//! Core `dq sync` bidirectional engine, remote stdio agent (`dq _sync-agent`),
//! SSH transport, and live native FSEvents/inotify watch loop.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::platform::canonicalize_clean;
use crate::sync::chunker::{
    atomic_write_file, chunk_file_fastcdc, create_dir_all_writable, hash_file_blake3,
    reflink_or_copy, set_mode_and_mtime, ChunkRef, SMALL_FILE_THRESHOLD,
};
use crate::sync::protocol::{
    pack_small_batch, read_msg, unpack_small_batch, write_msg, ChunkSource, CountingReader,
    CountingWriter, LargeFileRecipe, MetaOp, RpcMessage, PROTO_VERSION,
};
use crate::sync::state::{
    conflict_rel_path, reconcile, BaselineEntry, PairState, SyncAction, SyncDirection,
};
use crate::sync::tree::{scan_sync_tree, EntryKind, IgnoreMatcher, MerkleNode, SyncEntry, SyncTree};

const SMALL_BATCH_MAX_FILES: usize = 2048;
const SMALL_BATCH_MAX_BYTES: u64 = 16 * 1024 * 1024;
const LARGE_BATCH_MAX_WIRE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub local_root: PathBuf,
    /// `host:/abs/or/~/path` (or local path when testing via loopback).
    pub remote_spec: String,
    pub direction: SyncDirection,
    pub allow_delete: bool,
    pub dry_run: bool,
    pub ignore_patterns: Vec<String>,
    pub include_ds_store: bool,
    pub zstd_level: i32,
    pub streams: usize,
    pub threads: usize,
    pub verbose: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 16))
            .unwrap_or(8);
        Self {
            local_root: PathBuf::from("."),
            remote_spec: String::new(),
            direction: SyncDirection::Bidirectional,
            allow_delete: true,
            dry_run: false,
            ignore_patterns: Vec::new(),
            include_ds_store: false,
            zstd_level: 1,
            streams: 4,
            threads,
            verbose: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStats {
    pub local_files: u64,
    pub remote_files: u64,
    pub skipped_subtrees: u64,
    pub skipped_files: u64,
    pub pushed_files: u64,
    pub pulled_files: u64,
    pub deleted_local: u64,
    pub deleted_remote: u64,
    pub reflinked_files: u64,
    pub conflicts_resolved: u64,
    pub logical_bytes: u64,
    pub wire_tx_bytes: u64,
    pub wire_rx_bytes: u64,
    pub elapsed_ms: u64,
}

impl SyncStats {
    pub fn total_wire_bytes(&self) -> u64 {
        self.wire_tx_bytes + self.wire_rx_bytes
    }

    pub fn savings_factor(&self) -> f64 {
        let w = self.total_wire_bytes();
        if w == 0 || self.logical_bytes == 0 {
            1.0
        } else {
            self.logical_bytes as f64 / w as f64
        }
    }
}

/// Split `host:path` (handling `user@host:~/dir` and `[ipv6]:/dir`).
pub fn parse_remote_spec(spec: &str) -> io::Result<(String, String)> {
    if let Some(rest) = spec.strip_prefix('[') {
        if let Some(idx) = rest.find("]:") {
            let host = rest[..idx].to_string();
            let path = rest[idx + 2..].to_string();
            if !host.is_empty() && !path.is_empty() {
                return Ok((host, path));
            }
        }
    }
    let Some(colon) = spec.find(':') else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("remote must be in `host:path` form, got `{spec}`"),
        ));
    };
    let host = spec[..colon].trim().to_string();
    let path = spec[colon + 1..].trim().to_string();
    if host.is_empty() || path.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid remote spec `{spec}` (expected `host:path`)"),
        ));
    }
    Ok((host, path))
}

fn current_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 128];
        // SAFETY: standard POSIX gethostname into bounded stack buffer.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..len]) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "host".to_string())
}

fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Spawn remote `dq _sync-agent <dir>` over a lean SSH stdio pipe (`Compression=no` because
/// `dq sync` runs its own streaming Zstd compression at 5-20x higher speed & ratio).
pub struct SshAgentConn {
    child: Child,
    pub reader: BufReader<CountingReader<std::process::ChildStdout>>,
    pub writer: BufWriter<CountingWriter<std::process::ChildStdin>>,
    pub rx_bytes: Arc<AtomicU64>,
    pub tx_bytes: Arc<AtomicU64>,
}

impl SshAgentConn {
    pub fn connect(host: &str, remote_dir: &str) -> io::Result<Self> {
        // Expand leading `~` cleanly on the remote shell without breaking spaces/special chars.
        let dir_expr = if remote_dir == "~" {
            "\"$HOME\"".to_string()
        } else if let Some(rest) = remote_dir.strip_prefix("~/") {
            format!("\"$HOME\"/{}", shell_quote(rest))
        } else {
            shell_quote(remote_dir)
        };
        let remote_cmd = format!(
            "if [ -x \"$HOME/.local/bin/dq\" ]; then DQ=\"$HOME/.local/bin/dq\"; \
             elif command -v dq >/dev/null 2>&1; then DQ=$(command -v dq); \
             else echo 'dq binary not found on remote host' >&2; exit 127; fi; \
             exec \"$DQ\" _sync-agent {dir_expr}"
        );

        let mut child = Command::new("ssh")
            .args([
                "-T",
                "-o",
                "Compression=no",
                "-o",
                "BatchMode=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                host,
                &remote_cmd,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("failed to spawn ssh to {host}: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "missing ssh stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "missing ssh stdout"))?;

        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));
        Ok(Self {
            child,
            reader: BufReader::with_capacity(256 * 1024, CountingReader::new(stdout, Arc::clone(&rx_bytes))),
            writer: BufWriter::with_capacity(256 * 1024, CountingWriter::new(stdin, Arc::clone(&tx_bytes))),
            rx_bytes,
            tx_bytes,
        })
    }

    pub fn shutdown(mut self) {
        let _ = write_msg(&mut self.writer, &RpcMessage::Shutdown, 1);
        let _ = self.writer.flush();
        let _ = self.child.wait();
    }
}

impl Drop for SshAgentConn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Remote Agent (`dq _sync-agent <root>`)
// ═══════════════════════════════════════════════════════════════════════════

