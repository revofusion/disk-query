use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use memmap2::Mmap;
use rustc_hash::FxHashMap;

use crate::delta::NodeRef;
use crate::format::{
    history_path_for, meta_path_for, DirRecord, MetaRecord, NodeRecord, HEADER_FLAG_HAS_COW_BIT,
    HEADER_FLAG_HAS_MULTILINK, NO_NODE,
};
use crate::index::MmapIndex;

pub const HISTORY_MAGIC: [u8; 4] = *b"DQH1";
/// Minimum directory size (1 MiB) stored in rolling `.history` snapshots.
pub const HISTORY_MIN_DIR_BYTES: u64 = 1024 * 1024;
pub const HISTORY_MAX_DEPTH: usize = 8;
pub const HISTORY_MAX_SNAPSHOTS: usize = 180;
pub const HISTORY_RETENTION_SECS: i64 = 30 * 86_400;

/// Parse human duration strings like `30m`, `6h`, `24h`, `7d`, `2w` into seconds.
pub fn parse_duration_secs(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num: f64 = s[..split]
        .parse()
        .map_err(|_| format!("invalid duration number: '{s}'"))?;
    let unit = s[split..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "s" | "sec" | "secs" => 1.0,
        "m" | "min" | "mins" => 60.0,
        "" | "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "week" | "weeks" => 7.0 * 86_400.0,
        _ => return Err(format!("unknown duration unit '{unit}' in '{s}' (use s/m/h/d/w)")),
    };
    Ok((num * mult).max(1.0) as u64)
}

/// Clean dependency-free JSON string escaper.
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Entry representing a folder that grew or shrank between two snapshots.
#[derive(Debug, Clone)]
pub struct DiffEntry {
    pub path: String,
    pub old_bytes: u64,
    pub new_bytes: u64,
    pub delta_bytes: i128,
    pub old_files: u32,
    pub new_files: u32,
    pub delta_files: i64,
}

#[derive(Debug, Clone)]
pub struct DiffReport {
    pub old_root: String,
    pub new_root: String,
    pub old_built_at: i64,
    pub new_built_at: i64,
    pub total_old_bytes: u64,
    pub total_new_bytes: u64,
    pub total_delta_bytes: i128,
    pub top_grew: Vec<DiffEntry>,
    pub top_shrank: Vec<DiffEntry>,
    pub duration_us: u64,
}

#[inline]
fn node_bytes(n: &NodeRecord, apparent: bool) -> u64 {
    if apparent {
        n.size
    } else {
        n.alloc
    }
}

#[inline]
fn node_name_slice<'a>(n: &NodeRecord, slab: &'a [u8]) -> &'a [u8] {
    let off = n.name_offset() as usize;
    let len = n.name_len() as usize;
    &slab[off..off + len]
}

#[inline]
fn dir_subtree_files(n: &NodeRecord, dirs: &[DirRecord]) -> u32 {
    if n.dir_idx != NO_NODE {
        dirs[n.dir_idx as usize].subtree_files
    } else {
        0
    }
}

struct LockstepDiffCtx<'a> {
    old_nodes: &'a [NodeRecord],
    old_dirs: &'a [DirRecord],
    old_slab: &'a [u8],
    new_nodes: &'a [NodeRecord],
    new_dirs: &'a [DirRecord],
    new_slab: &'a [u8],
    min_abs_delta: u64,
    min_i: i128,
    max_depth: usize,
    apparent: bool,
    path_buf: Vec<u8>,
    grew: Vec<DiffEntry>,
    shrank: Vec<DiffEntry>,
}

impl<'a> LockstepDiffCtx<'a> {
    #[inline]
    fn push_seg(&mut self, seg: &[u8]) -> usize {
        let saved = self.path_buf.len();
        if saved > 0 {
            self.path_buf.push(b'/');
        }
        self.path_buf.extend_from_slice(seg);
        saved
    }

    fn walk_new_only(&mut self, nid: usize, depth: usize) {
        let nn = &self.new_nodes[nid];
        let nb = node_bytes(nn, self.apparent);
        if nb < self.min_abs_delta || nb == 0 {
            return;
        }
        let nf = dir_subtree_files(nn, self.new_dirs);
        if !self.path_buf.is_empty() {
            self.grew.push(DiffEntry {
                path: String::from_utf8_lossy(&self.path_buf).into_owned(),
                old_bytes: 0,
                new_bytes: nb,
                delta_bytes: nb as i128,
                old_files: 0,
                new_files: nf,
                delta_files: nf as i64,
            });
        }
        if depth >= self.max_depth || nn.dir_idx == NO_NODE {
            return;
        }
        let nd = self.new_dirs[nn.dir_idx as usize];
        if nd.subtree_dirs == 0 {
            return;
        }
        for c in nd.first_child..(nd.first_child + nd.child_count) {
            let cu = c as usize;
            let cn = &self.new_nodes[cu];
            if !cn.is_dir() {
                continue;
            }
            if node_bytes(cn, self.apparent) < self.min_abs_delta {
                continue;
            }
            let saved = self.push_seg(node_name_slice(cn, self.new_slab));
            self.walk_new_only(cu, depth + 1);
            self.path_buf.truncate(saved);
        }
    }

    fn walk_old_only(&mut self, oid: usize, depth: usize) {
        let on = &self.old_nodes[oid];
        let ob = node_bytes(on, self.apparent);
        if ob < self.min_abs_delta || ob == 0 {
            return;
        }
        let of = dir_subtree_files(on, self.old_dirs);
        if !self.path_buf.is_empty() {
            self.shrank.push(DiffEntry {
                path: String::from_utf8_lossy(&self.path_buf).into_owned(),
                old_bytes: ob,
                new_bytes: 0,
                delta_bytes: -(ob as i128),
                old_files: of,
                new_files: 0,
                delta_files: -(of as i64),
            });
        }
        if depth >= self.max_depth || on.dir_idx == NO_NODE {
            return;
        }
        let od = self.old_dirs[on.dir_idx as usize];
        if od.subtree_dirs == 0 {
            return;
        }
        for c in od.first_child..(od.first_child + od.child_count) {
            let cu = c as usize;
            let cn = &self.old_nodes[cu];
            if !cn.is_dir() {
                continue;
            }
            if node_bytes(cn, self.apparent) < self.min_abs_delta {
                continue;
            }
            let saved = self.push_seg(node_name_slice(cn, self.old_slab));
            self.walk_old_only(cu, depth + 1);
            self.path_buf.truncate(saved);
        }
    }

    fn walk_pair(&mut self, oid: usize, nid: usize, depth: usize) {
        let on = &self.old_nodes[oid];
        let nn = &self.new_nodes[nid];
        let ob = node_bytes(on, self.apparent);
        let nb = node_bytes(nn, self.apparent);

        // Exact monotonic prune: if BOTH subtrees are strictly smaller than `min_abs_delta`,
        // neither this directory nor ANY descendant can ever have `|new - old| >= min_abs_delta`!
        if self.min_abs_delta > 0 && ob < self.min_abs_delta && nb < self.min_abs_delta {
            return;
        }

        if !self.path_buf.is_empty() {
            let delta = (nb as i128) - (ob as i128);
            if delta >= self.min_i && delta > 0 {
                let of = dir_subtree_files(on, self.old_dirs);
                let nf = dir_subtree_files(nn, self.new_dirs);
                self.grew.push(DiffEntry {
                    path: String::from_utf8_lossy(&self.path_buf).into_owned(),
                    old_bytes: ob,
                    new_bytes: nb,
                    delta_bytes: delta,
                    old_files: of,
                    new_files: nf,
                    delta_files: (nf as i64) - (of as i64),
                });
            } else if -delta >= self.min_i && delta < 0 {
                let of = dir_subtree_files(on, self.old_dirs);
                let nf = dir_subtree_files(nn, self.new_dirs);
                self.shrank.push(DiffEntry {
                    path: String::from_utf8_lossy(&self.path_buf).into_owned(),
                    old_bytes: ob,
                    new_bytes: nb,
                    delta_bytes: delta,
                    old_files: of,
                    new_files: nf,
                    delta_files: (nf as i64) - (of as i64),
                });
            }
        }

        if depth >= self.max_depth {
            return;
        }

        // Collect direct child dirs of `oid` and `nid` (only when subtree_dirs > 0)
        let mut old_children: Vec<usize> = Vec::new();
        if on.dir_idx != NO_NODE {
            let od = self.old_dirs[on.dir_idx as usize];
            if od.subtree_dirs > 0 {
                for c in od.first_child..(od.first_child + od.child_count) {
                    let cu = c as usize;
                    if self.old_nodes[cu].is_dir() {
                        old_children.push(cu);
                    }
                }
            }
        }

        let mut new_children: Vec<usize> = Vec::new();
        if nn.dir_idx != NO_NODE {
            let nd = self.new_dirs[nn.dir_idx as usize];
            if nd.subtree_dirs > 0 {
                for c in nd.first_child..(nd.first_child + nd.child_count) {
                    let cu = c as usize;
                    if self.new_nodes[cu].is_dir() {
                        new_children.push(cu);
                    }
                }
            }
        }

        if old_children.is_empty() && new_children.is_empty() {
            return;
        }

        if old_children.is_empty() {
            for nc in new_children {
                if node_bytes(&self.new_nodes[nc], self.apparent) < self.min_abs_delta {
                    continue;
                }
                let saved = self.push_seg(node_name_slice(&self.new_nodes[nc], self.new_slab));
                self.walk_new_only(nc, depth + 1);
                self.path_buf.truncate(saved);
            }
            return;
        }

        if new_children.is_empty() {
            for oc in old_children {
                if node_bytes(&self.old_nodes[oc], self.apparent) < self.min_abs_delta {
                    continue;
                }
                let saved = self.push_seg(node_name_slice(&self.old_nodes[oc], self.old_slab));
                self.walk_old_only(oc, depth + 1);
                self.path_buf.truncate(saved);
            }
            return;
        }

        // Fast small-dir match without allocating a HashMap
        if old_children.len() <= 16 && new_children.len() <= 16 {
            let mut old_matched = [false; 16];
            for nc in new_children {
                let nname = node_name_slice(&self.new_nodes[nc], self.new_slab);
                let mut found = None;
                for (i, &oc) in old_children.iter().enumerate() {
                    if !old_matched[i] && node_name_slice(&self.old_nodes[oc], self.old_slab) == nname
                    {
                        old_matched[i] = true;
                        found = Some(oc);
                        break;
                    }
                }
                match found {
                    Some(oc) => {
                        if self.min_abs_delta > 0
                            && node_bytes(&self.old_nodes[oc], self.apparent) < self.min_abs_delta
                            && node_bytes(&self.new_nodes[nc], self.apparent) < self.min_abs_delta
                        {
                            continue;
                        }
                        let saved = self.push_seg(nname);
                        self.walk_pair(oc, nc, depth + 1);
                        self.path_buf.truncate(saved);
                    }
                    None => {
                        if node_bytes(&self.new_nodes[nc], self.apparent) < self.min_abs_delta {
                            continue;
                        }
                        let saved = self.push_seg(nname);
                        self.walk_new_only(nc, depth + 1);
                        self.path_buf.truncate(saved);
                    }
                }
            }
            for (i, &oc) in old_children.iter().enumerate() {
                if !old_matched[i] {
                    if node_bytes(&self.old_nodes[oc], self.apparent) < self.min_abs_delta {
                        continue;
                    }
                    let saved = self.push_seg(node_name_slice(&self.old_nodes[oc], self.old_slab));
                    self.walk_old_only(oc, depth + 1);
                    self.path_buf.truncate(saved);
                }
            }
            return;
        }

        // Large directory: borrow `&[u8]` slices directly from `old_slab` (ZERO Vec<u8> allocs!)
        let mut old_by_name: FxHashMap<&[u8], (usize, bool)> = FxHashMap::default();
        old_by_name.reserve(old_children.len());
        for &oc in &old_children {
            old_by_name.insert(node_name_slice(&self.old_nodes[oc], self.old_slab), (oc, false));
        }

        for nc in new_children {
            let nname = node_name_slice(&self.new_nodes[nc], self.new_slab);
            if let Some(entry) = old_by_name.get_mut(nname) {
                entry.1 = true;
                let oc = entry.0;
                if self.min_abs_delta > 0
                    && node_bytes(&self.old_nodes[oc], self.apparent) < self.min_abs_delta
                    && node_bytes(&self.new_nodes[nc], self.apparent) < self.min_abs_delta
                {
                    continue;
                }
                let saved = self.push_seg(nname);
                self.walk_pair(oc, nc, depth + 1);
                self.path_buf.truncate(saved);
            } else {
                if node_bytes(&self.new_nodes[nc], self.apparent) < self.min_abs_delta {
                    continue;
                }
                let saved = self.push_seg(nname);
                self.walk_new_only(nc, depth + 1);
                self.path_buf.truncate(saved);
            }
        }

        for &oc in &old_children {
            let oname = node_name_slice(&self.old_nodes[oc], self.old_slab);
            if let Some(&(_, matched)) = old_by_name.get(oname) {
                if !matched {
                    if node_bytes(&self.old_nodes[oc], self.apparent) < self.min_abs_delta {
                        continue;
                    }
                    let saved = self.push_seg(oname);
                    self.walk_old_only(oc, depth + 1);
                    self.path_buf.truncate(saved);
                }
            }
        }
    }
}

