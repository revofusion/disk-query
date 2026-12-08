//! Compact Zstd-compressed 3-way baseline state store and safe bidirectional reconciler.
//!
//! Tracks the last agreed state between `(local_root, remote_spec)` so `dq sync` can
//! distinguish local edits, remote edits, deletions, renames, and true conflicts
//! (preserving both copies on conflict — never silently clobbering data).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::platform::home_dir;
use crate::sync::chunker::temp_path_for;
use crate::sync::tree::{EntryKind, SyncEntry};

pub const STATE_VERSION: u32 = 1;
const STATE_BIN_MAGIC: &[u8; 8] = b"DQST1\0\0\0";

fn write_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn read_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    let slice = buf.get(*off..*off + 4)?;
    *off += 4;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_u64(buf: &[u8], off: &mut usize) -> Option<u64> {
    let slice = buf.get(*off..*off + 8)?;
    *off += 8;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn read_i64(buf: &[u8], off: &mut usize) -> Option<i64> {
    let slice = buf.get(*off..*off + 8)?;
    *off += 8;
    Some(i64::from_le_bytes(slice.try_into().ok()?))
}

fn read_str(buf: &[u8], off: &mut usize) -> Option<String> {
    let len = read_u32(buf, off)? as usize;
    let slice = buf.get(*off..*off + len)?;
    *off += len;
    std::str::from_utf8(slice).ok().map(String::from)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    Bidirectional,
    PushOnly,
    PullOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    /// Optional 256-bit BLAKE3 content hash (all zeros if not yet hashed).
    pub content_hash: [u8; 32],
    pub symlink_target: Option<String>,
}

impl From<&SyncEntry> for BaselineEntry {
    fn from(e: &SyncEntry) -> Self {
        Self {
            kind: e.kind,
            size: e.size,
            mtime_ns: e.mtime_ns,
            mode: e.mode,
            content_hash: [0u8; 32],
            symlink_target: e.symlink_target.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairState {
    pub version: u32,
    pub pair_id: String,
    pub local_root: String,
    pub remote_spec: String,
    pub local_fsevent_id: u64,
    pub remote_fsevent_id: u64,
    pub last_sync_unix: u64,
    pub entries: BTreeMap<String, BaselineEntry>,
}

impl PairState {
    pub fn empty(pair_id: String, local_root: String, remote_spec: String) -> Self {
        Self {
            version: STATE_VERSION,
            pair_id,
            local_root,
            remote_spec,
            local_fsevent_id: 0,
            remote_fsevent_id: 0,
            last_sync_unix: 0,
            entries: BTreeMap::new(),
        }
    }

    pub fn state_dir() -> io::Result<PathBuf> {
        let home = home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "home directory not found"))?;
        Ok(home.join(".local").join("share").join("dq").join("sync"))
    }

    pub fn pair_id_for(local_root: &Path, remote_spec: &str) -> String {
        let mut h = blake3::Hasher::new();
        h.update(local_root.to_string_lossy().as_bytes());
        h.update(b"\0");
        h.update(remote_spec.as_bytes());
        let hex = h.finalize().to_hex();
        hex[..16].to_string()
    }

    pub fn path_for(pair_id: &str) -> io::Result<PathBuf> {
        Ok(Self::state_dir()?.join(format!("{pair_id}.state.zst")))
    }

    /// Load persisted state from disk (fast compact binary `DQST1` with automatic JSON
    /// fallback for backwards compatibility), or return an empty baseline on first sync.
    pub fn load_or_empty(local_root: &Path, remote_spec: &str) -> Self {
        let pair_id = Self::pair_id_for(local_root, remote_spec);
        let fallback = Self::empty(
            pair_id.clone(),
            local_root.to_string_lossy().into_owned(),
            remote_spec.to_string(),
        );
        let Ok(path) = Self::path_for(&pair_id) else {
            return fallback;
        };
        let Ok(f) = File::open(&path) else {
            return fallback;
        };
        let Ok(mut dec) = zstd::stream::Decoder::new(f) else {
            return fallback;
        };
        let mut buf = Vec::new();
        if dec.read_to_end(&mut buf).is_err() {
            return fallback;
        }
        if buf.starts_with(STATE_BIN_MAGIC) {
            Self::decode_binary(&buf)
                .filter(|s| s.version == STATE_VERSION)
                .unwrap_or(fallback)
        } else {
            serde_json::from_slice::<Self>(&buf)
                .ok()
                .filter(|s| s.version == STATE_VERSION)
                .unwrap_or(fallback)
        }
    }

    fn encode_binary(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.entries.len() * 88);
        out.extend_from_slice(STATE_BIN_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        write_str(&mut out, &self.pair_id);
        write_str(&mut out, &self.local_root);
        write_str(&mut out, &self.remote_spec);
        out.extend_from_slice(&self.local_fsevent_id.to_le_bytes());
        out.extend_from_slice(&self.remote_fsevent_id.to_le_bytes());
        out.extend_from_slice(&self.last_sync_unix.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (k, e) in &self.entries {
            write_str(&mut out, k);
            let kind_b = match e.kind {
                EntryKind::File => 0u8,
                EntryKind::Dir => 1u8,
                EntryKind::Symlink => 2u8,
            };
            let has_hash = e.content_hash != [0u8; 32];
            let has_link = e.symlink_target.is_some();
            let flags = kind_b | (u8::from(has_hash) << 2) | (u8::from(has_link) << 3);
            out.push(flags);
            out.extend_from_slice(&e.size.to_le_bytes());
            out.extend_from_slice(&e.mtime_ns.to_le_bytes());
            out.extend_from_slice(&e.mode.to_le_bytes());
            if has_hash {
                out.extend_from_slice(&e.content_hash);
            }
            if let Some(ref tgt) = e.symlink_target {
                write_str(&mut out, tgt);
            }
        }
        out
    }

    fn decode_binary(buf: &[u8]) -> Option<Self> {
        if !buf.starts_with(STATE_BIN_MAGIC) {
            return None;
        }
        let mut off = STATE_BIN_MAGIC.len();
        let version = read_u32(buf, &mut off)?;
        let pair_id = read_str(buf, &mut off)?;
        let local_root = read_str(buf, &mut off)?;
        let remote_spec = read_str(buf, &mut off)?;
        let local_fsevent_id = read_u64(buf, &mut off)?;
        let remote_fsevent_id = read_u64(buf, &mut off)?;
        let last_sync_unix = read_u64(buf, &mut off)?;
        let count = read_u32(buf, &mut off)? as usize;
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let k = read_str(buf, &mut off)?;
            let flags = *buf.get(off)?;
            off += 1;
            let kind = match flags & 0x3 {
                0 => EntryKind::File,
                1 => EntryKind::Dir,
                2 => EntryKind::Symlink,
                _ => return None,
            };
            let has_hash = (flags & 0x4) != 0;
            let has_link = (flags & 0x8) != 0;
            let size = read_u64(buf, &mut off)?;
            let mtime_ns = read_i64(buf, &mut off)?;
            let mode = read_u32(buf, &mut off)?;
            let mut content_hash = [0u8; 32];
            if has_hash {
                let h = buf.get(off..off + 32)?;
                content_hash.copy_from_slice(h);
                off += 32;
            }
            let symlink_target = if has_link {
                Some(read_str(buf, &mut off)?)
            } else {
                None
            };
            entries.insert(
                k,
                BaselineEntry {
                    kind,
                    size,
                    mtime_ns,
                    mode,
                    content_hash,
                    symlink_target,
                },
            );
        }
        Some(Self {
            version,
            pair_id,
            local_root,
            remote_spec,
            local_fsevent_id,
            remote_fsevent_id,
            last_sync_unix,
            entries,
        })
    }

    /// Atomically persist baseline state as Zstd-compressed compact binary (`DQST1`).
    pub fn save(&mut self) -> io::Result<()> {
        let dir = Self::state_dir()?;
        fs::create_dir_all(&dir)?;
        self.last_sync_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dest = Self::path_for(&self.pair_id)?;
        let tmp = temp_path_for(&dest);
        let bytes = self.encode_binary();
        let res = (|| -> io::Result<()> {
            let f = File::create(&tmp)?;
            let mut enc = zstd::stream::Encoder::new(f, 1)?;
            enc.write_all(&bytes)?;
            let mut f = enc.finish()?;
            f.flush()?;
            drop(f);
            fs::rename(&tmp, &dest)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }
}

/// Action decided by 3-way reconciliation for a single relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    /// Push local entry (file, dir, or symlink) to remote.
    Push(SyncEntry),
    /// Pull remote entry (file, dir, or symlink) to local.
    Pull(SyncEntry),
    /// Delete entry on remote (deleted locally since baseline).
    DeleteRemote { rel_path: String, kind: EntryKind },
    /// Delete entry on local (deleted remotely since baseline).
    DeleteLocal { rel_path: String, kind: EntryKind },
    /// Both sides modified the same file with different metadata; needs BLAKE3 check.
    /// If content hashes match, metadata simply converges; if different, keep newer
    /// at canonical path and write older copy to a `.sync-conflict-*` sibling file.
    ResolveConflict {
        local: SyncEntry,
        remote: SyncEntry,
    },
}

#[derive(Debug, Default)]
pub struct SyncPlan {
    pub actions: Vec<SyncAction>,
    pub skipped_unchanged: u64,
}

#[inline]
fn mtime_sec(ns: i64) -> i64 {
    ns.div_euclid(1_000_000_000)
}

/// True if two entries represent the same file/dir/symlink metadata (1-second mtime tolerance
/// for cross-FS APFS/ext4/NTFS compatibility).
pub fn entries_meta_equal(a: &SyncEntry, b: &SyncEntry) -> bool {
    if a.kind != b.kind {
        return false;
    }
    match a.kind {
        EntryKind::Dir => true,
        EntryKind::Symlink => a.symlink_target == b.symlink_target,
        EntryKind::File => {
            a.size == b.size
                && (mtime_sec(a.mtime_ns) - mtime_sec(b.mtime_ns)).abs() <= 1
                && (a.mode & 0o111) == (b.mode & 0o111)
        }
    }
}

fn entry_matches_base(e: &SyncEntry, b: &BaselineEntry) -> bool {
    if e.kind != b.kind {
        return false;
    }
    match e.kind {
        EntryKind::Dir => true,
        EntryKind::Symlink => e.symlink_target == b.symlink_target,
        EntryKind::File => {
            e.size == b.size
                && (mtime_sec(e.mtime_ns) - mtime_sec(b.mtime_ns)).abs() <= 1
                && (e.mode & 0o111) == (b.mode & 0o111)
        }
    }
}

/// Generate a Syncthing-compatible conflict filename so no user edits are ever lost.
pub fn conflict_rel_path(rel_path: &str, host: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_host: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .take(24)
        .collect();
    let (dir, fname) = match rel_path.rfind('/') {
        Some(i) => (&rel_path[..=i], &rel_path[i + 1..]),
        None => ("", rel_path),
    };
    let (stem, ext) = match fname.rfind('.') {
        Some(i) if i > 0 => (&fname[..i], &fname[i..]),
        _ => (fname, ""),
    };
    format!("{dir}{stem}.sync-conflict-{now}-{safe_host}{ext}")
}

/// 3-way reconciliation over the set of diverged entries (`local_subset`, `remote_subset`)
/// against `base`.
pub fn reconcile(
    base: &BTreeMap<String, BaselineEntry>,
    local_entries: &BTreeMap<String, SyncEntry>,
    remote_entries: &BTreeMap<String, SyncEntry>,
    direction: SyncDirection,
    allow_delete: bool,
) -> SyncPlan {
    let mut plan = SyncPlan::default();
    let mut all_paths: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for k in local_entries.keys() {
        all_paths.insert(k.as_str());
    }
    for k in remote_entries.keys() {
        all_paths.insert(k.as_str());
    }
    // Only consider baseline deletions for paths inside the checked scope if caller passed
    // the matching subset of `base`, or full maps.
    for k in base.keys() {
        all_paths.insert(k.as_str());
    }

    for path in all_paths {
        let l = local_entries.get(path);
        let r = remote_entries.get(path);
        let b = base.get(path);

        match (l, r) {
            (Some(le), Some(re)) => {
                if entries_meta_equal(le, re) {
                    plan.skipped_unchanged += 1;
                    continue;
                }
                match direction {
                    SyncDirection::PushOnly => {
                        plan.actions.push(SyncAction::Push(le.clone()));
                    }
                    SyncDirection::PullOnly => {
                        plan.actions.push(SyncAction::Pull(re.clone()));
                    }
                    SyncDirection::Bidirectional => {
                        let l_same = b.is_some_and(|be| entry_matches_base(le, be));
                        let r_same = b.is_some_and(|be| entry_matches_base(re, be));
                        if l_same && !r_same {
                            plan.actions.push(SyncAction::Pull(re.clone()));
                        } else if r_same && !l_same {
                            plan.actions.push(SyncAction::Push(le.clone()));
                        } else if le.kind == EntryKind::File && re.kind == EntryKind::File {
                            plan.actions.push(SyncAction::ResolveConflict {
                                local: le.clone(),
                                remote: re.clone(),
                            });
                        } else if le.mtime_ns >= re.mtime_ns {
                            plan.actions.push(SyncAction::Push(le.clone()));
                        } else {
                            plan.actions.push(SyncAction::Pull(re.clone()));
                        }
                    }
                }
            }
            (Some(le), None) => match direction {
                SyncDirection::PushOnly => {
                    plan.actions.push(SyncAction::Push(le.clone()));
                }
                SyncDirection::PullOnly => {
                    if allow_delete {
                        plan.actions.push(SyncAction::DeleteLocal {
                            rel_path: le.rel_path.clone(),
                            kind: le.kind,
                        });
                    }
                }
                SyncDirection::Bidirectional => {
                    if allow_delete && b.is_some_and(|be| entry_matches_base(le, be)) {
                        // Existed in baseline and unchanged locally -> deleted on remote.
                        plan.actions.push(SyncAction::DeleteLocal {
                            rel_path: le.rel_path.clone(),
                            kind: le.kind,
                        });
                    } else {
                        // New locally (or edited locally after remote delete -> resurrect!).
                        plan.actions.push(SyncAction::Push(le.clone()));
                    }
                }
            },
            (None, Some(re)) => match direction {
                SyncDirection::PullOnly => {
                    plan.actions.push(SyncAction::Pull(re.clone()));
                }
                SyncDirection::PushOnly => {
                    if allow_delete {
                        plan.actions.push(SyncAction::DeleteRemote {
                            rel_path: re.rel_path.clone(),
                            kind: re.kind,
                        });
                    }
                }
                SyncDirection::Bidirectional => {
                    if allow_delete && b.is_some_and(|be| entry_matches_base(re, be)) {
                        // Existed in baseline and unchanged remotely -> deleted locally.
                        plan.actions.push(SyncAction::DeleteRemote {
                            rel_path: re.rel_path.clone(),
                            kind: re.kind,
                        });
                    } else {
                        // New remotely (or edited remotely after local delete -> resurrect!).
                        plan.actions.push(SyncAction::Pull(re.clone()));
                    }
                }
            },
            (None, None) => {
                // Deleted on both sides; baseline will drop it on next save.
            }
        }
    }

    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64, sec: i64) -> SyncEntry {
        SyncEntry {
            rel_path: path.into(),
            kind: EntryKind::File,
            size,
            mtime_ns: sec * 1_000_000_000,
            mode: 0o644,
            symlink_target: None,
        }
    }

    #[test]
    fn three_way_reconcile_handles_edits_deletes_and_conflicts() {
        let mut base = BTreeMap::new();
        let f_unchanged = file("same.txt", 10, 100);
        let f_del_local = file("del_local.txt", 20, 100);
        let f_del_remote = file("del_remote.txt", 30, 100);
        let f_conflict = file("both.txt", 40, 100);
        for f in [&f_unchanged, &f_del_local, &f_del_remote, &f_conflict] {
            base.insert(f.rel_path.clone(), BaselineEntry::from(f));
        }

        let mut local = BTreeMap::new();
        local.insert("same.txt".into(), f_unchanged.clone());
        local.insert("del_remote.txt".into(), f_del_remote.clone());
        local.insert("both.txt".into(), file("both.txt", 45, 200));
        local.insert("new_local.txt".into(), file("new_local.txt", 5, 150));

        let mut remote = BTreeMap::new();
        remote.insert("same.txt".into(), f_unchanged);
        remote.insert("del_local.txt".into(), f_del_local);
        remote.insert("both.txt".into(), file("both.txt", 50, 210));
        remote.insert("new_remote.txt".into(), file("new_remote.txt", 7, 160));

        let plan = reconcile(&base, &local, &remote, SyncDirection::Bidirectional, true);
        assert_eq!(plan.skipped_unchanged, 1);
        assert!(plan.actions.iter().any(|a| matches!(a, SyncAction::Push(e) if e.rel_path == "new_local.txt")));
        assert!(plan.actions.iter().any(|a| matches!(a, SyncAction::Pull(e) if e.rel_path == "new_remote.txt")));
        assert!(plan.actions.iter().any(|a| matches!(a, SyncAction::DeleteRemote { rel_path, .. } if rel_path == "del_local.txt")));
        assert!(plan.actions.iter().any(|a| matches!(a, SyncAction::DeleteLocal { rel_path, .. } if rel_path == "del_remote.txt")));
        assert!(plan.actions.iter().any(|a| matches!(a, SyncAction::ResolveConflict { local, .. } if local.rel_path == "both.txt")));
    }
}