/// Run the headless binary RPC agent over `reader`/`writer` (used both by `dq _sync-agent`
/// over stdin/stdout and by in-process loopback integration tests).
pub fn run_agent_io<R: Read, W: Write>(
    root_dir: &Path,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    fs::create_dir_all(root_dir)?;
    let root = canonicalize_clean(root_dir);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 16))
        .unwrap_or(8);

    // Wait for Hello before scanning so ignore patterns match the initiator.
    let (ignore, zstd_level) = match read_msg(&mut reader)? {
        RpcMessage::Hello {
            proto,
            ignore_patterns,
            include_ds_store,
            zstd_level,
            ..
        } => {
            if proto != PROTO_VERSION {
                let _ = write_msg(
                    &mut writer,
                    &RpcMessage::Error(format!(
                        "protocol mismatch: remote={PROTO_VERSION}, local={proto}"
                    )),
                    1,
                );
                return Err(io::Error::new(io::ErrorKind::InvalidData, "protocol mismatch"));
            }
            let ig = IgnoreMatcher::load(&root, &ignore_patterns, include_ds_store);
            (ig, zstd_level.clamp(1, 19))
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected Hello, got {other:?}"),
            ));
        }
    };

    let mut tree = scan_sync_tree(&root, &ignore, threads)?;
    let root_node = tree.merkle.get("").cloned().unwrap_or(MerkleNode {
        rel_dir: String::new(),
        hash: [0u8; 32],
        child_dirs: Vec::new(),
        file_count: 0,
        total_bytes: 0,
    });
    write_msg(
        &mut writer,
        &RpcMessage::HelloAck {
            proto: PROTO_VERSION,
            hostname: current_hostname(),
            root_canonical: root.to_string_lossy().into_owned(),
            total_files: root_node.file_count,
            total_bytes: root_node.total_bytes,
            root_hash: root_node.hash,
        },
        zstd_level,
    )?;

    // Lazily started native filesystem watcher (macOS FSEvents / Linux inotify) if client
    // invokes WatchPollReq.
    let mut watcher: Option<NativeDirtyWatcher> = None;

    loop {
        let msg = match read_msg(&mut reader) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };

        match msg {
            RpcMessage::MerkleReq { dirs } => {
                let mut nodes = Vec::with_capacity(dirs.len());
                for d in dirs {
                    if let Some(n) = tree.merkle.get(&d) {
                        nodes.push(n.clone());
                    }
                }
                write_msg(&mut writer, &RpcMessage::MerkleResp { nodes }, zstd_level)?;
            }
            RpcMessage::ListDirsReq { dirs, recursive } => {
                let mut entries = Vec::new();
                for d in dirs {
                    if recursive {
                        entries.extend(tree.subtree_entries(&d));
                    } else {
                        entries.extend(tree.direct_children(&d));
                    }
                }
                write_msg(&mut writer, &RpcMessage::ListDirsResp { entries }, zstd_level)?;
            }
            RpcMessage::HashFilesReq { paths } => {
                let hashes = compute_hashes_parallel(&root, &paths, threads);
                write_msg(&mut writer, &RpcMessage::HashFilesResp { hashes }, zstd_level)?;
            }
            RpcMessage::ChunkIndexReq { paths } => {
                let files = compute_chunks_parallel(&root, &paths, threads);
                write_msg(&mut writer, &RpcMessage::ChunkIndexResp { files }, zstd_level)?;
            }
            RpcMessage::PutSmallBatch { headers, zstd_data } => {
                unpack_small_batch(&root, &headers, &zstd_data)?;
                write_msg(&mut writer, &RpcMessage::Ack, zstd_level)?;
            }
            RpcMessage::GetSmallBatchReq { paths } => {
                let entries: Vec<SyncEntry> = paths
                    .iter()
                    .filter_map(|p| {
                        tree.entries.get(p).cloned().or_else(|| {
                            let meta = fs::symlink_metadata(root.join(p)).ok()?;
                            meta.file_type().is_file().then(|| SyncEntry {
                                rel_path: p.clone(),
                                kind: EntryKind::File,
                                size: meta.len(),
                                mtime_ns: crate::sync::chunker::metadata_mtime_ns(&meta),
                                mode: crate::sync::chunker::metadata_mode(&meta),
                                symlink_target: None,
                            })
                        })
                    })
                    .collect();
                let (headers, zstd_data, _, _) = pack_small_batch(&root, &entries, zstd_level)?;
                write_msg(
                    &mut writer,
                    &RpcMessage::GetSmallBatchResp { headers, zstd_data },
                    zstd_level,
                )?;
            }
            RpcMessage::PutLargeDelta {
                chunk_index,
                zstd_chunks,
                recipes,
            } => {
                apply_large_delta(&root, &chunk_index, &zstd_chunks, &recipes)?;
                write_msg(&mut writer, &RpcMessage::Ack, zstd_level)?;
            }
            RpcMessage::GetChunksReq { requests } => {
                let (chunk_index, zstd_chunks) = pack_requested_chunks(&root, &requests, zstd_level)?;
                write_msg(
                    &mut writer,
                    &RpcMessage::GetChunksResp {
                        chunk_index,
                        zstd_chunks,
                    },
                    zstd_level,
                )?;
            }
            RpcMessage::ApplyMetaOps { ops } => {
                apply_meta_ops(&root, &ops)?;
                write_msg(&mut writer, &RpcMessage::Ack, zstd_level)?;
            }
            RpcMessage::RescanReq => {
                tree = scan_sync_tree(&root, &ignore, threads)?;
                let rn = tree.merkle.get("").cloned().unwrap_or(MerkleNode {
                    rel_dir: String::new(),
                    hash: [0u8; 32],
                    child_dirs: Vec::new(),
                    file_count: 0,
                    total_bytes: 0,
                });
                write_msg(
                    &mut writer,
                    &RpcMessage::RescanResp {
                        total_files: rn.file_count,
                        total_bytes: rn.total_bytes,
                        root_hash: rn.hash,
                    },
                    zstd_level,
                )?;
            }
            RpcMessage::WatchPollReq { timeout_ms } => {
                if watcher.is_none() {
                    watcher = NativeDirtyWatcher::start(&root).ok();
                }
                let dirty_dirs = if let Some(w) = &watcher {
                    w.poll_dirty_rel_dirs(&root, Duration::from_millis(timeout_ms))
                } else {
                    std::thread::sleep(Duration::from_millis(timeout_ms.min(1000)));
                    Vec::new()
                };
                write_msg(
                    &mut writer,
                    &RpcMessage::WatchPollResp { dirty_dirs },
                    zstd_level,
                )?;
            }
            RpcMessage::Shutdown => break,
            other => {
                write_msg(
                    &mut writer,
                    &RpcMessage::Error(format!("unexpected message: {other:?}")),
                    zstd_level,
                )?;
            }
        }
    }

    Ok(())
}

/// Entry point for `dq _sync-agent <root_dir>`.
pub fn run_agent_stdio(root_dir: &Path) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::with_capacity(256 * 1024, stdin.lock());
    let writer = BufWriter::with_capacity(256 * 1024, stdout.lock());
    run_agent_io(root_dir, reader, writer)
}

// ═══════════════════════════════════════════════════════════════════════════
// Initiator (Client) — One-Shot Sync & Live Watch
// ═══════════════════════════════════════════════════════════════════════════

/// Run one complete bidirectional (or push/pull) sync over SSH to `opts.remote_spec`.
pub fn run_sync_once(opts: &SyncOptions) -> io::Result<SyncStats> {
    let (host, remote_dir) = parse_remote_spec(&opts.remote_spec)?;
    let mut conn = SshAgentConn::connect(&host, &remote_dir)?;
    let mut state = PairState::load_or_empty(&canonicalize_clean(&opts.local_root), &opts.remote_spec);
    let res = sync_session_pass(
        opts,
        &mut conn.reader,
        &mut conn.writer,
        &conn.rx_bytes,
        &conn.tx_bytes,
        &mut state,
        true,
    );
    conn.shutdown();
    res
}

/// Run a live bidirectional watch daemon over a persistent SSH session to `opts.remote_spec`.
/// Uses native OS FSEvents (macOS) / inotify (Linux) on BOTH sides for sub-second sync.
pub fn run_sync_watch(opts: &SyncOptions, stop: Arc<AtomicBool>) -> io::Result<()> {
    run_sync_watch_with_hooks(opts, stop, None, None)
}

/// Live bidirectional watch loop that can share the parent `dq watch` daemon's single
/// kernel FSEvents/fanotify stream (`external_dirty`) and notify the local `.dqi` index
/// immediately whenever remote edits are pulled locally (`on_local_mutated`).
pub fn run_sync_watch_with_hooks(
    opts: &SyncOptions,
    stop: Arc<AtomicBool>,
    external_dirty: Option<Arc<Mutex<Vec<String>>>>,
    on_local_mutated: Option<Arc<dyn Fn(&Path) + Send + Sync>>,
) -> io::Result<()> {
    let local_root = canonicalize_clean(&opts.local_root);
    fs::create_dir_all(&local_root)?;
    let (host, remote_dir) = parse_remote_spec(&opts.remote_spec)?;
    let mut state = PairState::load_or_empty(&local_root, &opts.remote_spec);
    // Only open a private FSEvents/inotify stream when NOT embedded inside `dq watch`.
    let local_watcher = if external_dirty.is_none() {
        NativeDirtyWatcher::start(&local_root).ok()
    } else {
        None
    };

    let mut backoff_secs = 2u64;
    while !stop.load(Ordering::Relaxed) {
        let mut conn = match SshAgentConn::connect(&host, &remote_dir) {
            Ok(c) => {
                backoff_secs = 2;
                c
            }
            Err(e) => {
                eprintln!("[dq sync] connect to {} failed: {e}; retrying in {backoff_secs}s", opts.remote_spec);
                sleep_interruptible(Duration::from_secs(backoff_secs), &stop);
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        // Initial pass on connect
        match sync_session_pass(
            opts,
            &mut conn.reader,
            &mut conn.writer,
            &conn.rx_bytes,
            &conn.tx_bytes,
            &mut state,
            true,
        ) {
            Ok(st) => {
                if st.pulled_files + st.deleted_local + st.reflinked_files > 0 {
                    if let Some(cb) = &on_local_mutated {
                        cb(&local_root);
                    }
                }
                if opts.verbose
                    || st.pushed_files + st.pulled_files + st.deleted_local + st.deleted_remote > 0
                {
                    eprintln!(
                        "[dq sync] {} <-> {} synced (+{} push, +{} pull, {} del, {} reflink, wire {} / logical {}, {:.2}s)",
                        local_root.display(),
                        opts.remote_spec,
                        st.pushed_files,
                        st.pulled_files,
                        st.deleted_local + st.deleted_remote,
                        st.reflinked_files,
                        crate::format::format_bytes(st.total_wire_bytes()),
                        crate::format::format_bytes(st.logical_bytes),
                        st.elapsed_ms as f64 / 1000.0
                    );
                }
            }
            Err(e) => {
                eprintln!("[dq sync] initial pass error: {e}");
                conn.shutdown();
                sleep_interruptible(Duration::from_secs(backoff_secs), &stop);
                continue;
            }
        }

        // Live event loop: watch both local (shared or private) and remote WatchPollReq.
        let mut last_full_check = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let local_dirty = if let Some(ext) = &external_dirty {
                let mut g = ext.lock().unwrap();
                std::mem::take(&mut *g)
            } else {
                local_watcher
                    .as_ref()
                    .map(|w| w.poll_dirty_rel_dirs(&local_root, Duration::from_millis(50)))
                    .unwrap_or_default()
            };

            let remote_dirty = match (|| -> io::Result<Vec<String>> {
                write_msg(
                    &mut conn.writer,
                    &RpcMessage::WatchPollReq { timeout_ms: 400 },
                    opts.zstd_level,
                )?;
                match read_msg(&mut conn.reader)? {
                    RpcMessage::WatchPollResp { dirty_dirs } => Ok(dirty_dirs),
                    RpcMessage::Error(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
                    other => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected watch response: {other:?}"),
                    )),
                }
            })() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[dq sync] connection lost ({e}); reconnecting...");
                    break;
                }
            };

            let periodic_due = last_full_check.elapsed() >= Duration::from_secs(30);
            if !local_dirty.is_empty() || !remote_dirty.is_empty() || periodic_due {
                // Brief debounce so multi-file saves coalesce into one solid Zstd batch.
                if !local_dirty.is_empty() || !remote_dirty.is_empty() {
                    sleep_interruptible(Duration::from_millis(200), &stop);
                }
                last_full_check = Instant::now();
                let rx_before = conn.rx_bytes.load(Ordering::Relaxed);
                let tx_before = conn.tx_bytes.load(Ordering::Relaxed);
                match sync_session_pass(
                    opts,
                    &mut conn.reader,
                    &mut conn.writer,
                    &conn.rx_bytes,
                    &conn.tx_bytes,
                    &mut state,
                    false,
                ) {
                    Ok(mut st) => {
                        st.wire_rx_bytes = conn.rx_bytes.load(Ordering::Relaxed).saturating_sub(rx_before);
                        st.wire_tx_bytes = conn.tx_bytes.load(Ordering::Relaxed).saturating_sub(tx_before);
                        if st.pulled_files + st.deleted_local + st.reflinked_files > 0 {
                            if let Some(cb) = &on_local_mutated {
                                cb(&local_root);
                            }
                        }
                        if st.pushed_files
                            + st.pulled_files
                            + st.deleted_local
                            + st.deleted_remote
                            + st.reflinked_files
                            > 0
                        {
                            eprintln!(
                                "[dq sync] live update: +{} push, +{} pull, {} del, {} reflink, {} wire ({:.1}x savings) in {}ms",
                                st.pushed_files,
                                st.pulled_files,
                                st.deleted_local + st.deleted_remote,
                                st.reflinked_files,
                                crate::format::format_bytes(st.total_wire_bytes()),
                                st.savings_factor(),
                                st.elapsed_ms
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("[dq sync] live sync error ({e}); reconnecting...");
                        break;
                    }
                }
            }
        }

        conn.shutdown();
    }
    Ok(())
}