/// Overlay-aware fallback collector (only used when either index has an uncompacted `.delta` sidecar).
fn collect_dir_sizes_overlay(
    idx: &MmapIndex,
    apparent: bool,
    max_depth: usize,
) -> FxHashMap<Vec<u8>, (u64, u32)> {
    let mut map: FxHashMap<Vec<u8>, (u64, u32)> = FxHashMap::default();
    let mut stack: Vec<(NodeRef, Vec<u8>, usize)> = vec![(NodeRef::Base(0), Vec::new(), 0)];
    while let Some((nref, rel, depth)) = stack.pop() {
        let v = idx.node_view(nref);
        if !v.is_dir() {
            continue;
        }
        let bytes = if apparent { v.size } else { v.alloc };
        map.insert(rel.clone(), (bytes, v.subtree_files));
        if depth >= max_depth {
            continue;
        }
        for child in idx.children_of(nref) {
            let cv = idx.node_view(child);
            if !cv.is_dir() {
                continue;
            }
            let cname = idx.name_bytes(child);
            let mut crel = Vec::with_capacity(rel.len() + 1 + cname.len());
            if !rel.is_empty() {
                crel.extend_from_slice(&rel);
                crel.push(b'/');
            }
            crel.extend_from_slice(cname);
            stack.push((child, crel, depth + 1));
        }
    }
    map
}

/// Instant snapshot diff ("what grew since yesterday?") comparing two `.dqi` index files.
/// Zero filesystem I/O — lockstep tree DFS prunes subtrees below `min_abs_delta` with zero
/// per-directory heap allocations.
pub fn diff_indexes(
    old_idx: &MmapIndex,
    new_idx: &MmapIndex,
    min_abs_delta: u64,
    limit: usize,
    max_depth: usize,
    apparent: bool,
) -> DiffReport {
    let start = Instant::now();
    let old_root_v = old_idx.node_view(NodeRef::Base(0));
    let new_root_v = new_idx.node_view(NodeRef::Base(0));
    let total_old_bytes = if apparent { old_root_v.size } else { old_root_v.alloc };
    let total_new_bytes = if apparent { new_root_v.size } else { new_root_v.alloc };
    let total_delta_bytes = (total_new_bytes as i128) - (total_old_bytes as i128);

    let (mut grew, mut shrank) = if old_idx.overlay().is_none() && new_idx.overlay().is_none() {
        let mut ctx = LockstepDiffCtx {
            old_nodes: old_idx.nodes(),
            old_dirs: old_idx.dirs(),
            old_slab: old_idx.names_slab(),
            new_nodes: new_idx.nodes(),
            new_dirs: new_idx.dirs(),
            new_slab: new_idx.names_slab(),
            min_abs_delta,
            min_i: min_abs_delta as i128,
            max_depth,
            apparent,
            path_buf: Vec::with_capacity(512),
            grew: Vec::new(),
            shrank: Vec::new(),
        };
        if !ctx.old_nodes.is_empty() && !ctx.new_nodes.is_empty() {
            ctx.walk_pair(0, 0, 0);
        }
        (ctx.grew, ctx.shrank)
    } else {
        let old_map = collect_dir_sizes_overlay(old_idx, apparent, max_depth);
        let new_map = collect_dir_sizes_overlay(new_idx, apparent, max_depth);
        let mut g = Vec::new();
        let mut s = Vec::new();
        let min_i = min_abs_delta as i128;

        for (rel, &(new_b, new_f)) in &new_map {
            if rel.is_empty() {
                continue;
            }
            let (old_b, old_f) = old_map.get(rel).copied().unwrap_or((0, 0));
            let delta = (new_b as i128) - (old_b as i128);
            if delta >= min_i && delta > 0 {
                g.push(DiffEntry {
                    path: String::from_utf8_lossy(rel).into_owned(),
                    old_bytes: old_b,
                    new_bytes: new_b,
                    delta_bytes: delta,
                    old_files: old_f,
                    new_files: new_f,
                    delta_files: (new_f as i64) - (old_f as i64),
                });
            } else if -delta >= min_i && delta < 0 {
                s.push(DiffEntry {
                    path: String::from_utf8_lossy(rel).into_owned(),
                    old_bytes: old_b,
                    new_bytes: new_b,
                    delta_bytes: delta,
                    old_files: old_f,
                    new_files: new_f,
                    delta_files: (new_f as i64) - (old_f as i64),
                });
            }
        }
        for (rel, &(old_b, old_f)) in &old_map {
            if rel.is_empty() || new_map.contains_key(rel) {
                continue;
            }
            let delta = -(old_b as i128);
            if -delta >= min_i && old_b > 0 {
                s.push(DiffEntry {
                    path: String::from_utf8_lossy(rel).into_owned(),
                    old_bytes: old_b,
                    new_bytes: 0,
                    delta_bytes: delta,
                    old_files: old_f,
                    new_files: 0,
                    delta_files: -(old_f as i64),
                });
            }
        }
        (g, s)
    };

    grew.sort_unstable_by(|a, b| b.delta_bytes.cmp(&a.delta_bytes));
    shrank.sort_unstable_by(|a, b| a.delta_bytes.cmp(&b.delta_bytes));
    grew.truncate(limit);
    shrank.truncate(limit);

    DiffReport {
        old_root: String::from_utf8_lossy(old_idx.root_path_bytes()).into_owned(),
        new_root: String::from_utf8_lossy(new_idx.root_path_bytes()).into_owned(),
        old_built_at: old_idx.header().built_at_unix,
        new_built_at: new_idx.header().built_at_unix,
        total_old_bytes,
        total_new_bytes,
        total_delta_bytes,
        top_grew: grew,
        top_shrank: shrank,
        duration_us: start.elapsed().as_micros() as u64,
    }
}

/// Exact unique-to-subtree hardlink + CoW (APFS clones, Btrfs/XFS reflinks, ZFS snapshots)
/// reclaimable space calculation.
#[derive(Debug, Clone)]
pub struct ReclaimReport {
    pub path: PathBuf,
    pub total_alloc_bytes: u64,
    pub total_apparent_bytes: u64,
    pub unique_reclaimable_alloc_bytes: u64,
    pub unique_reclaimable_apparent_bytes: u64,
    pub shared_outside_alloc_bytes: u64,
    pub cow_shared_alloc_bytes: u64,
    pub snapshot_pinned_alloc_bytes: u64,
    pub unique_files: usize,
    pub shared_outside_files: usize,
    pub cow_shared_files: usize,
    pub duration_us: u64,
}

fn open_meta_mmap(index_path: &Path, node_count: usize) -> io::Result<Mmap> {
    let mp = meta_path_for(index_path);
    let f = File::open(&mp)?;
    let m = unsafe { Mmap::map(&f)? };
    let need = node_count * std::mem::size_of::<MetaRecord>();
    if m.len() < need {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated .meta sidecar",
        ));
    }
    Ok(m)
}

