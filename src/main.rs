use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};

use dq::analytics::{
    append_history_snapshot, diff_indexes, diff_since_history, find_recent_writes,
    find_stale_folders, json_escape, list_history_snapshots, parse_duration_secs, true_reclaimable,
    HISTORY_MIN_DIR_BYTES,
};
use dq::builder::build_and_write_index;
use dq::delta::NodeRef;
use dq::format::{format_bytes, parse_size, prev_path_for};
use dq::fuzzy::fuzzy_search;
use dq::git::{git_status, scan_git_tree};
use dq::index::MmapIndex;
use dq::platform::{bytes_to_os_string, canonicalize_clean, home_dir, homebrew_keg, stderr_is_tty};
use dq::scanner::{scan_tree, set_current_thread_background, ScanOptions, ScanProgress};
use dq::service::{
    ensure_watcher_for_index, install_service, service_status, uninstall_service,
    uninstall_watcher_for_root,
};
use dq::store::{
    discover_indexes, plan_disk_scan, remove_index_and_sidecars, repo_index_path_for,
    resolve_index_for_query, tree_index_path_for, ScanPlan,
};
use dq::trigram::{build_trigram_index_with_progress, grep_index, TrigramProgress};
use dq::updater::{apply_delta_update, compact_index, DirtyEvent};
use dq::watch::{current_journal_cursor_for, run_watch_daemon, update_once};

#[derive(Parser)]
#[command(
    name = "dq",
    version,
    about = "Disk Query (dq) — fast full-disk & Git file tree indexer with instant queries, fuzzy search, content grep, and snapshot diffs"
)]
struct Cli {
    /// Explicit path to a binary index file (.dqi); auto-selected from ~/.cache/dq/ when omitted
    #[arg(short = 'i', long = "index", global = true)]
    index: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Install and start background live watcher (macOS launchd LaunchAgent / Linux systemd)
    Install {
        /// Root directory to keep live (defaults to home directory)
        root: Option<PathBuf>,
        /// Flush interval in seconds
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Optional Linux ZFS dataset name for zfs diff updates
        #[arg(long)]
        zfs_dataset: Option<String>,
    },
    /// Stop and remove background live watcher service(s) (all if no root given)
    Uninstall {
        /// Optional root directory to stop watching
        root: Option<PathBuf>,
    },
    /// Show background watcher installation and runtime status
    Status,
}

#[derive(Subcommand)]
enum SyncServiceAction {
    /// Install & start background live sync daemon (macOS launchd / Linux systemd --user)
    Install,
    /// Stop & remove background live sync daemon
    Uninstall,
    /// Show background sync daemon status
    Status,
}

