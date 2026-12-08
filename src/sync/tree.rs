//! Parallel directory scanner, `.dqsyncignore`/`.stignore` matcher, and
//! bottom-up BLAKE3 Merkle directory tree for O(changed subtrees) 1-RTT diffing.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;

use crossbeam_deque::{Injector, Steal, Worker};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

#[cfg(not(target_os = "macos"))]
use crate::sync::chunker::{metadata_mode, metadata_mtime_ns};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

/// Normalized relative entry metadata (always forward-slash separated `rel_path`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEntry {
    pub rel_path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    pub symlink_target: Option<String>,
}

/// One node of the bottom-up directory Merkle tree.
/// Comparing `hash` skips an entire unchanged subtree of 100k+ files in 32 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleNode {
    /// Relative directory path (`""` for root).
    pub rel_dir: String,
    /// BLAKE3 hash over all direct entries + child directory hashes.
    pub hash: [u8; 32],
    /// Direct child directories and their subtree hashes.
    pub child_dirs: Vec<(String, [u8; 32])>,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// Complete scanned tree + Merkle directory map.
#[derive(Debug, Clone, Default)]
pub struct SyncTree {
    pub entries: BTreeMap<String, SyncEntry>,
    pub merkle: FxHashMap<String, MerkleNode>,
}

impl SyncTree {
    /// Return direct files/symlinks/dirs inside `rel_dir` (empty string for root).
    pub fn direct_children(&self, rel_dir: &str) -> Vec<SyncEntry> {
        let prefix = if rel_dir.is_empty() {
            String::new()
        } else {
            format!("{rel_dir}/")
        };
        let mut out = Vec::new();
        for (k, v) in self.entries.range(prefix.clone()..) {
            if !prefix.is_empty() && !k.starts_with(&prefix) {
                break;
            }
            let rest = &k[prefix.len()..];
            if !rest.is_empty() && !rest.contains('/') {
                out.push(v.clone());
            }
        }
        out
    }

    /// Return all entries strictly under `rel_dir` (or all entries if `rel_dir.is_empty()`).
    pub fn subtree_entries(&self, rel_dir: &str) -> Vec<SyncEntry> {
        if rel_dir.is_empty() {
            return self.entries.values().cloned().collect();
        }
        let prefix = format!("{rel_dir}/");
        let mut out = Vec::new();
        if let Some(dir_entry) = self.entries.get(rel_dir) {
            out.push(dir_entry.clone());
        }
        for (k, v) in self.entries.range(prefix.clone()..) {
            if !k.starts_with(&prefix) {
                break;
            }
            out.push(v.clone());
        }
        out
    }
}

/// Pattern rule compatible with `.dqsyncignore`, `.stignore`, and CLI `--ignore`.
#[derive(Debug, Clone)]
struct IgnoreRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    case_insensitive: bool,
    pattern: String,
}

#[derive(Debug, Clone, Default)]
pub struct IgnoreMatcher {
    rules: Vec<IgnoreRule>,
    pub include_ds_store: bool,
}

impl IgnoreMatcher {
    /// Load `.dqsyncignore`, `.stignore` (if present in `root`), plus extra CLI patterns.
    pub fn load(root: &Path, extra_patterns: &[String], include_ds_store: bool) -> Self {
        let mut m = Self {
            rules: Vec::new(),
            include_ds_store,
        };
        for fname in [".dqsyncignore", ".stignore"] {
            let p = root.join(fname);
            if let Ok(content) = fs::read_to_string(&p) {
                m.add_lines(&content);
            }
        }
        for pat in extra_patterns {
            m.add_pattern(pat);
        }
        m
    }