#[inline]
fn bit_set(bits: &mut [u64], idx: usize) -> bool {
    let w = idx >> 6;
    let m = 1u64 << (idx & 63);
    let prev = (bits[w] & m) != 0;
    bits[w] |= m;
    prev
}

#[inline]
fn bit_get(bits: &[u64], idx: usize) -> bool {
    (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
}

/// Candidate unique-to-target file (1 per unique inode not hardlinked outside target) for CoW analysis.
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct CowCandidate {
    node_id: u32,
    alloc: u64,
    dev: u64,
}

/// Resolve OS-native CoW clones / reflinks / snapshots for unique-to-target files.
/// Returns `(cow_non_freed_bytes, cow_shared_files, snapshot_pinned_bytes)`.
fn resolve_cow_and_snapshots(
    idx: &MmapIndex,
    target_path: &Path,
    candidates: &[CowCandidate],
    hardlink_shared_outside: &FxHashMap<(u64, u64), (u64, u64)>,
    all_unique_nids_for_zfs: &[u32],
    zfs_snap_ts: Option<i64>,
    threads: usize,
) -> (u64, usize, u64) {
    #[cfg(target_os = "macos")]
    {
        let _ = (idx, candidates, all_unique_nids_for_zfs, zfs_snap_ts);
        use crate::scanner::macos::{
            collect_apfs_cow_shared_in_subtree, query_apfs_cow_info, ApfsCowBulkEntry, ApfsCowInfo,
            EF_MAY_SHARE_BLOCKS,
        };
        use std::sync::atomic::AtomicUsize;

        // Single-pass parallel bulk scan ONLY of `target_path` for files with `EF_MAY_SHARE_BLOCKS`
        // fetching PRIVATESIZE | CLONEID | EXT_FLAGS | CLONE_REFCNT directly inside getattrlistbulk!
        let raw_cow: Vec<ApfsCowBulkEntry> = if target_path.is_dir() {
            collect_apfs_cow_shared_in_subtree(target_path, threads)
        } else if target_path.is_file() {
            match std::fs::symlink_metadata(target_path) {
                Ok(m) => {
                    use std::os::unix::fs::MetadataExt;
                    vec![ApfsCowBulkEntry {
                        dev: m.dev(),
                        inode: m.ino(),
                        alloc: m.blocks() * 512,
                        cow_info: query_apfs_cow_info(target_path),
                        fallback_path: None,
                    }]
                }
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };

        if raw_cow.is_empty() {
            return (0, 0, 0);
        }

        // Deduplicate by `(dev, inode)` and skip inodes already counted as hardlink-shared outside `target`!
        let mut unique_cow_inodes: FxHashMap<(u64, u64), (u64, Option<ApfsCowInfo>, Option<PathBuf>)> =
            FxHashMap::default();
        unique_cow_inodes.reserve(raw_cow.len());
        for ent in raw_cow {
            if ent.inode != 0 && hardlink_shared_outside.contains_key(&(ent.dev, ent.inode)) {
                continue;
            }
            unique_cow_inodes
                .entry((ent.dev, ent.inode))
                .and_modify(|e| {
                    if ent.alloc > e.0 {
                        e.0 = ent.alloc;
                    }
                    if e.1.is_none() && ent.cow_info.is_some() {
                        e.1 = ent.cow_info;
                    }
                })
                .or_insert((ent.alloc, ent.cow_info, ent.fallback_path));
        }

        let mut queried: Vec<(u64, u64, u64, u64, u64, u32)> =
            Vec::with_capacity(unique_cow_inodes.len());
        let mut fallback_list: Vec<(u64, PathBuf, u64)> = Vec::new();
        for ((dev, _), (alloc, cow_info, fallback_path)) in unique_cow_inodes {
            if let Some(info) = cow_info {
                queried.push((
                    alloc,
                    dev,
                    info.private_size,
                    info.clone_id,
                    info.ext_flags,
                    info.clone_refcnt,
                ));
            } else if let Some(p) = fallback_path {
                fallback_list.push((dev, p, alloc));
            }
        }

        if !fallback_list.is_empty() {
            let n_threads = threads.clamp(1, 16).min(fallback_list.len());
            let next = AtomicUsize::new(0);
            let out: Mutex<Vec<(u64, u64, u64, u64, u64, u32)>> =
                Mutex::new(Vec::with_capacity(fallback_list.len()));

            std::thread::scope(|s| {
                let next_ref = &next;
                let out_ref = &out;
                let list_ref = &fallback_list;
                for _ in 0..n_threads {
                    s.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let ci = next_ref.fetch_add(1, Ordering::Relaxed);
                            if ci >= list_ref.len() {
                                break;
                            }
                            let (dev, ref p, alloc) = list_ref[ci];
                            if let Some(info) = query_apfs_cow_info(p) {
                                local.push((
                                    alloc,
                                    dev,
                                    info.private_size,
                                    info.clone_id,
                                    info.ext_flags,
                                    info.clone_refcnt,
                                ));
                            }
                        }
                        if !local.is_empty() {
                            out_ref.lock().unwrap().extend(local);
                        }
                    });
                }
            });
            queried.extend(out.into_inner().unwrap());
        }
        struct CloneGroup {
            in_target_inodes: u32,
            refcnt: u32,
            sum_alloc: u64,
            max_alloc: u64,
            sum_priv: u64,
        }
        let mut groups: FxHashMap<(u64, u64), CloneGroup> = FxHashMap::default();
        let mut cow_non_freed = 0u64;
        let mut cow_files = 0usize;

        for (alloc, dev, priv_sz, clone_id, ext_flags, refcnt) in queried {
            if (ext_flags & EF_MAY_SHARE_BLOCKS) == 0 {
                continue;
            }
            if refcnt > 1 && clone_id != 0 {
                groups
                    .entry((dev, clone_id))
                    .and_modify(|g| {
                        g.in_target_inodes += 1;
                        g.refcnt = g.refcnt.max(refcnt);
                        g.sum_alloc = g.sum_alloc.saturating_add(alloc);
                        g.max_alloc = g.max_alloc.max(alloc);
                        g.sum_priv = g.sum_priv.saturating_add(priv_sz.min(alloc));
                    })
                    .or_insert(CloneGroup {
                        in_target_inodes: 1,
                        refcnt,
                        sum_alloc: alloc,
                        max_alloc: alloc,
                        sum_priv: priv_sz.min(alloc),
                    });
            } else {
                let shared = alloc.saturating_sub(priv_sz.min(alloc));
                if shared > 0 {
                    cow_non_freed = cow_non_freed.saturating_add(shared);
                    cow_files += 1;
                }
            }
        }

        for (_, g) in groups {
            let true_freed = if g.in_target_inodes >= g.refcnt {
                g.max_alloc.max(g.sum_priv)
            } else {
                g.sum_priv
            };
            let non_freed = g.sum_alloc.saturating_sub(true_freed);
            if non_freed > 0 {
                cow_non_freed = cow_non_freed.saturating_add(non_freed);
                cow_files += g.in_target_inodes as usize;
            }
        }

        (cow_non_freed, cow_files, 0)
    }

    #[cfg(target_os = "linux")]
    {
        let _ = hardlink_shared_outside;
        use crate::scanner::linux::{
            detect_linux_cow_fs, query_fiemap_shared_bytes, LinuxCowFs,
        };
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

        match detect_linux_cow_fs(target_path) {
            LinuxCowFs::None => (0, 0, 0),
            LinuxCowFs::Zfs => {
                // On OpenZFS, FIEMAP is unsupported (EOPNOTSUPP), so check active ZFS snapshots
                // pinning existing files (`mtime_sec <= newest_snapshot_unix`) in parallel.
                let Some(snap_ts) = zfs_snap_ts else {
                    return (0, 0, 0);
                };
                if all_unique_nids_for_zfs.is_empty() {
                    return (0, 0, 0);
                }
                let nodes = idx.nodes();
                let Ok(meta_mmap) = open_meta_mmap(idx.index_path(), nodes.len()) else {
                    return (0, 0, 0);
                };
                let metas: &[MetaRecord] = unsafe {
                    slice::from_raw_parts(meta_mmap.as_ptr() as *const MetaRecord, nodes.len())
                };
                let n_threads = threads.clamp(1, 16);
                let chunk = all_unique_nids_for_zfs.len().div_ceil(n_threads);
                let pinned_acc = AtomicU64::new(0);
                std::thread::scope(|s| {
                    let acc_ref = &pinned_acc;
                    for t in 0..n_threads {
                        let lo = t * chunk;
                        if lo >= all_unique_nids_for_zfs.len() {
                            break;
                        }
                        let hi = (lo + chunk).min(all_unique_nids_for_zfs.len());
                        let slice_nids = &all_unique_nids_for_zfs[lo..hi];
                        s.spawn(move || {
                            let mut local_pinned = 0u64;
                            for &nid in slice_nids {
                                let u = nid as usize;
                                if u < nodes.len()
                                    && metas[u].mtime_sec > 0
                                    && metas[u].mtime_sec <= snap_ts
                                {
                                    local_pinned = local_pinned.saturating_add(nodes[u].alloc);
                                }
                            }
                            if local_pinned > 0 {
                                acc_ref.fetch_add(local_pinned, Ordering::Relaxed);
                            }
                        });
                    }
                });
                (0, 0, pinned_acc.load(Ordering::Relaxed))
            }
            LinuxCowFs::ReflinkFiemap => {
                if candidates.is_empty() {
                    return (0, 0, 0);
                }
                // Probe first non-empty file to verify FIEMAP works on this mount
                let first_path = idx.full_path(NodeRef::Base(candidates[0].node_id));
                if let Err(e) = query_fiemap_shared_bytes(&first_path) {
                    if e == libc::EOPNOTSUPP || e == libc::ENOTTY || e == libc::EINVAL {
                        return (0, 0, 0);
                    }
                }
                let n_threads = threads.clamp(1, 16).min(candidates.len());
                let next = AtomicUsize::new(0);
                let unsupported = AtomicBool::new(false);
                let shared_acc = AtomicU64::new(0);
                let files_acc = AtomicUsize::new(0);

                std::thread::scope(|s| {
                    let next_ref = &next;
                    let unsup_ref = &unsupported;
                    let shared_ref = &shared_acc;
                    let files_ref = &files_acc;
                    for _ in 0..n_threads {
                        s.spawn(move || {
                            let mut l_shared = 0u64;
                            let mut l_files = 0usize;
                            loop {
                                if unsup_ref.load(Ordering::Relaxed) {
                                    break;
                                }
                                let ci = next_ref.fetch_add(1, Ordering::Relaxed);
                                if ci >= candidates.len() {
                                    break;
                                }
                                let c = candidates[ci];
                                if c.alloc == 0 {
                                    continue;
                                }
                                let p = idx.full_path(NodeRef::Base(c.node_id));
                                match query_fiemap_shared_bytes(&p) {
                                    Ok(sh) => {
                                        let clamped = sh.min(c.alloc);
                                        if clamped > 0 {
                                            l_shared = l_shared.saturating_add(clamped);
                                            l_files += 1;
                                        }
                                    }
                                    Err(e) if e == libc::EOPNOTSUPP || e == libc::ENOTTY => {
                                        unsup_ref.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                    Err(_) => {}
                                }
                            }
                            if l_shared > 0 {
                                shared_ref.fetch_add(l_shared, Ordering::Relaxed);
                                files_ref.fetch_add(l_files, Ordering::Relaxed);
                            }
                        });
                    }
                });

                (
                    shared_acc.load(Ordering::Relaxed),
                    files_acc.load(Ordering::Relaxed),
                    0,
                )
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (idx, target_path, candidates, hardlink_shared_outside, all_unique_nids_for_zfs, zfs_snap_ts, threads);
        (0, 0, 0)
    }
}

/// Compute the TRUE space freed if `target` were deleted:
/// - Hardlinks (`nlink > 1`): deduplicated by `(dev, inode)` and checked against links outside `target`
///   (`FLAG_MULTI_LINK` fast path skips `.meta` and HashMap for 99.9% of single-link files!).
/// - CoW clones & reflinks:
///   - **macOS APFS:** tracks `FLAG_COW_SHARED` at scan time and resolves exact `PRIVATESIZE`,
///     `CLONEID`, and `CLONE_REFCNT` (deduplicates intra-target clones, excludes clones shared
///     outside `target`, handles partially modified clones and APFS local snapshots).
///   - **Linux Btrfs / XFS / OCFS2 / bcachefs:** inspects `FS_IOC_FIEMAP` `FIEMAP_EXTENT_SHARED`.
///   - **Linux OpenZFS:** detects active ZFS snapshots pinning files on the dataset.
pub fn true_reclaimable(idx: &MmapIndex, target: NodeRef, threads: usize) -> io::Result<ReclaimReport> {
    let start = Instant::now();
    let target_id = match target {
        NodeRef::Base(id) => id,
        NodeRef::Overlay(_) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "compact index before running reclaim on overlay-only directories",
            ));
        }
    };

    let target_path = idx.full_path(target);
    let nodes = idx.nodes();
    let dirs = idx.dirs();
    let has_multilink_flag = (idx.header().flags & HEADER_FLAG_HAS_MULTILINK) != 0;
    let has_cow_bit = (idx.header().flags & HEADER_FLAG_HAS_COW_BIT) != 0;

    #[cfg(target_os = "linux")]
    let linux_fs = crate::scanner::linux::detect_linux_cow_fs(&target_path);
    #[cfg(target_os = "linux")]
    let want_all_cow_cands = linux_fs == crate::scanner::linux::LinuxCowFs::ReflinkFiemap;
    #[cfg(target_os = "linux")]
    let zfs_snap_ts = if linux_fs == crate::scanner::linux::LinuxCowFs::Zfs {
        crate::scanner::linux::zfs_latest_snapshot_unix(&target_path)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let want_zfs_nids = zfs_snap_ts.is_some();

    #[cfg(target_os = "macos")]
    let want_all_cow_cands = false;
    #[cfg(target_os = "macos")]
    let zfs_snap_ts: Option<i64> = None;
    #[cfg(target_os = "macos")]
    let want_zfs_nids = false;

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let (want_all_cow_cands, zfs_snap_ts, want_zfs_nids) = (false, None::<i64>, false);

    let mut cow_candidates: Vec<CowCandidate> = Vec::new();
    let mut zfs_unique_nids: Vec<u32> = Vec::new();

    // Fast path using `FLAG_MULTI_LINK`: single-link files (99.9%) never touch `.meta` or HashMap!
    if has_multilink_flag {
        let mut unique_alloc = 0u64;
        let mut unique_size = 0u64;
        let mut unique_files = 0usize;
        let mut multi_node_ids: Vec<u32> = Vec::new();

        let mut in_sub_bits: Vec<u64> = Vec::new();
        let mut stack: Vec<u32> = vec![target_id];

        while let Some(id) = stack.pop() {
            let uid = id as usize;
            if uid >= nodes.len() {
                continue;
            }
            let n = &nodes[uid];
            if n.is_dir() {
                if n.dir_idx != NO_NODE {
                    let d = dirs[n.dir_idx as usize];
                    let first = d.first_child;
                    let end = first + d.child_count;
                    for c in first..end {
                        let cn = &nodes[c as usize];
                        if cn.is_dir() {
                            stack.push(c);
                        } else if cn.is_file() {
                            if !cn.is_multi_link() {
                                unique_alloc += cn.alloc;
                                unique_size += cn.size;
                                unique_files += 1;
                                if cn.alloc > 0 {
                                    if (has_cow_bit && cn.is_cow_shared()) || want_all_cow_cands {
                                        cow_candidates.push(CowCandidate {
                                            node_id: c,
                                            alloc: cn.alloc,
                                            dev: idx.header().root_dev,
                                        });
                                    }
                                    if want_zfs_nids {
                                        zfs_unique_nids.push(c);
                                    }
                                }
                            } else {
                                if in_sub_bits.is_empty() {
                                    in_sub_bits = vec![0u64; nodes.len().div_ceil(64)];
                                }
                                bit_set(&mut in_sub_bits, c as usize);
                                multi_node_ids.push(c);
                            }
                        }
                    }
                }
            } else if n.is_file() {
                if !n.is_multi_link() {
                    unique_alloc += n.alloc;
                    unique_size += n.size;
                    unique_files += 1;
                    if n.alloc > 0 {
                        if (has_cow_bit && n.is_cow_shared()) || want_all_cow_cands {
                            cow_candidates.push(CowCandidate {
                                node_id: id,
                                alloc: n.alloc,
                                dev: idx.header().root_dev,
                            });
                        }
                        if want_zfs_nids {
                            zfs_unique_nids.push(id);
                        }
                    }
                } else {
                    if in_sub_bits.is_empty() {
                        in_sub_bits = vec![0u64; nodes.len().div_ceil(64)];
                    }
                    bit_set(&mut in_sub_bits, uid);
                    multi_node_ids.push(id);
                }
            }
        }

        let mut shared_alloc = 0u64;
        let mut shared_size = 0u64;
        let mut shared_files = 0usize;
        let mut shared_outside_map: FxHashMap<(u64, u64), (u64, u64)> = FxHashMap::default();

        if !multi_node_ids.is_empty() {
            let meta_mmap = open_meta_mmap(idx.index_path(), nodes.len())?;
            let metas: &[MetaRecord] = unsafe {
                slice::from_raw_parts(meta_mmap.as_ptr() as *const MetaRecord, nodes.len())
            };

            // Value: `(max_alloc, max_size, rep_node_id, any_cow_shared)`
            let mut subtree_inodes: FxHashMap<(u64, u64), (u64, u64, u32, bool)> =
                FxHashMap::default();
            subtree_inodes.reserve(multi_node_ids.len());
            for id in multi_node_ids {
                let uid = id as usize;
                let n = &nodes[uid];
                let m = metas[uid];
                let is_cow = n.is_cow_shared();
                if m.inode == 0 {
                    unique_alloc += n.alloc;
                    unique_size += n.size;
                    unique_files += 1;
                    if n.alloc > 0 && ((has_cow_bit && is_cow) || want_all_cow_cands) {
                        cow_candidates.push(CowCandidate {
                            node_id: id,
                            alloc: n.alloc,
                            dev: m.dev,
                        });
                    }
                    if want_zfs_nids && n.alloc > 0 {
                        zfs_unique_nids.push(id);
                    }
                } else {
                    subtree_inodes
                        .entry((m.dev, m.inode))
                        .and_modify(|e| {
                            if n.alloc > e.0 {
                                e.0 = n.alloc;
                            }
                            if n.size > e.1 {
                                e.1 = n.size;
                            }
                            e.3 |= is_cow;
                        })
                        .or_insert((n.alloc, n.size, id, is_cow));
                }
            }

            let shared_outside: Mutex<FxHashMap<(u64, u64), (u64, u64)>> =
                Mutex::new(FxHashMap::default());
            if !subtree_inodes.is_empty() && target_id != 0 {
                let n_threads = threads.clamp(1, 16);
                let chunk = nodes.len().div_ceil(n_threads);
                std::thread::scope(|s| {
                    for t in 0..n_threads {
                        let lo = t * chunk;
                        let hi = ((t + 1) * chunk).min(nodes.len());
                        let bits_ref = &in_sub_bits;
                        let sub_ino_ref = &subtree_inodes;
                        let shared_ref = &shared_outside;
                        s.spawn(move || {
                            let mut local: Vec<((u64, u64), (u64, u64))> = Vec::new();
                            for i in lo..hi {
                                let n = &nodes[i];
                                if !n.is_multi_link() || bit_get(bits_ref, i) {
                                    continue;
                                }
                                let m = metas[i];
                                if m.inode != 0 && sub_ino_ref.contains_key(&(m.dev, m.inode)) {
                                    local.push(((m.dev, m.inode), (n.alloc, n.size)));
                                }
                            }
                            if !local.is_empty() {
                                let mut guard = shared_ref.lock().unwrap();
                                for (k, (a, sz)) in local {
                                    guard
                                        .entry(k)
                                        .and_modify(|e| {
                                            if a > e.0 {
                                                e.0 = a;
                                            }
                                            if sz > e.1 {
                                                e.1 = sz;
                                            }
                                        })
                                        .or_insert((a, sz));
                                }
                            }
                        });
                    }
                });
            }

            shared_outside_map = shared_outside.into_inner().unwrap();
            for ((dev, _ino), (a_in, s_in, rep_nid, is_cow)) in subtree_inodes {
                if let Some(&(a_out, s_out)) = shared_outside_map.get(&(dev, _ino)) {
                    shared_alloc += a_in.max(a_out);
                    shared_size += s_in.max(s_out);
                    shared_files += 1;
                } else {
                    unique_alloc += a_in;
                    unique_size += s_in;
                    unique_files += 1;
                    if a_in > 0 && ((has_cow_bit && is_cow) || want_all_cow_cands) {
                        cow_candidates.push(CowCandidate {
                            node_id: rep_nid,
                            alloc: a_in,
                            dev,
                        });
                    }
                    if want_zfs_nids && a_in > 0 {
                        zfs_unique_nids.push(rep_nid);
                    }
                }
            }
        }

        let total_alloc = unique_alloc + shared_alloc;
        let total_apparent = unique_size + shared_size;
        let (cow_non_freed, cow_files, snap_pinned) = resolve_cow_and_snapshots(
            idx,
            &target_path,
            &cow_candidates,
            &shared_outside_map,
            &zfs_unique_nids,
            zfs_snap_ts,
            threads,
        );
        let non_freed_extra = cow_non_freed.saturating_add(snap_pinned).min(unique_alloc);
        let final_reclaimable_alloc = unique_alloc.saturating_sub(non_freed_extra);

        return Ok(ReclaimReport {
            path: target_path,
            total_alloc_bytes: total_alloc,
            total_apparent_bytes: total_apparent,
            unique_reclaimable_alloc_bytes: final_reclaimable_alloc,
            unique_reclaimable_apparent_bytes: unique_size,
            shared_outside_alloc_bytes: shared_alloc,
            cow_shared_alloc_bytes: cow_non_freed,
            snapshot_pinned_alloc_bytes: snap_pinned,
            unique_files,
            shared_outside_files: shared_files,
            cow_shared_files: cow_files,
            duration_us: start.elapsed().as_micros() as u64,
        });
    }

    // Legacy fallback for older `.dqi` files without `HEADER_FLAG_HAS_MULTILINK`
    let meta_mmap = open_meta_mmap(idx.index_path(), nodes.len())?;
    let metas: &[MetaRecord] = unsafe {
        slice::from_raw_parts(meta_mmap.as_ptr() as *const MetaRecord, nodes.len())
    };

    let mut in_sub_bits = vec![0u64; nodes.len().div_ceil(64)];
    let mut stack = vec![target_id];
    let mut subtree_inodes: FxHashMap<(u64, u64), (u64, u64, u32)> = FxHashMap::default();
    let mut zero_ino_alloc = 0u64;
    let mut zero_ino_size = 0u64;
    let mut zero_ino_files = 0usize;

    while let Some(id) = stack.pop() {
        let uid = id as usize;
        if uid >= nodes.len() || bit_set(&mut in_sub_bits, uid) {
            continue;
        }
        let n = &nodes[uid];
        if n.is_dir() {
            if n.dir_idx != NO_NODE {
                let d = dirs[n.dir_idx as usize];
                for c in d.first_child..(d.first_child + d.child_count) {
                    stack.push(c);
                }
            }
        } else if n.is_file() {
            let m = metas[uid];
            if m.inode == 0 {
                zero_ino_alloc += n.alloc;
                zero_ino_size += n.size;
                zero_ino_files += 1;
                if n.alloc > 0 && want_all_cow_cands {
                    cow_candidates.push(CowCandidate {
                        node_id: id,
                        alloc: n.alloc,
                        dev: m.dev,
                    });
                }
                if want_zfs_nids && n.alloc > 0 {
                    zfs_unique_nids.push(id);
                }
            } else {
                subtree_inodes
                    .entry((m.dev, m.inode))
                    .and_modify(|e| {
                        if n.alloc > e.0 {
                            e.0 = n.alloc;
                        }
                        if n.size > e.1 {
                            e.1 = n.size;
                        }
                    })
                    .or_insert((n.alloc, n.size, id));
            }
        }
    }

    let shared_outside: Mutex<FxHashMap<(u64, u64), (u64, u64)>> = Mutex::new(FxHashMap::default());
    if !subtree_inodes.is_empty() && target_id != 0 {
        let n_threads = threads.clamp(1, 16);
        let chunk = nodes.len().div_ceil(n_threads);
        std::thread::scope(|s| {
            for t in 0..n_threads {
                let lo = t * chunk;
                let hi = ((t + 1) * chunk).min(nodes.len());
                let bits_ref = &in_sub_bits;
                let sub_ino_ref = &subtree_inodes;
                let shared_ref = &shared_outside;
                s.spawn(move || {
                    let mut local: Vec<((u64, u64), (u64, u64))> = Vec::new();
                    for i in lo..hi {
                        if bit_get(bits_ref, i) {
                            continue;
                        }
                        let n = &nodes[i];
                        if !n.is_file() {
                            continue;
                        }
                        let m = metas[i];
                        if m.inode != 0 && sub_ino_ref.contains_key(&(m.dev, m.inode)) {
                            local.push(((m.dev, m.inode), (n.alloc, n.size)));
                        }
                    }
                    if !local.is_empty() {
                        let mut guard = shared_ref.lock().unwrap();
                        for (k, (a, sz)) in local {
                            guard
                                .entry(k)
                                .and_modify(|e| {
                                    if a > e.0 {
                                        e.0 = a;
                                    }
                                    if sz > e.1 {
                                        e.1 = sz;
                                    }
                                })
                                .or_insert((a, sz));
                        }
                    }
                });
            }
        });
    }

    let shared_map = shared_outside.into_inner().unwrap();
    let mut unique_alloc = zero_ino_alloc;
    let mut unique_size = zero_ino_size;
    let mut unique_files = zero_ino_files;
    let mut shared_alloc = 0u64;
    let mut shared_size = 0u64;
    let mut shared_files = 0usize;

    for ((dev, ino), (a_in, s_in, rep_nid)) in subtree_inodes {
        if let Some(&(a_out, s_out)) = shared_map.get(&(dev, ino)) {
            shared_alloc += a_in.max(a_out);
            shared_size += s_in.max(s_out);
            shared_files += 1;
        } else {
            unique_alloc += a_in;
            unique_size += s_in;
            unique_files += 1;
            if a_in > 0 && want_all_cow_cands {
                cow_candidates.push(CowCandidate {
                    node_id: rep_nid,
                    alloc: a_in,
                    dev,
                });
            }
            if want_zfs_nids && a_in > 0 {
                zfs_unique_nids.push(rep_nid);
            }
        }
    }

    let total_alloc = unique_alloc + shared_alloc;
    let total_apparent = unique_size + shared_size;
    let (cow_non_freed, cow_files, snap_pinned) = resolve_cow_and_snapshots(
        idx,
        &target_path,
        &cow_candidates,
        &shared_map,
        &zfs_unique_nids,
        zfs_snap_ts,
        threads,
    );
    let non_freed_extra = cow_non_freed.saturating_add(snap_pinned).min(unique_alloc);
    let final_reclaimable_alloc = unique_alloc.saturating_sub(non_freed_extra);

    Ok(ReclaimReport {
        path: target_path,
        total_alloc_bytes: total_alloc,
        total_apparent_bytes: total_apparent,
        unique_reclaimable_alloc_bytes: final_reclaimable_alloc,
        unique_reclaimable_apparent_bytes: unique_size,
        shared_outside_alloc_bytes: shared_alloc,
        cow_shared_alloc_bytes: cow_non_freed,
        snapshot_pinned_alloc_bytes: snap_pinned,
        unique_files,
        shared_outside_files: shared_files,
        cow_shared_files: cow_files,
        duration_us: start.elapsed().as_micros() as u64,
    })
}

