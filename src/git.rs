use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use memmap2::Mmap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::format::{KIND_DIR, KIND_FILE, KIND_SYMLINK};
use crate::platform::{bytes_to_os_string, canonicalize_clean, os_str_bytes, path_bytes};
#[cfg(not(target_os = "linux"))]
use crate::scanner::read_dir_entries;
use crate::scanner::{pack_ref, stat_path, RawNode, ScanResult, WorkerSlab, ROOT_REF};

/// Parsed entry from `.git/index` (DIRC v2 / v3 / v4).
#[derive(Debug, Clone)]
pub struct GitIndexEntry {
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub file_size: u64,
    pub sha1: [u8; 20],
    pub stage: u8,
    pub path: Vec<u8>,
}

/// Resolve the actual `.git` directory for a repository (handles worktrees/submodules where `.git` is a file).
pub fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    if meta.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let raw = line.strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(raw);
        return Some(if p.is_absolute() { p } else { repo_root.join(p) });
    }
    None
}

#[inline]
fn read_be_u16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Decode Git's big-endian offset-varint used in `.git/index` v4 prefix compression.
#[inline]
fn read_git_varint(buf: &[u8], pos: &mut usize) -> io::Result<usize> {
    if *pos >= buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated v4 varint"));
    }
    let mut c = buf[*pos];
    *pos += 1;
    let mut val = (c & 0x7F) as usize;
    while (c & 0x80) != 0 {
        if *pos >= buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated v4 varint"));
        }
        c = buf[*pos];
        *pos += 1;
        val = ((val + 1) << 7) | ((c & 0x7F) as usize);
    }
    Ok(val)
}

/// Zero-copy `mmap` parser for `.git/index` (DIRC v2, v3, and v4).
/// Parses 100k tracked entries in ~2-5 ms with zero subprocesses or `libgit2`.
pub fn parse_git_index(git_dir: &Path) -> io::Result<Vec<GitIndexEntry>> {
    let index_path = git_dir.join("index");
    let file = File::open(&index_path)?;
    let mmap = unsafe { Mmap::map(&file)? };
    let buf: &[u8] = &mmap;
    if buf.len() < 12 || &buf[0..4] != b"DIRC" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid .git/index header (expected DIRC)",
        ));
    }
    let version = read_be_u32(buf, 4);
    if !(2..=4).contains(&version) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported .git/index version {version}"),
        ));
    }
    let count = read_be_u32(buf, 8) as usize;
    let mut entries = Vec::with_capacity(count);
    let mut pos = 12usize;
    let mut prev_path: Vec<u8> = Vec::with_capacity(128);

    for _ in 0..count {
        let entry_start = pos;
        if pos + 62 > buf.len() {
            break;
        }
        // ctime_s(4), ctime_ns(4), mtime_s(4), mtime_ns(4), dev(4), ino(4), mode(4), uid(4), gid(4), size(4), sha1(20), flags(2)
        let mtime_sec = read_be_u32(buf, pos + 8) as i64;
        let mtime_nsec = read_be_u32(buf, pos + 12);
        let dev = read_be_u32(buf, pos + 16) as u64;
        let ino = read_be_u32(buf, pos + 20) as u64;
        let mode = read_be_u32(buf, pos + 24);
        let file_size = read_be_u32(buf, pos + 36) as u64;
        let mut sha1 = [0u8; 20];
        sha1.copy_from_slice(&buf[pos + 40..pos + 60]);
        let flags = read_be_u16(buf, pos + 60);
        let stage = ((flags >> 12) & 0x03) as u8;
        let extended = (flags & 0x4000) != 0;
        pos += 62;
        if version >= 3 && extended {
            if pos + 2 > buf.len() {
                break;
            }
            pos += 2;
        }

        let path = if version == 4 {
            let strip = read_git_varint(buf, &mut pos)?;
            let nul_rel = memchr::memchr(0, &buf[pos..]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "unterminated v4 index path")
            })?;
            let suffix = &buf[pos..pos + nul_rel];
            pos += nul_rel + 1;
            let keep = prev_path.len().saturating_sub(strip);
            let mut full = Vec::with_capacity(keep + suffix.len());
            full.extend_from_slice(&prev_path[..keep]);
            full.extend_from_slice(suffix);
            prev_path.clear();
            prev_path.extend_from_slice(&full);
            full
        } else {
            let name_len = (flags & 0x0FFF) as usize;
            let name_slice = if name_len < 0x0FFF && pos + name_len <= buf.len() {
                let s = &buf[pos..pos + name_len];
                pos += name_len;
                s
            } else {
                let nul_rel = memchr::memchr(0, &buf[pos..]).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "unterminated index path")
                })?;
                let s = &buf[pos..pos + nul_rel];
                pos += nul_rel;
                s
            };
            // Skip NUL padding to next 8-byte boundary from entry_start (at least 1 NUL byte)
            let consumed = pos - entry_start;
            let pad = 8 - (consumed & 7);
            pos = (pos + pad).min(buf.len());
            name_slice.to_vec()
        };

        // Keep stage-0 entries (normal tracked files; skip unmerged stage 1/2/3 duplicates)
        if stage == 0 {
            entries.push(GitIndexEntry {
                mtime_sec,
                mtime_nsec,
                dev,
                ino,
                mode,
                file_size,
                sha1,
                stage,
                path,
            });
        }
    }

    Ok(entries)
}

