//! Realistic end-to-end profiling suite covering EVERY `dq` CLI command and `dq sync`.
//!
//! Builds a realistic 8,000-file multi-crate Git workspace (Rust/TS/JSON/Markdown +
//! large binary assets + dirty edits + untracked files) and measures exact wall-clock
//! timings for every command in release mode:
//!   scan, scan --git, update, compact, top, top -r, tree, stat, ls, find, fuzzy,
//!   diff, recent, stale, reclaim, git-status, grep-index, grep, info, indexes,
//!   and sync (initial, no-op, 1-file incremental, FastCDC delta, rename reflink).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use dq::sync::protocol::{CountingReader, CountingWriter};
use dq::sync::{
    run_agent_io, sync_session_pass, PairState, SyncDirection, SyncOptions, SyncStats,
};
use tempfile::TempDir;

fn dq_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dq"))
}

fn run_cmd(bin: &Path, args: &[&str]) -> (u128, String) {
    let t0 = Instant::now();
    let out = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run dq {:?}: {e}", args));
    let us = t0.elapsed().as_micros();
    assert!(
        out.status.success(),
        "dq {:?} failed (status={}):\nstdout: {}\nstderr: {}",
        args,
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (us, String::from_utf8_lossy(&out.stdout).into_owned())
}

fn create_realistic_workspace(root: &Path, num_packages: usize, files_per_pkg: usize) -> usize {
    let mut created = 0usize;
    let body_rs = "pub fn compute_merkle_hash(input: &[u8]) -> u64 {\n    let mut h = 0xcbf29ce484222325u64;\n    for &b in input { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }\n    h\n}\n// NEEDLE_UNIQUE_GREP_TARGET_42\n";
    let body_ts = "export interface SyncFrame { tag: number; payloadLen: number; checksum: string; }\nexport function encodeFrame(f: SyncFrame): string { return JSON.stringify(f); }\n";
    let body_json = "{\"service\":\"lightflow\",\"version\":\"0.2.6\",\"features\":[\"merkle\",\"zstd\",\"fastcdc\",\"reflink\"]}\n";

    for p in 0..num_packages {
        let pkg_dir = root.join(format!("crates/pkg_{p:02}/src"));
        let test_dir = root.join(format!("crates/pkg_{p:02}/tests"));
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(&test_dir).unwrap();
        for f in 0..files_per_pkg {
            let (dir, ext, content) = match f % 4 {
                0 => (&pkg_dir, "rs", body_rs),
                1 => (&pkg_dir, "ts", body_ts),
                2 => (&test_dir, "json", body_json),
                _ => (&test_dir, "md", "# Module Notes\n\nBenchmark documentation fixture.\n"),
            };
            let path = dir.join(format!("mod_{p:02}_{f:03}.{ext}"));
            let mut full = String::with_capacity(content.len() + 64);
            full.push_str(content);
            if p == 7 && f == 12 {
                full.push_str("// RARE_GREP_NEEDLE_ALPHA_999\n");
            }
            fs::write(path, full).unwrap();
            created += 1;
        }
    }

    // Add a few realistic binary/asset files (2 MiB total)
    let assets = root.join("assets");
    fs::create_dir_all(&assets).unwrap();
    let mut rng: u64 = 0x517cc1b727220a95;
    let mut blob = vec![0u8; 2 * 1024 * 1024];
    for b in &mut blob {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    fs::write(assets.join("weights.bin"), &blob).unwrap();
    created += 1;

    // Initialize real Git repo + commit so `scan --git` and `git-status` run on real `.git/index`
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status();
    if git_init.is_ok_and(|s| s.success()) {
        let _ = Command::new("git")
            .args(["config", "user.email", "bench@example.com"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["config", "user.name", "Bench"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["add", "."])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(root)
            .status();
        // Make 5 modified files + 3 untracked files for realistic git-status
        for i in 0..5 {
            let p = root.join(format!("crates/pkg_{i:02}/src/mod_{i:02}_000.rs"));
            let mut s = fs::read_to_string(&p).unwrap();
            s.push_str("// dirty edit\n");
            fs::write(&p, s).unwrap();
        }
        for i in 0..3 {
            fs::write(root.join(format!("untracked_{i}.txt")), b"new untracked\n").unwrap();
        }
    }

    created
}

struct ChanWriter(SyncSender<Vec<u8>>);
impl Write for ChanWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChanReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}
impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn run_sync_loopback(local: &Path, remote: &Path, state: &mut PairState) -> SyncStats {
    let (c2s_tx, c2s_rx) = mpsc::sync_channel::<Vec<u8>>(64);
    let (s2c_tx, s2c_rx) = mpsc::sync_channel::<Vec<u8>>(64);
    let remote_buf = remote.to_path_buf();
    let handle = thread::spawn(move || {
        let r = ChanReader {
            rx: c2s_rx,
            buf: Vec::new(),
            pos: 0,
        };
        let w = ChanWriter(s2c_tx);
        run_agent_io(&remote_buf, r, w).unwrap();
    });

    let rx_bytes = Arc::new(AtomicU64::new(0));
    let tx_bytes = Arc::new(AtomicU64::new(0));
    let mut reader = CountingReader::new(
        ChanReader {
            rx: s2c_rx,
            buf: Vec::new(),
            pos: 0,
        },
        Arc::clone(&rx_bytes),
    );
    let mut writer = CountingWriter::new(ChanWriter(c2s_tx), Arc::clone(&tx_bytes));

    let opts = SyncOptions {
        local_root: local.to_path_buf(),
        remote_spec: format!("loopback:{}", remote.display()),
        direction: SyncDirection::Bidirectional,
        allow_delete: true,
        dry_run: false,
        ignore_patterns: vec![".git/".into()],
        include_ds_store: false,
        zstd_level: 1,
        streams: 1,
        threads: 8,
        verbose: false,
    };

    let stats = sync_session_pass(
        &opts,
        &mut reader,
        &mut writer,
        &rx_bytes,
        &tx_bytes,
        state,
        true,
    )
    .unwrap();
    let _ = dq::sync::protocol::write_msg(
        &mut writer,
        &dq::sync::protocol::RpcMessage::Shutdown,
        1,
    );
    drop(writer);
    drop(reader);
    handle.join().unwrap();
    stats
}

#[test]
fn e2e_profile_all_commands() {
    let bin = dq_bin();
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();

    // 40 packages x 200 files = 8,001 realistic files + real Git repo
    let n_files = create_realistic_workspace(&ws, 40, 200);
    let ws_s = ws.to_string_lossy().into_owned();
    let idx = tmp.path().join("ws.dqi");
    let idx_s = idx.to_string_lossy().into_owned();
    let git_idx = tmp.path().join("ws-git.dqi");
    let git_idx_s = git_idx.to_string_lossy().into_owned();

    let mut timings: Vec<(&str, u128, String)> = Vec::new();

    // 1. scan
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "scan", &ws_s, "--no-watch", "--standalone"]);
    timings.push(("scan (8k files)", us, format!("{:.0} files/s", n_files as f64 / (us as f64 / 1e6))));

    // 2. scan --git
    let (us, _) = run_cmd(&bin, &["-i", &git_idx_s, "scan", &ws_s, "--git", "--no-watch", "--standalone"]);
    timings.push(("scan --git", us, String::new()));

    // 3. top (flat) & top -r (recursive)
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "top", "-n", "20"]);
    timings.push(("top", us, String::new()));
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "top", "-r", "-n", "20"]);
    timings.push(("top -r", us, String::new()));

    // 4. tree, stat, ls
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "tree", "--depth", "2"]);
    timings.push(("tree --depth 2", us, String::new()));
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "stat", &ws.join("crates/pkg_00").to_string_lossy()]);
    timings.push(("stat", us, String::new()));
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "ls", &ws.join("crates/pkg_00/src").to_string_lossy()]);
    timings.push(("ls", us, String::new()));

    // 5. find & fuzzy
    let (us, out) = run_cmd(&bin, &["-i", &idx_s, "find", "mod_07_", "-n", "20"]);
    assert!(out.contains("mod_07_012.rs"));
    timings.push(("find", us, String::new()));

    let (us, out) = run_cmd(&bin, &["-i", &idx_s, "fuzzy", "mod07012", "-n", "10"]);
    assert!(out.contains("mod_07_012"));
    timings.push(("fuzzy", us, String::new()));

    // 6. recent, stale, reclaim
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "recent", "--since", "1h", "-n", "20"]);
    timings.push(("recent", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "stale", "--days", "0", "--min-size", "1K", "-n", "20"]);
    timings.push(("stale", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "reclaim", &ws.join("crates/pkg_00").to_string_lossy()]);
    timings.push(("reclaim", us, String::new()));

    // 7. git-status
    let (us, out) = run_cmd(&bin, &["git-status", &ws_s, "--json"]);
    assert!(out.contains("untracked_0.txt") || out.contains("mod_00_000.rs"));
    timings.push(("git-status", us, String::new()));

    // 8. grep-index & grep
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "grep-index"]);
    timings.push(("grep-index", us, String::new()));

    let (us, out) = run_cmd(&bin, &["-i", &idx_s, "grep", "RARE_GREP_NEEDLE_ALPHA_999"]);
    assert!(out.contains("mod_07_012.rs"));
    timings.push(("grep (rare hit)", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "grep", "NEEDLE_UNIQUE_GREP_TARGET_42", "-n", "25"]);
    timings.push(("grep (common hit)", us, String::new()));

    // 9. update, diff, compact, info, indexes
    fs::write(ws.join("crates/pkg_00/src/added_live.rs"), b"pub fn live() {}\n").unwrap();
    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "update", &ws_s]);
    timings.push(("update (incremental)", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "compact"]);
    timings.push(("compact", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "diff"]);
    timings.push(("diff", us, String::new()));

    let (us, _) = run_cmd(&bin, &["-i", &idx_s, "info"]);
    timings.push(("info", us, String::new()));

    let (us, _) = run_cmd(&bin, &["indexes"]);
    timings.push(("indexes", us, String::new()));

    // 10. dq sync (all 5 phases on the 8,000-file realistic workspace!)
    let remote = TempDir::new().unwrap();
    let mut sync_state = PairState::empty(
        format!("prof-{}", std::process::id()),
        ws.to_string_lossy().into_owned(),
        format!("loopback:{}", remote.path().display()),
    );

    let t0 = Instant::now();
    let s_init = run_sync_loopback(&ws, remote.path(), &mut sync_state);
    timings.push((
        "sync: initial (8k files + 2M bin)",
        t0.elapsed().as_micros(),
        format!("wire {} ({:.1}x)", dq::format::format_bytes(s_init.total_wire_bytes()), s_init.savings_factor()),
    ));

    let t0 = Instant::now();
    let s_noop = run_sync_loopback(&ws, remote.path(), &mut sync_state);
    timings.push((
        "sync: Merkle no-op (8k files)",
        t0.elapsed().as_micros(),
        format!("wire {}", dq::format::format_bytes(s_noop.total_wire_bytes())),
    ));

    // Edit 1 small file
    let edit_p = ws.join("crates/pkg_05/src/mod_05_000.rs");
    fs::write(&edit_p, b"// edited single file\n").unwrap();
    let future_ns = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 10)
        * 1_000_000_000;
    dq::sync::chunker::set_mode_and_mtime(&edit_p, 0o644, future_ns).unwrap();
    let t0 = Instant::now();
    let s_1file = run_sync_loopback(&ws, remote.path(), &mut sync_state);
    assert_eq!(s_1file.pushed_files, 1);
    timings.push((
        "sync: 1-file edit (8k tree)",
        t0.elapsed().as_micros(),
        format!("wire {}", dq::format::format_bytes(s_1file.total_wire_bytes())),
    ));

    // Prepend 40 bytes to 2 MiB weights.bin -> FastCDC delta
    let bin_p = ws.join("assets/weights.bin");
    let orig = fs::read(&bin_p).unwrap();
    let mut shifted = Vec::with_capacity(orig.len() + 40);
    shifted.extend_from_slice(&[0xCC; 40]);
    shifted.extend_from_slice(&orig);
    fs::write(&bin_p, &shifted).unwrap();
    dq::sync::chunker::set_mode_and_mtime(&bin_p, 0o644, future_ns + 5_000_000_000).unwrap();
    let t0 = Instant::now();
    let s_delta = run_sync_loopback(&ws, remote.path(), &mut sync_state);
    assert_eq!(s_delta.pushed_files, 1);
    timings.push((
        "sync: 2M FastCDC shifted delta",
        t0.elapsed().as_micros(),
        format!("wire {} ({:.1}x)", dq::format::format_bytes(s_delta.total_wire_bytes()), s_delta.savings_factor()),
    ));

    // Rename 2 MiB weights.bin -> APFS reflink
    fs::rename(&bin_p, ws.join("assets/weights_v2.bin")).unwrap();
    let t0 = Instant::now();
    let s_rename = run_sync_loopback(&ws, remote.path(), &mut sync_state);
    assert_eq!(s_rename.reflinked_files, 1);
    timings.push((
        "sync: 2M rename (reflink)",
        t0.elapsed().as_micros(),
        format!("wire {} ({:.1}x)", dq::format::format_bytes(s_rename.total_wire_bytes()), s_rename.savings_factor()),
    ));

    if let Ok(p) = PairState::path_for(&sync_state.pair_id) {
        let _ = fs::remove_file(p);
    }

    println!("\n==================== DQ E2E PROFILE ({n_files} files) ====================");
    println!("{:<36} {:>12}  {}", "COMMAND", "TIME", "NOTES");
    println!("{}", "-".repeat(76));
    for (name, us, note) in &timings {
        let t_str = if *us >= 1_000_000 {
            format!("{:.2} s", *us as f64 / 1e6)
        } else if *us >= 1_000 {
            format!("{:.2} ms", *us as f64 / 1e3)
        } else {
            format!("{us} µs")
        };
        println!("{:<36} {:>12}  {}", name, t_str, note);
    }
    println!("============================================================================\n");
}