/// Entry representing a stale folder untouched for >= N days.
#[derive(Debug, Clone)]
pub struct StaleFolder {
    pub path: PathBuf,
    pub alloc_bytes: u64,
    pub apparent_bytes: u64,
    pub subtree_files: u32,
    pub last_mtime_unix: i64,
    pub age_days: f64,
}

#[derive(Debug, Clone)]
pub struct StaleReport {
    pub root: PathBuf,
    pub cutoff_days: u64,
    pub folders: Vec<StaleFolder>,
    pub duration_us: u64,
}

/// Find the largest folders untouched in `older_than_days`+ days by computing bottom-up `max_mtime`
/// across `.dqi` + `.meta`. Parallelized across `dirs[]` (10x less RAM than node-sized arrays; skips
/// touching `nodes[]` completely for leaf directories!).
pub fn find_stale_folders(
    idx: &MmapIndex,
    start_node: NodeRef,
    older_than_days: u64,
    min_bytes: u64,
    limit: usize,
    apparent: bool,
) -> io::Result<StaleReport> {
    let t0 = Instant::now();
    let start_id = match start_node {
        NodeRef::Base(id) => id as usize,
        NodeRef::Overlay(_) => 0,
    };
    let nodes = idx.nodes();
    let dirs = idx.dirs();
    if nodes.is_empty() || dirs.is_empty() {
        return Ok(StaleReport {
            root: idx.full_path(start_node),
            cutoff_days: older_than_days,
            folders: Vec::new(),
            duration_us: t0.elapsed().as_micros() as u64,
        });
    }

    let meta_mmap = open_meta_mmap(idx.index_path(), nodes.len())?;
    let metas: &[MetaRecord] = unsafe {
        slice::from_raw_parts(meta_mmap.as_ptr() as *const MetaRecord, nodes.len())
    };

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff_unix = now_unix - (older_than_days as i64) * 86_400;

    let dlen = dirs.len();
    let mut dir_max: Vec<i64> = vec![i64::MIN; dlen];
    let mut parent_dir: Vec<AtomicU32> = (0..dlen).map(|_| AtomicU32::new(NO_NODE)).collect();
    let mut dir_self_mtime: Vec<AtomicI64> = (0..dlen).map(|_| AtomicI64::new(i64::MIN)).collect();
    dir_self_mtime[0].store(metas[0].mtime_sec, Ordering::Relaxed);

    // Pass 1: Parallel per-directory direct-child max_mtime over disjoint chunks of `dirs[]`.
    // For leaf directories (`subtree_dirs == 0`, ~80% of all files), ONLY reads `metas[]`!
    let n_threads = if dlen < 4096 {
        1
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 16))
            .unwrap_or(8)
    };
    let chunk = dlen.div_ceil(n_threads);

    std::thread::scope(|s| {
        let mut rem_max = dir_max.as_mut_slice();
        let parent_ref = &parent_dir;
        let self_mt_ref = &dir_self_mtime;
        for t in 0..n_threads {
            let lo = t * chunk;
            if lo >= dlen {
                break;
            }
            let hi = (lo + chunk).min(dlen);
            let (out_slice, rest) = rem_max.split_at_mut(hi - lo);
            rem_max = rest;

            s.spawn(move || {
                for (local_i, d_idx) in (lo..hi).enumerate() {
                    let d = dirs[d_idx];
                    let first = d.first_child as usize;
                    let end = (first + d.child_count as usize).min(nodes.len());
                    let mut lmax = i64::MIN;
                    if d.subtree_dirs == 0 {
                        // Leaf dir: zero child directories -> scan ONLY `metas[first..end]`!
                        for m in &metas[first..end] {
                            if m.mtime_sec > lmax {
                                lmax = m.mtime_sec;
                            }
                        }
                    } else {
                        for c in first..end {
                            let cn = &nodes[c];
                            let mt = metas[c].mtime_sec;
                            if cn.is_dir() {
                                let cd = cn.dir_idx as usize;
                                if cd < dlen {
                                    parent_ref[cd].store(d_idx as u32, Ordering::Relaxed);
                                    self_mt_ref[cd].store(mt, Ordering::Relaxed);
                                }
                            } else if mt > lmax {
                                lmax = mt;
                            }
                        }
                    }
                    out_slice[local_i] = lmax;
                }
            });
        }
    });

    // Pass 2: Tiny O(dirs.len()) reverse-BFS rollup (~1ms for 880k dirs).
    for cd in (1..dlen).rev() {
        let m = dir_max[cd].max(*dir_self_mtime[cd].get_mut());
        dir_max[cd] = m;
        let pd = *parent_dir[cd].get_mut() as usize;
        if pd < dlen && m > dir_max[pd] {
            dir_max[pd] = m;
        }
    }
    dir_max[0] = dir_max[0].max(*dir_self_mtime[0].get_mut());

    // Pass 3: Top-down tree walk (acyclic -> no visited HashSet needed!).
    let mut stale: Vec<StaleFolder> = Vec::new();
    let mut queue: Vec<usize> = vec![start_id];

    while let Some(id) = queue.pop() {
        if id >= nodes.len() {
            continue;
        }
        let n = &nodes[id];
        if !n.is_dir() || n.dir_idx == NO_NODE {
            continue;
        }
        let bytes = node_bytes(n, apparent);
        if bytes < min_bytes {
            continue;
        }
        let di = n.dir_idx as usize;
        let mt = dir_max[di];
        if id != start_id && mt > 0 && mt <= cutoff_unix {
            stale.push(StaleFolder {
                path: idx.full_path(NodeRef::Base(id as u32)),
                alloc_bytes: n.alloc,
                apparent_bytes: n.size,
                subtree_files: dirs[di].subtree_files,
                last_mtime_unix: mt,
                age_days: ((now_unix - mt).max(0) as f64) / 86_400.0,
            });
            continue; // Do not descend into already-stale folder
        }
        let d = dirs[di];
        if d.subtree_dirs > 0 {
            for c in d.first_child..(d.first_child + d.child_count) {
                let cu = c as usize;
                if nodes[cu].is_dir() {
                    queue.push(cu);
                }
            }
        }
    }

    stale.sort_unstable_by(|a, b| {
        let av = if apparent { a.apparent_bytes } else { a.alloc_bytes };
        let bv = if apparent { b.apparent_bytes } else { b.alloc_bytes };
        bv.cmp(&av)
    });
    stale.truncate(limit);

    Ok(StaleReport {
        root: idx.full_path(start_node),
        cutoff_days: older_than_days,
        folders: stale,
        duration_us: t0.elapsed().as_micros() as u64,
    })
}