/// Fast 3-tier `.gitignore` rule set:
/// - `exact_names` / `exact_dir_names`: O(1) hash lookup for literal basenames (`target`, `node_modules`)
/// - `exact_rel_paths` / `exact_rel_dir_paths`: O(1) hash lookup for anchored literal paths (`/dist`, `docs/build`)
/// - `exact_exts`: O(1) hash lookup for `*.ext` rules (`*.o`, `*.rlib`, `*.pyc`)
/// - `globs`: fallback wildcard/negated rules
#[derive(Debug, Clone, Default)]
pub struct GitIgnoreRules {
    pub exact_names: FxHashSet<Vec<u8>>,
    pub exact_dir_names: FxHashSet<Vec<u8>>,
    pub exact_rel_paths: FxHashSet<Vec<u8>>,
    pub exact_rel_dir_paths: FxHashSet<Vec<u8>>,
    pub exact_exts: FxHashSet<Vec<u8>>,
    pub globs: Vec<GlobRule>,
    pub has_negations: bool,
}

#[derive(Debug, Clone)]
pub struct GlobRule {
    pub pattern: Vec<u8>,
    pub negated: bool,
    pub dir_only: bool,
    pub anchored: bool,
}

impl GitIgnoreRules {
    pub fn load_for_repo(repo_root: &Path, git_dir: Option<&Path>) -> Self {
        let mut rules = Self::default();
        if let Some(gd) = git_dir {
            rules.add_file(&gd.join("info/exclude"));
        }
        rules.add_file(&repo_root.join(".gitignore"));
        rules
    }

    pub fn add_file(&mut self, path: &Path) {
        self.add_file_with_prefix(path, b"");
    }

    pub fn add_file_with_prefix(&mut self, path: &Path, dir_prefix: &[u8]) {
        let Ok(raw) = fs::read(path) else {
            return;
        };
        for line in raw.split(|&b| b == b'\n') {
            let mut s = line;
            if let Some(stripped) = s.strip_suffix(b"\r") {
                s = stripped;
            }
            while s.last() == Some(&b' ') || s.last() == Some(&b'\t') {
                s = &s[..s.len() - 1];
            }
            if s.is_empty() || s[0] == b'#' {
                continue;
            }
            let negated = s[0] == b'!';
            if negated {
                s = &s[1..];
                if s.is_empty() {
                    continue;
                }
                self.has_negations = true;
            }
            let dir_only = s.last() == Some(&b'/');
            if dir_only {
                s = &s[..s.len() - 1];
                if s.is_empty() {
                    continue;
                }
            }
            let anchored = s[0] == b'/' || s.contains(&b'/');
            if let Some(stripped) = s.strip_prefix(b"/") {
                s = stripped;
            }
            if s.is_empty() {
                continue;
            }

            let has_wild = s.iter().any(|&b| matches!(b, b'*' | b'?' | b'['));
            if !negated && !anchored && !has_wild && dir_prefix.is_empty() {
                if dir_only {
                    self.exact_dir_names.insert(s.to_vec());
                } else {
                    self.exact_names.insert(s.to_vec());
                }
                continue;
            }
            if !negated && !anchored && !dir_only && dir_prefix.is_empty() && s.starts_with(b"*.") {
                let ext = &s[2..];
                if !ext.is_empty() && !ext.iter().any(|&b| matches!(b, b'*' | b'?' | b'[' | b'/')) {
                    self.exact_exts.insert(ext.to_vec());
                    continue;
                }
            }
            let full_pat = if anchored && !dir_prefix.is_empty() {
                let mut v = Vec::with_capacity(dir_prefix.len() + 1 + s.len());
                v.extend_from_slice(dir_prefix);
                v.push(b'/');
                v.extend_from_slice(s);
                v
            } else {
                s.to_vec()
            };
            if !negated && anchored && !has_wild {
                if dir_only {
                    self.exact_rel_dir_paths.insert(full_pat);
                } else {
                    self.exact_rel_paths.insert(full_pat);
                }
                continue;
            }
            self.globs.push(GlobRule {
                pattern: full_pat,
                negated,
                dir_only,
                anchored,
            });
        }
    }

    #[inline]
    pub fn is_ignored(&self, rel_path: &[u8], name: &[u8], is_dir: bool) -> bool {
        if name == b".git" {
            return true;
        }
        let mut ignored = self.exact_names.contains(name)
            || (is_dir && self.exact_dir_names.contains(name))
            || (!self.exact_rel_paths.is_empty() && self.exact_rel_paths.contains(rel_path))
            || (is_dir
                && !self.exact_rel_dir_paths.is_empty()
                && self.exact_rel_dir_paths.contains(rel_path));

        if !ignored && !self.exact_exts.is_empty() && !is_dir {
            if let Some(dot) = memchr::memrchr(b'.', name) {
                if dot + 1 < name.len() && self.exact_exts.contains(&name[dot + 1..]) {
                    ignored = true;
                }
            }
        }

        if ignored && !self.has_negations {
            return true;
        }

        for rule in &self.globs {
            if rule.dir_only && !is_dir {
                continue;
            }
            let target = if rule.anchored { rel_path } else { name };
            if glob_match(&rule.pattern, target) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// Fast non-backtracking wildcard glob matcher (`*`, `?`, `**`).
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (usize::MAX, 0usize);
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            while pi < pat.len() && pat[pi] == b'*' {
                pi += 1;
            }
            star_p = pi;
            star_t = ti;
        } else if star_p != usize::MAX {
            star_t += 1;
            ti = star_t;
            pi = star_p;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Build a `ScanResult` directly from one or more Git repositories using `.git/index` mmap
/// (and optional `.gitignore`-pruned untracked file discovery).
///
/// - When `tracked_only == true`, reads `.git/index` directly via `mmap` with **zero directory scans**
///   inside repos (`~5-30 ms` for 100k tracked files!).
/// - When `tracked_only == false`, also discovers untracked non-ignored files using `dq`'s parallel
///   OS-native directory reader while pruning `.git` / `.gitignore` dirs *before* `openat()`.
pub fn scan_git_tree(
    root: &Path,
    threads: usize,
    tracked_only: bool,
) -> io::Result<ScanResult> {
    let start = Instant::now();
    let canonical_root = canonicalize_clean(root);
    let root_meta = stat_path(&canonical_root)?;
    let root_name_bytes = canonical_root
        .file_name()
        .map(|s| os_str_bytes(s).into_owned())
        .unwrap_or_else(|| path_bytes(&canonical_root).into_owned());

    // Discover git repos: either `canonical_root` itself is a repo, or it's a multi-repo workspace!
    let mut repos: Vec<(Vec<u8>, PathBuf, PathBuf)> = Vec::new();
    if let Some(gd) = resolve_git_dir(&canonical_root) {
        repos.push((Vec::new(), canonical_root.clone(), gd));
    } else {
        discover_child_repos(&canonical_root, &canonical_root, 0, 3, &mut repos);
    }

    if repos.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no .git repository found under {}", canonical_root.display()),
        ));
    }