/// Execute a single sync pass over an already-connected RPC stream (used both by SSH and
/// by in-process loopback integration tests!).
pub fn sync_session_pass<R: Read, W: Write>(
    opts: &SyncOptions,
    reader: &mut R,
    writer: &mut W,
    rx_bytes: &Arc<AtomicU64>,
    tx_bytes: &Arc<AtomicU64>,
    state: &mut PairState,
    send_hello: bool,
) -> io::Result<SyncStats> {
    let t0 = Instant::now();
    let rx_start = rx_bytes.load(Ordering::Relaxed);
    let tx_start = tx_bytes.load(Ordering::Relaxed);

    fs::create_dir_all(&opts.local_root)?;
    let local_root = canonicalize_clean(&opts.local_root);
    let ignore = IgnoreMatcher::load(&local_root, &opts.ignore_patterns, opts.include_ds_store);
    let local_host = current_hostname();

    // 1. Handshake / Rescan remote in parallel with scanning local!
    if send_hello {
        write_msg(
            writer,
            &RpcMessage::Hello {
                proto: PROTO_VERSION,
                hostname: local_host.clone(),
                ignore_patterns: opts.ignore_patterns.clone(),
                include_ds_store: opts.include_ds_store,
                zstd_level: opts.zstd_level,
            },
            opts.zstd_level,
        )?;
        // Local scan runs concurrently while remote scans!
        let local_tree_res = scan_sync_tree(&local_root, &ignore, opts.threads);
        let ack = read_msg(reader)?;
        let local_tree = local_tree_res?;
        match ack {
            RpcMessage::HelloAck {
                hostname,
                total_files,
                root_hash,
                ..
            } => run_merkle_and_transfer(
                opts,
                &local_root,
                local_tree,
                &local_host,
                &hostname,
                total_files,
                root_hash,
                reader,
                writer,
                rx_bytes,
                tx_bytes,
                rx_start,
                tx_start,
                t0,
                state,
            ),
            RpcMessage::Error(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected HelloAck, got {other:?}"),
            )),
        }
    } else {
        write_msg(writer, &RpcMessage::RescanReq, opts.zstd_level)?;
        let local_tree_res = scan_sync_tree(&local_root, &ignore, opts.threads);
        let resp = read_msg(reader)?;
        let local_tree = local_tree_res?;
        let (remote_host, remote_files, remote_root_hash) = match resp {
            RpcMessage::RescanResp {
                total_files,
                root_hash,
                ..
            } => {
                let rhost = opts
                    .remote_spec
                    .split(':')
                    .next()
                    .unwrap_or("remote")
                    .to_string();
                (rhost, total_files, root_hash)
            }
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected RescanResp, got {other:?}"),
                ));
            }
        };
        run_merkle_and_transfer(
            opts,
            &local_root,
            local_tree,
            &local_host,
            &remote_host,
            remote_files,
            remote_root_hash,
            reader,
            writer,
            rx_bytes,
            tx_bytes,
            rx_start,
            tx_start,
            t0,
            state,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_merkle_and_transfer<R: Read, W: Write>(
    opts: &SyncOptions,
    local_root: &Path,
    local_tree: SyncTree,
    local_host: &str,
    remote_host: &str,
    remote_files: u64,
    remote_root_hash: [u8; 32],
    reader: &mut R,
    writer: &mut W,
    rx_bytes: &Arc<AtomicU64>,
    tx_bytes: &Arc<AtomicU64>,
    rx_start: u64,
    tx_start: u64,
    t0: Instant,
    state: &mut PairState,
) -> io::Result<SyncStats> {
    let mut stats = SyncStats {
        local_files: local_tree.merkle.get("").map(|n| n.file_count).unwrap_or(0),
        remote_files,
        ..Default::default()
    };

    // Fast path: root Merkle hashes match identically -> 0 bytes transferred!
    let local_root_hash = local_tree.merkle.get("").map(|n| n.hash).unwrap_or([0u8; 32]);
    if local_root_hash == remote_root_hash {
        stats.skipped_subtrees = 1;
        stats.skipped_files = stats.local_files;
        if !opts.dry_run && state.entries.is_empty() && !local_tree.entries.is_empty() {
            state.entries = local_tree
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), BaselineEntry::from(v)))
                .collect();
            let _ = state.save();
        }
        stats.wire_rx_bytes = rx_bytes.load(Ordering::Relaxed).saturating_sub(rx_start);
        stats.wire_tx_bytes = tx_bytes.load(Ordering::Relaxed).saturating_sub(tx_start);
        stats.elapsed_ms = t0.elapsed().as_millis() as u64;
        return Ok(stats);
    }

    // 2. Breadth-first batched Merkle tree walk: only descend into diverged directories!
    let mut diverged_dirs: Vec<String> = Vec::new();
    let mut remote_only_subtrees: Vec<String> = Vec::new();
    let mut local_only_subtrees: Vec<String> = Vec::new();
    let mut frontier: VecDeque<String> = VecDeque::new();
    frontier.push_back(String::new());

    while !frontier.is_empty() {
        let batch: Vec<String> = frontier.drain(..).collect();
        write_msg(writer, &RpcMessage::MerkleReq { dirs: batch }, opts.zstd_level)?;
        let remote_nodes = match read_msg(reader)? {
            RpcMessage::MerkleResp { nodes } => nodes,
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected MerkleResp, got {other:?}"),
                ));
            }
        };

        for rnode in remote_nodes {
            let Some(lnode) = local_tree.merkle.get(&rnode.rel_dir) else {
                remote_only_subtrees.push(rnode.rel_dir);
                continue;
            };
            if lnode.hash == rnode.hash {
                stats.skipped_subtrees += 1;
                stats.skipped_files += lnode.file_count;
                continue;
            }
            // This directory has diverged direct entries or child dirs.
            diverged_dirs.push(rnode.rel_dir.clone());

            let l_children: FxHashMap<&str, [u8; 32]> = lnode
                .child_dirs
                .iter()
                .map(|(d, h)| (d.as_str(), *h))
                .collect();
            let r_children: FxHashMap<&str, [u8; 32]> = rnode
                .child_dirs
                .iter()
                .map(|(d, h)| (d.as_str(), *h))
                .collect();

            for (rd, rh) in &rnode.child_dirs {
                match l_children.get(rd.as_str()) {
                    Some(lh) if lh == rh => {
                        stats.skipped_subtrees += 1;
                        if let Some(sub) = local_tree.merkle.get(rd) {
                            stats.skipped_files += sub.file_count;
                        }
                    }
                    Some(_) => frontier.push_back(rd.clone()),
                    None => remote_only_subtrees.push(rd.clone()),
                }
            }
            for (ld, _) in &lnode.child_dirs {
                if !r_children.contains_key(ld.as_str()) {
                    local_only_subtrees.push(ld.clone());
                }
            }
        }
    }

    // 3. Fetch ONLY diverged entries from remote (zero unchanged subtrees cross the wire!).
    let mut remote_subset: BTreeMap<String, SyncEntry> = BTreeMap::new();
    if !diverged_dirs.is_empty() {
        write_msg(
            writer,
            &RpcMessage::ListDirsReq {
                dirs: diverged_dirs.clone(),
                recursive: false,
            },
            opts.zstd_level,
        )?;
        match read_msg(reader)? {
            RpcMessage::ListDirsResp { entries } => {
                for e in entries {
                    remote_subset.insert(e.rel_path.clone(), e);
                }
            }
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected ListDirsResp, got {other:?}"),
                ));
            }
        }
    }
    if !remote_only_subtrees.is_empty() {
        write_msg(
            writer,
            &RpcMessage::ListDirsReq {
                dirs: remote_only_subtrees.clone(),
                recursive: true,
            },
            opts.zstd_level,
        )?;
        match read_msg(reader)? {
            RpcMessage::ListDirsResp { entries } => {
                for e in entries {
                    remote_subset.insert(e.rel_path.clone(), e);
                }
            }
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected ListDirsResp, got {other:?}"),
                ));
            }
        }
    }

    // Build matching local subset + baseline subset over the exact diverged scope!
    let mut local_subset: BTreeMap<String, SyncEntry> = BTreeMap::new();
    for d in &diverged_dirs {
        for e in local_tree.direct_children(d) {
            local_subset.insert(e.rel_path.clone(), e);
        }
    }
    for d in &local_only_subtrees {
        for e in local_tree.subtree_entries(d) {
            local_subset.insert(e.rel_path.clone(), e);
        }
    }

    let mut base_subset: BTreeMap<String, BaselineEntry> = BTreeMap::new();
    for k in local_subset.keys().chain(remote_subset.keys()) {
        if let Some(be) = state.entries.get(k) {
            base_subset.insert(k.clone(), be.clone());
        }
    }

    // 4. 3-way reconciliation
    let mut plan = reconcile(
        &base_subset,
        &local_subset,
        &remote_subset,
        opts.direction,
        opts.allow_delete,
    );
    stats.skipped_files += plan.skipped_unchanged;

    // 5. Resolve conflicts via parallel BLAKE3 content hashing (never overwrite unseen edits!)
    let conflicts: Vec<(SyncEntry, SyncEntry)> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            SyncAction::ResolveConflict { local, remote } => Some((local.clone(), remote.clone())),
            _ => None,
        })
        .collect();
    plan.actions
        .retain(|a| !matches!(a, SyncAction::ResolveConflict { .. }));

    let mut remote_meta_ops: Vec<MetaOp> = Vec::new();
    let mut local_meta_ops: Vec<MetaOp> = Vec::new();

    if !conflicts.is_empty() {
        let paths: Vec<String> = conflicts.iter().map(|(l, _)| l.rel_path.clone()).collect();
        write_msg(
            writer,
            &RpcMessage::HashFilesReq {
                paths: paths.clone(),
            },
            opts.zstd_level,
        )?;
        let local_hashes: FxHashMap<String, [u8; 32]> =
            compute_hashes_parallel(local_root, &paths, opts.threads)
                .into_iter()
                .collect();
        let remote_hashes: FxHashMap<String, [u8; 32]> = match read_msg(reader)? {
            RpcMessage::HashFilesResp { hashes } => hashes.into_iter().collect(),
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected HashFilesResp, got {other:?}"),
                ));
            }
        };

        for (le, re) in conflicts {
            let lh = local_hashes.get(&le.rel_path);
            let rh = remote_hashes.get(&re.rel_path);
            if lh.is_some() && lh == rh {
                // Identical content! Converge metadata only (0 file bytes transferred).
                stats.skipped_files += 1;
                if le.mtime_ns >= re.mtime_ns {
                    remote_meta_ops.push(MetaOp::SetMeta {
                        rel_path: le.rel_path,
                        mode: le.mode,
                        mtime_ns: le.mtime_ns,
                    });
                } else {
                    local_meta_ops.push(MetaOp::SetMeta {
                        rel_path: re.rel_path,
                        mode: re.mode,
                        mtime_ns: re.mtime_ns,
                    });
                }
            } else {
                // True conflict: keep newer at canonical path, save loser as `.sync-conflict-*`!
                stats.conflicts_resolved += 1;
                if le.mtime_ns >= re.mtime_ns {
                    let conflict_path = conflict_rel_path(&re.rel_path, remote_host);
                    // Preserve remote's older copy locally via remote reflink + pull, then push local.
                    remote_meta_ops.push(MetaOp::ReflinkCopy {
                        src_rel: re.rel_path.clone(),
                        dst_rel: conflict_path.clone(),
                        mode: re.mode,
                        mtime_ns: re.mtime_ns,
                    });
                    let mut conflict_entry = re.clone();
                    conflict_entry.rel_path = conflict_path;
                    plan.actions.push(SyncAction::Pull(conflict_entry));
                    plan.actions.push(SyncAction::Push(le));
                } else {
                    let conflict_path = conflict_rel_path(&le.rel_path, local_host);
                    local_meta_ops.push(MetaOp::ReflinkCopy {
                        src_rel: le.rel_path.clone(),
                        dst_rel: conflict_path.clone(),
                        mode: le.mode,
                        mtime_ns: le.mtime_ns,
                    });
                    let mut conflict_entry = le.clone();
                    conflict_entry.rel_path = conflict_path;
                    plan.actions.push(SyncAction::Push(conflict_entry));
                    plan.actions.push(SyncAction::Pull(re));
                }
            }
        }
    }

    // Partition actions into dirs, symlinks, files, and deletes.
    let mut push_files: Vec<SyncEntry> = Vec::new();
    let mut pull_files: Vec<SyncEntry> = Vec::new();
    let mut delete_remote: Vec<(String, EntryKind)> = Vec::new();
    let mut delete_local: Vec<(String, EntryKind)> = Vec::new();

    for action in plan.actions {
        match action {
            SyncAction::Push(e) => match e.kind {
                EntryKind::Dir => remote_meta_ops.push(MetaOp::Mkdir {
                    rel_path: e.rel_path,
                    mode: e.mode,
                }),
                EntryKind::Symlink => {
                    if let Some(target) = e.symlink_target {
                        remote_meta_ops.push(MetaOp::Symlink {
                            rel_path: e.rel_path,
                            target,
                        });
                    }
                }
                EntryKind::File => push_files.push(e),
            },
            SyncAction::Pull(e) => match e.kind {
                EntryKind::Dir => local_meta_ops.push(MetaOp::Mkdir {
                    rel_path: e.rel_path,
                    mode: e.mode,
                }),
                EntryKind::Symlink => {
                    if let Some(target) = e.symlink_target {
                        local_meta_ops.push(MetaOp::Symlink {
                            rel_path: e.rel_path,
                            target,
                        });
                    }
                }
                EntryKind::File => pull_files.push(e),
            },
            SyncAction::DeleteRemote { rel_path, kind } => delete_remote.push((rel_path, kind)),
            SyncAction::DeleteLocal { rel_path, kind } => delete_local.push((rel_path, kind)),
            SyncAction::ResolveConflict { .. } => {}
        }
    }

    if opts.dry_run {
        stats.pushed_files = push_files.len() as u64;
        stats.pulled_files = pull_files.len() as u64;
        stats.deleted_remote = delete_remote.len() as u64;
        stats.deleted_local = delete_local.len() as u64;
        stats.logical_bytes = push_files.iter().map(|f| f.size).sum::<u64>()
            + pull_files.iter().map(|f| f.size).sum::<u64>();
        stats.wire_rx_bytes = rx_bytes.load(Ordering::Relaxed).saturating_sub(rx_start);
        stats.wire_tx_bytes = tx_bytes.load(Ordering::Relaxed).saturating_sub(tx_start);
        stats.elapsed_ms = t0.elapsed().as_millis() as u64;
        return Ok(stats);
    }

    // 6. Execute pre-transfer meta ops (mkdirs, symlinks, conflict reflinks).
    let mut local_mutated = false;
    if !local_meta_ops.is_empty() {
        apply_meta_ops(local_root, &local_meta_ops)?;
        local_meta_ops.clear();
        local_mutated = true;
    }
    if !remote_meta_ops.is_empty() {
        write_msg(
            writer,
            &RpcMessage::ApplyMetaOps {
                ops: std::mem::take(&mut remote_meta_ops),
            },
            opts.zstd_level,
        )?;
        expect_ack(reader)?;
    }

    // 7. Zero-wire rename / move / duplicate detection via baseline content hashes!
    // Build index `(size, blake3) -> existing_rel_path` for entries known to exist on remote / local.
    let mut remote_known_by_hash: FxHashMap<(u64, [u8; 32]), String> = FxHashMap::default();
    let mut local_known_by_hash: FxHashMap<(u64, [u8; 32]), String> = FxHashMap::default();
    for (p, be) in &state.entries {
        if be.kind == EntryKind::File && be.size > 0 && be.content_hash != [0u8; 32] {
            if !delete_remote.iter().any(|(dp, _)| dp == p) || remote_subset.contains_key(p) {
                remote_known_by_hash
                    .entry((be.size, be.content_hash))
                    .or_insert_with(|| p.clone());
            }
            if local_tree.entries.contains_key(p) {
                local_known_by_hash
                    .entry((be.size, be.content_hash))
                    .or_insert_with(|| p.clone());
            }
        }
    }

    // Check push_files for 0-byte remote reflink dedup (renames/copies!)
    let mut remaining_push = Vec::with_capacity(push_files.len());
    let mut remote_reflinks = Vec::new();
    let mut updated_hashes: FxHashMap<String, [u8; 32]> = FxHashMap::default();
    for f in push_files {
        if f.size > 0 && !remote_known_by_hash.is_empty() {
            if let Ok(h) = hash_file_blake3(&local_root.join(&f.rel_path)) {
                updated_hashes.insert(f.rel_path.clone(), h);
                if let Some(existing_src) = remote_known_by_hash.get(&(f.size, h)) {
                    if existing_src != &f.rel_path {
                        remote_reflinks.push(MetaOp::ReflinkCopy {
                            src_rel: existing_src.clone(),
                            dst_rel: f.rel_path.clone(),
                            mode: f.mode,
                            mtime_ns: f.mtime_ns,
                        });
                        stats.reflinked_files += 1;
                        stats.logical_bytes += f.size;
                        continue;
                    }
                }
            }
        }
        remaining_push.push(f);
    }
    if !remote_reflinks.is_empty() {
        write_msg(
            writer,
            &RpcMessage::ApplyMetaOps {
                ops: remote_reflinks,
            },
            opts.zstd_level,
        )?;
        expect_ack(reader)?;
    }

    let ssh_target = if opts.streams >= 2 && !opts.remote_spec.starts_with("loopback:") {
        parse_remote_spec(&opts.remote_spec).ok()
    } else {
        None
    };

    // 8. Push: FastCDC delta ONLY for large files that ALREADY exist on remote;
    //    brand-new files (any size!) + small modified files go straight through
    //    parallel multi-stream continuous Zstd streaming (zero double-read, zero Ack stalls!).
    let (push_delta_large, push_direct): (Vec<SyncEntry>, Vec<SyncEntry>) =
        remaining_push.into_iter().partition(|f| {
            f.size >= SMALL_FILE_THRESHOLD
                && remote_subset
                    .get(&f.rel_path)
                    .is_some_and(|re| re.kind == EntryKind::File && re.size >= SMALL_FILE_THRESHOLD)
        });

    let push_direct_bytes: u64 = push_direct.iter().map(|f| f.size).sum();
    if let Some((ref host, ref rdir)) = ssh_target {
        if !push_direct.is_empty()
            && (push_direct.len() >= 64 || push_direct_bytes >= 1024 * 1024)
        {
            let (nf, nb, wtx, wrx) = crate::sync::stream::parallel_ssh_push(
                local_root,
                host,
                rdir,
                &push_direct,
                opts.zstd_level,
                opts.streams,
                opts.verbose,
                &mut updated_hashes,
            )?;
            stats.pushed_files += nf;
            stats.logical_bytes += nb;
            tx_bytes.fetch_add(wtx, Ordering::Relaxed);
            rx_bytes.fetch_add(wrx, Ordering::Relaxed);
        } else {
            // Brand-new files <= 16 MiB go straight through fast solid Zstd batches (skipping FastCDC!)
            let (ps, pl): (Vec<SyncEntry>, Vec<SyncEntry>) = push_direct
                .into_iter()
                .partition(|f| f.size <= SMALL_BATCH_MAX_BYTES);
            push_small_batches(
                local_root,
                &ps,
                opts.zstd_level,
                writer,
                reader,
                &mut stats,
                &mut updated_hashes,
            )?;
            push_large_deltas(
                local_root,
                &pl,
                &remote_subset,
                opts.zstd_level,
                opts.threads,
                writer,
                reader,
                &mut stats,
                &mut updated_hashes,
            )?;
        }
    } else {
        let (ps, pl): (Vec<SyncEntry>, Vec<SyncEntry>) = push_direct
            .into_iter()
            .partition(|f| f.size <= SMALL_BATCH_MAX_BYTES);
        push_small_batches(
            local_root,
            &ps,
            opts.zstd_level,
            writer,
            reader,
            &mut stats,
            &mut updated_hashes,
        )?;
        push_large_deltas(
            local_root,
            &pl,
            &remote_subset,
            opts.zstd_level,
            opts.threads,
            writer,
            reader,
            &mut stats,
            &mut updated_hashes,
        )?;
    }
    push_large_deltas(
        local_root,
        &push_delta_large,
        &remote_subset,
        opts.zstd_level,
        opts.threads,
        writer,
        reader,
        &mut stats,
        &mut updated_hashes,
    )?;

    // 9. Pull: FastCDC delta ONLY for large files that ALREADY exist locally;
    //    brand-new files (any size!) + small modified files stream in parallel across N SSH Zstd workers!
    // First check pull_files for 0-byte local reflink dedup when receiver already has matching hash!
    let mut remaining_pull = Vec::with_capacity(pull_files.len());
    if !pull_files.is_empty() && !local_known_by_hash.is_empty() {
        let candidate_paths: Vec<String> = pull_files
            .iter()
            .filter(|f| f.size > 0)
            .map(|f| f.rel_path.clone())
            .collect();
        if !candidate_paths.is_empty() {
            write_msg(
                writer,
                &RpcMessage::HashFilesReq {
                    paths: candidate_paths,
                },
                opts.zstd_level,
            )?;
            let r_hashes: FxHashMap<String, [u8; 32]> = match read_msg(reader)? {
                RpcMessage::HashFilesResp { hashes } => hashes.into_iter().collect(),
                RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected HashFilesResp, got {other:?}"),
                    ));
                }
            };
            for f in pull_files {
                if let Some(&h) = r_hashes.get(&f.rel_path) {
                    updated_hashes.insert(f.rel_path.clone(), h);
                    if let Some(src_rel) = local_known_by_hash.get(&(f.size, h)) {
                        if src_rel != &f.rel_path
                            && reflink_or_copy(
                                &local_root.join(src_rel),
                                &local_root.join(&f.rel_path),
                                f.mode,
                                f.mtime_ns,
                            )
                            .is_ok()
                        {
                            stats.reflinked_files += 1;
                            stats.logical_bytes += f.size;
                            continue;
                        }
                    }
                }
                remaining_pull.push(f);
            }
        } else {
            remaining_pull = pull_files;
        }
    } else {
        remaining_pull = pull_files;
    }

    let (pull_delta_large, pull_direct): (Vec<SyncEntry>, Vec<SyncEntry>) =
        remaining_pull.into_iter().partition(|f| {
            f.size >= SMALL_FILE_THRESHOLD
                && local_tree
                    .entries
                    .get(&f.rel_path)
                    .is_some_and(|le| le.kind == EntryKind::File && le.size >= SMALL_FILE_THRESHOLD)
        });

    let pull_direct_bytes: u64 = pull_direct.iter().map(|f| f.size).sum();
    if let Some((ref host, ref rdir)) = ssh_target {
        if !pull_direct.is_empty()
            && (pull_direct.len() >= 64 || pull_direct_bytes >= 1024 * 1024)
        {
            let (nf, nb, wtx, wrx) = crate::sync::stream::parallel_ssh_pull(
                local_root,
                host,
                rdir,
                &pull_direct,
                opts.zstd_level,
                opts.streams,
                opts.verbose,
                &mut updated_hashes,
            )?;
            stats.pulled_files += nf;
            stats.logical_bytes += nb;
            tx_bytes.fetch_add(wtx, Ordering::Relaxed);
            rx_bytes.fetch_add(wrx, Ordering::Relaxed);
        } else {
            let (ps, pl): (Vec<SyncEntry>, Vec<SyncEntry>) = pull_direct
                .into_iter()
                .partition(|f| f.size <= SMALL_BATCH_MAX_BYTES);
            pull_small_batches(
                local_root,
                &ps,
                opts.zstd_level,
                writer,
                reader,
                &mut stats,
            )?;
            pull_large_deltas(
                local_root,
                &pl,
                &local_tree,
                opts.zstd_level,
                opts.threads,
                writer,
                reader,
                &mut stats,
                &mut updated_hashes,
            )?;
        }
    } else {
        let (ps, pl): (Vec<SyncEntry>, Vec<SyncEntry>) = pull_direct
            .into_iter()
            .partition(|f| f.size <= SMALL_BATCH_MAX_BYTES);
        pull_small_batches(
            local_root,
            &ps,
            opts.zstd_level,
            writer,
            reader,
            &mut stats,
        )?;
        pull_large_deltas(
            local_root,
            &pl,
            &local_tree,
            opts.zstd_level,
            opts.threads,
            writer,
            reader,
            &mut stats,
            &mut updated_hashes,
        )?;
    }
    pull_large_deltas(
        local_root,
        &pull_delta_large,
        &local_tree,
        opts.zstd_level,
        opts.threads,
        writer,
        reader,
        &mut stats,
        &mut updated_hashes,
    )?;

    // 10. Execute deletions AFTER transfers & reflinks (so renames can reflink before source vanishes!).
    // Sort deepest paths first so files inside deleted dirs are removed before their parent dir.
    if !delete_local.is_empty() {
        delete_local.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        let ops: Vec<MetaOp> = delete_local
            .iter()
            .map(|(p, k)| MetaOp::Delete {
                rel_path: p.clone(),
                kind: *k,
            })
            .collect();
        apply_meta_ops(local_root, &ops)?;
        stats.deleted_local = delete_local.len() as u64;
    }
    if !delete_remote.is_empty() {
        delete_remote.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        let ops: Vec<MetaOp> = delete_remote
            .iter()
            .map(|(p, k)| MetaOp::Delete {
                rel_path: p.clone(),
                kind: *k,
            })
            .collect();
        write_msg(writer, &RpcMessage::ApplyMetaOps { ops }, opts.zstd_level)?;
        expect_ack(reader)?;
        stats.deleted_remote = delete_remote.len() as u64;
    }

    // 11. Refresh & persist 3-way baseline state (skip redundant re-scan when local disk wasn't modified!).
    let final_entries = if local_mutated
        || stats.pulled_files > 0
        || stats.deleted_local > 0
        || stats.reflinked_files > 0
    {
        scan_sync_tree(
            local_root,
            &IgnoreMatcher::load(local_root, &opts.ignore_patterns, opts.include_ds_store),
            opts.threads,
        )?
        .entries
    } else {
        local_tree.entries
    };
    let prev_entries = std::mem::take(&mut state.entries);
    for (k, e) in final_entries {
        let mut be = BaselineEntry::from(&e);
        if let Some(&h) = updated_hashes.get(&k) {
            be.content_hash = h;
        } else if let Some(old) = prev_entries.get(&k) {
            if old.size == be.size && old.mtime_ns == be.mtime_ns && old.content_hash != [0u8; 32] {
                be.content_hash = old.content_hash;
            }
        }
        state.entries.insert(k, be);
    }
    state.save()?;

    stats.wire_rx_bytes = rx_bytes.load(Ordering::Relaxed).saturating_sub(rx_start);
    stats.wire_tx_bytes = tx_bytes.load(Ordering::Relaxed).saturating_sub(tx_start);
    stats.elapsed_ms = t0.elapsed().as_millis() as u64;
    Ok(stats)
}