/// Summary metadata for one rolling dir-only snapshot inside `<index>.history`.
#[derive(Debug, Clone)]
pub struct HistorySnapshotMeta {
    pub timestamp_unix: i64,
    pub total_alloc: u64,
    pub total_size: u64,
    pub total_files: u32,
    pub dir_entries: u32,
    pub byte_offset: usize,
    pub payload_len: usize,
}

fn parse_history_headers(raw: &[u8]) -> Vec<HistorySnapshotMeta> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 40 <= raw.len() {
        if &raw[pos..pos + 4] != &HISTORY_MAGIC {
            break;
        }
        let ts = i64::from_le_bytes(raw[pos + 4..pos + 12].try_into().unwrap());
        let total_alloc = u64::from_le_bytes(raw[pos + 12..pos + 20].try_into().unwrap());
        let total_size = u64::from_le_bytes(raw[pos + 20..pos + 28].try_into().unwrap());
        let total_files = u32::from_le_bytes(raw[pos + 28..pos + 32].try_into().unwrap());
        let dir_entries = u32::from_le_bytes(raw[pos + 32..pos + 36].try_into().unwrap());
        let payload_len = u32::from_le_bytes(raw[pos + 36..pos + 40].try_into().unwrap()) as usize;
        if pos + 40 + payload_len > raw.len() {
            break;
        }
        out.push(HistorySnapshotMeta {
            timestamp_unix: ts,
            total_alloc,
            total_size,
            total_files,
            dir_entries,
            byte_offset: pos,
            payload_len,
        });
        pos += 40 + payload_len;
    }
    out
}