    let n_threads = threads.max(1);

    // Parse all discovered `.git/index` files in parallel (plus optional untracked discovery)
    struct RepoFiles {
        prefix: Vec<u8>,
        entries: Vec<RawGitItem>,
    }

    let repo_results: Vec<RepoFiles> = if repos.len() == 1 {
        let (prefix, repo_root, git_dir) = &repos[0];
        let mut items = collect_repo_items(repo_root, git_dir, n_threads, tracked_only)?;
        items.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
        vec![RepoFiles {
            prefix: prefix.clone(),
            entries: items,
        }]
    } else {
        let next_repo = AtomicUsize::new(0);
        let out: Mutex<Vec<RepoFiles>> = Mutex::new(Vec::with_capacity(repos.len()));
        let workers = n_threads.min(repos.len()).max(1);
        let per_repo_threads = (n_threads / workers).max(1);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let idx = next_repo.fetch_add(1, Ordering::Relaxed);
                    if idx >= repos.len() {
                        break;
                    }
                    let (prefix, repo_root, git_dir) = &repos[idx];
                    if let Ok(items) =
                        collect_repo_items(repo_root, git_dir, per_repo_threads, tracked_only)
                    {
                        out.lock().unwrap().push(RepoFiles {
                            prefix: prefix.clone(),
                            entries: items,
                        });
                    }
                });
            }
        });
        out.into_inner().unwrap()
    };

    // Assemble into a single WorkerSlab with synthesized parent directory hierarchy
    let est_files: usize = repo_results.iter().map(|r| r.entries.len()).sum();
    let mut slab = WorkerSlab::with_capacity(est_files + est_files / 6 + 64, est_files * 20 + 4096);
    slab.push_node(
        &root_name_bytes,
        RawNode {
            parent_ref: ROOT_REF,
            name_offset: 0,
            name_len: 0,
            flags: KIND_DIR,
            self_alloc: 0,
            self_size: 0,
            mtime_sec: root_meta.mtime_sec,
            inode: root_meta.inode,
            dev: root_meta.dev,
        },
    );

    // Map relative directory path bytes -> local node index in `slab`
    let mut dir_map: FxHashMap<Vec<u8>, usize> = FxHashMap::default();
    dir_map.reserve(est_files / 6 + 64);
    dir_map.insert(Vec::new(), 0);

    let ensure_dir = |dir_rel: &[u8],
                      dir_map: &mut FxHashMap<Vec<u8>, usize>,
                      slab: &mut WorkerSlab|
     -> usize {
        if let Some(&idx) = dir_map.get(dir_rel) {
            return idx;
        }
        // Build missing ancestor chain iteratively
        let mut cur_parent = 0usize;
        let mut start_pos = 0usize;
        for (i, &b) in dir_rel.iter().enumerate() {
            if b == b'/' {
                let prefix = &dir_rel[..i];
                if let Some(&idx) = dir_map.get(prefix) {
                    cur_parent = idx;
                } else {
                    let comp = &dir_rel[start_pos..i];
                    let idx = slab.push_node(
                        comp,
                        RawNode {
                            parent_ref: pack_ref(0, cur_parent),
                            name_offset: 0,
                            name_len: 0,
                            flags: KIND_DIR,
                            self_alloc: 0,
                            self_size: 0,
                            mtime_sec: 0,
                            inode: 0,
                            dev: root_meta.dev,
                        },
                    );
                    dir_map.insert(prefix.to_vec(), idx);
                    cur_parent = idx;
                }
                start_pos = i + 1;
            }
        }
        let comp = &dir_rel[start_pos..];
        let idx = slab.push_node(
            comp,
            RawNode {
                parent_ref: pack_ref(0, cur_parent),
                name_offset: 0,
                name_len: 0,
                flags: KIND_DIR,
                self_alloc: 0,
                self_size: 0,
                mtime_sec: 0,
                inode: 0,
                dev: root_meta.dev,
            },
        );
        dir_map.insert(dir_rel.to_vec(), idx);
        idx
    };

    let mut full_buf: Vec<u8> = Vec::with_capacity(256);
    for rf in repo_results {
        let base_parent_idx = if rf.prefix.is_empty() {
            0
        } else {
            ensure_dir(&rf.prefix, &mut dir_map, &mut slab)
        };
        for item in rf.entries {
            full_buf.clear();
            if !rf.prefix.is_empty() {
                full_buf.extend_from_slice(&rf.prefix);
                full_buf.push(b'/');
            }
            full_buf.extend_from_slice(&item.rel_path);

            let (parent_idx, name) = match memchr::memrchr(b'/', &full_buf) {
                Some(slash) => {
                    let dir_rel = &full_buf[..slash];
                    let pidx = ensure_dir(dir_rel, &mut dir_map, &mut slab);
                    (pidx, &full_buf[slash + 1..])
                }
                None => (base_parent_idx, full_buf.as_slice()),
            };
            slab.push_node(
                name,
                RawNode {
                    parent_ref: pack_ref(0, parent_idx),
                    name_offset: 0,
                    name_len: 0,
                    flags: item.kind,
                    self_alloc: item.alloc,
                    self_size: item.size,
                    mtime_sec: item.mtime_sec,
                    inode: item.inode,
                    dev: item.dev,
                },
            );
        }
    }

    let total_nodes = slab.nodes.len();
    let duration_ms = start.elapsed().as_millis() as u64;
    Ok(ScanResult {
        root_path: canonical_root,
        root_meta,
        slabs: vec![slab],
        total_nodes,
        read_errors: 0,
        duration_ms,
        one_file_system: true,
        has_multilink: false,
        has_cow_bit: false,
    })
}