// ═══════════════════════════════════════════════════════════════════════════
// Batched Solid Zstd Small-File Transfer & FastCDC Delta Engine
// ═══════════════════════════════════════════════════════════════════════════

fn push_small_batches<R: Read, W: Write>(
    local_root: &Path,
    files: &[SyncEntry],
    zstd_level: i32,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
    updated_hashes: &mut FxHashMap<String, [u8; 32]>,
) -> io::Result<()> {
    let mut batch: Vec<SyncEntry> = Vec::new();
    let mut batch_bytes = 0u64;

    for f in files {
        if !batch.is_empty()
            && (batch.len() >= SMALL_BATCH_MAX_FILES
                || batch_bytes + f.size > SMALL_BATCH_MAX_BYTES)
        {
            flush_push_small(local_root, &batch, zstd_level, writer, reader, stats, updated_hashes)?;
            batch.clear();
            batch_bytes = 0;
        }
        batch_bytes += f.size;
        batch.push(f.clone());
    }
    if !batch.is_empty() {
        flush_push_small(local_root, &batch, zstd_level, writer, reader, stats, updated_hashes)?;
    }
    Ok(())
}

fn flush_push_small<R: Read, W: Write>(
    local_root: &Path,
    batch: &[SyncEntry],
    zstd_level: i32,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
    updated_hashes: &mut FxHashMap<String, [u8; 32]>,
) -> io::Result<()> {
    // Single-pass parallel read + BLAKE3 hash + solid Zstd compression!
    let (headers, zstd_data, raw_total, hashes) = pack_small_batch(local_root, batch, zstd_level)?;
    for (rel_path, h) in hashes {
        updated_hashes.insert(rel_path, h);
    }
    let count = headers.len() as u64;
    write_msg(
        writer,
        &RpcMessage::PutSmallBatch { headers, zstd_data },
        zstd_level,
    )?;
    expect_ack(reader)?;
    stats.pushed_files += count;
    stats.logical_bytes += raw_total;
    Ok(())
}