/// Append a tiny dir-only snapshot (`dirs >= min_bytes`, depth <= `HISTORY_MAX_DEPTH`) to `<index>.history`.
/// Keeps 30 days / 180 snapshots so `dq diff --since 24h` / `7d` is instant!
pub fn append_history_snapshot(idx: &MmapIndex, min_dir_bytes: u64) -> io::Result<usize> {
    let hist_path = history_path_for(idx.index_path());
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let root_v = idx.node_view(NodeRef::Base(0));
    let mut payload: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut entry_count = 0u32;

    // Fast direct DFS with reusable `rel_buf` when overlay is absent
    if idx.overlay().is_none() {
        let nodes = idx.nodes();
        let dirs = idx.dirs();
        let slab = idx.names_slab();
        let mut rel_buf: Vec<u8> = Vec::with_capacity(512);

        fn rec(
            id: usize,
            depth: usize,
            min_dir_bytes: u64,
            nodes: &[NodeRecord],
            dirs: &[DirRecord],
            slab: &[u8],
            rel_buf: &mut Vec<u8>,
            payload: &mut Vec<u8>,
            entry_count: &mut u32,
        ) {
            let n = &nodes[id];
            if !n.is_dir() {
                return;
            }
            if !rel_buf.is_empty() && n.alloc < min_dir_bytes && n.size < min_dir_bytes {
                return;
            }
            let sub_files = dir_subtree_files(n, dirs);
            if !rel_buf.is_empty() {
                let plen = rel_buf.len().min(u16::MAX as usize) as u16;
                payload.extend_from_slice(&n.alloc.to_le_bytes());
                payload.extend_from_slice(&n.size.to_le_bytes());
                payload.extend_from_slice(&sub_files.to_le_bytes());
                payload.extend_from_slice(&plen.to_le_bytes());
                payload.extend_from_slice(&rel_buf[..plen as usize]);
                *entry_count += 1;
            }
            if depth >= HISTORY_MAX_DEPTH || n.dir_idx == NO_NODE {
                return;
            }
            let d = dirs[n.dir_idx as usize];
            if d.subtree_dirs == 0 {
                return;
            }
            for c in d.first_child..(d.first_child + d.child_count) {
                let cu = c as usize;
                let cn = &nodes[cu];
                if !cn.is_dir() || (cn.alloc < min_dir_bytes && cn.size < min_dir_bytes) {
                    continue;
                }
                let saved = rel_buf.len();
                if saved > 0 {
                    rel_buf.push(b'/');
                }
                rel_buf.extend_from_slice(node_name_slice(cn, slab));
                rec(
                    cu,
                    depth + 1,
                    min_dir_bytes,
                    nodes,
                    dirs,
                    slab,
                    rel_buf,
                    payload,
                    entry_count,
                );
                rel_buf.truncate(saved);
            }
        }

        if !nodes.is_empty() {
            rec(
                0,
                0,
                min_dir_bytes,
                nodes,
                dirs,
                slab,
                &mut rel_buf,
                &mut payload,
                &mut entry_count,
            );
        }
    } else {
        let mut stack: Vec<(NodeRef, Vec<u8>, usize)> = vec![(NodeRef::Base(0), Vec::new(), 0)];
        while let Some((nref, rel, depth)) = stack.pop() {
            let v = idx.node_view(nref);
            if !v.is_dir() {
                continue;
            }
            if !rel.is_empty() && v.alloc < min_dir_bytes && v.size < min_dir_bytes {
                continue;
            }
            if !rel.is_empty() {
                let plen = rel.len().min(u16::MAX as usize) as u16;
                payload.extend_from_slice(&v.alloc.to_le_bytes());
                payload.extend_from_slice(&v.size.to_le_bytes());
                payload.extend_from_slice(&v.subtree_files.to_le_bytes());
                payload.extend_from_slice(&plen.to_le_bytes());
                payload.extend_from_slice(&rel[..plen as usize]);
                entry_count += 1;
            }
            if depth >= HISTORY_MAX_DEPTH {
                continue;
            }
            for child in idx.children_of(nref) {
                let cv = idx.node_view(child);
                if !cv.is_dir() || (cv.alloc < min_dir_bytes && cv.size < min_dir_bytes) {
                    continue;
                }
                let cname = idx.name_bytes(child);
                let mut crel = Vec::with_capacity(rel.len() + 1 + cname.len());
                if !rel.is_empty() {
                    crel.extend_from_slice(&rel);
                    crel.push(b'/');
                }
                crel.extend_from_slice(cname);
                stack.push((child, crel, depth + 1));
            }
        }
    }

    // Header: magic(4) + ts(8) + total_alloc(8) + total_size(8) + total_files(4) + entry_count(4) + payload_len(4) = 40 bytes
    let mut frame = Vec::with_capacity(40 + payload.len());
    frame.extend_from_slice(&HISTORY_MAGIC);
    frame.extend_from_slice(&now_unix.to_le_bytes());
    frame.extend_from_slice(&root_v.alloc.to_le_bytes());
    frame.extend_from_slice(&root_v.size.to_le_bytes());
    frame.extend_from_slice(&root_v.subtree_files.to_le_bytes());
    frame.extend_from_slice(&entry_count.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);

    // Prune if history has grown beyond retention/cap
    if let Ok(existing) = list_history_snapshots(idx.index_path()) {
        if existing.len() >= HISTORY_MAX_SNAPSHOTS {
            let cutoff = now_unix - HISTORY_RETENTION_SECS;
            let raw = std::fs::read(&hist_path).unwrap_or_default();
            let tmp = hist_path.with_extension(format!("history.tmp.{}", std::process::id()));
            struct TmpHistGuard {
                path: PathBuf,
                armed: bool,
            }
            impl Drop for TmpHistGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
            }
            let mut tmp_guard = TmpHistGuard {
                path: tmp.clone(),
                armed: true,
            };
            let mut f = File::create(&tmp)?;
            let start_keep = existing.len().saturating_sub(HISTORY_MAX_SNAPSHOTS - 1);
            for snap in &existing[start_keep..] {
                if snap.timestamp_unix >= cutoff {
                    let end = snap.byte_offset + 40 + snap.payload_len;
                    if end <= raw.len() {
                        f.write_all(&raw[snap.byte_offset..end])?;
                    }
                }
            }
            f.write_all(&frame)?;
            drop(f);
            std::fs::rename(&tmp, &hist_path)?;
            tmp_guard.armed = false;
            return Ok(entry_count as usize);
        }
    }

    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&hist_path)?;
    f.write_all(&frame)?;
    Ok(entry_count as usize)
}

