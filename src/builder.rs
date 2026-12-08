use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::platform::path_bytes;

use crate::format::{
    align_up_64, delta_path_for, fmask_path_for, meta_path_for, DirRecord, FileHeader, MetaRecord,
    NodeRecord, FLAG_KIND_MASK, HEADER_FLAG_FMASK_V2, HEADER_FLAG_HAS_COW_BIT,
    HEADER_FLAG_HAS_MULTILINK, HEADER_FLAG_NUL_DELIM_NAMES, HEADER_FLAG_ONE_FS, KIND_DIR,
    KIND_FILE, MAGIC, NO_NODE, VERSION,
};
use crate::fuzzy::char_mask_v2;
use crate::scanner::{unpack_ref, ScanResult, ROOT_REF};

pub struct BuildSummary {
    pub node_count: usize,
    pub dir_count: usize,
    pub total_alloc: u64,
    pub total_size: u64,
    pub total_files: u32,
    pub total_dirs: u32,
    pub index_bytes: u64,
    pub meta_bytes: u64,
}

/// Convert a parallel `ScanResult` into a compact `DQI2` binary index:
/// - 32-byte `NodeRecord[]` (2 nodes per cache line)
/// - 16-byte `DirRecord[]` (directories only)
/// - NUL-delimited `names[]` slab (flat SIMD `find`)
/// - Separate `<index>.meta` file written in parallel on a background thread.
pub fn build_and_write_index(
    scan: &ScanResult,
    out_path: &Path,
    last_event_id: u64,
) -> io::Result<BuildSummary> {
    let n = scan.total_nodes;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "scan produced zero nodes",
        ));
    }
    if n > (u32::MAX as usize - 1) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "node count exceeds u32::MAX",
        ));
    }

    // 1. Dense temporary IDs for each worker slab.
    let num_workers = scan.slabs.len();
    let mut slab_base = vec![0usize; num_workers];
    let mut acc = 0usize;
    for (w, slab) in scan.slabs.iter().enumerate() {
        slab_base[w] = acc;
        acc += slab.nodes.len();
    }

    let mut parent_dense = vec![NO_NODE; n];
    let mut child_counts = vec![0u32; n];
    let mut owner_worker = vec![0u16; n];
    let mut owner_local = vec![0u32; n];

    for (w, slab) in scan.slabs.iter().enumerate() {
        let base = slab_base[w];
        for (i, rn) in slab.nodes.iter().enumerate() {
            let id = base + i;
            owner_worker[id] = w as u16;
            owner_local[id] = i as u32;
            if rn.parent_ref != ROOT_REF {
                let (pw, pi) = unpack_ref(rn.parent_ref);
                let p = slab_base[pw] + pi;
                parent_dense[id] = p as u32;
                child_counts[p] += 1;
            }
        }
    }

    // 2. CSR adjacency array.
    let mut csr_start = vec![0u32; n + 1];
    for i in 0..n {
        csr_start[i + 1] = csr_start[i] + child_counts[i];
    }
    let mut csr_cursor = csr_start[..n].to_vec();
    let mut csr_children = vec![0u32; n.saturating_sub(1)];
    for id in 0..n {
        let p = parent_dense[id];
        if p != NO_NODE {
            let pos = csr_cursor[p as usize] as usize;
            csr_children[pos] = id as u32;
            csr_cursor[p as usize] += 1;
        }
    }
    drop(parent_dense);
    drop(child_counts);
    drop(csr_cursor);

    // 3. Iterative BFS order from root (temp ID 0).
    let mut bfs_order = Vec::with_capacity(n);
    bfs_order.push(0u32);
    let mut q_head = 0usize;
    while q_head < bfs_order.len() {
        let u = bfs_order[q_head] as usize;
        q_head += 1;
        let s = csr_start[u] as usize;
        let e = csr_start[u + 1] as usize;
        bfs_order.extend_from_slice(&csr_children[s..e]);
    }

    // 4. Bottom-up subtree totals (strictly linear reverse-BFS).
    let mut sub_alloc = vec![0u64; n];
    let mut sub_size = vec![0u64; n];
    let mut sub_files = vec![0u32; n];
    let mut sub_dirs = vec![0u32; n];

    for &u_u32 in bfs_order.iter().rev() {
        let u = u_u32 as usize;
        let rn = &scan.slabs[owner_worker[u] as usize].nodes[owner_local[u] as usize];
        let kind = rn.flags & FLAG_KIND_MASK;
        let mut ta = rn.self_alloc;
        let mut ts = rn.self_size;
        let mut tf = if kind == KIND_FILE { 1u32 } else { 0u32 };
        let mut td = if kind == KIND_DIR { 1u32 } else { 0u32 };

        let s = csr_start[u] as usize;
        let e = csr_start[u + 1] as usize;
        for &c_u32 in &csr_children[s..e] {
            let c = c_u32 as usize;
            ta = ta.saturating_add(sub_alloc[c]);
            ts = ts.saturating_add(sub_size[c]);
            tf = tf.saturating_add(sub_files[c]);
            td = td.saturating_add(sub_dirs[c]);
        }
        sub_alloc[u] = ta;
        sub_size[u] = ts;
        sub_files[u] = tf;
        sub_dirs[u] = td;
    }

    // 4b. Parallel per-directory descending sort across disjoint CSR slices (zero locks!).
    // Respects the scan's concurrency budget (`scan.slabs.len()`) so background scans stay quiet.
    let sort_threads = scan.slabs.len().clamp(1, 8);
    if n >= 16_384 && sort_threads > 1 {
        let chunk_nodes = (n + sort_threads - 1) / sort_threads;
        std::thread::scope(|scope| {
            let mut rem_slice = csr_children.as_mut_slice();
            let mut consumed_edges = 0usize;
            for t in 0..sort_threads {
                let u_lo = t * chunk_nodes;
                if u_lo >= n {
                    break;
                }
                let u_hi = (u_lo + chunk_nodes).min(n);
                let edge_hi = csr_start[u_hi] as usize;
                let take = edge_hi - consumed_edges;
                let (part, rest) = rem_slice.split_at_mut(take);
                rem_slice = rest;
                let base_edge = consumed_edges;
                consumed_edges = edge_hi;

                let csr_start_ref = &csr_start;
                let sub_alloc_ref = &sub_alloc;
                let sub_size_ref = &sub_size;
                scope.spawn(move || {
                    for u in u_lo..u_hi {
                        let s = csr_start_ref[u] as usize - base_edge;
                        let e = csr_start_ref[u + 1] as usize - base_edge;
                        if e - s > 1 {
                            part[s..e].sort_unstable_by(|&a, &b| {
                                sub_alloc_ref[b as usize]
                                    .cmp(&sub_alloc_ref[a as usize])
                                    .then_with(|| sub_size_ref[b as usize].cmp(&sub_size_ref[a as usize]))
                            });
                        }
                    }
                });
            }
        });
    } else {
        for u in 0..n {
            let s = csr_start[u] as usize;
            let e = csr_start[u + 1] as usize;
            if e - s > 1 {
                csr_children[s..e].sort_unstable_by(|&a, &b| {
                    sub_alloc[b as usize]
                        .cmp(&sub_alloc[a as usize])
                        .then_with(|| sub_size[b as usize].cmp(&sub_size[a as usize]))
                });
            }
        }
    }

    // 5. Emit final BFS-packed 32-byte NodeRecords + 16-byte DirRecords while streaming
    //    `.meta`, `.fmask`, and `names` straight to disk (saves ~1.3 GB+ RAM on 24M+ nodes!).
    let reachable_n = bfs_order.len();
    drop(bfs_order);
    let est_dirs = sub_dirs[0] as usize + 1;

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let meta_path = meta_path_for(out_path);
    let fmask_path = fmask_path_for(out_path);
    let pid = std::process::id();
    let tmp_main = out_path.with_extension(format!("dqi.tmp.{pid}"));
    let tmp_meta = meta_path.with_extension(format!("meta.tmp.{pid}"));
    let tmp_fmask = fmask_path.with_extension(format!("fmask.tmp.{pid}"));
    let tmp_names = out_path.with_extension(format!("names.tmp.{pid}"));

    struct StreamTmpGuard {
        paths: [PathBuf; 4],
        armed: bool,
    }
    impl Drop for StreamTmpGuard {
        fn drop(&mut self) {
            if self.armed {
                for p in &self.paths {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
    let mut tmp_guard = StreamTmpGuard {
        paths: [
            tmp_main.clone(),
            tmp_meta.clone(),
            tmp_fmask.clone(),
            tmp_names.clone(),
        ],
        armed: true,
    };

    let mut final_nodes: Vec<NodeRecord> = Vec::with_capacity(reachable_n);
    let mut final_dirs: Vec<DirRecord> = Vec::with_capacity(est_dirs);
    // Only non-empty directories need BFS expansion (skips ~90% leaf files, cutting queue memory ~10x).
    let mut emit_queue: Vec<(u32, u32)> = Vec::with_capacity(est_dirs);

    // Fast in-memory path for small-to-medium indexes (<= 500k nodes, ~16 MB RAM):
    // skips `tmp_names` disk round-trip & `io::copy`, and writes `.dqi`, `.meta`, `.fmask` in parallel!
    let in_memory_fast = reachable_n <= 500_000;
    let mut mem_names: Vec<u8> = if in_memory_fast {
        Vec::with_capacity(reachable_n * 20)
    } else {
        Vec::new()
    };
    let mut mem_meta: Vec<MetaRecord> = if in_memory_fast {
        Vec::with_capacity(reachable_n)
    } else {
        Vec::new()
    };
    let mut mem_fmask: Vec<u64> = if in_memory_fast {
        Vec::with_capacity(reachable_n)
    } else {
        Vec::new()
    };

    let mut meta_writer: Option<BufWriter<File>> = if in_memory_fast {
        None
    } else {
        Some(BufWriter::with_capacity(256 * 1024, File::create(&tmp_meta)?))
    };
    let mut fmask_writer: Option<BufWriter<File>> = if in_memory_fast {
        None
    } else {
        Some(BufWriter::with_capacity(256 * 1024, File::create(&tmp_fmask)?))
    };
    let mut names_writer: Option<BufWriter<File>> = if in_memory_fast {
        None
    } else {
        Some(BufWriter::with_capacity(256 * 1024, File::create(&tmp_names)?))
    };
    let mut names_len: u64 = 0;

    let push_node = |temp_id: usize,
                     final_parent: u32,
                     final_nodes: &mut Vec<NodeRecord>,
                     final_dirs: &mut Vec<DirRecord>,
                     meta_writer: &mut Option<BufWriter<File>>,
                     fmask_writer: &mut Option<BufWriter<File>>,
                     names_writer: &mut Option<BufWriter<File>>,
                     mem_names: &mut Vec<u8>,
                     mem_meta: &mut Vec<MetaRecord>,
                     mem_fmask: &mut Vec<u64>,
                     names_len: &mut u64|
     -> io::Result<u32> {
        let w = owner_worker[temp_id] as usize;
        let l = owner_local[temp_id] as usize;
        let slab = &scan.slabs[w];
        let rn = &slab.nodes[l];

        let name_off = *names_len;
        let src_start = rn.name_offset as usize;
        let src_end = src_start + rn.name_len as usize;
        let name_bytes = &slab.names[src_start..src_end];
        if let Some(nw) = names_writer.as_mut() {
            nw.write_all(name_bytes)?;
            nw.write_all(&[0u8])?;
        } else {
            mem_names.extend_from_slice(name_bytes);
            mem_names.push(0u8);
        }
        *names_len += (name_bytes.len() + 1) as u64;

        let kind = rn.flags & FLAG_KIND_MASK;
        let dir_idx = if kind == KIND_DIR {
            let idx = final_dirs.len() as u32;
            final_dirs.push(DirRecord {
                first_child: 0,
                child_count: 0,
                subtree_files: sub_files[temp_id],
                subtree_dirs: sub_dirs[temp_id],
            });
            idx
        } else {
            NO_NODE
        };

        let fid = final_nodes.len() as u32;
        final_nodes.push(NodeRecord {
            parent: final_parent,
            dir_idx,
            name_meta: NodeRecord::pack_name_meta(name_off, rn.name_len, rn.flags),
            alloc: if kind == KIND_DIR { sub_alloc[temp_id] } else { rn.self_alloc },
            size: if kind == KIND_DIR { sub_size[temp_id] } else { rn.self_size },
        });

        let mr = MetaRecord {
            mtime_sec: rn.mtime_sec,
            inode: rn.inode,
            dev: rn.dev,
        };
        let mask = char_mask_v2(name_bytes, kind == KIND_FILE);

        if let Some(mw) = meta_writer.as_mut() {
            let mr_bytes = unsafe {
                slice::from_raw_parts(
                    &mr as *const MetaRecord as *const u8,
                    std::mem::size_of::<MetaRecord>(),
                )
            };
            mw.write_all(mr_bytes)?;
        } else {
            mem_meta.push(mr);
        }

        if let Some(fw) = fmask_writer.as_mut() {
            fw.write_all(&mask.to_ne_bytes())?;
        } else {
            mem_fmask.push(mask);
        }

        Ok(fid)
    };

    let root_fid = push_node(
        0,
        NO_NODE,
        &mut final_nodes,
        &mut final_dirs,
        &mut meta_writer,
        &mut fmask_writer,
        &mut names_writer,
        &mut mem_names,
        &mut mem_meta,
        &mut mem_fmask,
        &mut names_len,
    )?;
    emit_queue.push((0, root_fid));
    let mut eq_head = 0usize;

    while eq_head < emit_queue.len() {
        let (u_temp, u_final) = emit_queue[eq_head];
        eq_head += 1;
        let s = csr_start[u_temp as usize] as usize;
        let e = csr_start[u_temp as usize + 1] as usize;
        let count = e - s;
        if count > 0 {
            let first = final_nodes.len() as u32;
            let didx = final_nodes[u_final as usize].dir_idx;
            if didx != NO_NODE {
                final_dirs[didx as usize].first_child = first;
                final_dirs[didx as usize].child_count = count as u32;
            }
            for &c_temp in &csr_children[s..e] {
                let c_final = push_node(
                    c_temp as usize,
                    u_final,
                    &mut final_nodes,
                    &mut final_dirs,
                    &mut meta_writer,
                    &mut fmask_writer,
                    &mut names_writer,
                    &mut mem_names,
                    &mut mem_meta,
                    &mut mem_fmask,
                    &mut names_len,
                )?;
                if csr_start[c_temp as usize + 1] > csr_start[c_temp as usize] {
                    emit_queue.push((c_temp, c_final));
                }
            }
        }
    }

    if let Some(mut mw) = meta_writer {
        mw.flush()?;
    }
    if let Some(mut fw) = fmask_writer {
        fw.flush()?;
    }
    if let Some(mut nw) = names_writer {
        nw.flush()?;
    }

    // Free temporary build arrays (~1 GB on 24M nodes) before assembling main `.dqi`.
    drop(emit_queue);
    drop(owner_worker);
    drop(owner_local);
    drop(csr_start);
    drop(csr_children);
    drop(sub_alloc);
    drop(sub_size);
    drop(sub_files);
    drop(sub_dirs);

    let root_bytes_cow = path_bytes(&scan.root_path);
    let root_bytes = root_bytes_cow.as_ref();
    let mut header_flags = HEADER_FLAG_NUL_DELIM_NAMES | HEADER_FLAG_FMASK_V2;
    if scan.has_multilink {
        header_flags |= HEADER_FLAG_HAS_MULTILINK;
    }
    if scan.has_cow_bit {
        header_flags |= HEADER_FLAG_HAS_COW_BIT;
    }
    if scan.one_file_system {
        header_flags |= HEADER_FLAG_ONE_FS;
    }

    let root_path_offset = std::mem::size_of::<FileHeader>() as u64;
    let nodes_offset = align_up_64(root_path_offset + root_bytes.len() as u64);
    let nodes_bytes_len = (final_nodes.len() * std::mem::size_of::<NodeRecord>()) as u64;
    let dirs_offset = align_up_64(nodes_offset + nodes_bytes_len);
    let dirs_bytes_len = (final_dirs.len() * std::mem::size_of::<DirRecord>()) as u64;
    let names_offset = align_up_64(dirs_offset + dirs_bytes_len);
    let index_bytes = names_offset + names_len;
    let meta_bytes = (final_nodes.len() * std::mem::size_of::<MetaRecord>()) as u64;

    let built_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let header = FileHeader {
        magic: MAGIC,
        version: VERSION,
        flags: header_flags,
        node_count: final_nodes.len() as u64,
        dir_count: final_dirs.len() as u64,
        root_path_offset,
        root_path_len: root_bytes.len() as u64,
        nodes_offset,
        dirs_offset,
        names_offset,
        names_len,
        built_at_unix,
        last_event_id,
        root_dev: scan.root_meta.dev,
        scan_duration_ms: scan.duration_ms,
        _reserved: [0; 2],
    };

    if in_memory_fast {
        std::thread::scope(|s| -> io::Result<()> {
            let h_meta = s.spawn(|| -> io::Result<()> {
                let mut f = File::create(&tmp_meta)?;
                let b = unsafe {
                    slice::from_raw_parts(
                        mem_meta.as_ptr() as *const u8,
                        mem_meta.len() * std::mem::size_of::<MetaRecord>(),
                    )
                };
                f.write_all(b)
            });
            let h_fmask = s.spawn(|| -> io::Result<()> {
                let mut f = File::create(&tmp_fmask)?;
                let b = unsafe {
                    slice::from_raw_parts(
                        mem_fmask.as_ptr() as *const u8,
                        mem_fmask.len() * std::mem::size_of::<u64>(),
                    )
                };
                f.write_all(b)
            });

            let mut f = File::create(&tmp_main)?;
            let mut preamble = Vec::with_capacity(nodes_offset as usize);
            let header_bytes = unsafe {
                slice::from_raw_parts(
                    &header as *const FileHeader as *const u8,
                    std::mem::size_of::<FileHeader>(),
                )
            };
            preamble.extend_from_slice(header_bytes);
            preamble.extend_from_slice(root_bytes);
            preamble.resize(nodes_offset as usize, 0);
            f.write_all(&preamble)?;

            let nodes_bytes = unsafe {
                slice::from_raw_parts(
                    final_nodes.as_ptr() as *const u8,
                    final_nodes.len() * std::mem::size_of::<NodeRecord>(),
                )
            };
            f.write_all(nodes_bytes)?;
            write_pad(&mut f, dirs_offset - (nodes_offset + nodes_bytes_len))?;

            let dirs_bytes = unsafe {
                slice::from_raw_parts(
                    final_dirs.as_ptr() as *const u8,
                    final_dirs.len() * std::mem::size_of::<DirRecord>(),
                )
            };
            f.write_all(dirs_bytes)?;
            write_pad(&mut f, names_offset - (dirs_offset + dirs_bytes_len))?;
            f.write_all(&mem_names)?;

            h_meta.join().unwrap()?;
            h_fmask.join().unwrap()?;
            Ok(())
        })?;
    } else {
        {
            let mut f = File::create(&tmp_main)?;
            let mut preamble = Vec::with_capacity(nodes_offset as usize);
            let header_bytes = unsafe {
                slice::from_raw_parts(
                    &header as *const FileHeader as *const u8,
                    std::mem::size_of::<FileHeader>(),
                )
            };
            preamble.extend_from_slice(header_bytes);
            preamble.extend_from_slice(root_bytes);
            preamble.resize(nodes_offset as usize, 0);
            f.write_all(&preamble)?;

            let nodes_bytes = unsafe {
                slice::from_raw_parts(
                    final_nodes.as_ptr() as *const u8,
                    final_nodes.len() * std::mem::size_of::<NodeRecord>(),
                )
            };
            f.write_all(nodes_bytes)?;
            write_pad(&mut f, dirs_offset - (nodes_offset + nodes_bytes_len))?;

            let dirs_bytes = unsafe {
                slice::from_raw_parts(
                    final_dirs.as_ptr() as *const u8,
                    final_dirs.len() * std::mem::size_of::<DirRecord>(),
                )
            };
            f.write_all(dirs_bytes)?;
            write_pad(&mut f, names_offset - (dirs_offset + dirs_bytes_len))?;

            let mut names_reader = File::open(&tmp_names)?;
            io::copy(&mut names_reader, &mut f)?;
        }
        let _ = std::fs::remove_file(&tmp_names);
    }
    std::fs::rename(&tmp_meta, &meta_path)?;
    std::fs::rename(&tmp_fmask, &fmask_path)?;
    std::fs::rename(&tmp_main, out_path)?;
    tmp_guard.armed = false;

    // Clear any stale delta sidecar belonging to an older base index.
    let _ = std::fs::remove_file(delta_path_for(out_path));

    let root_dir = if final_nodes[0].dir_idx != NO_NODE {
        final_dirs[final_nodes[0].dir_idx as usize]
    } else {
        DirRecord {
            first_child: 0,
            child_count: 0,
            subtree_files: if final_nodes[0].is_file() { 1 } else { 0 },
            subtree_dirs: 0,
        }
    };

    Ok(BuildSummary {
        node_count: reachable_n,
        dir_count: final_dirs.len(),
        total_alloc: final_nodes[0].alloc,
        total_size: final_nodes[0].size,
        total_files: root_dir.subtree_files,
        total_dirs: root_dir.subtree_dirs,
        index_bytes,
        meta_bytes,
    })
}

/// Write `DQI2` main index and `.meta` sidecar in parallel, atomically swapping both.
#[allow(clippy::too_many_arguments)]
pub fn write_raw_index_v2(
    out_path: &Path,
    root_path_bytes: &[u8],
    nodes: &[NodeRecord],
    dirs: &[DirRecord],
    meta: &[MetaRecord],
    names: &[u8],
    flags: u32,
    last_event_id: u64,
    root_dev: u64,
    scan_duration_ms: u64,
) -> io::Result<(u64, u64)> {
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let root_path_offset = std::mem::size_of::<FileHeader>() as u64;
    let nodes_offset = align_up_64(root_path_offset + root_path_bytes.len() as u64);
    let nodes_bytes_len = (nodes.len() * std::mem::size_of::<NodeRecord>()) as u64;
    let dirs_offset = align_up_64(nodes_offset + nodes_bytes_len);
    let dirs_bytes_len = (dirs.len() * std::mem::size_of::<DirRecord>()) as u64;
    let names_offset = align_up_64(dirs_offset + dirs_bytes_len);
    let total_index_bytes = names_offset + names.len() as u64;

    let built_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let header = FileHeader {
        magic: MAGIC,
        version: VERSION,
        flags: flags | HEADER_FLAG_FMASK_V2,
        node_count: nodes.len() as u64,
        dir_count: dirs.len() as u64,
        root_path_offset,
        root_path_len: root_path_bytes.len() as u64,
        nodes_offset,
        dirs_offset,
        names_offset,
        names_len: names.len() as u64,
        built_at_unix,
        last_event_id,
        root_dev,
        scan_duration_ms,
        _reserved: [0; 2],
    };

    let meta_path = meta_path_for(out_path);
    let fmask_path = fmask_path_for(out_path);
    let tmp_main = out_path.with_extension(format!("dqi.tmp.{}", std::process::id()));
    let tmp_meta = meta_path.with_extension(format!("meta.tmp.{}", std::process::id()));
    let tmp_fmask = fmask_path.with_extension(format!("fmask.tmp.{}", std::process::id()));

    struct TmpFilesGuard {
        paths: [PathBuf; 3],
        armed: bool,
    }
    impl Drop for TmpFilesGuard {
        fn drop(&mut self) {
            if self.armed {
                for p in &self.paths {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
    let mut tmp_guard = TmpFilesGuard {
        paths: [tmp_main.clone(), tmp_meta.clone(), tmp_fmask.clone()],
        armed: true,
    };

    // Write main index, cold `.meta` sidecar, and 64-bit fuzzy char-bitmask `.fmask` sidecar
    // concurrently on 3 threads, bypassing BufWriter double-copying on large contiguous arrays!
    let (main_res, meta_res, fmask_res) = std::thread::scope(|s| {
        let meta_handle = s.spawn(|| -> io::Result<u64> {
            let mut f = File::create(&tmp_meta)?;
            let meta_bytes = unsafe {
                slice::from_raw_parts(
                    meta.as_ptr() as *const u8,
                    meta.len() * std::mem::size_of::<MetaRecord>(),
                )
            };
            f.write_all(meta_bytes)?;
            Ok(meta_bytes.len() as u64)
        });

        let fmask_handle = s.spawn(|| -> io::Result<()> {
            let mut w = BufWriter::with_capacity(256 * 1024, File::create(&tmp_fmask)?);
            for n in nodes {
                let off = n.name_offset() as usize;
                let len = n.name_len() as usize;
                let mask = char_mask_v2(&names[off..off + len], n.is_file());
                w.write_all(&mask.to_ne_bytes())?;
            }
            w.flush()?;
            Ok(())
        });

        let main_res: io::Result<u64> = (|| {
            let mut f = File::create(&tmp_main)?;

            // Pack small header + root_path + padding into one tiny buffer
            let mut preamble = Vec::with_capacity(nodes_offset as usize);
            let header_bytes = unsafe {
                slice::from_raw_parts(
                    &header as *const FileHeader as *const u8,
                    std::mem::size_of::<FileHeader>(),
                )
            };
            preamble.extend_from_slice(header_bytes);
            preamble.extend_from_slice(root_path_bytes);
            preamble.resize(nodes_offset as usize, 0);
            f.write_all(&preamble)?;

            let nodes_bytes = unsafe {
                slice::from_raw_parts(
                    nodes.as_ptr() as *const u8,
                    nodes.len() * std::mem::size_of::<NodeRecord>(),
                )
            };
            f.write_all(nodes_bytes)?;
            write_pad(&mut f, dirs_offset - (nodes_offset + nodes_bytes_len))?;

            let dirs_bytes = unsafe {
                slice::from_raw_parts(
                    dirs.as_ptr() as *const u8,
                    dirs.len() * std::mem::size_of::<DirRecord>(),
                )
            };
            f.write_all(dirs_bytes)?;
            write_pad(&mut f, names_offset - (dirs_offset + dirs_bytes_len))?;

            f.write_all(names)?;
            Ok(total_index_bytes)
        })();

        let meta_res = meta_handle.join().expect("meta writer thread panicked");
        let fmask_res = fmask_handle.join().expect("fmask writer thread panicked");
        (main_res, meta_res, fmask_res)
    });

    let index_bytes = main_res?;
    let meta_bytes = meta_res?;
    fmask_res?;

    // Rename sidecars first, then atomically swap main index.
    // (`dq diff` uses the compact rolling `.history` file instead of duplicating `.dqi` into `.prev`.)
    std::fs::rename(&tmp_meta, &meta_path)?;
    std::fs::rename(&tmp_fmask, &fmask_path)?;
    std::fs::rename(&tmp_main, out_path)?;
    tmp_guard.armed = false;
    Ok((index_bytes, meta_bytes))
}

fn write_pad<W: Write>(w: &mut W, count: u64) -> io::Result<()> {
    const ZEROS: [u8; 64] = [0u8; 64];
    let mut rem = count as usize;
    while rem > 0 {
        let n = rem.min(ZEROS.len());
        w.write_all(&ZEROS[..n])?;
        rem -= n;
    }
    Ok(())
}
