//! Instant folder/file sizes backed by `dq top --json` (local or over SSH), plus
//! incremental notification of existing `dq` indexes (`_apply-events`) — NEVER creates
//! a new standalone index or runs `dq scan`.
//!
//! Exact `dq top --json -n 500 <dir>` output schema:
//! ```json
//! {
//!   "query_us": 7499,
//!   "items": [
//!     {
//!       "path": "/abs/path/to/child",
//!       "is_dir": true,
//!       "alloc_bytes": 3361927168,
//!       "apparent_bytes": 3325790387,
//!       "files": 22840,
//!       "share_pct": 68.51
//!     }
//!   ]
//! }
//! ```

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Deserialize)]
struct DqTopOutput {
    #[serde(default)]
    items: Vec<DqTopItem>,
}

#[derive(Deserialize)]
struct DqTopItem {
    path: String,
    #[serde(default)]
    alloc_bytes: u64,
    #[serde(default)]
    apparent_bytes: u64,
}

/// Locate a local `dq` binary: prefer the current executable if it is `dq`, else
/// `dq` on `PATH` or common user install locations (`~/.local/bin/dq`, `~/.cargo/bin/dq`).
pub(crate) fn local_dq_bin() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(stem) = exe.file_stem().and_then(|s| s.to_str())
        && stem.eq_ignore_ascii_case("dq")
    {
        return Some(exe);
    }
    if let Some(found) = find_on_path("dq") {
        return Some(found);
    }
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let home = PathBuf::from(home);
        for rel in [".local/bin/dq", ".cargo/bin/dq"] {
            let candidate = home.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{bin}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// Shell snippet that resolves `dq` on a remote host (prints path or returns 127).
pub(crate) const REMOTE_FIND_DQ: &str = "DQ=$(command -v dq 2>/dev/null \
    || ([ -x \"$HOME/.local/bin/dq\" ] && echo \"$HOME/.local/bin/dq\") \
    || ([ -x \"$HOME/.cargo/bin/dq\" ] && echo \"$HOME/.cargo/bin/dq\")); \
    [ -n \"$DQ\" ] || exit 127";

/// Parse `dq top --json` stdout into `path -> alloc_bytes` (falling back to
/// `apparent_bytes` when `alloc_bytes == 0`).
pub(crate) fn parse_dq_top_json(stdout: &str) -> HashMap<PathBuf, u64> {
    let Ok(parsed) = serde_json::from_str::<DqTopOutput>(stdout) else {
        return HashMap::new();
    };
    let mut map = HashMap::with_capacity(parsed.items.len());
    for item in parsed.items {
        if item.path.is_empty() {
            continue;
        }
        let bytes = if item.alloc_bytes > 0 { item.alloc_bytes } else { item.apparent_bytes };
        map.insert(PathBuf::from(item.path), bytes);
    }
    map
}

/// Query child sizes for `dir` via `dq top --json -n 500 <dir>` (locally when `host` is
/// `None`, or over multiplexed SSH via `core::remote::ssh_base_args` when `host` is `Some`).
/// Uses ONLY existing `dq` indexes — never runs `dq scan` or creates a new index.
/// Returns `path -> alloc_bytes` (falling back to `apparent_bytes` if `alloc_bytes == 0`);
/// returns an empty map on any error or when `dq` / index is unavailable.
pub fn query_dir_sizes(host: Option<&str>, dir: &Path) -> HashMap<PathBuf, u64> {
    match host {
        None => query_local(dir),
        Some(h) => query_remote(h, dir),
    }
}

fn query_local(dir: &Path) -> HashMap<PathBuf, u64> {
    let Some(dq) = local_dq_bin() else {
        return HashMap::new();
    };
    let Ok(out) = Command::new(dq)
        .args(["top", "--json", "-n", "500"])
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    let Ok(stdout) = String::from_utf8(out.stdout) else {
        return HashMap::new();
    };
    parse_dq_top_json(&stdout)
}

fn query_remote(host: &str, dir: &Path) -> HashMap<PathBuf, u64> {
    let qdir = crate::core::remote::sh_path_public(dir);
    let cmd = format!("{REMOTE_FIND_DQ}; \"$DQ\" top --json -n 500 {qdir}");
    let mut args = crate::core::remote::ssh_base_args(host);
    args.push(cmd);
    let Ok(out) = Command::new(crate::core::remote::ssh_bin_public())
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    let Ok(stdout) = String::from_utf8(out.stdout) else {
        return HashMap::new();
    };
    parse_dq_top_json(&stdout)
}

/// Incrementally notify an *already-existing* `dq` index that `target_dir` changed
/// (e.g. after save, create, rename, delete, copy, or move).
///
/// Uses `dq stat` to verify a covering `.dqi` index already exists, then runs
/// `dq _apply-events --background` with `cwd = target_dir` and `D<target_dir>\0` on stdin
/// (surgical single-dir diff, never triggering a full root rescan or resetting `last_event_id`).
/// NEVER runs `dq scan` or creates a new standalone index. Best-effort: silently ignores errors.
pub fn notify_dq_index(host: Option<&str>, target_dir: &Path) {
    match host {
        None => notify_local(target_dir),
        Some(h) => notify_remote(h, target_dir),
    }
}

fn notify_local(target_dir: &Path) {
    let Some(dq) = local_dq_bin() else {
        return;
    };
    let dir = if target_dir.is_dir() {
        target_dir.to_path_buf()
    } else {
        match target_dir.parent() {
            Some(p) if p.is_dir() => p.to_path_buf(),
            _ => return,
        }
    };
    let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);

    // 1. Verify an existing covering `.dqi` index contains this directory (never creates one).
    let covered = Command::new(&dq)
        .args(["stat", "--json"])
        .arg(&canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !covered {
        return;
    }

    // 2. Apply incremental subtree delta to that exact existing index (`cwd = canonical`).
    let mut child = match Command::new(&dq)
        .args(["_apply-events", "--background"])
        .current_dir(&canonical)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = Vec::with_capacity(canonical.as_os_str().len() + 2);
        payload.push(b'D');
        payload.extend_from_slice(canonical.to_string_lossy().as_bytes());
        payload.push(0);
        let _ = stdin.write_all(&payload);
    }
    let _ = child.wait();
}