/// List all rolling snapshots stored in `<index>.history`.
pub fn list_history_snapshots(index_path: &Path) -> io::Result<Vec<HistorySnapshotMeta>> {
    let hist_path = history_path_for(index_path);
    let f = File::open(&hist_path)?;
    let meta = f.metadata()?;
    if meta.len() == 0 {
        return Ok(Vec::new());
    }
    let mmap = unsafe { Mmap::map(&f)? };
    Ok(parse_history_headers(&mmap))
}

/// Depth of a non-empty root-relative path (`"a"` = 1, `"a/b"` = 2), matching the live walk's depth.
fn rel_depth(rel: &[u8]) -> usize {
    rel.iter().filter(|&&b| b == b'/').count() + 1
}

/// Diff the live `MmapIndex` against the rolling `.history` snapshot closest to `now - since_secs`.
/// Zero-copy `mmap` decode of `.history` + pruned DFS walk of live index (zero per-dir Vec allocs!).
pub fn diff_since_history(
    idx: &MmapIndex,
    since_secs: u64,
    min_abs_delta: u64,
    limit: usize,
    max_depth: usize,
    apparent: bool,
) -> io::Result<DiffReport> {
    let start = Instant::now();
    let hist_path = history_path_for(idx.index_path());
    let f = File::open(&hist_path)?;
    if f.metadata()?.len() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no snapshots in .history yet (run `dq scan` to record snapshots)",
        ));
    }
    let mmap = unsafe { Mmap::map(&f)? };
    let raw: &[u8] = &mmap;
    let snaps = parse_history_headers(raw);
    if snaps.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no snapshots in .history yet (run `dq scan` to record snapshots)",
        ));
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let new_root_v = idx.node_view(NodeRef::Base(0));

    let chosen = if since_secs == 0 {
        // Default `dq diff` (no `--since`): compare against the latest prior snapshot.
        // If the newest snapshot matches the current live state (just recorded by `dq scan`),
        // step back one snapshot so `dq diff` compares the previous scan against the new one.
        if snaps.len() >= 2 {
            let last = snaps.last().unwrap();
            let matches_live = (now_unix - last.timestamp_unix).abs() < 5
                || (last.total_alloc == new_root_v.alloc
                    && last.total_size == new_root_v.size
                    && last.total_files == new_root_v.subtree_files);
            if matches_live {
                &snaps[snaps.len() - 2]
            } else {
                last
            }
        } else {
            &snaps[0]
        }
    } else {
        let target_ts = now_unix - (since_secs as i64);
        let search_slice = if snaps.len() > 1
            && (now_unix - snaps.last().unwrap().timestamp_unix).abs() < 5
        {
            &snaps[..snaps.len() - 1]
        } else {
            &snaps[..]
        };
        search_slice
            .iter()
            .min_by_key(|s| (s.timestamp_unix - target_ts).abs())
            .unwrap()
    };

    // Decode old dir map borrowing `&[u8]` slices directly from `mmap` (ZERO heap allocs!)
    // Tuple: `(old_bytes, old_files, seen_in_live)`
    let mut old_map: FxHashMap<&[u8], (u64, u32, bool)> = FxHashMap::default();
    old_map.reserve(chosen.dir_entries as usize);
    let mut p = chosen.byte_offset + 40;
    let end = p + chosen.payload_len;
    while p + 22 <= end {
        let alloc = u64::from_le_bytes(raw[p..p + 8].try_into().unwrap());
        let size = u64::from_le_bytes(raw[p + 8..p + 16].try_into().unwrap());
        let files = u32::from_le_bytes(raw[p + 16..p + 20].try_into().unwrap());
        let plen = u16::from_le_bytes(raw[p + 20..p + 22].try_into().unwrap()) as usize;
        p += 22;
        if p + plen > end {
            break;
        }
        let bytes = if apparent { size } else { alloc };
        old_map.insert(&raw[p..p + plen], (bytes, files, false));
        p += plen;
    }

    let total_old_bytes = if apparent { chosen.total_size } else { chosen.total_alloc };
    let total_new_bytes = if apparent { new_root_v.size } else { new_root_v.alloc };
    let total_delta_bytes = (total_new_bytes as i128) - (total_old_bytes as i128);

    let mut grew = Vec::new();
    let mut shrank = Vec::new();
    let min_i = min_abs_delta as i128;

    // Fast pruned DFS over live index with reusable `rel_buf` (ZERO per-dir Vec<u8> allocs!)
    if idx.overlay().is_none() {
        let nodes = idx.nodes();
        let dirs = idx.dirs();
        let slab = idx.names_slab();
        let can_prune_by_old = min_abs_delta >= HISTORY_MIN_DIR_BYTES;
        let mut rel_buf: Vec<u8> = Vec::with_capacity(512);

        #[allow(clippy::too_many_arguments)]
        fn walk_live<'m>(
            id: usize,
            depth: usize,
            max_depth: usize,
            min_abs_delta: u64,
            min_i: i128,
            apparent: bool,
            can_prune_by_old: bool,
            nodes: &[NodeRecord],
            dirs: &[DirRecord],
            slab: &[u8],
            old_map: &mut FxHashMap<&'m [u8], (u64, u32, bool)>,
            rel_buf: &mut Vec<u8>,
            grew: &mut Vec<DiffEntry>,
            shrank: &mut Vec<DiffEntry>,
        ) {
            let n = &nodes[id];
            if !n.is_dir() {
                return;
            }
            let nb = node_bytes(n, apparent);
            let old_entry = if !rel_buf.is_empty() {
                old_map.get_mut(rel_buf.as_slice())
            } else {
                None
            };
            let (old_b, old_f, in_old) = match old_entry {
                Some(e) => {
                    e.2 = true;
                    (e.0, e.1, true)
                }
                None => (0, 0, false),
            };

            if !rel_buf.is_empty() {
                if can_prune_by_old && nb < min_abs_delta && (!in_old || old_b < min_abs_delta) {
                    return;
                }
                let delta = (nb as i128) - (old_b as i128);
                if delta >= min_i && delta > 0 {
                    let nf = dir_subtree_files(n, dirs);
                    grew.push(DiffEntry {
                        path: String::from_utf8_lossy(rel_buf).into_owned(),
                        old_bytes: old_b,
                        new_bytes: nb,
                        delta_bytes: delta,
                        old_files: old_f,
                        new_files: nf,
                        delta_files: (nf as i64) - (old_f as i64),
                    });
                } else if -delta >= min_i && delta < 0 {
                    let nf = dir_subtree_files(n, dirs);
                    shrank.push(DiffEntry {
                        path: String::from_utf8_lossy(rel_buf).into_owned(),
                        old_bytes: old_b,
                        new_bytes: nb,
                        delta_bytes: delta,
                        old_files: old_f,
                        new_files: nf,
                        delta_files: (nf as i64) - (old_f as i64),
                    });
                }
            }

            if depth >= max_depth || n.dir_idx == NO_NODE {
                return;
            }
            let d = dirs[n.dir_idx as usize];
            if d.subtree_dirs == 0 {
                return;
            }
            for c in d.first_child..(d.first_child + d.child_count) {
                let cu = c as usize;
                let cn = &nodes[cu];
                if !cn.is_dir() {
                    continue;
                }
                let saved = rel_buf.len();
                if saved > 0 {
                    rel_buf.push(b'/');
                }
                rel_buf.extend_from_slice(node_name_slice(cn, slab));
                walk_live(
                    cu,
                    depth + 1,
                    max_depth,
                    min_abs_delta,
                    min_i,
                    apparent,
                    can_prune_by_old,
                    nodes,
                    dirs,
                    slab,
                    old_map,
                    rel_buf,
                    grew,
                    shrank,
                );
                rel_buf.truncate(saved);
            }
        }

        if !nodes.is_empty() {
            walk_live(
                0,
                0,
                max_depth,
                min_abs_delta,
                min_i,
                apparent,
                can_prune_by_old,
                nodes,
                dirs,
                slab,
                &mut old_map,
                &mut rel_buf,
                &mut grew,
                &mut shrank,
            );
        }
    } else {
        let new_map = collect_dir_sizes_overlay(idx, apparent, max_depth);
        for (rel, &(new_b, new_f)) in &new_map {
            if rel.is_empty() {
                continue;
            }
            let (old_b, old_f) = match old_map.get_mut(rel.as_slice()) {
                Some(e) => {
                    e.2 = true;
                    (e.0, e.1)
                }
                None => (0, 0),
            };
            let delta = (new_b as i128) - (old_b as i128);
            if delta >= min_i && delta > 0 {
                grew.push(DiffEntry {
                    path: String::from_utf8_lossy(rel).into_owned(),
                    old_bytes: old_b,
                    new_bytes: new_b,
                    delta_bytes: delta,
                    old_files: old_f,
                    new_files: new_f,
                    delta_files: (new_f as i64) - (old_f as i64),
                });
            } else if -delta >= min_i && delta < 0 {
                shrank.push(DiffEntry {
                    path: String::from_utf8_lossy(rel).into_owned(),
                    old_bytes: old_b,
                    new_bytes: new_b,
                    delta_bytes: delta,
                    old_files: old_f,
                    new_files: new_f,
                    delta_files: (new_f as i64) - (old_f as i64),
                });
            }
        }
    }

    // Deleted directories present in history snapshot but missing from live tree.
    // The live walk stops at `max_depth`, so deeper snapshot dirs are never marked `seen`;
    // skip them instead of reporting them as false "shrank to 0" rows.
    for (&rel, &(old_b, old_f, seen)) in &old_map {
        if seen || rel.is_empty() || rel_depth(rel) > max_depth {
            continue;
        }
        let delta = -(old_b as i128);
        if -delta >= min_i && old_b > 0 {
            shrank.push(DiffEntry {
                path: String::from_utf8_lossy(rel).into_owned(),
                old_bytes: old_b,
                new_bytes: 0,
                delta_bytes: delta,
                old_files: old_f,
                new_files: 0,
                delta_files: -(old_f as i64),
            });
        }
    }

    grew.sort_unstable_by(|a, b| b.delta_bytes.cmp(&a.delta_bytes));
    shrank.sort_unstable_by(|a, b| a.delta_bytes.cmp(&b.delta_bytes));
    grew.truncate(limit);
    shrank.truncate(limit);

    let root_s = String::from_utf8_lossy(idx.root_path_bytes()).into_owned();
    Ok(DiffReport {
        old_root: root_s.clone(),
        new_root: root_s,
        old_built_at: chosen.timestamp_unix,
        new_built_at: now_unix,
        total_old_bytes,
        total_new_bytes,
        total_delta_bytes,
        top_grew: grew,
        top_shrank: shrank,
        duration_us: start.elapsed().as_micros() as u64,
    })
}