fn pull_small_batches<R: Read, W: Write>(
    local_root: &Path,
    files: &[SyncEntry],
    zstd_level: i32,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
) -> io::Result<()> {
    let mut batch: Vec<String> = Vec::new();
    let mut batch_bytes = 0u64;

    for f in files {
        if !batch.is_empty()
            && (batch.len() >= SMALL_BATCH_MAX_FILES
                || batch_bytes + f.size > SMALL_BATCH_MAX_BYTES)
        {
            flush_pull_small(local_root, &batch, zstd_level, writer, reader, stats)?;
            batch.clear();
            batch_bytes = 0;
        }
        batch_bytes += f.size;
        batch.push(f.rel_path.clone());
    }
    if !batch.is_empty() {
        flush_pull_small(local_root, &batch, zstd_level, writer, reader, stats)?;
    }
    Ok(())
}

fn flush_pull_small<R: Read, W: Write>(
    local_root: &Path,
    paths: &[String],
    zstd_level: i32,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
) -> io::Result<()> {
    write_msg(
        writer,
        &RpcMessage::GetSmallBatchReq {
            paths: paths.to_vec(),
        },
        zstd_level,
    )?;
    match read_msg(reader)? {
        RpcMessage::GetSmallBatchResp { headers, zstd_data } => {
            let count = headers.len() as u64;
            let raw = unpack_small_batch(local_root, &headers, &zstd_data)?;
            stats.pulled_files += count;
            stats.logical_bytes += raw;
            Ok(())
        }
        RpcMessage::Error(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected GetSmallBatchResp, got {other:?}"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn push_large_deltas<R: Read, W: Write>(
    local_root: &Path,
    files: &[SyncEntry],
    remote_subset: &BTreeMap<String, SyncEntry>,
    zstd_level: i32,
    threads: usize,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
    updated_hashes: &mut FxHashMap<String, [u8; 32]>,
) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }

    // Ask remote to FastCDC-chunk only files that already exist on remote (true delta targets!).
    let existing_on_remote: Vec<String> = files
        .iter()
        .filter(|f| {
            remote_subset
                .get(&f.rel_path)
                .is_some_and(|re| re.kind == EntryKind::File && re.size >= SMALL_FILE_THRESHOLD)
        })
        .map(|f| f.rel_path.clone())
        .collect();

    if !existing_on_remote.is_empty() {
        write_msg(
            writer,
            &RpcMessage::ChunkIndexReq {
                paths: existing_on_remote,
            },
            zstd_level,
        )?;
    }

    // Chunk local large files in parallel while remote chunks its existing copies!
    let local_paths: Vec<String> = files.iter().map(|f| f.rel_path.clone()).collect();
    let local_chunks_map: FxHashMap<String, ([u8; 32], Vec<ChunkRef>)> =
        compute_chunks_parallel(local_root, &local_paths, threads)
            .into_iter()
            .map(|(p, h, cs)| (p, (h, cs)))
            .collect();

    // Build global map of chunk_hash -> (remote_rel_path, offset) already present on remote!
    let mut remote_chunk_pool: FxHashMap<[u8; 16], (String, u64)> = FxHashMap::default();
    if !files.iter().all(|f| !remote_subset.contains_key(&f.rel_path)) {
        // Only read ChunkIndexResp if we actually sent ChunkIndexReq above.
        if files.iter().any(|f| {
            remote_subset
                .get(&f.rel_path)
                .is_some_and(|re| re.kind == EntryKind::File && re.size >= SMALL_FILE_THRESHOLD)
        }) {
            match read_msg(reader)? {
                RpcMessage::ChunkIndexResp { files: rfiles } => {
                    for (rpath, _, chunks) in rfiles {
                        for c in chunks {
                            remote_chunk_pool.entry(c.hash).or_insert_with(|| (rpath.clone(), c.offset));
                        }
                    }
                }
                RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected ChunkIndexResp, got {other:?}"),
                    ));
                }
            }
        }
    }

    // Stream missing unique chunks in bounded Zstd batches + recipes.
    let mut chunk_index: Vec<([u8; 16], u32)> = Vec::new();
    let mut sent_in_batch: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut enc = zstd::stream::Encoder::new(Vec::new(), zstd_level.clamp(1, 19))?;
    let mut raw_chunk_bytes = 0u64;
    let mut recipes: Vec<LargeFileRecipe> = Vec::new();
    let mut batch_logical = 0u64;

    for f in files {
        let Some((file_hash, chunks)) = local_chunks_map.get(&f.rel_path) else {
            continue;
        };
        updated_hashes.insert(f.rel_path.clone(), *file_hash);

        let mut src_file = File::open(local_root.join(&f.rel_path))?;
        let mut pieces = Vec::with_capacity(chunks.len());
        let mut buf = Vec::new();

        for c in chunks {
            if let Some((rpath, roff)) = remote_chunk_pool.get(&c.hash) {
                pieces.push(ChunkSource {
                    existing: Some((rpath.clone(), *roff)),
                    len: c.len,
                    hash: c.hash,
                });
            } else {
                if sent_in_batch.insert(c.hash) {
                    buf.resize(c.len as usize, 0);
                    src_file.seek(SeekFrom::Start(c.offset))?;
                    src_file.read_exact(&mut buf)?;
                    enc.write_all(&buf)?;
                    chunk_index.push((c.hash, c.len));
                    raw_chunk_bytes += c.len as u64;
                }
                pieces.push(ChunkSource {
                    existing: None,
                    len: c.len,
                    hash: c.hash,
                });
            }
        }

        recipes.push(LargeFileRecipe {
            rel_path: f.rel_path.clone(),
            mode: f.mode,
            mtime_ns: f.mtime_ns,
            expected_blake3: *file_hash,
            pieces,
        });
        batch_logical += f.size;

        if raw_chunk_bytes >= LARGE_BATCH_MAX_WIRE_BYTES {
            let zstd_chunks = enc.finish()?;
            let n_files = recipes.len() as u64;
            write_msg(
                writer,
                &RpcMessage::PutLargeDelta {
                    chunk_index: std::mem::take(&mut chunk_index),
                    zstd_chunks,
                    recipes: std::mem::take(&mut recipes),
                },
                zstd_level,
            )?;
            expect_ack(reader)?;
            stats.pushed_files += n_files;
            stats.logical_bytes += batch_logical;
            batch_logical = 0;
            raw_chunk_bytes = 0;
            sent_in_batch.clear();
            enc = zstd::stream::Encoder::new(Vec::new(), zstd_level.clamp(1, 19))?;
        }
    }

    if !recipes.is_empty() {
        let zstd_chunks = enc.finish()?;
        let n_files = recipes.len() as u64;
        write_msg(
            writer,
            &RpcMessage::PutLargeDelta {
                chunk_index,
                zstd_chunks,
                recipes,
            },
            zstd_level,
        )?;
        expect_ack(reader)?;
        stats.pushed_files += n_files;
        stats.logical_bytes += batch_logical;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn pull_large_deltas<R: Read, W: Write>(
    local_root: &Path,
    files: &[SyncEntry],
    local_tree: &SyncTree,
    zstd_level: i32,
    threads: usize,
    writer: &mut W,
    reader: &mut R,
    stats: &mut SyncStats,
    updated_hashes: &mut FxHashMap<String, [u8; 32]>,
) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }

    // Request FastCDC chunk index for all remote large files we want to pull.
    let remote_paths: Vec<String> = files.iter().map(|f| f.rel_path.clone()).collect();
    write_msg(
        writer,
        &RpcMessage::ChunkIndexReq {
            paths: remote_paths,
        },
        zstd_level,
    )?;

    // Concurrently chunk existing local versions of those same files for delta reuse!
    let existing_local: Vec<String> = files
        .iter()
        .filter(|f| {
            local_tree
                .entries
                .get(&f.rel_path)
                .is_some_and(|le| le.kind == EntryKind::File && le.size >= SMALL_FILE_THRESHOLD)
        })
        .map(|f| f.rel_path.clone())
        .collect();
    let local_chunk_pool: FxHashMap<[u8; 16], (String, u64)> = {
        let mut pool = FxHashMap::default();
        for (lpath, _, chunks) in compute_chunks_parallel(local_root, &existing_local, threads) {
            for c in chunks {
                pool.entry(c.hash).or_insert_with(|| (lpath.clone(), c.offset));
            }
        }
        pool
    };

    let remote_chunks_map: FxHashMap<String, ([u8; 32], Vec<ChunkRef>)> = match read_msg(reader)? {
        RpcMessage::ChunkIndexResp { files: rfiles } => rfiles
            .into_iter()
            .map(|(p, h, cs)| (p, (h, cs)))
            .collect(),
        RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected ChunkIndexResp, got {other:?}"),
            ));
        }
    };

    // Request missing unique chunks in bounded Zstd batches and assemble locally.
    let mut requests: Vec<(String, u64, u32, [u8; 16])> = Vec::new();
    let mut requested_hashes: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut pending_bytes = 0u64;
    let mut recipes: Vec<LargeFileRecipe> = Vec::new();
    let mut batch_logical = 0u64;

    for f in files {
        let Some((file_hash, chunks)) = remote_chunks_map.get(&f.rel_path) else {
            continue;
        };
        updated_hashes.insert(f.rel_path.clone(), *file_hash);

        let mut pieces = Vec::with_capacity(chunks.len());
        for c in chunks {
            if let Some((lpath, loff)) = local_chunk_pool.get(&c.hash) {
                pieces.push(ChunkSource {
                    existing: Some((lpath.clone(), *loff)),
                    len: c.len,
                    hash: c.hash,
                });
            } else {
                if requested_hashes.insert(c.hash) {
                    requests.push((f.rel_path.clone(), c.offset, c.len, c.hash));
                    pending_bytes += c.len as u64;
                }
                pieces.push(ChunkSource {
                    existing: None,
                    len: c.len,
                    hash: c.hash,
                });
            }
        }

        recipes.push(LargeFileRecipe {
            rel_path: f.rel_path.clone(),
            mode: f.mode,
            mtime_ns: f.mtime_ns,
            expected_blake3: *file_hash,
            pieces,
        });
        batch_logical += f.size;

        if pending_bytes >= LARGE_BATCH_MAX_WIRE_BYTES {
            fetch_and_assemble_batch(
                local_root,
                std::mem::take(&mut requests),
                &recipes,
                zstd_level,
                writer,
                reader,
            )?;
            stats.pulled_files += recipes.len() as u64;
            stats.logical_bytes += batch_logical;
            recipes.clear();
            requested_hashes.clear();
            pending_bytes = 0;
            batch_logical = 0;
        }
    }

    if !recipes.is_empty() {
        fetch_and_assemble_batch(local_root, requests, &recipes, zstd_level, writer, reader)?;
        stats.pulled_files += recipes.len() as u64;
        stats.logical_bytes += batch_logical;
    }

    Ok(())
}