#[derive(Subcommand)]
enum SyncAction {
    /// Run a one-shot sync between a local folder and `host:remote_dir` (or a named pair)
    Run {
        /// Local directory path OR configured pair name (when remote is omitted)
        local_or_name: String,
        /// Remote target in `host:path` form (e.g. `bork:~/Lightspark`)
        remote: Option<String>,
        /// Push local -> remote only
        #[arg(long, conflicts_with = "pull")]
        push: bool,
        /// Pull remote -> local only
        #[arg(long, conflicts_with = "push")]
        pull: bool,
        /// Do not propagate deletions
        #[arg(long)]
        no_delete: bool,
        /// Preview actions without modifying files
        #[arg(long)]
        dry_run: bool,
        /// Extra ignore glob pattern (repeatable; `.dqsyncignore` and `.stignore` are auto-loaded)
        #[arg(long = "ignore")]
        ignore: Vec<String>,
        /// Include `.DS_Store` files (ignored by default)
        #[arg(long)]
        include_ds_store: bool,
        /// Zstd compression level (1-19, default 1 for max throughput)
        #[arg(long, default_value_t = 1)]
        zstd_level: i32,
        /// Parallel SSH Zstd transfer streams for bulk sync (default 4)
        #[arg(long, default_value_t = 4)]
        streams: usize,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Emit machine-readable JSON stats
        #[arg(long)]
        json: bool,
    },
    /// Keep a folder continuously synced in real time (FSEvents / inotify over persistent SSH)
    Watch {
        /// Local directory path OR configured pair name (when remote is omitted)
        local_or_name: String,
        /// Remote target in `host:path` form
        remote: Option<String>,
        /// Do not propagate deletions
        #[arg(long)]
        no_delete: bool,
        /// Extra ignore glob pattern (repeatable)
        #[arg(long = "ignore")]
        ignore: Vec<String>,
        /// Include `.DS_Store` files
        #[arg(long)]
        include_ds_store: bool,
        /// Zstd compression level (1-19, default 1 for max throughput)
        #[arg(long, default_value_t = 1)]
        zstd_level: i32,
        /// Parallel SSH Zstd transfer streams for bulk sync (default 4)
        #[arg(long, default_value_t = 4)]
        streams: usize,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
    },
    /// Save a named sync pair to ~/.config/dq/sync.json
    Add {
        /// Short pair name (e.g. `lightspark`)
        name: String,
        /// Local directory path (e.g. `~/Lightspark`)
        local: PathBuf,
        /// Remote target in `host:path` form (e.g. `bork:~/Lightspark`)
        remote: String,
        /// Extra ignore glob pattern (repeatable)
        #[arg(long = "ignore")]
        ignore: Vec<String>,
        /// Zstd compression level (1-19, default 3)
        #[arg(long, default_value_t = 3)]
        zstd_level: i32,
    },
    /// List configured sync pairs
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a configured sync pair
    Remove {
        /// Pair name to remove
        name: String,
    },
    /// Run live bidirectional watchers for all configured pairs (used by background service)
    Daemon,
    /// Manage background sync service (macOS launchd / Linux systemd --user)
    Service {
        #[command(subcommand)]
        action: SyncServiceAction,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Parallel scan of a directory, disk, or Git workspace into a compact DQI2 index
    Scan {
        /// Root directory to index (e.g. / or ~/Projects or /nvme/guests)
        #[arg(default_value = ".")]
        root: PathBuf,
        /// Stay on one filesystem (do not cross mount boundaries)
        #[arg(short = 'x', long)]
        one_file_system: bool,
        /// Worker threads (defaults to tuned OS concurrency)
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Exclude exact directory path(s) (repeatable)
        #[arg(long = "exclude")]
        exclude: Vec<PathBuf>,
        /// Load additional .gitignore-syntax exclude rules from file
        #[arg(long = "exclude-file")]
        exclude_file: Option<PathBuf>,
        /// Include private/sensitive folders (.ssh, .gnupg, .aws, Keychains, etc.) that are skipped by default
        #[arg(long)]
        include_private: bool,
        /// Git-aware fast scan using .git/index mmap + .gitignore pruning (works on single repos & multi-repo workspaces)
        #[arg(long)]
        git: bool,
        /// With --git: index only tracked files straight from .git/index (zero directory walks)
        #[arg(long)]
        tracked_only: bool,
        /// Force a standalone index instead of splicing into an existing covering parent index
        #[arg(long)]
        standalone: bool,
        /// Do not auto-install/start the background live watcher after scanning
        #[arg(long)]
        no_watch: bool,
        /// Do not skip virtual/auxiliary filesystems (/proc, /sys, /dev, /System/Volumes)
        #[arg(long)]
        no_skip_virtual: bool,
        /// Run worker threads at low background QoS (used by background watcher subprocesses)
        #[arg(long, hide = true)]
        background: bool,
    },

    /// Self-update `dq` to the latest GitHub release (or update a `.dqi` index when a path is given)
    #[command(visible_aliases = ["upgrade", "self-update"])]
    Update {
        /// Optional root directory to incrementally update its `.dqi` index (omit to self-update `dq`)
        root: Option<PathBuf>,
        /// Check whether a newer `dq` release is available without installing it
        #[arg(long)]
        check: bool,
        /// Reinstall even if already on the latest `dq` version
        #[arg(long)]
        force: bool,
        /// Install a specific release tag (e.g. `v0.2.7`)
        #[arg(long)]
        version: Option<String>,
        /// Stay on one filesystem (when updating an index)
        #[arg(short = 'x', long)]
        one_file_system: bool,
        /// Worker threads (when updating an index)
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Optional Linux ZFS dataset name (e.g. nvme/guests) for instant zfs diff updates
        #[arg(long)]
        zfs_dataset: Option<String>,
    },

    /// Compact base .dqi + sidecar .delta into a fresh pre-sorted DQI2 index
    Compact,

    /// Internal worker used by `dq watch` to apply a batch of dirty directory events in a
    /// short-lived process so the OS immediately reclaims 100% of delta/compaction memory.
    #[command(name = "_apply-events", hide = true)]
    ApplyEvents {
        #[arg(long, default_value_t = 0)]
        cursor: u64,
        #[arg(short = 'x', long)]
        one_file_system: bool,
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        #[arg(long = "exclude")]
        exclude: Vec<PathBuf>,
        #[arg(long)]
        include_private: bool,
        #[arg(long)]
        no_skip_virtual: bool,
        #[arg(long)]
        background: bool,
    },

    /// Background incremental daemon that flushes tiny .delta overlays every --interval seconds
    Watch {
        /// Root directory to index and watch
        #[arg(default_value = ".")]
        root: PathBuf,
        /// Flush interval in seconds (delayed batch updates, e.g. 60-300)
        #[arg(long, default_value_t = 120)]
        interval: u64,
        /// Stay on one filesystem
        #[arg(short = 'x', long)]
        one_file_system: bool,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Optional Linux ZFS dataset name for zfs diff polling
        #[arg(long)]
        zfs_dataset: Option<String>,
    },

    /// Instant largest items under a path (pre-sorted in index; parallel when --recursive)
    Top {
        /// Path inside the index (defaults to index root)
        path: Option<PathBuf>,
        /// Number of results
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        /// Sort and display apparent logical bytes instead of allocated disk blocks
        #[arg(long)]
        apparent: bool,
        /// Only show files
        #[arg(long)]
        files: bool,
        /// Only show directories
        #[arg(long)]
        dirs: bool,
        /// Search recursively across entire subtree (multi-threaded from root)
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Instant formatted directory tree with sizes and percentages
    Tree {
        /// Path inside the index (defaults to index root)
        path: Option<PathBuf>,
        /// Maximum display depth
        #[arg(short = 'd', long, default_value_t = 2)]
        depth: usize,
        /// Maximum children per directory
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
        /// Use apparent logical bytes instead of allocated disk usage
        #[arg(long)]
        apparent: bool,
    },

    /// Instant size & count summary for a specific path
    Stat {
        /// Path inside the index (defaults to index root)
        path: Option<PathBuf>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Instant direct-children directory listing for interactive browsing (sorted & sliced server-side)
    Ls {
        /// Path inside the index (defaults to index root)
        path: Option<PathBuf>,
        /// Sort key: name, size, mtime, or type
        #[arg(long, default_value = "name")]
        sort: String,
        /// Sort descending instead of ascending
        #[arg(long)]
        desc: bool,
        /// Group directories before files/symlinks (pass --dirs-first=false to disable)
        #[arg(long, default_value_t = true)]
        dirs_first: bool,
        /// Skip this many entries after sorting
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum entries to emit
        #[arg(short = 'n', long, default_value_t = 100000)]
        limit: usize,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Multi-threaded SIMD-accelerated substring search across all indexed names
    Find {
        /// Substring to match in filenames/dirnames
        pattern: String,
        /// Optional subtree root inside the index
        #[arg(short = 'p', long)]
        path: Option<PathBuf>,
        /// Minimum size filter (e.g. 10M, 1G)
        #[arg(long)]
        min_size: Option<String>,
        /// Maximum results
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        /// Case-insensitive match
        #[arg(short = 'I', long)]
        ignore_case: bool,
        /// Use apparent logical bytes instead of allocated disk usage
        #[arg(long)]
        apparent: bool,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Ultra-fast 64-bit bitmask + boundary-aware fuzzy file finder across indexed names/paths
    Fuzzy {
        /// Fuzzy query (supports multi-segment paths like `src/main.rs`)
        query: String,
        /// Maximum results
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Only match files (skip directories)
        #[arg(long)]
        files: bool,
        /// Allowed typos (0 = strict subsequence, 1 = 1-typo tolerant; default: auto)
        #[arg(long)]
        typos: Option<u8>,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Instant snapshot diff ("what grew since yesterday?") between two .dqi indexes or rolling .history
    Diff {
        /// Older index path (defaults to previous `.history` snapshot, or `<index>.prev` if present)
        old_index: Option<PathBuf>,
        /// Newer index path (defaults to `<index>`)
        new_index: Option<PathBuf>,
        /// Compare live index against rolling `.history` snapshot closest to `now - <duration>` (e.g. `24h`, `7d`, `6h`)
        #[arg(long)]
        since: Option<String>,
        /// Minimum absolute byte delta to report (e.g. 10M, 1G)
        #[arg(long, default_value = "1M")]
        min_delta: String,
        /// Maximum directory depth to compare
        #[arg(short = 'd', long, default_value_t = 6)]
        depth: usize,
        /// Maximum entries per section (grew / shrank)
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Compare apparent logical bytes instead of allocated disk blocks
        #[arg(long)]
        apparent: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// List rolling dir-only snapshots stored in `<index>.history`
    History {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Single-index mtime rollup ("what was written in the last 24h / 7d?" — zero prior history needed)
    Recent {
        /// Optional subtree root inside the index
        path: Option<PathBuf>,
        /// Lookback window (e.g. `24h`, `7d`, `6h`)
        #[arg(long, default_value = "24h")]
        since: String,
        /// Minimum recent bytes per folder (e.g. 10M, 100M)
        #[arg(long, default_value = "10M")]
        min_size: String,
        /// Maximum directory depth
        #[arg(short = 'd', long, default_value_t = 6)]
        depth: usize,
        /// Maximum folders to report
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        /// Use apparent logical bytes instead of allocated disk blocks
        #[arg(long)]
        apparent: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Show true unique space freed if a folder were deleted (excludes hardlinks shared outside)
    Reclaim {
        /// Path inside the index (defaults to index root)
        path: Option<PathBuf>,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Find largest folders untouched for N+ days (ideal for spotting stale caches)
    Stale {
        /// Optional subtree root inside the index
        path: Option<PathBuf>,
        /// Minimum age in days since any file in the folder was modified
        #[arg(long, default_value_t = 7)]
        days: u64,
        /// Minimum folder size (e.g. 100M, 1G)
        #[arg(long, default_value = "100M")]
        min_size: String,
        /// Maximum folders to report
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        /// Sort/filter by apparent logical bytes instead of allocated disk blocks
        #[arg(long)]
        apparent: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Parallel Git status via zero-copy .git/index mmap + OS-native bulk stat (no libgit2)
    GitStatus {
        /// Path to Git repository root
        #[arg(default_value = ".")]
        repo: PathBuf,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Skip untracked file discovery (only check tracked files for modifications/deletions)
        #[arg(long)]
        no_untracked: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Build compact 16-file block inverted trigram sidecar (<index>.trigram) for instant dq grep
    GrepIndex {
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Bypass the 500,000-file safety limit (for huge monorepos or full-disk indexes)
        #[arg(long)]
        force: bool,
    },

    /// Fast content search using <index>.trigram inverted index (falls back to parallel SIMD memmem)
    Grep {
        /// Literal substring pattern to search file contents for
        pattern: String,
        /// Case-insensitive match
        #[arg(short = 'I', long)]
        ignore_case: bool,
        /// Maximum matching lines
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Show index & delta overlay metadata
    Info,

    /// List all cached tree & Git repo indexes in ~/.cache/dq/
    Indexes {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Manage always-live background watcher service (macOS launchd / Linux systemd)
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },

    /// Ultra-fast, low-bandwidth bidirectional folder sync (Syncthing replacement)
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },

    /// Internal remote stdio RPC agent invoked over SSH by `dq sync`
    #[command(name = "_sync-agent", hide = true)]
    SyncAgent {
        /// Root directory to serve
        root: PathBuf,
    },

    /// Internal parallel Zstd stream receiver invoked over SSH by `dq sync`
    #[command(name = "_sync-stream-put", hide = true)]
    SyncStreamPut {
        /// Root directory to unpack into
        root: PathBuf,
    },

    /// Internal parallel Zstd stream sender invoked over SSH by `dq sync`
    #[command(name = "_sync-stream-get", hide = true)]
    SyncStreamGet {
        /// Zstd compression level
        #[arg(long, default_value_t = 1)]
        zstd_level: i32,
        /// Root directory to read from
        root: PathBuf,
    },

    /// Launch the interactive terminal code editor (`dq tui [path[:line[:col]]]` or `dq tui diffs`)
    #[command(disable_help_flag = true, disable_version_flag = true)]
    Tui {
        /// Arguments passed directly to the TUI (`[path[:line[:col]]]`, `diffs [path]`, `--help`, `--version`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Benchmark scan speed, parallel recursive top, parallel SIMD find, and fuzzy search
    Bench {
        /// Directory to benchmark
        #[arg(default_value = ".")]
        root: PathBuf,
        /// Stay on one filesystem
        #[arg(short = 'x', long)]
        one_file_system: bool,
        /// Worker threads
        #[arg(short = 'j', long)]
        threads: Option<usize>,
    },
}

fn expand_index_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn resolve_target(idx: &MmapIndex, path: Option<&Path>) -> Result<NodeRef, String> {
    match path {
        None => Ok(NodeRef::Base(0)),
        Some(p) => idx
            .lookup_path(p)
            .ok_or_else(|| format!("path not found in index: {}", p.display())),
    }
}

fn format_signed_bytes(delta: i128) -> String {
    if delta >= 0 {
        format!("+{}", format_bytes(delta as u64))
    } else {
        format!("-{}", format_bytes((-delta) as u64))
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let rem = s.len() - i;
        if i > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_rate(per_sec: f64) -> String {
    if per_sec >= 1_000_000.0 {
        format!("{:.2}M/s", per_sec / 1_000_000.0)
    } else if per_sec >= 1_000.0 {
        format!("{:.0}k/s", per_sec / 1_000.0)
    } else {
        format!("{:.0}/s", per_sec)
    }
}

/// Live stderr spinner (plus estimated progress bar when re-scanning an existing index).
/// Automatically disables itself when stderr is not a TTY and clears the line on drop.
struct ScanSpinner {
    phase: Arc<AtomicU8>, // 0 = scanning, 1 = writing index, 2 = stop
    total_nodes_final: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ScanSpinner {
    fn start(
        label: String,
        progress: Option<Arc<ScanProgress>>,
        expected_nodes: Option<u64>,
    ) -> Self {
        let is_tty = stderr_is_tty();
        let phase = Arc::new(AtomicU8::new(0));
        let total_nodes_final = Arc::new(AtomicU64::new(0));
        if !is_tty {
            return Self {
                phase,
                total_nodes_final,
                handle: None,
            };
        }

        let p_phase = Arc::clone(&phase);
        let p_total = Arc::clone(&total_nodes_final);
        let handle = std::thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let t0 = Instant::now();
            let mut tick = 0usize;
            let mut drew = false;

            while p_phase.load(Ordering::Relaxed) < 2 {
                let elapsed = t0.elapsed().as_secs_f64();
                let ph = p_phase.load(Ordering::Relaxed);
                let spin = FRAMES[tick % FRAMES.len()];
                tick += 1;

                // Wait 120ms before first draw so ultra-fast 10ms scans don't flicker
                if elapsed >= 0.12 {
                    drew = true;
                    let mut stderr = std::io::stderr().lock();
                    if ph == 0 {
                        if let Some(ref prog) = progress {
                            let files = prog.files.load(Ordering::Relaxed);
                            let dirs = prog.dirs.load(Ordering::Relaxed);
                            let bytes = prog.bytes.load(Ordering::Relaxed);
                            let nodes = files + dirs;
                            let rate = if elapsed > 0.05 { nodes as f64 / elapsed } else { 0.0 };
                            if let Some(exp) = expected_nodes.filter(|&e| e > 100) {
                                let pct = ((nodes as f64 / exp as f64) * 100.0).min(99.0);
                                let filled = ((pct / 100.0) * 18.0).round() as usize;
                                let bar: String = "█".repeat(filled) + &"░".repeat(18 - filled);
                                let _ = write!(
                                    stderr,
                                    "\r\x1b[2K{spin} Scanning {label}  [{bar}] {:>2.0}%  {} nodes · {} · {} · {:.1}s",
                                    pct,
                                    format_count(nodes),
                                    format_bytes(bytes),
                                    format_rate(rate),
                                    elapsed
                                );
                            } else {
                                let _ = write!(
                                    stderr,
                                    "\r\x1b[2K{spin} Scanning {label}  {} nodes ({} files, {} dirs) · {} · {} · {:.1}s",
                                    format_count(nodes),
                                    format_count(files),
                                    format_count(dirs),
                                    format_bytes(bytes),
                                    format_rate(rate),
                                    elapsed
                                );
                            }
                        } else {
                            let _ = write!(stderr, "\r\x1b[2K{spin} Scanning {label} · {:.1}s", elapsed);
                        }
                    } else {
                        let tot = p_total.load(Ordering::Relaxed);
                        let _ = write!(
                            stderr,
                            "\r\x1b[2K{spin} Writing index ({} nodes) · {:.1}s",
                            format_count(tot),
                            elapsed
                        );
                    }
                    let _ = stderr.flush();
                }

                std::thread::sleep(Duration::from_millis(80));
            }

            if drew {
                let mut stderr = std::io::stderr().lock();
                let _ = write!(stderr, "\r\x1b[2K");
                let _ = stderr.flush();
            }
        });

        Self {
            phase,
            total_nodes_final,
            handle: Some(handle),
        }
    }

    fn set_indexing(&self, total_nodes: u64) {
        self.total_nodes_final.store(total_nodes, Ordering::Relaxed);
        self.phase.store(1, Ordering::Relaxed);
    }

    fn finish(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.phase.store(2, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ScanSpinner {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Live stderr progress bar for `dq grep-index` (exact % bar since candidate file count is known).
struct TrigramSpinner {
    progress: Arc<TrigramProgress>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TrigramSpinner {
    fn start(label: String, progress: Arc<TrigramProgress>) -> Self {
        let is_tty = stderr_is_tty();
        if !is_tty {
            return Self {
                progress,
                handle: None,
            };
        }
        let prog = Arc::clone(&progress);
        let handle = std::thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let t0 = Instant::now();
            let mut tick = 0usize;
            let mut drew = false;

            while prog.phase.load(Ordering::Relaxed) < 3 {
                let elapsed = t0.elapsed().as_secs_f64();
                let ph = prog.phase.load(Ordering::Relaxed);
                let spin = FRAMES[tick % FRAMES.len()];
                tick += 1;

                if elapsed >= 0.12 {
                    drew = true;
                    let mut stderr = std::io::stderr().lock();
                    match ph {
                        0 => {
                            let _ = write!(
                                stderr,
                                "\r\x1b[2K{spin} Collecting text files in {label} · {:.1}s",
                                elapsed
                            );
                        }
                        1 => {
                            let tot = prog.total_candidates.load(Ordering::Relaxed).max(1);
                            let done = prog.processed.load(Ordering::Relaxed).min(tot);
                            let bytes = prog.bytes_read.load(Ordering::Relaxed);
                            let pct = (done as f64 / tot as f64) * 100.0;
                            let filled = ((pct / 100.0) * 18.0).round() as usize;
                            let bar: String = "█".repeat(filled) + &"░".repeat(18 - filled);
                            let rate = if elapsed > 0.05 { done as f64 / elapsed } else { 0.0 };
                            let _ = write!(
                                stderr,
                                "\r\x1b[2K{spin} Indexing content [{bar}] {:>3.0}%  {}/{} files · {} · {} · {:.1}s",
                                pct,
                                format_count(done),
                                format_count(tot),
                                format_bytes(bytes),
                                format_rate(rate),
                                elapsed
                            );
                        }
                        _ => {
                            let docs = prog.indexed_docs.load(Ordering::Relaxed);
                            let bytes = prog.bytes_read.load(Ordering::Relaxed);
                            let _ = write!(
                                stderr,
                                "\r\x1b[2K{spin} Sorting & writing trigram index ({} text files, {}) · {:.1}s",
                                format_count(docs),
                                format_bytes(bytes),
                                elapsed
                            );
                        }
                    }
                    let _ = stderr.flush();
                }

                std::thread::sleep(Duration::from_millis(80));
            }

            if drew {
                let mut stderr = std::io::stderr().lock();
                let _ = write!(stderr, "\r\x1b[2K");
                let _ = stderr.flush();
            }
        });
        Self {
            progress,
            handle: Some(handle),
        }
    }

    fn finish(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.progress.phase.store(3, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TrigramSpinner {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let explicit_index = cli.index.as_deref().map(expand_index_path);

    match cli.command {
        Commands::Scan {
            root,
            one_file_system,
            threads,
            exclude,
            exclude_file,
            include_private,
            git,
            tracked_only,
            standalone,
            no_watch,
            no_skip_virtual,
            background,
        } => {
            if background {
                set_current_thread_background();
            }
            let mut opts = ScanOptions::default();
            opts.one_file_system = one_file_system;
            opts.background = background;
            if let Some(t) = threads {
                opts.threads = t.max(1);
            }
            opts.exclude_paths = exclude;
            opts.skip_virtual_fs = !no_skip_virtual;
            opts.skip_private = !include_private;
            if let Some(ef) = exclude_file {
                let mut rules = opts
                    .ignore_rules
                    .as_deref()
                    .cloned()
                    .unwrap_or_default();
                rules.add_file(&ef);
                opts.ignore_rules = Some(Arc::new(rules));
            }

            let total_start = Instant::now();
            let canonical_root = canonicalize_clean(&root);
            let cursor = current_journal_cursor_for(&canonical_root);
            let auto_watch = !git
                && !no_watch
                && explicit_index.is_none()
                && std::env::var_os("DQ_NO_AUTO_WATCH").is_none()
                && std::env::var_os("DQ_CACHE_DIR").is_none();

            // Unified routing when `-i` is omitted:
            // - `--git` -> isolated `~/.cache/dq/repos/<slug>-<hash>.dqi` (never touches disk trees!)
            // - `--standalone` -> dedicated `~/.cache/dq/trees/<slug>-<hash>.dqi`
            // - default -> smart ScanPlan: splice subfolder in place / refresh same root / subsume narrower / new disjoint root
            let (index_path, subsumed_children) = if let Some(p) = explicit_index {
                (p, Vec::new())
            } else if git {
                (repo_index_path_for(&canonical_root), Vec::new())
            } else if standalone {
                (tree_index_path_for(&canonical_root), Vec::new())
            } else {
                match plan_disk_scan(&canonical_root) {
                    ScanPlan::SpliceSubtree {
                        existing_index,
                        existing_root,
                        target_subpath,
                    } => {
                        let progress = Arc::new(ScanProgress::default());
                        opts.progress = Some(Arc::clone(&progress));
                        let spinner = ScanSpinner::start(
                            format!("{} (refreshing inside {})", target_subpath.display(), existing_root.display()),
                            Some(progress),
                            None,
                        );
                        let stats = apply_delta_update(
                            &existing_index,
                            &[DirtyEvent {
                                path: target_subpath.clone(),
                                rescan_subtree: true,
                            }],
                            &opts,
                            cursor,
                        )
                        .map_err(|e| format!("subtree refresh failed: {e}"))?;
                        if let Ok(live_idx) = MmapIndex::open(&existing_index) {
                            let _ = append_history_snapshot(&live_idx, HISTORY_MIN_DIR_BYTES);
                        }
                        spinner.finish();
                        println!(
                            "Refreshed subtree {} inside {} ({})",
                            target_subpath.display(),
                            existing_root.display(),
                            existing_index.display()
                        );
                        println!(
                            "  Updated:  +{} -{} ~{} entries | delta {} | {} ms{}",
                            stats.entries_added,
                            stats.entries_removed,
                            stats.entries_modified,
                            format_bytes(stats.delta_bytes),
                            stats.duration_ms,
                            if stats.compacted { " (auto-compacted)" } else { "" }
                        );
                        if auto_watch {
                            match ensure_watcher_for_index(&existing_root, &existing_index, 30) {
                                Ok(msg) => println!("  Watcher:  {msg}"),
                                Err(e) => eprintln!("  Watcher:  not started ({e})"),
                            }
                        }
                        return Ok(());
                    }
                    ScanPlan::ReplaceSameRoot { index_path } => (index_path, Vec::new()),
                    ScanPlan::SubsumeChildren {
                        new_index_path,
                        subsumed,
                    } => (new_index_path, subsumed),
                    ScanPlan::NewRoot { index_path } => (index_path, Vec::new()),
                }
            };

            // If re-scanning the same root into an existing index, use previous node_count
            // to show an estimated progress bar alongside the live spinner!
            let expected_nodes = if !git {
                MmapIndex::open(&index_path).ok().and_then(|prev| {
                    let prev_root = PathBuf::from(bytes_to_os_string(prev.root_path_bytes()));
                    if prev_root == canonical_root {
                        Some(prev.header().node_count)
                    } else {
                        None
                    }
                })
            } else {
                None
            };

            let progress = if !git {
                let p = Arc::new(ScanProgress::default());
                opts.progress = Some(Arc::clone(&p));
                Some(p)
            } else {
                None
            };
            let spinner = ScanSpinner::start(
                canonical_root.display().to_string(),
                progress,
                expected_nodes,
            );

            let scan = if git {
                scan_git_tree(&root, opts.threads, tracked_only)
                    .map_err(|e| format!("git scan failed: {e}"))?
            } else {
                scan_tree(&root, &opts).map_err(|e| format!("scan failed: {e}"))?
            };
            spinner.set_indexing(scan.total_nodes as u64);
            let build_start = Instant::now();
            let summary = build_and_write_index(&scan, &index_path, cursor)
                .map_err(|e| format!("write index failed: {e}"))?;
            // Append compact dir-only snapshot (< 1 MiB) to rolling `.history` for `dq diff --since 24h/7d`
            if let Ok(live_idx) = MmapIndex::open(&index_path) {
                let _ = append_history_snapshot(&live_idx, HISTORY_MIN_DIR_BYTES);
            }
            // Prune any narrower overlapping indexes (and their watchers) now subsumed by this broader scan
            for old in &subsumed_children {
                if old.path != index_path {
                    if auto_watch {
                        uninstall_watcher_for_root(&old.root);
                    }
                    let _ = remove_index_and_sidecars(&old.path);
                }
            }
            spinner.finish();
            let build_ms = build_start.elapsed().as_millis();
            let total_ms = total_start.elapsed().as_millis();
            let rate = if scan.duration_ms > 0 {
                (summary.node_count as f64 / (scan.duration_ms as f64 / 1000.0)) as u64
            } else {
                summary.node_count as u64
            };

            println!(
                "Scanned {} -> {}",
                scan.root_path.display(),
                index_path.display()
            );
            println!(
                "  Nodes:    {} ({} files, {} dirs) | Read errors: {}",
                summary.node_count, summary.total_files, summary.total_dirs, scan.read_errors
            );
            println!(
                "  Size:     {} allocated | {} apparent",
                format_bytes(summary.total_alloc),
                format_bytes(summary.total_size)
            );
            println!(
                "  Timing:   walk {} ms ({} entries/sec) | build+write {} ms | total {} ms",
                scan.duration_ms, rate, build_ms, total_ms
            );
            println!(
                "  Index:    {} hot (.dqi) + {} cold (.meta) | journal cursor: {}",
                format_bytes(summary.index_bytes),
                format_bytes(summary.meta_bytes),
                cursor
            );
            if !subsumed_children.is_empty() {
                println!(
                    "  Subsumed: {} narrower index(es) replaced by this broader scan",
                    subsumed_children.len()
                );
            }
            if auto_watch {
                match ensure_watcher_for_index(&scan.root_path, &index_path, 60) {
                    Ok(msg) => println!("  Watcher:  {msg}"),
                    Err(e) => eprintln!("  Watcher:  not started ({e})"),
                }
            }
        }

        Commands::Update {
            root,
            check,
            force,
            version,
            one_file_system,
            threads,
            zfs_dataset,
        } => {
            let is_index_update = root.is_some()
                || explicit_index.is_some()
                || one_file_system
                || threads.is_some()
                || zfs_dataset.is_some();
            if !is_index_update || check || force || version.is_some() {
                run_self_update(version.as_deref(), check, force)?;
            } else {
                let root = root.unwrap_or_else(|| PathBuf::from("."));
                let mut opts = ScanOptions::default();
                opts.one_file_system = one_file_system;
                if let Some(t) = threads {
                    opts.threads = t.max(1);
                }
                let canonical_root = canonicalize_clean(&root);
                let index_path = match explicit_index {
                    Some(p) => p,
                    None => resolve_index_for_query(None, Some(&canonical_root), false)
                        .unwrap_or_else(|_| tree_index_path_for(&canonical_root)),
                };
                let effective_root = MmapIndex::open(&index_path)
                    .map(|i| i.root_path())
                    .unwrap_or(canonical_root);
                update_once(&effective_root, &index_path, &opts, zfs_dataset.as_deref())
                    .map_err(|e| format!("update failed: {e}"))?;
                if let Ok(live_idx) = MmapIndex::open(&index_path) {
                    let _ = append_history_snapshot(&live_idx, HISTORY_MIN_DIR_BYTES);
                }
            }
        }

        Commands::Compact => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, false)?;
            let t0 = Instant::now();
            let summary = compact_index(&index_path)
                .map_err(|e| format!("compact failed: {e}"))?;
            if let Ok(live_idx) = MmapIndex::open(&index_path) {
                let _ = append_history_snapshot(&live_idx, HISTORY_MIN_DIR_BYTES);
            }
            println!(
                "Compacted {} in {} ms -> {} nodes ({} hot .dqi + {} cold .meta, {} alloc)",
                index_path.display(),
                t0.elapsed().as_millis(),
                summary.node_count,
                format_bytes(summary.index_bytes),
                format_bytes(summary.meta_bytes),
                format_bytes(summary.total_alloc)
            );
        }

        Commands::ApplyEvents {
            cursor,
            one_file_system,
            threads,
            exclude,
            include_private,
            no_skip_virtual,
            background,
        } => {
            use std::io::Read;

            if background {
                set_current_thread_background();
            }

            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, false)?;
            let mut opts = ScanOptions::default();
            opts.one_file_system = one_file_system;
            opts.background = background;
            if let Some(t) = threads {
                opts.threads = t.max(1);
            } else if background {
                opts.threads = 2;
            }
            opts.exclude_paths = exclude;
            opts.skip_virtual_fs = !no_skip_virtual;
            opts.skip_private = !include_private;

            let mut raw = Vec::new();
            std::io::stdin()
                .read_to_end(&mut raw)
                .map_err(|e| format!("failed reading dirty events from stdin: {e}"))?;

            let mut events = Vec::new();
            for rec in raw.split(|&b| b == 0) {
                if rec.len() < 2 {
                    continue;
                }
                let rescan_subtree = rec[0] == b'R';
                let path = PathBuf::from(bytes_to_os_string(&rec[1..]));
                events.push(DirtyEvent {
                    path,
                    rescan_subtree,
                });
            }

            let stats = apply_delta_update(&index_path, &events, &opts, cursor)
                .map_err(|e| format!("apply-events failed: {e}"))?;
            println!(
                "{} {} {} {} {} {} {} {} {}",
                stats.dirty_dirs_processed,
                stats.subtrees_rescanned,
                stats.entries_added,
                stats.entries_removed,
                stats.entries_modified,
                stats.delta_bytes,
                stats.root_alloc,
                if stats.compacted { 1 } else { 0 },
                stats.duration_ms
            );
        }

        Commands::Watch {
            root,
            interval,
            one_file_system,
            threads,
            zfs_dataset,
        } => {
            set_current_thread_background();
            let mut opts = ScanOptions::default();
            opts.one_file_system = one_file_system;
            opts.background = true;
            // Background watcher defaults to 2 Efficiency-core / low-priority threads so it
            // never saturates P-cores during FSEvents rescans or subtree grafts.
            opts.threads = threads.map(|t| t.max(1)).unwrap_or(2);
            let canonical_root = canonicalize_clean(&root);
            let index_path = match explicit_index {
                Some(p) => p,
                None => match plan_disk_scan(&canonical_root) {
                    ScanPlan::ReplaceSameRoot { index_path } => index_path,
                    ScanPlan::SpliceSubtree { existing_index, .. } => existing_index,
                    ScanPlan::SubsumeChildren { new_index_path, .. } => new_index_path,
                    ScanPlan::NewRoot { index_path } => index_path,
                },
            };
            run_watch_daemon(&canonical_root, &index_path, &opts, interval, zfs_dataset.as_deref())
                .map_err(|e| format!("watch failed: {e}"))?;
        }

        Commands::Top {
            path,
            limit,
            apparent,
            files,
            dirs,
            recursive,
            json,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let start = resolve_target(&idx, path.as_deref())?;
            let parent_v = idx.node_view(start);
            let denom = if apparent {
                parent_v.size.max(1)
            } else {
                parent_v.alloc.max(1)
            };
            let results = idx.top(start, limit, apparent, files, dirs, recursive);
            let elapsed_us = t0.elapsed().as_micros();

            if json {
                print!("{{\"query_us\":{elapsed_us},\"items\":[");
                for (i, r) in results.iter().enumerate() {
                    let v = idx.node_view(*r);
                    let val = if apparent { v.size } else { v.alloc };
                    let pct = (val as f64 / denom as f64) * 100.0;
                    let full = idx.full_path(*r).display().to_string();
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"is_dir\":{},\"alloc_bytes\":{},\"apparent_bytes\":{},\"files\":{},\"share_pct\":{:.2}}}",
                        json_escape(&full),
                        v.is_dir(),
                        v.alloc,
                        v.size,
                        v.subtree_files,
                        pct
                    );
                }
                println!("]}}");
            } else {
                println!(
                    "{:>10}  {:>6}  {:>9}  {}",
                    if apparent { "APPARENT" } else { "ALLOCATED" },
                    "SHARE",
                    "FILES",
                    "PATH"
                );
                for r in results {
                    let v = idx.node_view(r);
                    let val = if apparent { v.size } else { v.alloc };
                    let pct = (val as f64 / denom as f64) * 100.0;
                    let suffix = if v.is_dir() { "/" } else { "" };
                    let display = if recursive {
                        idx.full_path(r).display().to_string()
                    } else {
                        idx.name_lossy(r).into_owned()
                    };
                    println!(
                        "{:>10}  {:5.1}%  {:>9}  {}{suffix}",
                        format_bytes(val),
                        pct,
                        v.subtree_files,
                        display
                    );
                }
                eprintln!("(query served from mmap in {elapsed_us} µs)");
            }
        }

        Commands::Tree {
            path,
            depth,
            limit,
            apparent,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let start = resolve_target(&idx, path.as_deref())?;
            let out = idx.format_tree(start, depth, limit, apparent);
            let elapsed_us = t0.elapsed().as_micros();
            print!("{out}");
            eprintln!("(query served from mmap in {elapsed_us} µs)");
        }

        Commands::Stat { path, json } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let r = resolve_target(&idx, path.as_deref())?;
            let v = idx.node_view(r);
            let meta_mmap = idx.open_meta().ok().flatten();
            let (ino, mtime) = match r {
                NodeRef::Base(id) => meta_mmap
                    .as_ref()
                    .map(|mm| {
                        let m = idx.meta_slice(mm)[id as usize];
                        (m.inode, m.mtime_sec)
                    })
                    .unwrap_or((0, 0)),
                NodeRef::Overlay(oid) => {
                    let on = &idx.overlay().unwrap().overlay_nodes[oid as usize];
                    (on.inode, on.mtime_sec)
                }
            };
            let elapsed_us = t0.elapsed().as_micros();
            let full = idx.full_path(r).display().to_string();
            let kind_str = if v.is_dir() {
                "directory"
            } else if v.is_file() {
                "file"
            } else if v.is_symlink() {
                "symlink"
            } else {
                "other"
            };
            if json {
                println!(
                    "{{\"path\":{},\"type\":{},\"alloc_bytes\":{},\"apparent_bytes\":{},\"subtree_files\":{},\"subtree_dirs\":{},\"direct_entries\":{},\"inode\":{},\"mtime_unix\":{},\"query_us\":{}}}",
                    json_escape(&full),
                    json_escape(kind_str),
                    v.alloc,
                    v.size,
                    v.subtree_files,
                    v.subtree_dirs,
                    v.child_count,
                    ino,
                    mtime,
                    elapsed_us
                );
            } else {
                println!("Path:           {full}");
                println!("Type:           {kind_str}");
                println!("Allocated:      {} ({} B)", format_bytes(v.alloc), v.alloc);
                println!("Apparent:       {} ({} B)", format_bytes(v.size), v.size);
                println!("Subtree files:  {}", v.subtree_files);
                println!("Subtree dirs:   {}", v.subtree_dirs);
                println!("Direct entries: {}", v.child_count);
                println!("Inode / mtime:  {} / {}", ino, mtime);
                eprintln!("(query served from mmap in {elapsed_us} µs)");
            }
        }

        Commands::Ls {
            path,
            sort,
            desc,
            dirs_first,
            offset,
            limit,
            json,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let r = resolve_target(&idx, path.as_deref())?;
            let v = idx.node_view(r);
            if !v.is_dir() {
                return Err(format!(
                    "path is not a directory: {}",
                    idx.full_path(r).display()
                ));
            }
            let meta_mmap = idx.open_meta().ok().flatten();
            struct Row {
                name: Vec<u8>,
                flags: u8,
                alloc: u64,
                size: u64,
                subtree_files: u32,
                subtree_dirs: u32,
                mtime: i64,
            }
            let meta_of = |cr: NodeRef| -> i64 {
                match cr {
                    NodeRef::Base(cid) => meta_mmap
                        .as_ref()
                        .map(|mm| idx.meta_slice(mm)[cid as usize].mtime_sec)
                        .unwrap_or(0),
                    NodeRef::Overlay(oid) => {
                        idx.overlay().unwrap().overlay_nodes[oid as usize].mtime_sec
                    }
                }
            };
            let mut rows: Vec<Row> = idx
                .children_of(r)
                .into_iter()
                .filter(|cr| !matches!(cr, NodeRef::Base(cid) if idx.is_base_tombstoned(*cid)))
                .map(|cr| {
                    let cv = idx.node_view(cr);
                    Row {
                        name: idx.name_bytes(cr).to_vec(),
                        flags: cv.flags,
                        alloc: cv.alloc,
                        size: cv.size,
                        subtree_files: cv.subtree_files,
                        subtree_dirs: cv.subtree_dirs,
                        mtime: meta_of(cr),
                    }
                })
                .collect();
            let total = rows.len();
            let kind_rank = |flags: u8| -> u8 {
                let nv_flags = flags;
                if nv_flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_DIR {
                    0
                } else if nv_flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_FILE {
                    1
                } else if nv_flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_SYMLINK {
                    2
                } else {
                    3
                }
            };
            let name_key = |n: &[u8]| -> Vec<u8> {
                n.iter().map(|b| b.to_ascii_lowercase()).collect()
            };
            rows.sort_by(|a, b| {
                let primary = match sort.as_str() {
                    "size" => a.size.cmp(&b.size).then_with(|| name_key(&a.name).cmp(&name_key(&b.name))),
                    "mtime" => a.mtime.cmp(&b.mtime).then_with(|| name_key(&a.name).cmp(&name_key(&b.name))),
                    "type" => kind_rank(a.flags).cmp(&kind_rank(b.flags)).then_with(|| name_key(&a.name).cmp(&name_key(&b.name))),
                    _ => name_key(&a.name).cmp(&name_key(&b.name)),
                };
                let ordered = if desc { primary.reverse() } else { primary };
                if dirs_first && sort.as_str() != "type" {
                    let ad = kind_rank(a.flags) == 0;
                    let bd = kind_rank(b.flags) == 0;
                    bd.cmp(&ad).then(ordered)
                } else {
                    ordered
                }
            });
            let page: Vec<&Row> = rows.iter().skip(offset).take(limit).collect();
            let elapsed_us = t0.elapsed().as_micros();
            let full = idx.full_path(r).display().to_string();
            if json {
                let mut out = String::with_capacity(page.len() * 96 + 256);
                out.push_str(&format!(
                    "{{\"path\":{},\"total\":{},\"offset\":{},\"query_us\":{},\"entries\":[",
                    json_escape(&full),
                    total,
                    offset,
                    elapsed_us
                ));
                for (i, row) in page.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let kind_str = if row.flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_DIR {
                        "directory"
                    } else if row.flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_FILE {
                        "file"
                    } else if row.flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_SYMLINK {
                        "symlink"
                    } else {
                        "other"
                    };
                    out.push_str(&format!(
                        "{{\"name\":{},\"type\":{},\"alloc_bytes\":{},\"apparent_bytes\":{},\"subtree_files\":{},\"subtree_dirs\":{},\"mtime_unix\":{}}}",
                        json_escape(&String::from_utf8_lossy(&row.name)),
                        json_escape(kind_str),
                        row.alloc,
                        row.size,
                        row.subtree_files,
                        row.subtree_dirs,
                        row.mtime
                    ));
                }
                out.push_str("]}");
                println!("{out}");
            } else {
                println!("{full} — {total} entries (showing {})", page.len());
                for row in &page {
                    let kind_ch = if row.flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_DIR {
                        'd'
                    } else if row.flags & dq::format::FLAG_KIND_MASK == dq::format::KIND_SYMLINK {
                        'l'
                    } else {
                        '-'
                    };
                    println!(
                        "{} {:>10}  {}",
                        kind_ch,
                        format_bytes(row.alloc),
                        String::from_utf8_lossy(&row.name)
                    );
                }
                eprintln!("(query served from mmap in {elapsed_us} µs)");
            }
        }

        Commands::Find {
            pattern,
            path,
            min_size,
            limit,
            ignore_case,
            apparent,
            threads,
            json,
        } => {
            let min_bytes = match min_size {
                Some(s) => parse_size(&s)?,
                None => 0,
            };
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let start = resolve_target(&idx, path.as_deref())?;
            let hits = idx.find_with_threads(&pattern, start, min_bytes, limit, apparent, ignore_case, threads);
            let elapsed_us = t0.elapsed().as_micros();
            if json {
                print!("{{\"query_us\":{elapsed_us},\"hits\":[");
                for (i, r) in hits.iter().enumerate() {
                    let v = idx.node_view(*r);
                    let full = idx.full_path(*r).display().to_string();
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"is_dir\":{},\"alloc_bytes\":{},\"apparent_bytes\":{}}}",
                        json_escape(&full),
                        v.is_dir(),
                        v.alloc,
                        v.size
                    );
                }
                println!("]}}");
            } else {
                for r in hits {
                    let v = idx.node_view(r);
                    let val = if apparent { v.size } else { v.alloc };
                    let suffix = if v.is_dir() { "/" } else { "" };
                    println!(
                        "{:>10}  {}{suffix}",
                        format_bytes(val),
                        idx.full_path(r).display()
                    );
                }
                eprintln!("(search served from mmap in {elapsed_us} µs)");
            }
        }

        Commands::Fuzzy {
            query,
            limit,
            files,
            typos,
            threads,
            json,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, true)?;
            let t0 = Instant::now();
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let hits = fuzzy_search(&idx, &query, limit, files, typos, threads);
            let elapsed_us = t0.elapsed().as_micros();
            if json {
                print!("{{\"query_us\":{elapsed_us},\"hits\":[");
                for (i, h) in hits.iter().enumerate() {
                    let full = idx.full_path(h.node).display().to_string();
                    if i > 0 {
                        print!(",");
                    }
                    let v = idx.node_view(h.node);
                    print!(
                        "{{\"path\":{},\"score\":{},\"is_dir\":{},\"alloc_bytes\":{}}}",
                        json_escape(&full),
                        h.score,
                        v.is_dir(),
                        v.alloc
                    );
                }
                println!("]}}");
            } else {
                for h in hits {
                    println!("{:>6}  {}", h.score, idx.full_path(h.node).display());
                }
                eprintln!("(fuzzy search served from mmap in {elapsed_us} µs)");
            }
        }

        Commands::Diff {
            old_index,
            new_index,
            since,
            min_delta,
            depth,
            limit,
            apparent,
            json,
        } => {
            let min_abs = parse_size(&min_delta)?;
            let new_p = match new_index {
                Some(p) => p,
                None => resolve_index_for_query(explicit_index.as_deref(), None, false)?,
            };
            let (old_label, rep) = if let Some(since_str) = since {
                let secs = parse_duration_secs(&since_str)?;
                let live_idx = MmapIndex::open(&new_p)
                    .map_err(|e| format!("open {}: {e}", new_p.display()))?;
                let r = diff_since_history(&live_idx, secs, min_abs, limit, depth, apparent)
                    .map_err(|e| format!("history diff failed: {e}"))?;
                (format!("history(-{since_str})"), r)
            } else if let Some(old_p) = old_index {
                let old_idx = MmapIndex::open(&old_p)
                    .map_err(|e| format!("open old snapshot {}: {e}", old_p.display()))?;
                let new_idx = MmapIndex::open(&new_p)
                    .map_err(|e| format!("open new snapshot {}: {e}", new_p.display()))?;
                let r = diff_indexes(&old_idx, &new_idx, min_abs, limit, depth, apparent);
                (old_p.display().to_string(), r)
            } else {
                let legacy_prev = prev_path_for(&new_p);
                if legacy_prev.is_file() {
                    let old_idx = MmapIndex::open(&legacy_prev)
                        .map_err(|e| format!("open old snapshot {}: {e}", legacy_prev.display()))?;
                    let new_idx = MmapIndex::open(&new_p)
                        .map_err(|e| format!("open new snapshot {}: {e}", new_p.display()))?;
                    let r = diff_indexes(&old_idx, &new_idx, min_abs, limit, depth, apparent);
                    (legacy_prev.display().to_string(), r)
                } else {
                    let live_idx = MmapIndex::open(&new_p)
                        .map_err(|e| format!("open {}: {e}", new_p.display()))?;
                    let r = diff_since_history(&live_idx, 0, min_abs, limit, depth, apparent)
                        .map_err(|e| format!("history diff failed: {e}"))?;
                    ("history(prev)".to_string(), r)
                }
            };

            if json {
                print!(
                    "{{\"old_root\":{},\"new_root\":{},\"old_built_at\":{},\"new_built_at\":{},\"total_old_bytes\":{},\"total_new_bytes\":{},\"total_delta_bytes\":{},\"duration_us\":{},\"grew\":[",
                    json_escape(&rep.old_root),
                    json_escape(&rep.new_root),
                    rep.old_built_at,
                    rep.new_built_at,
                    rep.total_old_bytes,
                    rep.total_new_bytes,
                    rep.total_delta_bytes,
                    rep.duration_us
                );
                for (i, e) in rep.top_grew.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"old_bytes\":{},\"new_bytes\":{},\"delta_bytes\":{},\"delta_files\":{}}}",
                        json_escape(&e.path),
                        e.old_bytes,
                        e.new_bytes,
                        e.delta_bytes,
                        e.delta_files
                    );
                }
                print!("],\"shrank\":[");
                for (i, e) in rep.top_shrank.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"old_bytes\":{},\"new_bytes\":{},\"delta_bytes\":{},\"delta_files\":{}}}",
                        json_escape(&e.path),
                        e.old_bytes,
                        e.new_bytes,
                        e.delta_bytes,
                        e.delta_files
                    );
                }
                println!("]}}");
            } else {
                println!(
                    "Snapshot diff: {} -> {} (net {} | {} -> {})",
                    old_label,
                    new_p.display(),
                    format_signed_bytes(rep.total_delta_bytes),
                    format_bytes(rep.total_old_bytes),
                    format_bytes(rep.total_new_bytes)
                );
                if !rep.top_grew.is_empty() {
                    println!("\nTOP GREW:");
                    println!("{:>12}  {:>10} -> {:>10}  {:>9}  PATH", "DELTA", "OLD", "NEW", "DFILES");
                    for e in &rep.top_grew {
                        println!(
                            "{:>12}  {:>10} -> {:>10}  {:+9}  {}/",
                            format_signed_bytes(e.delta_bytes),
                            format_bytes(e.old_bytes),
                            format_bytes(e.new_bytes),
                            e.delta_files,
                            e.path
                        );
                    }
                }
                if !rep.top_shrank.is_empty() {
                    println!("\nTOP SHRANK:");
                    println!("{:>12}  {:>10} -> {:>10}  {:>9}  PATH", "DELTA", "OLD", "NEW", "DFILES");
                    for e in &rep.top_shrank {
                        println!(
                            "{:>12}  {:>10} -> {:>10}  {:+9}  {}/",
                            format_signed_bytes(e.delta_bytes),
                            format_bytes(e.old_bytes),
                            format_bytes(e.new_bytes),
                            e.delta_files,
                            e.path
                        );
                    }
                }
                eprintln!("(diff computed from mmap in {} µs)", rep.duration_us);
            }
        }

        Commands::History { json } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, false)?;
            let snaps = list_history_snapshots(&index_path)
                .map_err(|e| format!("read history for {}: {e}", index_path.display()))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if json {
                print!("{{\"snapshots\":[");
                for (i, s) in snaps.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    let age_h = ((now - s.timestamp_unix).max(0) as f64) / 3600.0;
                    print!(
                        "{{\"timestamp_unix\":{},\"age_hours\":{:.2},\"total_alloc_bytes\":{},\"total_apparent_bytes\":{},\"total_files\":{},\"dir_entries\":{}}}",
                        s.timestamp_unix, age_h, s.total_alloc, s.total_size, s.total_files, s.dir_entries
                    );
                }
                println!("]}}");
            } else {
                println!("{:>12}  {:>8}  {:>10}  {:>10}  {:>9}  DIRS", "TIMESTAMP", "AGE", "ALLOC", "APPARENT", "FILES");
                for s in &snaps {
                    let age_h = ((now - s.timestamp_unix).max(0) as f64) / 3600.0;
                    println!(
                        "{:>12}  {:6.1}h  {:>10}  {:>10}  {:>9}  {}",
                        s.timestamp_unix,
                        age_h,
                        format_bytes(s.total_alloc),
                        format_bytes(s.total_size),
                        s.total_files,
                        s.dir_entries
                    );
                }
            }
        }

        Commands::Recent {
            path,
            since,
            min_size,
            depth,
            limit,
            apparent,
            json,
        } => {
            let since_secs = parse_duration_secs(&since)?;
            let min_bytes = parse_size(&min_size)?;
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let start = resolve_target(&idx, path.as_deref())?;
            let rep = find_recent_writes(&idx, start, since_secs, min_bytes, limit, depth, apparent)
                .map_err(|e| format!("recent failed: {e}"))?;
            if json {
                print!(
                    "{{\"root\":{},\"since_secs\":{},\"total_recent_bytes\":{},\"total_recent_files\":{},\"duration_us\":{},\"folders\":[",
                    json_escape(&rep.root.display().to_string()),
                    rep.since_secs,
                    rep.total_recent_bytes,
                    rep.total_recent_files,
                    rep.duration_us
                );
                for (i, f) in rep.folders.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"recent_bytes\":{},\"recent_files\":{},\"total_bytes\":{}}}",
                        json_escape(&f.path.display().to_string()),
                        f.recent_bytes,
                        f.recent_files,
                        f.total_bytes
                    );
                }
                println!("]}}");
            } else {
                println!(
                    "Recent writes (last {}): {} across {} files",
                    since,
                    format_bytes(rep.total_recent_bytes),
                    rep.total_recent_files
                );
                println!("{:>10}  {:>9}  {:>10}  PATH", "RECENT", "RFILES", "TOTAL");
                for f in &rep.folders {
                    println!(
                        "{:>10}  {:>9}  {:>10}  {}/",
                        format_bytes(f.recent_bytes),
                        f.recent_files,
                        format_bytes(f.total_bytes),
                        f.path.display()
                    );
                }
                eprintln!("(recent query computed from mmap in {} µs)", rep.duration_us);
            }
        }

        Commands::Reclaim {
            path,
            threads,
            json,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let target = resolve_target(&idx, path.as_deref())?;
            let n_threads = threads.unwrap_or_else(|| ScanOptions::default().threads);
            let rep = true_reclaimable(&idx, target, n_threads)
                .map_err(|e| format!("reclaim failed: {e}"))?;
            let pstr = rep.path.display().to_string();
            if json {
                println!(
                    "{{\"path\":{},\"total_alloc_bytes\":{},\"unique_reclaimable_alloc_bytes\":{},\"shared_outside_alloc_bytes\":{},\"cow_shared_alloc_bytes\":{},\"snapshot_pinned_alloc_bytes\":{},\"total_apparent_bytes\":{},\"unique_reclaimable_apparent_bytes\":{},\"unique_files\":{},\"shared_outside_files\":{},\"cow_shared_files\":{},\"duration_us\":{}}}",
                    json_escape(&pstr),
                    rep.total_alloc_bytes,
                    rep.unique_reclaimable_alloc_bytes,
                    rep.shared_outside_alloc_bytes,
                    rep.cow_shared_alloc_bytes,
                    rep.snapshot_pinned_alloc_bytes,
                    rep.total_apparent_bytes,
                    rep.unique_reclaimable_apparent_bytes,
                    rep.unique_files,
                    rep.shared_outside_files,
                    rep.cow_shared_files,
                    rep.duration_us
                );
            } else {
                println!("Path:                  {pstr}");
                println!(
                    "Subtree total:         {} allocated ({} apparent)",
                    format_bytes(rep.total_alloc_bytes),
                    format_bytes(rep.total_apparent_bytes)
                );
                println!(
                    "True space freed:      {} ({} unique files)",
                    format_bytes(rep.unique_reclaimable_alloc_bytes),
                    rep.unique_files
                );
                println!(
                    "Hardlink-shared out:   {} ({} hardlinked files NOT freed)",
                    format_bytes(rep.shared_outside_alloc_bytes),
                    rep.shared_outside_files
                );
                if rep.cow_shared_alloc_bytes > 0 || rep.cow_shared_files > 0 {
                    println!(
                        "CoW-shared (clones):   {} ({} CoW-cloned/reflinked files)",
                        format_bytes(rep.cow_shared_alloc_bytes),
                        rep.cow_shared_files
                    );
                }
                if rep.snapshot_pinned_alloc_bytes > 0 {
                    println!(
                        "Snapshot-pinned (ZFS): {} (held by active ZFS snapshot)",
                        format_bytes(rep.snapshot_pinned_alloc_bytes)
                    );
                }
                eprintln!("(reclaim computed in {} µs)", rep.duration_us);
            }
        }

        Commands::Stale {
            path,
            days,
            min_size,
            limit,
            apparent,
            json,
        } => {
            let min_bytes = parse_size(&min_size)?;
            let index_path = resolve_index_for_query(explicit_index.as_deref(), path.as_deref(), false)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let start = resolve_target(&idx, path.as_deref())?;
            let rep = find_stale_folders(&idx, start, days, min_bytes, limit, apparent)
                .map_err(|e| format!("stale scan failed: {e}"))?;
            if json {
                print!(
                    "{{\"root\":{},\"cutoff_days\":{},\"duration_us\":{},\"folders\":[",
                    json_escape(&rep.root.display().to_string()),
                    rep.cutoff_days,
                    rep.duration_us
                );
                for (i, f) in rep.folders.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"alloc_bytes\":{},\"apparent_bytes\":{},\"files\":{},\"last_mtime_unix\":{},\"age_days\":{:.1}}}",
                        json_escape(&f.path.display().to_string()),
                        f.alloc_bytes,
                        f.apparent_bytes,
                        f.subtree_files,
                        f.last_mtime_unix,
                        f.age_days
                    );
                }
                println!("]}}");
            } else {
                println!(
                    "{:>10}  {:>7}  {:>9}  PATH (untouched >= {}d)",
                    if apparent { "APPARENT" } else { "ALLOCATED" },
                    "AGE",
                    "FILES",
                    days
                );
                for f in &rep.folders {
                    let val = if apparent { f.apparent_bytes } else { f.alloc_bytes };
                    println!(
                        "{:>10}  {:5.0}d  {:>9}  {}/",
                        format_bytes(val),
                        f.age_days,
                        f.subtree_files,
                        f.path.display()
                    );
                }
                eprintln!("(stale query computed from mmap in {} µs)", rep.duration_us);
            }
        }

        Commands::GitStatus {
            repo,
            threads,
            no_untracked,
            json,
        } => {
            let n_threads = threads.unwrap_or_else(|| ScanOptions::default().threads);
            let rep = git_status(&repo, n_threads, !no_untracked)
                .map_err(|e| format!("git-status failed: {e}"))?;
            if json {
                print!(
                    "{{\"repo\":{},\"tracked\":{},\"duration_ms\":{},\"modified\":[",
                    json_escape(&rep.repo_root.display().to_string()),
                    rep.tracked_count,
                    rep.duration_ms
                );
                for (i, p) in rep.modified.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!("{}", json_escape(p));
                }
                print!("],\"deleted\":[");
                for (i, p) in rep.deleted.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!("{}", json_escape(p));
                }
                print!("],\"untracked\":[");
                for (i, p) in rep.untracked.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!("{}", json_escape(p));
                }
                println!("]}}");
            } else {
                for p in &rep.modified {
                    println!(" M {p}");
                }
                for p in &rep.deleted {
                    println!(" D {p}");
                }
                for p in &rep.untracked {
                    println!("?? {p}");
                }
                eprintln!(
                    "(git-status: {} tracked, {} modified, {} deleted, {} untracked in {} ms)",
                    rep.tracked_count,
                    rep.modified.len(),
                    rep.deleted.len(),
                    rep.untracked.len(),
                    rep.duration_ms
                );
            }
        }

        Commands::GrepIndex { threads, force } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, true)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let n_threads = threads.unwrap_or_else(|| ScanOptions::default().threads);
            let prog = Arc::new(TrigramProgress::default());
            let spinner = TrigramSpinner::start(idx.root_path().display().to_string(), Arc::clone(&prog));
            let stats = build_trigram_index_with_progress(&idx, n_threads, Some(&prog), force)
                .map_err(|e| format!("grep-index failed: {e}"))?;
            spinner.finish();
            let pct = if stats.source_bytes > 0 {
                (stats.index_bytes as f64 / stats.source_bytes as f64) * 100.0
            } else {
                0.0
            };
            println!(
                "Built trigram index for {} in {} ms",
                index_path.display(),
                stats.duration_ms
            );
            println!(
                "  Docs:     {} text files ({} 16-file blocks) | Source: {}",
                stats.docs_indexed,
                stats.blocks,
                format_bytes(stats.source_bytes)
            );
            println!(
                "  Trigrams: {} unique ({} stop-trigrams pruned) | Index: {} ({:.2}% of source)",
                stats.unique_trigrams,
                stats.dropped_stop_trigrams,
                format_bytes(stats.index_bytes),
                pct
            );
        }

        Commands::Grep {
            pattern,
            ignore_case,
            limit,
            threads,
            json,
        } => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, true)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let n_threads = threads.unwrap_or_else(|| ScanOptions::default().threads);
            let rep = grep_index(&idx, &pattern, ignore_case, limit, n_threads)
                .map_err(|e| format!("grep failed: {e}"))?;
            if json {
                print!(
                    "{{\"used_trigram_index\":{},\"candidate_files\":{},\"total_indexed_files\":{},\"duration_us\":{},\"matches\":[",
                    rep.used_trigram_index,
                    rep.candidate_files,
                    rep.total_indexed_files,
                    rep.duration_us
                );
                for (i, m) in rep.matches.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":{},\"line\":{},\"text\":{}}}",
                        json_escape(&m.path.display().to_string()),
                        m.line_num,
                        json_escape(&m.line)
                    );
                }
                println!("]}}");
            } else {
                for m in &rep.matches {
                    println!("{}:{}:{}", m.path.display(), m.line_num, m.line);
                }
                eprintln!(
                    "(grep: {} matches across {}/{} candidate files [trigram={}] in {} µs)",
                    rep.matches.len(),
                    rep.candidate_files,
                    rep.total_indexed_files,
                    rep.used_trigram_index,
                    rep.duration_us
                );
            }
        }

        Commands::Info => {
            let index_path = resolve_index_for_query(explicit_index.as_deref(), None, false)?;
            let idx = MmapIndex::open(&index_path)
                .map_err(|e| format!("open {}: {e}", index_path.display()))?;
            let h = idx.header();
            let root = idx.node_view(NodeRef::Base(0));
            println!("Index:          {} (DQI2)", index_path.display());
            println!("Root:           {}", idx.root_path().display());
            println!(
                "Base nodes:     {} ({} dirs) | Live: {} files, {} dirs",
                h.node_count, h.dir_count, root.subtree_files, root.subtree_dirs
            );
            println!("Total alloc:    {}", format_bytes(root.alloc));
            println!("Total apparent: {}", format_bytes(root.size));
            println!("Built at unix:  {}", h.built_at_unix);
            println!("Journal cursor: {}", idx.effective_last_event_id());
            println!("Last scan ms:   {}", h.scan_duration_ms);
            println!(
                "Fuzzy bitmask:  {}",
                if idx.fmasks().is_some() { "present (.fmask)" } else { "absent" }
            );
            if let Some(ov) = idx.overlay() {
                println!(
                    "Delta overlay:  ACTIVE ({} patched dirs, {} overlay nodes, {} tombstones)",
                    ov.dir_patches.len(),
                    ov.overlay_nodes.len(),
                    ov.tombstoned_base.len()
                );
            } else {
                println!("Delta overlay:  none (clean)");
            }
        }

        Commands::Indexes { json } => {
            let all = discover_indexes(true);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if json {
                print!("{{\"indexes\":[");
                for (i, e) in all.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"kind\":{},\"root\":{},\"path\":{},\"node_count\":{},\"index_bytes\":{},\"built_at_unix\":{}}}",
                        json_escape(if e.is_repo { "repo" } else { "tree" }),
                        json_escape(&e.root.display().to_string()),
                        json_escape(&e.path.display().to_string()),
                        e.node_count,
                        e.size_bytes,
                        e.built_at_unix
                    );
                }
                println!("]}}");
            } else if all.is_empty() {
                println!("No indexes found. Run `dq scan ~` to build your first index.");
            } else {
                println!(
                    "{:<6}  {:>10}  {:>10}  {:>8}  ROOT",
                    "KIND", "NODES", "INDEX", "AGE"
                );
                for e in &all {
                    let age_s = (now - e.built_at_unix).max(0);
                    let age = if age_s < 60 {
                        format!("{age_s}s")
                    } else if age_s < 3600 {
                        format!("{}m", age_s / 60)
                    } else if age_s < 86_400 {
                        format!("{}h", age_s / 3600)
                    } else {
                        format!("{}d", age_s / 86_400)
                    };
                    println!(
                        "{:<6}  {:>10}  {:>10}  {:>8}  {}  ({})",
                        if e.is_repo { "repo" } else { "tree" },
                        format_count(e.node_count),
                        format_bytes(e.size_bytes),
                        age,
                        e.root.display(),
                        e.path.display()
                    );
                }
            }
        }

        Commands::Service { action } => match action {
            ServiceAction::Install {
                root,
                interval,
                zfs_dataset,
            } => {
                let target_root = match root {
                    Some(p) => p,
                    None => home_dir().unwrap_or_else(|| PathBuf::from(".")),
                };
                let msg = install_service(
                    &target_root,
                    explicit_index.as_deref(),
                    interval,
                    zfs_dataset.as_deref(),
                )?;
                println!("{msg}");
            }
            ServiceAction::Uninstall { root } => {
                let msg = uninstall_service(root.as_deref())?;
                println!("{msg}");
            }
            ServiceAction::Status => {
                let msg = service_status()?;
                println!("{msg}");
            }
        },

        Commands::Tui { .. } => unreachable!("handled in main"),

        Commands::SyncAgent { root } => {
            dq::sync::run_agent_stdio(&root)
                .map_err(|e| format!("_sync-agent failed: {e}"))?;
        }

        Commands::SyncStreamPut { root } => {
            dq::sync::run_stream_put_agent(&root)
                .map_err(|e| format!("_sync-stream-put failed: {e}"))?;
        }

        Commands::SyncStreamGet { zstd_level, root } => {
            dq::sync::run_stream_get_agent(&root, zstd_level)
                .map_err(|e| format!("_sync-stream-get failed: {e}"))?;
        }

        Commands::Sync { action } => match action {
            SyncAction::Add {
                name,
                local,
                remote,
                ignore,
                zstd_level,
            } => {
                let local = expand_index_path(&local.to_string_lossy());
                let pair = dq::sync::add_pair(name, &local, remote, ignore, zstd_level)
                    .map_err(|e| format!("sync add failed: {e}"))?;
                println!("Added sync pair `{}`: {} <-> {}", pair.name, pair.local, pair.remote);
            }
            SyncAction::List { json } => {
                let cfg = dq::sync::SyncConfigFile::load()
                    .map_err(|e| format!("sync list failed: {e}"))?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&cfg.pairs)
                            .map_err(|e| format!("json serialize failed: {e}"))?
                    );
                } else if cfg.pairs.is_empty() {
                    println!("No sync pairs configured. Add one with: dq sync add <name> <local> <host:remote>");
                } else {
                    for p in &cfg.pairs {
                        println!("{:<18} {} <-> {}", p.name, p.local, p.remote);
                    }
                }
            }
            SyncAction::Remove { name } => {
                let mut cfg = dq::sync::SyncConfigFile::load()
                    .map_err(|e| format!("sync remove failed: {e}"))?;
                if cfg.remove(&name) {
                    cfg.save().map_err(|e| format!("save failed: {e}"))?;
                    println!("Removed sync pair `{name}`");
                } else {
                    return Err(format!("sync pair `{name}` not found"));
                }
            }
            SyncAction::Daemon => {
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                dq::sync::run_multi_pair_daemon(stop)
                    .map_err(|e| format!("sync daemon failed: {e}"))?;
            }
            SyncAction::Service { action } => match action {
                SyncServiceAction::Install => {
                    let msg = dq::sync::install_sync_service()
                        .map_err(|e| format!("sync service install failed: {e}"))?;
                    println!("{msg}");
                }
                SyncServiceAction::Uninstall => {
                    let msg = dq::sync::uninstall_sync_service()
                        .map_err(|e| format!("sync service uninstall failed: {e}"))?;
                    println!("{msg}");
                }
                SyncServiceAction::Status => {
                    let msg = dq::sync::sync_service_status()
                        .map_err(|e| format!("sync service status failed: {e}"))?;
                    println!("{msg}");
                }
            },
            SyncAction::Run {
                local_or_name,
                remote,
                push,
                pull,
                no_delete,
                dry_run,
                ignore,
                include_ds_store,
                zstd_level,
                streams,
                threads,
                json,
            } => {
                let (local_root, remote_spec, mut extra_ignore, eff_zstd, eff_del, eff_ds) =
                    if let Some(rem) = remote {
                        (
                            expand_index_path(&local_or_name),
                            rem,
                            ignore,
                            zstd_level,
                            !no_delete,
                            include_ds_store,
                        )
                    } else {
                        let cfg = dq::sync::SyncConfigFile::load()
                            .map_err(|e| format!("load sync config failed: {e}"))?;
                        let pair = cfg
                            .pairs
                            .into_iter()
                            .find(|p| p.name == local_or_name)
                            .ok_or_else(|| {
                                format!(
                                    "unknown sync pair `{local_or_name}` (pass `<local> <host:remote>` or configure with `dq sync add`)"
                                )
                            })?;
                        let mut ig = pair.ignore;
                        ig.extend(ignore);
                        (
                            PathBuf::from(pair.local),
                            pair.remote,
                            ig,
                            pair.zstd_level,
                            pair.delete && !no_delete,
                            pair.include_ds_store || include_ds_store,
                        )
                    };
                let _ = &mut extra_ignore;
                let direction = if push {
                    dq::sync::SyncDirection::PushOnly
                } else if pull {
                    dq::sync::SyncDirection::PullOnly
                } else {
                    dq::sync::SyncDirection::Bidirectional
                };
                let mut opts = dq::sync::SyncOptions {
                    local_root,
                    remote_spec,
                    direction,
                    allow_delete: eff_del,
                    dry_run,
                    ignore_patterns: extra_ignore,
                    include_ds_store: eff_ds,
                    zstd_level: eff_zstd,
                    streams: streams.clamp(1, 16),
                    verbose: !json,
                    ..Default::default()
                };
                if let Some(t) = threads {
                    opts.threads = t.clamp(1, 32);
                }
                let stats = dq::sync::run_sync_once(&opts)
                    .map_err(|e| format!("sync failed: {e}"))?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&stats)
                            .map_err(|e| format!("json serialize failed: {e}"))?
                    );
                } else {
                    let prefix = if dry_run { "[dry-run] " } else { "" };
                    println!(
                        "{prefix}Synced {} <-> {} in {:.2}s",
                        opts.local_root.display(),
                        opts.remote_spec,
                        stats.elapsed_ms as f64 / 1000.0
                    );
                    println!(
                        "  Files:     +{} pushed, +{} pulled, {} del-local, {} del-remote, {} reflinked, {} conflicts",
                        stats.pushed_files,
                        stats.pulled_files,
                        stats.deleted_local,
                        stats.deleted_remote,
                        stats.reflinked_files,
                        stats.conflicts_resolved
                    );
                    println!(
                        "  Skipped:   {} files across {} unchanged Merkle subtrees",
                        stats.skipped_files, stats.skipped_subtrees
                    );
                    println!(
                        "  Bandwidth: {} logical -> {} wire ({:.1}x reduction; tx {} / rx {})",
                        format_bytes(stats.logical_bytes),
                        format_bytes(stats.total_wire_bytes()),
                        stats.savings_factor(),
                        format_bytes(stats.wire_tx_bytes),
                        format_bytes(stats.wire_rx_bytes),
                    );
                }
            }
            SyncAction::Watch {
                local_or_name,
                remote,
                no_delete,
                ignore,
                include_ds_store,
                zstd_level,
                streams,
                threads,
            } => {
                let (local_root, remote_spec, extra_ignore, eff_zstd, eff_del, eff_ds) =
                    if let Some(rem) = remote {
                        (
                            expand_index_path(&local_or_name),
                            rem,
                            ignore,
                            zstd_level,
                            !no_delete,
                            include_ds_store,
                        )
                    } else {
                        let cfg = dq::sync::SyncConfigFile::load()
                            .map_err(|e| format!("load sync config failed: {e}"))?;
                        let pair = cfg
                            .pairs
                            .into_iter()
                            .find(|p| p.name == local_or_name)
                            .ok_or_else(|| format!("unknown sync pair `{local_or_name}`"))?;
                        let mut ig = pair.ignore;
                        ig.extend(ignore);
                        (
                            PathBuf::from(pair.local),
                            pair.remote,
                            ig,
                            pair.zstd_level,
                            pair.delete && !no_delete,
                            pair.include_ds_store || include_ds_store,
                        )
                    };
                let mut opts = dq::sync::SyncOptions {
                    local_root,
                    remote_spec,
                    direction: dq::sync::SyncDirection::Bidirectional,
                    allow_delete: eff_del,
                    dry_run: false,
                    ignore_patterns: extra_ignore,
                    include_ds_store: eff_ds,
                    zstd_level: eff_zstd,
                    streams: streams.clamp(1, 16),
                    verbose: true,
                    ..Default::default()
                };
                if let Some(t) = threads {
                    opts.threads = t.clamp(1, 32);
                }
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                dq::sync::run_sync_watch(&opts, stop)
                    .map_err(|e| format!("sync watch failed: {e}"))?;
            }
        },

        Commands::Bench {
            root,
            one_file_system,
            threads,
        } => {
            let mut opts = ScanOptions::default();
            opts.one_file_system = one_file_system;
            if let Some(t) = threads {
                opts.threads = t.max(1);
            }
            let tmp = std::env::temp_dir().join(format!("dq-bench-{}.dqi", std::process::id()));
            let t0 = Instant::now();
            let cursor = current_journal_cursor_for(&root);
            let scan = scan_tree(&root, &opts).map_err(|e| format!("scan failed: {e}"))?;
            let t_build = Instant::now();
            let summary = build_and_write_index(&scan, &tmp, cursor)
                .map_err(|e| format!("build failed: {e}"))?;
            let build_ms = t_build.elapsed().as_millis();
            let total_ms = t0.elapsed().as_millis();

            let q0 = Instant::now();
            let idx = MmapIndex::open(&tmp).map_err(|e| format!("open failed: {e}"))?;
            let _top = idx.top(NodeRef::Base(0), 20, false, false, false, false);
            let top_us = q0.elapsed().as_micros();

            let r0 = Instant::now();
            let _rec = idx.top(NodeRef::Base(0), 20, false, true, false, true);
            let rec_us = r0.elapsed().as_micros();

            let f0 = Instant::now();
            let _hits = idx.find_with_threads(".rs", NodeRef::Base(0), 0, 20, false, false, Some(opts.threads));
            let find_us = f0.elapsed().as_micros();

            let fz0 = Instant::now();
            let _fhits = fuzzy_search(&idx, "main.rs", 20, true, None, Some(opts.threads));
            let fuzzy_us = fz0.elapsed().as_micros();

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(dq::format::meta_path_for(&tmp));
            let _ = std::fs::remove_file(dq::format::fmask_path_for(&tmp));
            let _ = std::fs::remove_file(dq::format::delta_path_for(&tmp));
            let _ = std::fs::remove_file(dq::format::prev_path_for(&tmp));

            let rate = if scan.duration_ms > 0 {
                (summary.node_count as f64 / (scan.duration_ms as f64 / 1000.0)) as u64
            } else {
                summary.node_count as u64
            };
            println!("Benchmark on {} ({} threads):", scan.root_path.display(), opts.threads);
            println!(
                "  Nodes:           {} ({} files, {} dirs)",
                summary.node_count, summary.total_files, summary.total_dirs
            );
            println!(
                "  Total size:      {} alloc | {} apparent",
                format_bytes(summary.total_alloc),
                format_bytes(summary.total_size)
            );
            println!("  Walk time:       {} ms ({} entries/sec)", scan.duration_ms, rate);
            println!(
                "  Build + write:   {} ms ({} hot .dqi + {} cold .meta)",
                build_ms,
                format_bytes(summary.index_bytes),
                format_bytes(summary.meta_bytes)
            );
            println!("  Total E2E:       {} ms", total_ms);
            println!("  mmap + top 20:   {} µs", top_us);
            println!("  parallel top -r: {} µs", rec_us);
            println!("  parallel find:   {} µs", find_us);
            println!("  parallel fuzzy:  {} µs", fuzzy_us);
        }
    }

    Ok(())
}