    pub fn add_lines(&mut self, text: &str) {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            self.add_pattern(line);
        }
    }

    pub fn add_pattern(&mut self, raw: &str) {
        let mut s = raw.trim();
        if s.is_empty() {
            return;
        }
        let mut case_insensitive = false;
        let mut negated = false;
        // Strip Syncthing-style prefixes like (?i), (?d), !
        loop {
            if let Some(rest) = s.strip_prefix("(?i)") {
                case_insensitive = true;
                s = rest;
            } else if let Some(rest) = s.strip_prefix("(?d)") {
                s = rest;
            } else if let Some(rest) = s.strip_prefix('!') {
                negated = !negated;
                s = rest;
            } else {
                break;
            }
        }
        let anchored = s.starts_with('/');
        let s = s.trim_start_matches('/');
        let dir_only = s.ends_with('/');
        let s = s.trim_end_matches('/');
        if s.is_empty() {
            return;
        }
        self.rules.push(IgnoreRule {
            negated,
            dir_only,
            anchored,
            case_insensitive,
            pattern: if case_insensitive {
                s.to_ascii_lowercase()
            } else {
                s.to_string()
            },
        });
    }

    /// Returns true if `rel_path` (forward-slash relative path) should be skipped.
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        // Always ignore internal sync/Syncthing temp & marker artifacts.
        if name.starts_with(".dq-sync-tmp-")
            || name == ".stfolder"
            || name == ".stversions"
            || name.starts_with(".syncthing.")
            || name.ends_with(".tmp.syncthing")
        {
            return true;
        }
        if !self.include_ds_store && name == ".DS_Store" {
            return true;
        }

        let mut ignored = false;
        for r in &self.rules {
            if r.dir_only && !is_dir {
                continue;
            }
            let matched = if r.anchored || r.pattern.contains('/') {
                if r.case_insensitive {
                    glob_match(&r.pattern, &rel_path.to_ascii_lowercase())
                } else {
                    glob_match(&r.pattern, rel_path)
                }
            } else if r.case_insensitive {
                glob_match(&r.pattern, &name.to_ascii_lowercase())
            } else {
                glob_match(&r.pattern, name)
            };
            if matched {
                ignored = !r.negated;
            }
        }
        ignored
    }
}

/// Simple, fast glob matcher supporting `*`, `**`, and `?` (no regex compile overhead).
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p = pat.as_bytes();
    let t = text.as_bytes();
    glob_match_bytes(p, t)
}