fn fetch_and_assemble_batch<R: Read, W: Write>(
    local_root: &Path,
    requests: Vec<(String, u64, u32, [u8; 16])>,
    recipes: &[LargeFileRecipe],
    zstd_level: i32,
    writer: &mut W,
    reader: &mut R,
) -> io::Result<()> {
    let (chunk_index, zstd_chunks) = if requests.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        write_msg(writer, &RpcMessage::GetChunksReq { requests }, zstd_level)?;
        match read_msg(reader)? {
            RpcMessage::GetChunksResp {
                chunk_index,
                zstd_chunks,
            } => (chunk_index, zstd_chunks),
            RpcMessage::Error(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected GetChunksResp, got {other:?}"),
                ));
            }
        }
    };
    apply_large_delta(local_root, &chunk_index, &zstd_chunks, recipes)
}

fn pack_requested_chunks(
    root: &Path,
    requests: &[(String, u64, u32, [u8; 16])],
    zstd_level: i32,
) -> io::Result<(Vec<([u8; 16], u32)>, Vec<u8>)> {
    let mut chunk_index = Vec::with_capacity(requests.len());
    let mut enc = zstd::stream::Encoder::new(Vec::new(), zstd_level.clamp(1, 19))?;
    let mut open_files: FxHashMap<&str, File> = FxHashMap::default();
    let mut buf = Vec::new();

    for (rel_path, offset, len, hash) in requests {
        let f = match open_files.entry(rel_path.as_str()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(File::open(root.join(rel_path))?),
        };
        buf.resize(*len as usize, 0);
        f.seek(SeekFrom::Start(*offset))?;
        f.read_exact(&mut buf)?;
        enc.write_all(&buf)?;
        chunk_index.push((*hash, *len));
    }

    let zstd_chunks = enc.finish()?;
    Ok((chunk_index, zstd_chunks))
}