const GITHUB_REPO: &str = "revofusion/disk-query";

fn release_target_triple() -> Result<(&'static str, &'static str), String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    match (os, arch) {
        ("macos", "aarch64") => Ok(("aarch64-apple-darwin", "tar.gz")),
        ("macos", "x86_64") => Ok(("x86_64-apple-darwin", "tar.gz")),
        ("linux", "x86_64") => Ok(("x86_64-unknown-linux-gnu", "tar.gz")),
        ("linux", "aarch64") => Ok(("aarch64-unknown-linux-gnu", "tar.gz")),
        ("windows", "x86_64") => Ok(("x86_64-pc-windows-msvc", "zip")),
        ("windows", "aarch64") => Ok(("aarch64-pc-windows-msvc", "zip")),
        _ => Err(format!(
            "unsupported platform {arch}-{os} for prebuilt releases (build with `cargo install --git https://github.com/{GITHUB_REPO}`)"
        )),
    }
}

fn fetch_latest_release_tag() -> Result<String, String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: dq-self-update",
            &url,
        ])
        .output()
        .map_err(|e| format!("failed to run curl to check latest release: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "GitHub release check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse GitHub release JSON: {e}"))?;
    v.get("tag_name")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| "GitHub release response missing tag_name".to_string())
}

fn download_url_to_file(url: &str, dest: &Path) -> Result<(), String> {
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "-o", &dest.to_string_lossy(), url])
        .output()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "download failed ({url}): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn sha256_hex_file(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        for (bin, args) in [
            ("shasum", vec!["-a", "256"]),
            ("sha256sum", vec![]),
        ] {
            let mut cmd = std::process::Command::new(bin);
            cmd.args(args).arg(path);
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout);
                    if let Some(hex) = s.split_whitespace().next() {
                        return Some(hex.to_ascii_lowercase());
                    }
                }
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let script = format!(
            "(Get-FileHash -Algorithm SHA256 -LiteralPath '{}').Hash.ToLower()",
            path.display()
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .ok()?;
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }
}

fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let clean = s.trim().trim_start_matches('v').split('-').next()?;
    let mut it = clean.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it.next()?.parse().ok()?;
    Some((major, minor, patch))
}

fn run_self_update(requested_version: Option<&str>, check_only: bool, force: bool) -> Result<(), String> {
    let current = env!("CARGO_PKG_VERSION");
    // Replacing a Homebrew keg's binary would leave Homebrew tracking a version it didn't install.
    let homebrew = std::env::current_exe().ok().and_then(|exe| homebrew_keg(&exe)).map(|(formula, _)| formula);
    if let (Some(formula), false) = (&homebrew, check_only) {
        return Err(format!("dq is managed by Homebrew; update it with `brew upgrade {formula}`"));
    }
    let (target, ext) = release_target_triple()?;

    let tag = match requested_version {
        Some(v) => {
            if v.starts_with('v') {
                v.to_string()
            } else {
                format!("v{v}")
            }
        }
        None => fetch_latest_release_tag()?,
    };
    let latest_ver = tag.trim_start_matches('v');
    let already_up_to_date = requested_version.is_none()
        && match (parse_semver(current), parse_semver(latest_ver)) {
            (Some(cur), Some(lat)) => cur >= lat,
            _ => latest_ver == current,
        };

    if check_only {
        if already_up_to_date {
            if latest_ver == current {
                println!("dq v{current} is up to date.");
            } else {
                println!("dq v{current} is already ahead of latest published release {tag}.");
            }
        } else {
            println!("Update available: dq v{current} -> {tag}");
            match &homebrew {
                Some(formula) => println!("Run `brew upgrade {formula}` to install."),
                None => println!("Run `dq update` to install."),
            }
        }
        return Ok(());
    }

    if !force && (already_up_to_date || latest_ver == current) {
        println!("dq v{current} is already up to date (use --force to reinstall).");
        return Ok(());
    }

    let archive_name = format!("dq-{target}.{ext}");
    let base_url = format!("https://github.com/{GITHUB_REPO}/releases/download/{tag}");
    let archive_url = format!("{base_url}/{archive_name}");
    let checksums_url = format!("{base_url}/checksums.txt");

    let tmp_dir = std::env::temp_dir().join(format!("dq-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("create temp dir: {e}"))?;

    struct CleanDir(PathBuf);
    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = CleanDir(tmp_dir.clone());

    eprintln!("Downloading dq {tag} ({archive_name})...");
    let archive_path = tmp_dir.join(&archive_name);
    download_url_to_file(&archive_url, &archive_path)?;

    // Verify SHA-256 against release checksums.txt when available
    let checksums_path = tmp_dir.join("checksums.txt");
    if download_url_to_file(&checksums_url, &checksums_path).is_ok() {
        if let Ok(text) = std::fs::read_to_string(&checksums_path) {
            if let Some(expected) = text.lines().find_map(|line| {
                let mut parts = line.split_whitespace();
                let hash = parts.next()?;
                let name = parts.next()?.trim_start_matches('*');
                (name == archive_name).then(|| hash.to_ascii_lowercase())
            }) {
                if let Some(actual) = sha256_hex_file(&archive_path) {
                    if actual != expected {
                        return Err(format!(
                            "SHA-256 mismatch for {archive_name}: expected {expected}, got {actual}"
                        ));
                    }
                }
            }
        }
    }

    // Extract binary
    let extract_dir = tmp_dir.join("extract");
    std::fs::create_dir_all(&extract_dir).map_err(|e| format!("create extract dir: {e}"))?;
    #[cfg(unix)]
    {
        let out = std::process::Command::new("tar")
            .args([
                "-xzf",
                &archive_path.to_string_lossy(),
                "-C",
                &extract_dir.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("failed to run tar: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "tar extract failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    #[cfg(windows)]
    {
        let script = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            archive_path.display(),
            extract_dir.display()
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .map_err(|e| format!("failed to extract zip: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "zip extract failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }

    let bin_name = if cfg!(windows) { "dq.exe" } else { "dq" };
    let extracted_bin = extract_dir.join(bin_name);
    if !extracted_bin.exists() {
        return Err(format!("archive did not contain expected binary `{bin_name}`"));
    }

    let exe_path = std::env::current_exe()
        .map_err(|e| format!("cannot locate current executable: {e}"))?;
    let exe_path = std::fs::canonicalize(&exe_path).unwrap_or(exe_path);
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| "cannot determine executable directory".to_string())?;
    let staged = exe_dir.join(format!(".dq.new.{}", std::process::id()));

    std::fs::copy(&extracted_bin, &staged)
        .map_err(|e| format!("stage new binary at {}: {e}", staged.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-", &staged.to_string_lossy()])
            .output();
    }

    #[cfg(windows)]
    {
        let old = exe_dir.join("dq.exe.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&exe_path, &old)
            .map_err(|e| format!("backup existing binary: {e}"))?;
        if let Err(e) = std::fs::rename(&staged, &exe_path) {
            let _ = std::fs::rename(&old, &exe_path);
            let _ = std::fs::remove_file(&staged);
            return Err(format!("install new binary: {e}"));
        }
    }

    #[cfg(not(windows))]
    {
        if let Err(e) = std::fs::rename(&staged, &exe_path) {
            let _ = std::fs::remove_file(&staged);
            return Err(format!("replace {}: {e}", exe_path.display()));
        }
    }

    println!("Updated dq v{current} -> {tag} ({})", exe_path.display());
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Commands::Tui { args } = cli.command {
        return ExitCode::from(dq_tui::run_cli(&args) as u8);
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