fn glob_match_bytes(p: &[u8], t: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            // Collapse consecutive `*` (`**` matches across `/`).
            let is_double = pi + 1 < p.len() && p[pi + 1] == b'*';
            if is_double {
                while pi < p.len() && p[pi] == b'*' {
                    pi += 1;
                }
                if pi < p.len() && p[pi] == b'/' {
                    // `**/` can match zero directories.
                    if glob_match_bytes(&p[pi + 1..], &t[ti..]) {
                        return true;
                    }
                }
                star_pi = Some(pi);
                star_ti = ti;
                continue;
            }
            // Single `*` does not cross `/`
            let rest_p = &p[pi + 1..];
            let mut k = ti;
            loop {
                if glob_match_bytes(rest_p, &t[k..]) {
                    return true;
                }
                if k >= t.len() || t[k] == b'/' {
                    return false;
                }
                k += 1;
            }
        } else if pi < p.len() && (p[pi] == b'?' && t[ti] != b'/' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Parallel work-stealing directory scan that produces a complete `SyncTree` + bottom-up
/// BLAKE3 Merkle directory hashes. Uses `getattrlistbulk(2)` on macOS (100+ entries/syscall,
/// empty-dir skip & EOF-skip) for 3-5x faster scans!
pub fn scan_sync_tree(root: &Path, ignore: &IgnoreMatcher, threads: usize) -> io::Result<SyncTree> {
    let n_threads = threads.clamp(1, 32);
    let injector: Injector<(PathBuf, String, u32)> = Injector::new();
    injector.push((root.to_path_buf(), String::new(), u32::MAX));

    let workers: Vec<Worker<(PathBuf, String, u32)>> =
        (0..n_threads).map(|_| Worker::new_fifo()).collect();
    let stealers: Vec<_> = workers.iter().map(|w| w.stealer()).collect();
    let active = std::sync::atomic::AtomicUsize::new(1);
    let collected: Mutex<Vec<SyncEntry>> = Mutex::new(Vec::new());

    thread::scope(|s| {
        for worker in workers {
            let injector = &injector;
            let stealers = &stealers;
            let active = &active;
            let collected = &collected;
            s.spawn(move || {
                #[cfg(target_os = "macos")]
                let mut scratch = vec![0u8; 128 * 1024];
                let mut local_entries: Vec<SyncEntry> = Vec::with_capacity(256);
                loop {
                    let task = worker
                        .pop()
                        .or_else(|| loop {
                            match injector.steal_batch_and_pop(&worker) {
                                Steal::Success(t) => break Some(t),
                                Steal::Retry => continue,
                                Steal::Empty => break None,
                            }
                        })
                        .or_else(|| {
                            for st in stealers {
                                loop {
                                    match st.steal() {
                                        Steal::Success(t) => return Some(t),
                                        Steal::Retry => continue,
                                        Steal::Empty => break,
                                    }
                                }
                            }
                            None
                        });

                    let Some((abs_dir, rel_dir, expected_entries)) = task else {
                        if active.load(std::sync::atomic::Ordering::Acquire) == 0 {
                            break;
                        }
                        thread::yield_now();
                        continue;
                    };

                    #[cfg(target_os = "macos")]
                    {
                        let _ = scan_dir_macos_bulk(
                            &abs_dir,
                            &rel_dir,
                            expected_entries,
                            ignore,
                            &mut scratch,
                            &mut local_entries,
                            &worker,
                            active,
                        );
                    }

                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = expected_entries;
                        if let Ok(rd) = fs::read_dir(&abs_dir) {
                            for dent in rd.flatten() {
                                let fname = dent.file_name();
                                let Some(name_str) = fname.to_str() else {
                                    continue;
                                };
                                let rel_path = if rel_dir.is_empty() {
                                    name_str.to_string()
                                } else {
                                    format!("{rel_dir}/{name_str}")
                                };
                                let abs_path = dent.path();
                                let Ok(meta) = fs::symlink_metadata(&abs_path) else {
                                    continue;
                                };
                                let ft = meta.file_type();
                                let is_dir = ft.is_dir();
                                if ignore.is_ignored(&rel_path, is_dir) {
                                    continue;
                                }
                                if ft.is_symlink() {
                                    let target = fs::read_link(&abs_path)
                                        .ok()
                                        .and_then(|p| p.to_str().map(String::from));
                                    local_entries.push(SyncEntry {
                                        rel_path,
                                        kind: EntryKind::Symlink,
                                        size: 0,
                                        mtime_ns: metadata_mtime_ns(&meta),
                                        mode: 0o777,
                                        symlink_target: target,
                                    });
                                } else if is_dir {
                                    local_entries.push(SyncEntry {
                                        rel_path: rel_path.clone(),
                                        kind: EntryKind::Dir,
                                        size: 0,
                                        mtime_ns: metadata_mtime_ns(&meta),
                                        mode: metadata_mode(&meta),
                                        symlink_target: None,
                                    });
                                    active.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                                    worker.push((abs_path, rel_path, u32::MAX));
                                } else if ft.is_file() {
                                    local_entries.push(SyncEntry {
                                        rel_path,
                                        kind: EntryKind::File,
                                        size: meta.len(),
                                        mtime_ns: metadata_mtime_ns(&meta),
                                        mode: metadata_mode(&meta),
                                        symlink_target: None,
                                    });
                                }
                            }
                        }
                    }

                    active.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                }

                if !local_entries.is_empty() {
                    collected.lock().unwrap().extend(local_entries);
                }
            });
        }
    });

    let raw = collected.into_inner().unwrap();
    let mut entries = BTreeMap::new();
    for e in raw {
        entries.insert(e.rel_path.clone(), e);
    }
    let merkle = build_merkle(&entries);
    Ok(SyncTree { entries, merkle })
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn scan_dir_macos_bulk(
    abs_dir: &Path,
    rel_dir: &str,
    expected_entries: u32,
    ignore: &IgnoreMatcher,
    scratch: &mut Vec<u8>,
    local_entries: &mut Vec<SyncEntry>,
    worker: &Worker<(PathBuf, String, u32)>,
    active: &std::sync::atomic::AtomicUsize,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::ptr;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_DIR_ENTRYCOUNT: u32 = 0x0000_0002;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttributeSet {
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttrReference {
        attr_dataoffset: i32,
        attr_length: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RawTimespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            attrlist: *mut AttrList,
            attrbuf: *mut libc::c_void,
            bufsize: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    let fd = crate::scanner::macos::open_dir_fd(None, abs_dir.as_os_str().as_bytes())?;
    let mut attrlist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_ACCESSMASK,
        volattr: 0,
        dirattr: ATTR_DIR_ENTRYCOUNT,
        fileattr: ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    let mut seen: u32 = 0;
    loop {
        let count = unsafe {
            getattrlistbulk(
                fd.0,
                &mut attrlist as *mut AttrList,
                scratch.as_mut_ptr() as *mut libc::c_void,
                scratch.len(),
                0,
            )
        };
        if count < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if count == 0 {
            break;
        }
        seen = seen.saturating_add(count as u32);

        let buf = scratch.as_slice();
        let mut cursor = 0usize;
        for _ in 0..count {
            if cursor + 4 > buf.len() {
                break;
            }
            let entry_len =
                unsafe { ptr::read_unaligned(buf.as_ptr().add(cursor) as *const u32) } as usize;
            if entry_len < 4 || cursor + entry_len > buf.len() {
                break;
            }
            let record_end = cursor + entry_len;
            let mut field = cursor + 4;
            if field + std::mem::size_of::<AttributeSet>() > record_end {
                cursor = record_end;
                continue;
            }
            let returned =
                unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const AttributeSet) };
            field += std::mem::size_of::<AttributeSet>();

            let mut name_slice: &[u8] = &[];
            let mut obj_type: u32 = 0;
            let mut mtime_ns: i64 = 0;
            let mut mode: u32 = 0o644;
            let mut dir_ec: u32 = u32::MAX;
            let mut data_len: u64 = 0;

            if (returned.commonattr & ATTR_CMN_NAME) != 0 && field + 8 <= record_end {
                let aref = unsafe {
                    ptr::read_unaligned(buf.as_ptr().add(field) as *const AttrReference)
                };
                let ns = (field as isize + aref.attr_dataoffset as isize) as usize;
                let rl = aref.attr_length as usize;
                if ns <= record_end && ns + rl <= record_end && rl > 0 {
                    let raw = &buf[ns..ns + rl];
                    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    name_slice = &raw[..end];
                }
                field += 8;
            }
            if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 && field + 4 <= record_end {
                obj_type = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) };
                field += 4;
            }
            if (returned.commonattr & ATTR_CMN_MODTIME) != 0 && field + 16 <= record_end {
                let ts = unsafe {
                    ptr::read_unaligned(buf.as_ptr().add(field) as *const RawTimespec)
                };
                mtime_ns = ts.tv_sec.saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec);
                field += 16;
            }
            if (returned.commonattr & ATTR_CMN_ACCESSMASK) != 0 && field + 4 <= record_end {
                mode = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) } & 0o7777;
                field += 4;
            }
            if (returned.dirattr & ATTR_DIR_ENTRYCOUNT) != 0 && field + 4 <= record_end {
                dir_ec = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) };
                field += 4;
            }
            if (returned.fileattr & ATTR_FILE_DATALENGTH) != 0 && field + 8 <= record_end {
                let v = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const i64) };
                data_len = v.max(0) as u64;
            }

            if !name_slice.is_empty() && name_slice != b"." && name_slice != b".." {
                if let Ok(name_str) = std::str::from_utf8(name_slice) {
                    let rel_path = if rel_dir.is_empty() {
                        name_str.to_string()
                    } else {
                        let mut s = String::with_capacity(rel_dir.len() + 1 + name_str.len());
                        s.push_str(rel_dir);
                        s.push('/');
                        s.push_str(name_str);
                        s
                    };
                    let is_dir = obj_type == VDIR;
                    if !ignore.is_ignored(&rel_path, is_dir) {
                        if obj_type == VREG {
                            local_entries.push(SyncEntry {
                                rel_path,
                                kind: EntryKind::File,
                                size: data_len,
                                mtime_ns,
                                mode,
                                symlink_target: None,
                            });
                        } else if is_dir {
                            local_entries.push(SyncEntry {
                                rel_path: rel_path.clone(),
                                kind: EntryKind::Dir,
                                size: 0,
                                mtime_ns,
                                mode,
                                symlink_target: None,
                            });
                            if dir_ec != 0 {
                                active.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                                worker.push((abs_dir.join(name_str), rel_path, dir_ec));
                            }
                        } else if obj_type == VLNK {
                            let target = fs::read_link(abs_dir.join(name_str))
                                .ok()
                                .and_then(|p| p.to_str().map(String::from));
                            local_entries.push(SyncEntry {
                                rel_path,
                                kind: EntryKind::Symlink,
                                size: 0,
                                mtime_ns,
                                mode: 0o777,
                                symlink_target: target,
                            });
                        }
                    }
                }
            }
            cursor = record_end;
        }

        if expected_entries != u32::MAX && seen >= expected_entries {
            break;
        }
    }
    Ok(())
}