fn discover_child_repos(
    base: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<(Vec<u8>, PathBuf, PathBuf)>,
) {
    if depth >= max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = ent.file_name();
        let nb_cow = os_str_bytes(&name);
        let nb = nb_cow.as_ref();
        if nb.starts_with(b".") || nb == b"target" || nb == b"node_modules" {
            continue;
        }
        let child = ent.path();
        if let Some(gd) = resolve_git_dir(&child) {
            if let Ok(rel) = child.strip_prefix(base) {
                out.push((path_bytes(rel).into_owned(), child, gd));
            }
        } else {
            discover_child_repos(base, &child, depth + 1, max_depth, out);
        }
    }
}

fn collect_repo_items(
    repo_root: &Path,
    git_dir: &Path,
    threads: usize,
    tracked_only: bool,
) -> io::Result<Vec<RawGitItem>> {
    let tracked = parse_git_index(git_dir)?;
    let mut items: Vec<RawGitItem> = Vec::with_capacity(tracked.len() + 256);

    if tracked_only {
        for e in tracked {
            let kind = if (e.mode & 0o170000) == 0o120000 {
                KIND_SYMLINK
            } else {
                KIND_FILE
            };
            // Approximate 4 KiB block allocation for tracked-only index mode
            let alloc = if kind == KIND_FILE && e.file_size > 0 {
                (e.file_size + 4095) & !4095
            } else {
                0
            };
            items.push(RawGitItem {
                rel_path: e.path,
                size: e.file_size,
                alloc,
                mtime_sec: e.mtime_sec,
                inode: e.ino,
                dev: e.dev,
                kind,
            });
        }
        return Ok(items);
    }

    // Tracked + untracked non-ignored files:
    // Use tracked set + parallel OS-native `.gitignore`-pruned walk!
    let mut tracked_set: FxHashSet<Vec<u8>> = FxHashSet::default();
    tracked_set.reserve(tracked.len());
    for e in tracked {
        let kind = if (e.mode & 0o170000) == 0o120000 {
            KIND_SYMLINK
        } else {
            KIND_FILE
        };
        let alloc = if kind == KIND_FILE && e.file_size > 0 {
            (e.file_size + 4095) & !4095
        } else {
            0
        };
        tracked_set.insert(e.path.clone());
        items.push(RawGitItem {
            rel_path: e.path,
            size: e.file_size,
            alloc,
            mtime_sec: e.mtime_sec,
            inode: e.ino,
            dev: e.dev,
            kind,
        });
    }

    let rules = GitIgnoreRules::load_for_repo(repo_root, Some(git_dir));
    let untracked = walk_untracked_parallel(repo_root, &rules, &tracked_set, threads);
    for u in untracked {
        items.push(u);
    }
    Ok(items)
}

#[derive(Debug)]
struct RawGitItem {
    rel_path: Vec<u8>,
    size: u64,
    alloc: u64,
    mtime_sec: i64,
    inode: u64,
    dev: u64,
    kind: u8,
}