fn apply_large_delta(
    root: &Path,
    chunk_index: &[([u8; 16], u32)],
    zstd_chunks: &[u8],
    recipes: &[LargeFileRecipe],
) -> io::Result<()> {
    // Decode transferred chunks into an in-memory map keyed by 16-byte BLAKE3 hash.
    let mut wire_chunks: FxHashMap<[u8; 16], Vec<u8>> =
        FxHashMap::with_capacity_and_hasher(chunk_index.len(), Default::default());
    if !chunk_index.is_empty() {
        let mut dec = zstd::stream::Decoder::new(zstd_chunks)?;
        for &(hash, len) in chunk_index {
            let mut data = vec![0u8; len as usize];
            dec.read_exact(&mut data)?;
            wire_chunks.insert(hash, data);
        }
    }

    let mut existing_buf = Vec::new();
    for recipe in recipes {
        let dest = root.join(&recipe.rel_path);
        let mut open_src: FxHashMap<&str, File> = FxHashMap::default();
        let mut hasher = blake3::Hasher::new();

        atomic_write_file(&dest, recipe.mode, recipe.mtime_ns, |out| {
            for piece in &recipe.pieces {
                if let Some((src_rel, offset)) = &piece.existing {
                    let f = match open_src.entry(src_rel.as_str()) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(File::open(root.join(src_rel))?)
                        }
                    };
                    existing_buf.resize(piece.len as usize, 0);
                    f.seek(SeekFrom::Start(*offset))?;
                    f.read_exact(&mut existing_buf)?;
                    hasher.update(&existing_buf);
                    out.write_all(&existing_buf)?;
                } else {
                    let data = wire_chunks.get(&piece.hash).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("missing chunk for {}", recipe.rel_path),
                        )
                    })?;
                    hasher.update(data);
                    out.write_all(data)?;
                }
            }
            if *hasher.finalize().as_bytes() != recipe.expected_blake3 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("BLAKE3 verification failed while assembling {}", recipe.rel_path),
                ));
            }
            Ok(())
        })?;
    }

    Ok(())
}