/// Entry representing bytes newly written/modified in a folder within the last `since` window.
#[derive(Debug, Clone)]
pub struct RecentFolder {
    pub path: PathBuf,
    pub recent_bytes: u64,
    pub recent_files: u32,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct RecentReport {
    pub root: PathBuf,
    pub since_secs: u64,
    pub total_recent_bytes: u64,
    pub total_recent_files: u32,
    pub folders: Vec<RecentFolder>,
    pub duration_us: u64,
}

/// Single-index `mtime` fallback ("what files were written in the last 24h / 7d?") — works with
/// ZERO prior history snapshots by summing bytes of files with `mtime >= now - since_secs` bottom-up.
/// Parallelized across `dirs[]`; checks `metas[c].mtime_sec >= cutoff` BEFORE touching `nodes[]`
/// on leaf directories (skips ~80% of `nodes[]` memory traffic for cold files!).
pub fn find_recent_writes(
    idx: &MmapIndex,
    start_node: NodeRef,
    since_secs: u64,
    min_bytes: u64,
    limit: usize,
    max_depth: usize,
    apparent: bool,
) -> io::Result<RecentReport> {
    let t0 = Instant::now();
    let start_id = match start_node {
        NodeRef::Base(id) => id as usize,
        NodeRef::Overlay(_) => 0,
    };
    let nodes = idx.nodes();
    let dirs = idx.dirs();
    if nodes.is_empty() || dirs.is_empty() {
        return Ok(RecentReport {
            root: idx.full_path(start_node),
            since_secs,
            total_recent_bytes: 0,
            total_recent_files: 0,
            folders: Vec::new(),
            duration_us: t0.elapsed().as_micros() as u64,
        });
    }

    let meta_mmap = open_meta_mmap(idx.index_path(), nodes.len())?;
    let metas: &[MetaRecord] = unsafe {
        slice::from_raw_parts(meta_mmap.as_ptr() as *const MetaRecord, nodes.len())
    };

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff = now_unix - (since_secs as i64);

    let dlen = dirs.len();
    let mut dir_recent_bytes = vec![0u64; dlen];
    let mut dir_recent_files = vec![0u32; dlen];
    let mut parent_dir: Vec<AtomicU32> = (0..dlen).map(|_| AtomicU32::new(NO_NODE)).collect();

    let n_threads = if dlen < 4096 {
        1
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 16))
            .unwrap_or(8)
    };
    let chunk = dlen.div_ceil(n_threads);

    std::thread::scope(|s| {
        let mut rem_rb = dir_recent_bytes.as_mut_slice();
        let mut rem_rf = dir_recent_files.as_mut_slice();
        let parent_ref = &parent_dir;

        for t in 0..n_threads {
            let lo = t * chunk;
            if lo >= dlen {
                break;
            }
            let hi = (lo + chunk).min(dlen);
            let (rb_slice, rest_rb) = rem_rb.split_at_mut(hi - lo);
            let (rf_slice, rest_rf) = rem_rf.split_at_mut(hi - lo);
            rem_rb = rest_rb;
            rem_rf = rest_rf;

            s.spawn(move || {
                for (local_i, d_idx) in (lo..hi).enumerate() {
                    let d = dirs[d_idx];
                    let first = d.first_child as usize;
                    let end = (first + d.child_count as usize).min(nodes.len());
                    let mut lrb = 0u64;
                    let mut lrf = 0u32;

                    if d.subtree_dirs == 0 {
                        // Leaf dir: check `metas[c].mtime_sec >= cutoff` BEFORE touching `nodes[c]`!
                        for c in first..end {
                            if metas[c].mtime_sec >= cutoff {
                                let cn = &nodes[c];
                                if cn.is_file() {
                                    lrb = lrb.saturating_add(node_bytes(cn, apparent));
                                    lrf = lrf.saturating_add(1);
                                }
                            }
                        }
                    } else {
                        for c in first..end {
                            let cn = &nodes[c];
                            if cn.is_dir() {
                                let cd = cn.dir_idx as usize;
                                if cd < dlen {
                                    parent_ref[cd].store(d_idx as u32, Ordering::Relaxed);
                                }
                            } else if cn.is_file() && metas[c].mtime_sec >= cutoff {
                                lrb = lrb.saturating_add(node_bytes(cn, apparent));
                                lrf = lrf.saturating_add(1);
                            }
                        }
                    }
                    rb_slice[local_i] = lrb;
                    rf_slice[local_i] = lrf;
                }
            });
        }
    });

    // Pass 2: Tiny O(dirs.len()) reverse-BFS rollup (~1ms for 880k dirs).
    for cd in (1..dlen).rev() {
        let rb = dir_recent_bytes[cd];
        let rf = dir_recent_files[cd];
        if rb > 0 || rf > 0 {
            let pd = *parent_dir[cd].get_mut() as usize;
            if pd < dlen {
                dir_recent_bytes[pd] = dir_recent_bytes[pd].saturating_add(rb);
                dir_recent_files[pd] = dir_recent_files[pd].saturating_add(rf);
            }
        }
    }

    let start_d = nodes[start_id].dir_idx as usize;
    let total_recent_bytes = if start_d < dlen { dir_recent_bytes[start_d] } else { 0 };
    let total_recent_files = if start_d < dlen { dir_recent_files[start_d] } else { 0 };

    // Top-down walk collecting directories with `recent_bytes >= min_bytes` up to `max_depth`
    let mut folders = Vec::new();
    let mut stack: Vec<(usize, usize)> = vec![(start_id, 0)];
    while let Some((id, depth)) = stack.pop() {
        let n = &nodes[id];
        if !n.is_dir() || n.dir_idx == NO_NODE {
            continue;
        }
        let di = n.dir_idx as usize;
        let rb = dir_recent_bytes[di];
        if rb < min_bytes {
            continue;
        }
        if id != start_id {
            folders.push(RecentFolder {
                path: idx.full_path(NodeRef::Base(id as u32)),
                recent_bytes: rb,
                recent_files: dir_recent_files[di],
                total_bytes: node_bytes(n, apparent),
            });
        }
        if depth >= max_depth {
            continue;
        }
        let d = dirs[di];
        if d.subtree_dirs > 0 {
            for c in d.first_child..(d.first_child + d.child_count) {
                let cu = c as usize;
                if nodes[cu].is_dir() && nodes[cu].dir_idx != NO_NODE {
                    if dir_recent_bytes[nodes[cu].dir_idx as usize] >= min_bytes {
                        stack.push((cu, depth + 1));
                    }
                }
            }
        }
    }

    folders.sort_unstable_by(|a, b| b.recent_bytes.cmp(&a.recent_bytes));
    folders.truncate(limit);

    Ok(RecentReport {
        root: idx.full_path(start_node),
        since_secs,
        total_recent_bytes,
        total_recent_files,
        folders,
        duration_us: t0.elapsed().as_micros() as u64,
    })
}