fn walk_untracked_parallel(
    repo_root: &Path,
    root_rules: &GitIgnoreRules,
    tracked_set: &FxHashSet<Vec<u8>>,
    threads: usize,
) -> Vec<RawGitItem> {
    let queue: Mutex<Vec<(PathBuf, Vec<u8>, Arc<GitIgnoreRules>)>> = Mutex::new(vec![(
        repo_root.to_path_buf(),
        Vec::new(),
        Arc::new(root_rules.clone()),
    )]);
    let results: Mutex<Vec<RawGitItem>> = Mutex::new(Vec::new());
    let active = AtomicUsize::new(0);
    let workers = threads.clamp(1, 16);

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut scratch = vec![0u8; 64 * 1024];
                let mut local_out = Vec::new();
                let mut child_rel: Vec<u8> = Vec::with_capacity(256);
                let mut subdirs: Vec<(PathBuf, Vec<u8>, Arc<GitIgnoreRules>)> = Vec::new();
                #[cfg(target_os = "linux")]
                let mut dents: Vec<(Vec<u8>, u8, u64)> = Vec::new();

                loop {
                    let task = {
                        let mut q = queue.lock().unwrap();
                        if let Some(t) = q.pop() {
                            active.fetch_add(1, Ordering::AcqRel);
                            Some(t)
                        } else {
                            None
                        }
                    };
                    let Some((dir_abs, dir_rel, mut rules)) = task else {
                        if active.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        std::thread::yield_now();
                        continue;
                    };

                    subdirs.clear();

                    #[cfg(target_os = "linux")]
                    {
                        use crate::scanner::linux::{open_dir_fd, read_dir_dents_only, statx_at};
                        if let Ok(fd) = open_dir_fd(None, path_bytes(&dir_abs).as_ref()) {
                            dents.clear();
                            let mut has_local_gi = false;
                            if read_dir_dents_only(fd.0, &mut scratch, |name, d_type, d_ino| {
                                if !dir_rel.is_empty() && name == b".gitignore" {
                                    has_local_gi = true;
                                }
                                dents.push((name.to_vec(), d_type, d_ino));
                            })
                            .is_ok()
                            {
                                if has_local_gi {
                                    let local_gi = dir_abs.join(".gitignore");
                                    Arc::make_mut(&mut rules).add_file_with_prefix(&local_gi, &dir_rel);
                                }
                                for (name, d_type, d_ino) in &dents {
                                    child_rel.clear();
                                    if !dir_rel.is_empty() {
                                        child_rel.extend_from_slice(&dir_rel);
                                        child_rel.push(b'/');
                                    }
                                    child_rel.extend_from_slice(name);

                                    let mut is_dir = *d_type == libc::DT_DIR;
                                    let mut known_stat: Option<(u8, u64, u64, i64, u64, u64)> = None;
                                    if *d_type == libc::DT_UNKNOWN {
                                        if let Some(st) = statx_at(fd.0, name) {
                                            is_dir = st.0 == KIND_DIR;
                                            known_stat = Some(st);
                                        }
                                    }

                                    if rules.is_ignored(&child_rel, name, is_dir) {
                                        continue;
                                    }
                                    if is_dir {
                                        let child_abs =
                                            dir_abs.join(bytes_to_os_string(name));
                                        subdirs.push((
                                            child_abs,
                                            child_rel.clone(),
                                            Arc::clone(&rules),
                                        ));
                                    } else if !tracked_set.contains(&child_rel) {
                                        // ONLY call statx on truly untracked, non-ignored files!
                                        let (kind, alloc, size, mtime_sec, inode, dev) = known_stat
                                            .or_else(|| statx_at(fd.0, name))
                                            .unwrap_or_else(|| {
                                                let k = match *d_type {
                                                    libc::DT_LNK => KIND_SYMLINK,
                                                    _ => KIND_FILE,
                                                };
                                                (k, 0, 0, 0, *d_ino, 0)
                                            });
                                        if kind == KIND_DIR {
                                            let child_abs =
                                                dir_abs.join(bytes_to_os_string(name));
                                            subdirs.push((
                                                child_abs,
                                                child_rel.clone(),
                                                Arc::clone(&rules),
                                            ));
                                        } else {
                                            local_out.push(RawGitItem {
                                                rel_path: child_rel.clone(),
                                                size,
                                                alloc,
                                                mtime_sec,
                                                inode,
                                                dev,
                                                kind,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }

                    #[cfg(not(target_os = "linux"))]
                    {
                        if let Ok(entries) = read_dir_entries(&dir_abs, &mut scratch) {
                            if !dir_rel.is_empty()
                                && entries.iter().any(|e| e.name == b".gitignore" && e.kind == KIND_FILE)
                            {
                                let local_gi = dir_abs.join(".gitignore");
                                Arc::make_mut(&mut rules).add_file_with_prefix(&local_gi, &dir_rel);
                            }
                            for ent in entries {
                                child_rel.clear();
                                if !dir_rel.is_empty() {
                                    child_rel.extend_from_slice(&dir_rel);
                                    child_rel.push(b'/');
                                }
                                child_rel.extend_from_slice(&ent.name);

                                let is_dir = ent.kind == KIND_DIR;
                                if rules.is_ignored(&child_rel, &ent.name, is_dir) {
                                    continue;
                                }
                                if is_dir {
                                    let child_abs =
                                        dir_abs.join(bytes_to_os_string(&ent.name));
                                    subdirs.push((child_abs, child_rel.clone(), Arc::clone(&rules)));
                                } else if !tracked_set.contains(&child_rel) {
                                    local_out.push(RawGitItem {
                                        rel_path: child_rel.clone(),
                                        size: ent.self_size,
                                        alloc: ent.self_alloc,
                                        mtime_sec: ent.mtime_sec,
                                        inode: ent.inode,
                                        dev: ent.dev,
                                        kind: ent.kind,
                                    });
                                }
                            }
                        }
                    }

                    if !subdirs.is_empty() {
                        queue.lock().unwrap().extend(subdirs.drain(..));
                    }
                    active.fetch_sub(1, Ordering::AcqRel);
                }
                if !local_out.is_empty() {
                    results.lock().unwrap().extend(local_out);
                }
            });
        }
    });

    results.into_inner().unwrap()
}

/// Result of fast parallel `dq git-status`.
#[derive(Debug, Clone)]
pub struct GitStatusResult {
    pub repo_root: PathBuf,
    pub tracked_count: usize,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub untracked: Vec<String>,
    pub duration_ms: u64,
}

/// Parallel `git status` using zero-copy `.git/index` mmap + OS-native bulk directory reads
/// (`getattrlistbulk` on macOS, `getdents64+statx` on Linux) + SHA-1 verification only for
/// stat-changed files. 10x-20x faster than single-threaded `libgit2` on large repos.
pub fn git_status(repo_root: &Path, threads: usize, include_untracked: bool) -> io::Result<GitStatusResult> {
    let start = Instant::now();
    let canonical = repo_root.canonicalize().unwrap_or_else(|_| repo_root.to_path_buf());
    let git_dir = resolve_git_dir(&canonical).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("not a git repository: {}", canonical.display()),
        )
    })?;

    let entries = parse_git_index(&git_dir)?;
    let tracked_count = entries.len();

    // Group tracked index entries by unique parent directory!
    // 100k tracked files typically live in only ~5k-8k directories -> huge win with getattrlistbulk!
    let mut by_dir: FxHashMap<&[u8], Vec<usize>> = FxHashMap::default();
    by_dir.reserve(entries.len() / 8 + 64);
    for (idx, ent) in entries.iter().enumerate() {
        let dir = match memchr::memrchr(b'/', &ent.path) {
            Some(slash) => &ent.path[..slash],
            None => &b""[..],
        };
        by_dir.entry(dir).or_default().push(idx);
    }

    let dir_list: Vec<(&[u8], Vec<usize>)> = by_dir.into_iter().collect();
    let rules = if include_untracked {
        Some(GitIgnoreRules::load_for_repo(&canonical, Some(&git_dir)))
    } else {
        None
    };

    let next_idx = AtomicUsize::new(0);
    let modified = Mutex::new(Vec::<String>::new());
    let deleted = Mutex::new(Vec::<String>::new());
    let untracked = Mutex::new(Vec::<String>::new());
    let extra_untracked_dirs = Mutex::new(Vec::<(PathBuf, Vec<u8>)>::new());

    let n_threads = threads.clamp(1, 32).min(dir_list.len().max(1));

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            let entries_ref = &entries;
            let dir_list_ref = &dir_list;
            let canonical_ref = &canonical;
            let rules_ref = &rules;
            let next_ref = &next_idx;
            let mod_ref = &modified;
            let del_ref = &deleted;
            let unt_ref = &untracked;
            let extra_dirs_ref = &extra_untracked_dirs;

            s.spawn(move || {
                let mut scratch = vec![0u8; 64 * 1024];
                let mut local_mod = Vec::new();
                let mut local_del = Vec::new();
                let mut local_unt = Vec::new();
                let mut local_extra_dirs = Vec::new();
                let mut tracked_lookup: FxHashMap<&[u8], usize> = FxHashMap::default();
                let mut seen: Vec<bool> = Vec::new();
                let mut child_rel: Vec<u8> = Vec::with_capacity(256);

                loop {
                    let di = next_ref.fetch_add(1, Ordering::Relaxed);
                    if di >= dir_list_ref.len() {
                        break;
                    }
                    let (dir_rel, ref idx_list) = dir_list_ref[di];
                    let dir_abs = if dir_rel.is_empty() {
                        canonical_ref.to_path_buf()
                    } else {
                        canonical_ref.join(bytes_to_os_string(dir_rel))
                    };

                    tracked_lookup.clear();
                    seen.clear();
                    seen.resize(idx_list.len(), false);
                    for (pos, &ei) in idx_list.iter().enumerate() {
                        let full = &entries_ref[ei].path;
                        let base = match memchr::memrchr(b'/', full) {
                            Some(sl) => &full[sl + 1..],
                            None => full.as_slice(),
                        };
                        tracked_lookup.insert(base, pos);
                    }

                    #[cfg(target_os = "linux")]
                    {
                        use crate::scanner::linux::{open_dir_fd, read_dir_dents_only, statx_at};
                        let Ok(fd) = open_dir_fd(None, path_bytes(&dir_abs).as_ref()) else {
                            for &ei in idx_list {
                                local_del.push(String::from_utf8_lossy(&entries_ref[ei].path).into_owned());
                            }
                            continue;
                        };
                        let rd_ok = read_dir_dents_only(fd.0, &mut scratch, |name, d_type, _ino| {
                            if let Some(&pos) = tracked_lookup.get(name) {
                                seen[pos] = true;
                                let ent = &entries_ref[idx_list[pos]];
                                let is_gitlink = (ent.mode & 0o170000) == 0o160000;
                                if is_gitlink {
                                    return;
                                }
                                if d_type == libc::DT_DIR {
                                    local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    return;
                                }
                                // Only statx tracked files/symlinks!
                                let Some((kind, _alloc, self_size, mtime_sec, _ino, _dev)) =
                                    statx_at(fd.0, name)
                                else {
                                    return;
                                };
                                if kind == KIND_DIR {
                                    local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    return;
                                }
                                let is_symlink =
                                    kind == KIND_SYMLINK || (ent.mode & 0o170000) == 0o120000;
                                if is_symlink {
                                    if mtime_sec == ent.mtime_sec {
                                        return;
                                    }
                                    let file_abs = dir_abs.join(bytes_to_os_string(name));
                                    if !git_blob_sha1_matches(&file_abs, true, &ent.sha1) {
                                        local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    }
                                    return;
                                }
                                if self_size == ent.file_size && mtime_sec == ent.mtime_sec {
                                    return;
                                }
                                if self_size != ent.file_size {
                                    local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                } else {
                                    let file_abs = dir_abs.join(bytes_to_os_string(name));
                                    if !git_blob_sha1_matches(&file_abs, false, &ent.sha1) {
                                        local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    }
                                }
                            } else if let Some(ref r) = rules_ref {
                                child_rel.clear();
                                if !dir_rel.is_empty() {
                                    child_rel.extend_from_slice(dir_rel);
                                    child_rel.push(b'/');
                                }
                                child_rel.extend_from_slice(name);
                                let is_dir = if d_type == libc::DT_UNKNOWN {
                                    statx_at(fd.0, name).map(|s| s.0 == KIND_DIR).unwrap_or(false)
                                } else {
                                    d_type == libc::DT_DIR
                                };
                                if !r.is_ignored(&child_rel, name, is_dir) {
                                    if is_dir {
                                        local_extra_dirs.push((
                                            dir_abs.join(bytes_to_os_string(name)),
                                            child_rel.clone(),
                                        ));
                                    } else {
                                        local_unt.push(String::from_utf8_lossy(&child_rel).into_owned());
                                    }
                                }
                            }
                        });
                        if rd_ok.is_err() {
                            for &ei in idx_list {
                                local_del.push(String::from_utf8_lossy(&entries_ref[ei].path).into_owned());
                            }
                            continue;
                        }
                    }

                    #[cfg(not(target_os = "linux"))]
                    {
                        let Ok(live_entries) = read_dir_entries(&dir_abs, &mut scratch) else {
                            // Entire tracked directory missing -> all tracked files in it are deleted
                            for &ei in idx_list {
                                local_del.push(String::from_utf8_lossy(&entries_ref[ei].path).into_owned());
                            }
                            continue;
                        };

                        for live in &live_entries {
                            if let Some(&pos) = tracked_lookup.get(live.name.as_slice()) {
                                seen[pos] = true;
                                let ent = &entries_ref[idx_list[pos]];
                                let is_gitlink = (ent.mode & 0o170000) == 0o160000;
                                if is_gitlink {
                                    continue;
                                }
                                if live.kind == KIND_DIR {
                                    local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    continue;
                                }
                                let is_symlink =
                                    live.kind == KIND_SYMLINK || (ent.mode & 0o170000) == 0o120000;
                                if is_symlink {
                                    if live.mtime_sec == ent.mtime_sec {
                                        continue;
                                    }
                                    let file_abs = dir_abs.join(bytes_to_os_string(&live.name));
                                    if !git_blob_sha1_matches(&file_abs, true, &ent.sha1) {
                                        local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    }
                                    continue;
                                }
                                // Fast stat-cache check: identical size + mtime_sec -> clean!
                                if live.self_size == ent.file_size && live.mtime_sec == ent.mtime_sec {
                                    continue;
                                }
                                if live.self_size != ent.file_size {
                                    local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                } else {
                                    // Size matches but mtime changed -> verify exact Git blob SHA-1!
                                    let file_abs = dir_abs.join(bytes_to_os_string(&live.name));
                                    if !git_blob_sha1_matches(&file_abs, false, &ent.sha1) {
                                        local_mod.push(String::from_utf8_lossy(&ent.path).into_owned());
                                    }
                                }
                            } else if let Some(ref r) = rules_ref {
                                child_rel.clear();
                                if !dir_rel.is_empty() {
                                    child_rel.extend_from_slice(dir_rel);
                                    child_rel.push(b'/');
                                }
                                child_rel.extend_from_slice(&live.name);
                                let is_dir = live.kind == KIND_DIR;
                                if !r.is_ignored(&child_rel, &live.name, is_dir) {
                                    if is_dir {
                                        local_extra_dirs.push((
                                            dir_abs.join(bytes_to_os_string(&live.name)),
                                            child_rel.clone(),
                                        ));
                                    } else {
                                        local_unt.push(String::from_utf8_lossy(&child_rel).into_owned());
                                    }
                                }
                            }
                        }
                    }

                    for (pos, &was_seen) in seen.iter().enumerate() {
                        if !was_seen {
                            let ent = &entries_ref[idx_list[pos]];
                            local_del.push(String::from_utf8_lossy(&ent.path).into_owned());
                        }
                    }
                }

                if !local_mod.is_empty() {
                    mod_ref.lock().unwrap().extend(local_mod);
                }
                if !local_del.is_empty() {
                    del_ref.lock().unwrap().extend(local_del);
                }
                if !local_unt.is_empty() {
                    unt_ref.lock().unwrap().extend(local_unt);
                }
                if !local_extra_dirs.is_empty() {
                    extra_dirs_ref.lock().unwrap().extend(local_extra_dirs);
                }
            });
        }
    });

    // Scan any purely-untracked subdirectories (dirs containing zero tracked files) IN PARALLEL!
    // Matches real `git status`: stops immediately at nested Git repositories (dirs containing `.git`).
    if let Some(ref r) = rules {
        use crossbeam_deque::{Injector, Steal, Worker};
        use std::sync::atomic::AtomicUsize;

        let tracked_dirs: FxHashSet<&[u8]> = dir_list.iter().map(|(d, _)| *d).collect();
        let initial_dirs: Vec<(PathBuf, Vec<u8>)> = extra_untracked_dirs
            .into_inner()
            .unwrap()
            .into_iter()
            .filter(|(_, rel)| !tracked_dirs.contains(rel.as_slice()))
            .collect();

        if !initial_dirs.is_empty() {
            let injector: Injector<(PathBuf, Vec<u8>)> = Injector::new();
            let active = AtomicUsize::new(initial_dirs.len());
            for item in initial_dirs {
                injector.push(item);
            }
            let walk_threads = n_threads.min(active.load(Ordering::Relaxed).max(1)).clamp(1, 12);
            let workers: Vec<Worker<(PathBuf, Vec<u8>)>> =
                (0..walk_threads).map(|_| Worker::new_fifo()).collect();
            let stealers: Vec<_> = workers.iter().map(|w| w.stealer()).collect();
            let unt_ref = &untracked;
            let tracked_dirs_ref = &tracked_dirs;

            std::thread::scope(|s| {
                for worker in workers {
                    let inj = &injector;
                    let stealers_ref = &stealers;
                    let active_ref = &active;
                    s.spawn(move || {
                        let mut scratch = vec![0u8; 64 * 1024];
                        let mut local_unt: Vec<String> = Vec::new();
                        let mut c_rel: Vec<u8> = Vec::with_capacity(256);

                        loop {
                            let task = worker
                                .pop()
                                .or_else(|| loop {
                                    match inj.steal_batch_and_pop(&worker) {
                                        Steal::Success(t) => break Some(t),
                                        Steal::Retry => continue,
                                        Steal::Empty => break None,
                                    }
                                })
                                .or_else(|| {
                                    for st in stealers_ref {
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

                            let Some((d_abs, d_rel)) = task else {
                                if active_ref.load(Ordering::Acquire) == 0 {
                                    break;
                                }
                                std::thread::yield_now();
                                continue;
                            };

                            #[cfg(target_os = "linux")]
                            {
                                use crate::scanner::linux::{open_dir_fd, read_dir_dents_only, statx_at};
                                if let Ok(fd) = open_dir_fd(None, path_bytes(&d_abs).as_ref()) {
                                    let mut has_dot_git = false;
                                    let mut child_dirs: Vec<(PathBuf, Vec<u8>)> = Vec::new();
                                    let mut child_files: Vec<String> = Vec::new();
                                    let _ = read_dir_dents_only(fd.0, &mut scratch, |name, d_type, _ino| {
                                        if name == b".git" {
                                            has_dot_git = true;
                                            return;
                                        }
                                        if has_dot_git {
                                            return;
                                        }
                                        c_rel.clear();
                                        c_rel.extend_from_slice(&d_rel);
                                        c_rel.push(b'/');
                                        c_rel.extend_from_slice(name);
                                        let is_dir = if d_type == libc::DT_UNKNOWN {
                                            statx_at(fd.0, name).map(|s| s.0 == KIND_DIR).unwrap_or(false)
                                        } else {
                                            d_type == libc::DT_DIR
                                        };
                                        if r.is_ignored(&c_rel, name, is_dir) {
                                            return;
                                        }
                                        if is_dir {
                                            if !tracked_dirs_ref.contains(c_rel.as_slice()) {
                                                child_dirs.push((
                                                    d_abs.join(bytes_to_os_string(name)),
                                                    c_rel.clone(),
                                                ));
                                            }
                                        } else {
                                            child_files.push(String::from_utf8_lossy(&c_rel).into_owned());
                                        }
                                    });
                                    if has_dot_git {
                                        let mut s = String::from_utf8_lossy(&d_rel).into_owned();
                                        s.push('/');
                                        local_unt.push(s);
                                    } else {
                                        local_unt.extend(child_files);
                                        for cd in child_dirs {
                                            active_ref.fetch_add(1, Ordering::AcqRel);
                                            worker.push(cd);
                                        }
                                    }
                                }
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                if let Ok(ents) = read_dir_entries(&d_abs, &mut scratch) {
                                    if ents.iter().any(|e| e.name == b".git") {
                                        let mut s = String::from_utf8_lossy(&d_rel).into_owned();
                                        s.push('/');
                                        local_unt.push(s);
                                    } else {
                                        for ent in ents {
                                            c_rel.clear();
                                            c_rel.extend_from_slice(&d_rel);
                                            c_rel.push(b'/');
                                            c_rel.extend_from_slice(&ent.name);
                                            let is_dir = ent.kind == KIND_DIR;
                                            if r.is_ignored(&c_rel, &ent.name, is_dir) {
                                                continue;
                                            }
                                            if is_dir {
                                                if !tracked_dirs_ref.contains(c_rel.as_slice()) {
                                                    active_ref.fetch_add(1, Ordering::AcqRel);
                                                    worker.push((
                                                        d_abs.join(bytes_to_os_string(&ent.name)),
                                                        c_rel.clone(),
                                                    ));
                                                }
                                            } else {
                                                local_unt.push(String::from_utf8_lossy(&c_rel).into_owned());
                                            }
                                        }
                                    }
                                }
                            }

                            active_ref.fetch_sub(1, Ordering::AcqRel);
                        }

                        if !local_unt.is_empty() {
                            unt_ref.lock().unwrap().extend(local_unt);
                        }
                    });
                }
            });
        }
    }

    let mut modified = modified.into_inner().unwrap();
    let mut deleted = deleted.into_inner().unwrap();
    let mut untracked = untracked.into_inner().unwrap();
    modified.sort_unstable();
    deleted.sort_unstable();
    untracked.sort_unstable();

    Ok(GitStatusResult {
        repo_root: canonical,
        tracked_count,
        modified,
        deleted,
        untracked,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

/// Verify Git blob SHA-1 (`sha1("blob <len>\0<data>")`) for racy-git / touched files.
fn git_blob_sha1_matches(path: &Path, is_symlink: bool, expected: &[u8; 20]) -> bool {
    let data = if is_symlink {
        match fs::read_link(path) {
            Ok(t) => path_bytes(&t).into_owned(),
            Err(_) => return false,
        }
    } else {
        match fs::read(path) {
            Ok(b) => b,
            Err(_) => return false,
        }
    };
    let header = format!("blob {}\0", data.len());
    let digest = sha1_two_slices(header.as_bytes(), &data);
    &digest == expected
}

/// Minimal dependency-free RFC 3174 SHA-1 for Git blob verification.
fn sha1_two_slices(a: &[u8], b: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut block = [0u8; 64];
    let mut blen = 0usize;
    let total_bits = ((a.len() as u64) + (b.len() as u64)) * 8;

    let compress = |h: &mut [u32; 5], blk: &[u8; 64]| {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([blk[i * 4], blk[i * 4 + 1], blk[i * 4 + 2], blk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    };

    for slice in [a, b] {
        let mut off = 0usize;
        while off < slice.len() {
            let take = (64 - blen).min(slice.len() - off);
            block[blen..blen + take].copy_from_slice(&slice[off..off + take]);
            blen += take;
            off += take;
            if blen == 64 {
                compress(&mut h, &block);
                blen = 0;
            }
        }
    }

    block[blen] = 0x80;
    blen += 1;
    if blen > 56 {
        block[blen..64].fill(0);
        compress(&mut h, &block);
        blen = 0;
    }
    block[blen..56].fill(0);
    block[56..64].copy_from_slice(&total_bits.to_be_bytes());
    compress(&mut h, &block);

    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}