/// Build bottom-up BLAKE3 Merkle hashes over every directory in `entries`.
pub fn build_merkle(entries: &BTreeMap<String, SyncEntry>) -> FxHashMap<String, MerkleNode> {
    // Group direct entries by borrowed parent directory (zero String allocs per file!).
    let mut dir_children: FxHashMap<&str, Vec<&SyncEntry>> = FxHashMap::default();
    let mut all_dirs: Vec<&str> = vec![""];
    dir_children.entry("").or_default();

    for entry in entries.values() {
        let parent = match entry.rel_path.rfind('/') {
            Some(i) => &entry.rel_path[..i],
            None => "",
        };
        dir_children.entry(parent).or_default().push(entry);
        if entry.kind == EntryKind::Dir {
            all_dirs.push(entry.rel_path.as_str());
            dir_children.entry(entry.rel_path.as_str()).or_default();
        }
    }

    // Sort deepest directories first so children are hashed before parents.
    all_dirs.sort_by(|a, b| {
        let da = a.bytes().filter(|&c| c == b'/').count() + usize::from(!a.is_empty());
        let db = b.bytes().filter(|&c| c == b'/').count() + usize::from(!b.is_empty());
        db.cmp(&da).then_with(|| a.cmp(b))
    });
    all_dirs.dedup();

    let mut merkle: FxHashMap<String, MerkleNode> =
        FxHashMap::with_capacity_and_hasher(all_dirs.len(), Default::default());

    for dir in all_dirs {
        // `entries` is already a BTreeMap sorted by `rel_path`, so `children` is already sorted!
        let children = dir_children.remove(dir).unwrap_or_default();

        let mut hasher = blake3::Hasher::new();
        hasher.update(b"DQ-MERKLE-V1\0");
        let mut child_dirs = Vec::new();
        let mut file_count = 0u64;
        let mut total_bytes = 0u64;

        for e in children {
            let name = e.rel_path.rsplit('/').next().unwrap_or(&e.rel_path);
            match e.kind {
                EntryKind::File => {
                    hasher.update(b"F\0");
                    hasher.update(name.as_bytes());
                    hasher.update(b"\0");
                    hasher.update(&e.size.to_le_bytes());
                    // Quantize mtime to whole seconds for cross-FS stability in Merkle check
                    // (APFS/ext4/NTFS sub-second rounding differences don't trigger false diffs).
                    let sec = e.mtime_ns.div_euclid(1_000_000_000);
                    hasher.update(&sec.to_le_bytes());
                    hasher.update(&(e.mode & 0o777).to_le_bytes());
                    file_count += 1;
                    total_bytes = total_bytes.saturating_add(e.size);
                }
                EntryKind::Symlink => {
                    hasher.update(b"L\0");
                    hasher.update(name.as_bytes());
                    hasher.update(b"\0");
                    if let Some(t) = &e.symlink_target {
                        hasher.update(t.as_bytes());
                    }
                    hasher.update(b"\0");
                    file_count += 1;
                }
                EntryKind::Dir => {
                    let sub = merkle.get(e.rel_path.as_str());
                    let sub_hash = sub.map(|n| n.hash).unwrap_or([0u8; 32]);
                    hasher.update(b"D\0");
                    hasher.update(name.as_bytes());
                    hasher.update(b"\0");
                    hasher.update(&sub_hash);
                    if let Some(n) = sub {
                        file_count += n.file_count;
                        total_bytes = total_bytes.saturating_add(n.total_bytes);
                    }
                    child_dirs.push((e.rel_path.clone(), sub_hash));
                }
            }
        }

        merkle.insert(
            dir.to_string(),
            MerkleNode {
                rel_dir: dir.to_string(),
                hash: *hasher.finalize().as_bytes(),
                child_dirs,
                file_count,
                total_bytes,
            },
        );
    }

    merkle
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn merkle_detects_single_leaf_change_and_skips_unchanged_subtrees() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("alpha/sub")).unwrap();
        fs::create_dir_all(tmp.path().join("beta")).unwrap();
        fs::write(tmp.path().join("alpha/sub/a.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("beta/b.txt"), b"world").unwrap();

        let ig = IgnoreMatcher::default();
        let t1 = scan_sync_tree(tmp.path(), &ig, 2).unwrap();

        fs::write(tmp.path().join("beta/b.txt"), b"world-changed").unwrap();
        let t2 = scan_sync_tree(tmp.path(), &ig, 2).unwrap();

        assert_ne!(t1.merkle[""].hash, t2.merkle[""].hash);
        assert_eq!(t1.merkle["alpha"].hash, t2.merkle["alpha"].hash);
        assert_ne!(t1.merkle["beta"].hash, t2.merkle["beta"].hash);
    }

    #[test]
    fn ignore_matcher_handles_stignore_and_globs() {
        let mut ig = IgnoreMatcher::default();
        ig.add_lines("(?i)*.log\nnode_modules/\n!important.log\nbuild/**\n");
        assert!(ig.is_ignored("debug.LOG", false));
        assert!(!ig.is_ignored("important.log", false));
        assert!(ig.is_ignored("web/node_modules", true));
        assert!(ig.is_ignored("build/out/a.o", false));
        assert!(ig.is_ignored(".dq-sync-tmp-123-1", false));
        assert!(ig.is_ignored(".DS_Store", false));
    }
}