fn notify_remote(host: &str, target_dir: &Path) {
    let qdir = crate::core::remote::sh_path_public(target_dir);
    // Single SSH call: verify covering index via `dq stat`, then apply incremental single-dir event.
    let cmd = format!(
        "{REMOTE_FIND_DQ}; \
         d={qdir}; [ -d \"$d\" ] || d=$(dirname \"$d\"); \
         cd \"$d\" 2>/dev/null || exit 0; \
         abs=$(pwd -P); \
         \"$DQ\" stat --json \"$abs\" >/dev/null 2>&1 || exit 0; \
         printf 'D%s\\0' \"$abs\" | \"$DQ\" _apply-events --background >/dev/null 2>&1 || true"
    );
    let mut args = crate::core::remote::ssh_base_args(host);
    args.push(cmd);
    let _ = Command::new(crate::core::remote::ssh_bin_public())
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Format a byte count into a compact, fixed-feel human string for the file tree:
/// e.g. `0B`, `512B`, `4K`, `820M`, `14.2G`, `1.2T` (omitting trailing `.0`).
pub fn format_bytes_compact(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    // Avoid displaying "1000K" or "1024K" after rounding.
    if val >= 999.5 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    let unit = UNITS[idx];
    if val >= 100.0 {
        format!("{val:.0}{unit}")
    } else {
        let tenths = (val * 10.0).round() as u64;
        if tenths % 10 == 0 {
            format!("{}{unit}", tenths / 10)
        } else {
            format!("{}.{}{unit}", tenths / 10, tenths % 10)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_byte_formatting() {
        assert_eq!(format_bytes_compact(0), "0B");
        assert_eq!(format_bytes_compact(512), "512B");
        assert_eq!(format_bytes_compact(1023), "1023B");
        assert_eq!(format_bytes_compact(1024), "1K");
        assert_eq!(format_bytes_compact(4096), "4K");
        assert_eq!(format_bytes_compact(820 * 1024 * 1024), "820M");
        assert_eq!(
            format_bytes_compact((14.2 * 1024.0 * 1024.0 * 1024.0) as u64),
            "14.2G"
        );
        assert_eq!(
            format_bytes_compact((1.2 * 1024.0 * 1024.0 * 1024.0 * 1024.0) as u64),
            "1.2T"
        );
    }

    #[test]
    fn parses_dq_top_json_with_apparent_fallback() {
        let json = r#"{
            "query_us": 7499,
            "items": [
                {"path": "/a/b", "is_dir": true, "alloc_bytes": 3361927168, "apparent_bytes": 3325790387, "files": 22840, "share_pct": 68.51},
                {"path": "/a/c", "is_dir": false, "alloc_bytes": 0, "apparent_bytes": 4096, "files": 1, "share_pct": 0.01}
            ]
        }"#;
        let map = parse_dq_top_json(json);
        assert_eq!(map.get(Path::new("/a/b")), Some(&3361927168));
        assert_eq!(map.get(Path::new("/a/c")), Some(&4096));
        assert!(parse_dq_top_json("not json").is_empty());
    }
}