fn apply_meta_ops(root: &Path, ops: &[MetaOp]) -> io::Result<()> {
    for op in ops {
        match op {
            MetaOp::Mkdir { rel_path, mode } => {
                let p = root.join(rel_path);
                // If an existing regular file or symlink blocks directory creation, skip or replace safely.
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if !meta.file_type().is_dir() {
                        let _ = fs::remove_file(&p);
                    }
                }
                create_dir_all_writable(&p).map_err(|e| {
                    io::Error::new(e.kind(), format!("mkdir {}: {e}", p.display()))
                })?;
                // Always keep owner rwx (0o700) on synced directories so subsequent file
                // writes into read-only cache dirs (e.g. Go pkg/mod, CodeQL, Bazel) succeed.
                let _ = set_mode_and_mtime(&p, *mode | 0o700, 0);
            }
            MetaOp::Symlink { rel_path, target } => {
                let p = root.join(rel_path);
                if let Some(parent) = p.parent() {
                    create_dir_all_writable(parent)?;
                }
                let _ = fs::remove_file(&p);
                #[cfg(unix)]
                {
                    let _ = std::os::unix::fs::symlink(target, &p);
                }
                #[cfg(windows)]
                {
                    let _ = std::os::windows::fs::symlink_file(target, &p);
                }
            }
            MetaOp::ReflinkCopy {
                src_rel,
                dst_rel,
                mode,
                mtime_ns,
            } => {
                let src = root.join(src_rel);
                let dst = root.join(dst_rel);
                if src.exists() {
                    reflink_or_copy(&src, &dst, *mode, *mtime_ns)?;
                }
            }
            MetaOp::Delete { rel_path, kind } => {
                let p = root.join(rel_path);
                match kind {
                    // Use non-recursive `remove_dir` so directory deletions can NEVER
                    // nuke files inside a directory that still has kept or newly-synced items.
                    EntryKind::Dir => {
                        let _ = fs::remove_dir(&p);
                    }
                    EntryKind::File | EntryKind::Symlink => {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
            MetaOp::SetMeta {
                rel_path,
                mode,
                mtime_ns,
            } => {
                let p = root.join(rel_path);
                if p.exists() {
                    let _ = set_mode_and_mtime(&p, *mode, *mtime_ns);
                }
            }
        }
    }
    Ok(())
}

fn expect_ack<R: Read>(reader: &mut R) -> io::Result<()> {
    match read_msg(reader)? {
        RpcMessage::Ack => Ok(()),
        RpcMessage::Error(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected Ack, got {other:?}"),
        )),
    }
}

fn compute_hashes_parallel(root: &Path, paths: &[String], threads: usize) -> Vec<(String, [u8; 32])> {
    if paths.len() <= 2 {
        return paths
            .iter()
            .filter_map(|p| hash_file_blake3(&root.join(p)).ok().map(|h| (p.clone(), h)))
            .collect();
    }
    let n = threads.clamp(1, paths.len().min(16));
    let chunk_sz = paths.len().div_ceil(n);
    let out = Mutex::new(Vec::with_capacity(paths.len()));
    std::thread::scope(|s| {
        for slice in paths.chunks(chunk_sz) {
            let out = &out;
            s.spawn(move || {
                let mut local = Vec::with_capacity(slice.len());
                for p in slice {
                    if let Ok(h) = hash_file_blake3(&root.join(p)) {
                        local.push((p.clone(), h));
                    }
                }
                out.lock().unwrap().extend(local);
            });
        }
    });
    out.into_inner().unwrap()
}

fn compute_chunks_parallel(
    root: &Path,
    paths: &[String],
    threads: usize,
) -> Vec<(String, [u8; 32], Vec<ChunkRef>)> {
    if paths.len() <= 1 {
        return paths
            .iter()
            .filter_map(|p| {
                chunk_file_fastcdc(&root.join(p))
                    .ok()
                    .map(|(h, cs)| (p.clone(), h, cs))
            })
            .collect();
    }
    let n = threads.clamp(1, paths.len().min(16));
    let chunk_sz = paths.len().div_ceil(n);
    let out = Mutex::new(Vec::with_capacity(paths.len()));
    std::thread::scope(|s| {
        for slice in paths.chunks(chunk_sz) {
            let out = &out;
            s.spawn(move || {
                let mut local = Vec::with_capacity(slice.len());
                for p in slice {
                    if let Ok((h, cs)) = chunk_file_fastcdc(&root.join(p)) {
                        local.push((p.clone(), h, cs));
                    }
                }
                out.lock().unwrap().extend(local);
            });
        }
    });
    out.into_inner().unwrap()
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Cross-platform Native Dirty Watcher (reuses dq's FSEvents / inotify!)
// ═══════════════════════════════════════════════════════════════════════════

struct NativeDirtyWatcher {
    pending: Arc<Mutex<Vec<crate::updater::DirtyEvent>>>,
    #[cfg(target_os = "macos")]
    _handle: crate::watch::macos_fsevents::LiveStreamHandle,
    #[cfg(not(target_os = "macos"))]
    _stop: Arc<AtomicBool>,
}

impl NativeDirtyWatcher {
    fn start(root: &Path) -> io::Result<Self> {
        let pending = Arc::new(Mutex::new(Vec::new()));
        #[cfg(target_os = "macos")]
        {
            let latest_id = Arc::new(AtomicU64::new(0));
            let handle = crate::watch::macos_fsevents::start_live_stream(
                root,
                0,
                Arc::clone(&pending),
                latest_id,
            )?;
            Ok(Self {
                pending,
                _handle: handle,
            })
        }
        #[cfg(target_os = "linux")]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let p_clone = Arc::clone(&pending);
            let s_clone = Arc::clone(&stop);
            let root_buf = root.to_path_buf();
            std::thread::spawn(move || {
                if let Ok(mut w) = crate::watch::linux_watch::LinuxWatcher::new(&root_buf) {
                    while !s_clone.load(Ordering::Relaxed) {
                        let evs = w.poll_events(Duration::from_millis(250));
                        if !evs.is_empty() {
                            p_clone.lock().unwrap().extend(evs);
                        }
                    }
                }
            });
            Ok(Self {
                pending,
                _stop: stop,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let _ = root;
            Ok(Self {
                pending,
                _stop: stop,
            })
        }
    }

    fn poll_dirty_rel_dirs(&self, root: &Path, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let drained: Vec<_> = {
                let mut g = self.pending.lock().unwrap();
                std::mem::take(&mut *g)
            };
            if !drained.is_empty() {
                let mut out: FxHashSet<String> = FxHashSet::default();
                for ev in drained {
                    let rel = ev
                        .path
                        .strip_prefix(root)
                        .ok()
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .replace('\\', "/");
                    out.insert(rel);
                }
                return out.into_iter().collect();
            }
            if Instant::now() >= deadline {
                return Vec::new();
            }
            std::thread::sleep(Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}
