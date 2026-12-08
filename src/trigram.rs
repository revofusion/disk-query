use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use memchr::memmem;
use memmap2::Mmap;
use rustc_hash::FxHashSet;

use crate::delta::NodeRef;
use crate::format::{align_up_64, trigram_path_for};
use crate::index::MmapIndex;

pub const TRIGRAM_MAGIC: [u8; 8] = *b"DQT2\0\0\0\0";
pub const TRIGRAM_VERSION: u32 = 2;
/// Group 16 BFS-adjacent sibling files per posting block -> cuts trigram index size by 6x-10x
/// (~4-5% of raw source size instead of ~20-25%) while narrowing 100k files to ~16-64 files!
pub const BLOCK_SHIFT: u32 = 4;
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Drop only truly ubiquitous stop-trigrams appearing in >75% of 16-file blocks.
const MAX_BLOCK_FREQ_NUM: usize = 3;
const MAX_BLOCK_FREQ_DEN: usize = 4;
const MAX_INDEXED_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Safety limit for `dq grep-index` without `--force` so users don't accidentally trigram-index
/// an entire multi-million-file home directory or full disk.
pub const MAX_DEFAULT_GREP_INDEX_FILES: usize = 500_000;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TrigramHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub block_size: u32,
    pub doc_count: u32,
    pub block_count: u32,
    pub trigram_count: u32,
    pub valid_doc_count: u32,
    pub docs_offset: u64,
    pub keys_offset: u64,
    pub offsets_offset: u64,
    pub postings_offset: u64,
    pub source_bytes: u64,
    pub built_at_unix: i64,
}

const _: () = assert!(std::mem::size_of::<TrigramHeader>() == 80);

#[derive(Debug, Clone)]
pub struct TrigramBuildStats {
    pub docs_indexed: usize,
    pub blocks: usize,
    pub unique_trigrams: usize,
    pub dropped_stop_trigrams: usize,
    pub source_bytes: u64,
    pub index_bytes: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct GrepMatch {
    pub path: PathBuf,
    pub line_num: usize,
    pub line: String,
}

#[derive(Debug, Clone)]
pub struct GrepResult {
    pub matches: Vec<GrepMatch>,
    pub candidate_files: usize,
    pub total_indexed_files: usize,
    pub used_trigram_index: bool,
    pub duration_us: u64,
}

#[inline]
fn ascii_lower(b: u8) -> u8 {
    if b.is_ascii_uppercase() {
        b + 32
    } else {
        b
    }
}

#[inline]
fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Fast single-syscall file reader when expected file size is known from `.dqi` mmap.
/// Avoids `fstat()` + redundant 2nd EOF `read()` syscall inside `File::read_to_end`.
#[inline]
fn read_file_fast(path: &Path, expected_size: usize, buf: &mut Vec<u8>) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    buf.clear();
    if expected_size > 0 && expected_size <= MAX_INDEXED_FILE_BYTES as usize {
        buf.reserve(expected_size + 1);
        // SAFETY: we only read into the spare buffer up to `expected_size + 1` and immediately set_len(n).
        let cap_slice = unsafe {
            slice::from_raw_parts_mut(buf.as_mut_ptr(), expected_size + 1)
        };
        let mut total = 0usize;
        loop {
            match f.read(&mut cap_slice[total..]) {
                Ok(0) => {
                    unsafe { buf.set_len(total) };
                    return total > 0;
                }
                Ok(n) => {
                    total += n;
                    if total <= expected_size {
                        // Common case: entire file fit in one read() with 1 byte slack -> EOF confirmed if < expected_size + 1
                        if total == expected_size {
                            // Verify exact fit without extra alloc; rare growth handled below
                            unsafe { buf.set_len(total) };
                            return true;
                        }
                    } else {
                        // File grew since scan -> finish with read_to_end
                        unsafe { buf.set_len(total) };
                        return f.read_to_end(buf).is_ok() && !buf.is_empty();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }
    f.read_to_end(buf).is_ok() && !buf.is_empty()
}

/// Fast O(1) extension filter to skip obvious binary/generated artifacts before even opening them.
#[inline]
pub fn is_likely_binary_name(name: &[u8]) -> bool {
    let Some(dot) = memchr::memrchr(b'.', name) else {
        return false;
    };
    let ext = &name[dot + 1..];
    if ext.len() > 8 {
        return false;
    }
    let mut lower = [0u8; 8];
    for (i, &b) in ext.iter().enumerate() {
        lower[i] = ascii_lower(b);
    }
    matches!(
        &lower[..ext.len()],
        b"o" | b"a"
            | b"so"
            | b"dylib"
            | b"dll"
            | b"exe"
            | b"rlib"
            | b"rmeta"
            | b"d"
            | b"pyc"
            | b"pyo"
            | b"class"
            | b"jar"
            | b"wasm"
            | b"png"
            | b"jpg"
            | b"jpeg"
            | b"gif"
            | b"webp"
            | b"ico"
            | b"bmp"
            | b"tiff"
            | b"pdf"
            | b"zip"
            | b"gz"
            | b"tar"
            | b"xz"
            | b"zst"
            | b"bz2"
            | b"7z"
            | b"rar"
            | b"pack"
            | b"idx"
            | b"bin"
            | b"dat"
            | b"db"
            | b"sqlite"
            | b"sqlite3"
            | b"gguf"
            | b"safetens"
            | b"pt"
            | b"pth"
            | b"onnx"
            | b"mp3"
            | b"mp4"
            | b"mov"
            | b"avi"
            | b"mkv"
            | b"wav"
            | b"flac"
            | b"woff"
            | b"woff2"
            | b"ttf"
            | b"otf"
            | b"eot"
            | b"dqi"
            | b"meta"
            | b"fmask"
            | b"trigram"
            | b"delta"
    )
}

#[inline]
fn encode_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn decode_posting_list(slice: &[u8], out: &mut Vec<u32>) {
    out.clear();
    let mut i = 0usize;
    let mut prev = 0u32;
    let mut first = true;
    while i < slice.len() {
        let mut val = 0u32;
        let mut shift = 0u32;
        loop {
            let b = slice[i];
            i += 1;
            val |= ((b & 0x7F) as u32) << shift;
            if (b & 0x80) == 0 || i >= slice.len() {
                break;
            }
            shift += 7;
        }
        let id = if first {
            first = false;
            val
        } else {
            prev + val
        };
        prev = id;
        out.push(id);
    }
}

/// Extract case-folded 24-bit trigrams from a query string into a HashSet.
#[inline]
fn extract_query_trigrams(bytes: &[u8], seen: &mut FxHashSet<u32>) {
    if bytes.len() < 3 {
        return;
    }
    let mut b0 = ascii_lower(bytes[0]);
    let mut b1 = ascii_lower(bytes[1]);
    for &raw in &bytes[2..] {
        let b2 = ascii_lower(raw);
        if !(is_whitespace(b0) && is_whitespace(b1) && is_whitespace(b2)) {
            let tri = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
            seen.insert(tri);
        }
        b0 = b1;
        b1 = b2;
    }
}

/// L2-cache-resident 256 KiB ASCII trigram bitset (`2^21` bits = `32,768` u64s) + sparse UTF-8
/// fallback set. Eliminates `FxHashSet::insert` hashing for 99.99% of source code bytes and clears
/// ONLY touched words per block (zero `memset`).
struct FastTrigramSet {
    ascii_bits: Vec<u64>,
    ascii_list: Vec<u32>,
    utf8_extra: FxHashSet<u32>,
}

impl FastTrigramSet {
    fn new() -> Self {
        Self {
            ascii_bits: vec![0u64; 1 << 15], // 32,768 * 8 = 256 KiB (fits in L2 cache!)
            ascii_list: Vec::with_capacity(4096),
            utf8_extra: FxHashSet::default(),
        }
    }

    #[inline]
    fn extract(&mut self, bytes: &[u8]) {
        if bytes.len() < 3 {
            return;
        }
        let bits = self.ascii_bits.as_mut_slice();
        let list = &mut self.ascii_list;
        let utf8 = &mut self.utf8_extra;

        let mut b0 = ascii_lower(bytes[0]);
        let mut b1 = ascii_lower(bytes[1]);
        for &raw in &bytes[2..] {
            let b2 = ascii_lower(raw);
            if ((b0 | b1 | b2) & 0x80) == 0 {
                if !(is_whitespace(b0) && is_whitespace(b1) && is_whitespace(b2)) {
                    let idx = ((b0 as usize) << 14) | ((b1 as usize) << 7) | (b2 as usize);
                    let w = idx >> 6;
                    let mask = 1u64 << (idx & 63);
                    // SAFETY: idx < 2^21 -> w < 32768 == bits.len()
                    let word = unsafe { bits.get_unchecked_mut(w) };
                    if (*word & mask) == 0 {
                        *word |= mask;
                        list.push(((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32));
                    }
                }
            } else {
                let tri = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
                utf8.insert(tri);
            }
            b0 = b1;
            b1 = b2;
        }
    }

    /// Take all unique trigrams collected in this block and reset ONLY touched bitset words!
    #[inline]
    fn take_and_clear(&mut self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.ascii_list.len() + self.utf8_extra.len());
        let bits = self.ascii_bits.as_mut_slice();
        for &tri in &self.ascii_list {
            let b0 = ((tri >> 16) & 0x7F) as usize;
            let b1 = ((tri >> 8) & 0x7F) as usize;
            let b2 = (tri & 0x7F) as usize;
            let idx = (b0 << 14) | (b1 << 7) | b2;
            unsafe {
                *bits.get_unchecked_mut(idx >> 6) = 0;
            }
            out.push(tri);
        }
        self.ascii_list.clear();
        if !self.utf8_extra.is_empty() {
            out.extend(self.utf8_extra.drain());
        }
        out
    }
}

/// Live progress counters for `dq grep-index` (updated once per 16-file block, zero contention).
#[derive(Debug, Default)]
pub struct TrigramProgress {
    pub total_candidates: AtomicU64,
    pub processed: AtomicU64,
    pub indexed_docs: AtomicU64,
    pub bytes_read: AtomicU64,
    /// 0 = scanning index, 1 = reading files & extracting trigrams, 2 = sorting & writing, 3 = done
    pub phase: AtomicU8,
}

/// Build an ultra-compact 16-file BFS-block inverted trigram sidecar (`<index>.trigram`, `DQT2`)
/// over all non-binary text files in `idx`. Typically ~4-5% of raw source size!
pub fn build_trigram_index(idx: &MmapIndex, threads: usize) -> io::Result<TrigramBuildStats> {
    build_trigram_index_with_progress(idx, threads, None, false)
}

/// Same as `build_trigram_index`, updating optional `TrigramProgress` counters for live TTY display.
/// Refuses to index more than `MAX_DEFAULT_GREP_INDEX_FILES` candidate files unless `force` is true.
pub fn build_trigram_index_with_progress(
    idx: &MmapIndex,
    threads: usize,
    progress: Option<&TrigramProgress>,
    force: bool,
) -> io::Result<TrigramBuildStats> {
    let start = Instant::now();
    let nodes = idx.nodes();
    let slab = idx.names_slab();

    // 1. Collect eligible text file node IDs in BFS order (already directory-clustered!)
    let mut candidate_ids: Vec<u32> = Vec::with_capacity(nodes.len().min(MAX_DEFAULT_GREP_INDEX_FILES + 1) / 2);
    for (id, n) in nodes.iter().enumerate() {
        if !n.is_file() || n.size == 0 || n.size > MAX_INDEXED_FILE_BYTES {
            continue;
        }
        let off = n.name_offset() as usize;
        let len = n.name_len() as usize;
        if is_likely_binary_name(&slab[off..off + len]) {
            continue;
        }
        candidate_ids.push(id as u32);
        if !force && candidate_ids.len() > MAX_DEFAULT_GREP_INDEX_FILES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to trigram-index > {} candidate text files (index has {} total nodes). `dq grep-index` is meant for codebases/Git repos (e.g. `dq scan --git <repo> && dq grep-index`). Re-run with `--force` to index anyway.",
                    MAX_DEFAULT_GREP_INDEX_FILES,
                    nodes.len()
                ),
            ));
        }
    }

    let n_threads = threads.clamp(1, 32);
    let total_cand = candidate_ids.len();
    let total_blocks_est = total_cand.div_ceil(BLOCK_SIZE);
    if let Some(p) = progress {
        p.total_candidates.store(total_cand as u64, Ordering::Relaxed);
        p.phase.store(1, Ordering::Relaxed);
    }

    // 2. Process in 16-file blocks in parallel using L2-resident 256 KiB bitset per worker!
    let next_block = AtomicUsize::new(0);
    let source_bytes_acc = AtomicUsize::new(0);
    let valid_docs_per_block: Mutex<Vec<(usize, Vec<u32>, Vec<u32>)>> =
        Mutex::new(Vec::with_capacity(total_blocks_est));

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            let cand_ref = &candidate_ids;
            let next_ref = &next_block;
            let bytes_ref = &source_bytes_acc;
            let out_ref = &valid_docs_per_block;

            s.spawn(move || {
                let mut file_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                let mut tri_set = FastTrigramSet::new();
                let mut local_blocks: Vec<(usize, Vec<u32>, Vec<u32>)> = Vec::new();
                let mut local_bytes = 0usize;
                let mut cached_parent_id: u32 = crate::format::NO_NODE;
                let mut cached_parent_path = PathBuf::new();

                loop {
                    let bi = next_ref.fetch_add(1, Ordering::Relaxed);
                    let start_idx = bi * BLOCK_SIZE;
                    if start_idx >= cand_ref.len() {
                        break;
                    }
                    let end_idx = (start_idx + BLOCK_SIZE).min(cand_ref.len());
                    let mut block_docs = Vec::with_capacity(end_idx - start_idx);
                    let mut block_bytes = 0u64;

                    for &nid in &cand_ref[start_idx..end_idx] {
                        let node = &nodes[nid as usize];
                        let expected_sz = node.size as usize;
                        let full_path = if node.parent != crate::format::NO_NODE {
                            if node.parent != cached_parent_id {
                                cached_parent_id = node.parent;
                                cached_parent_path = idx.full_path(NodeRef::Base(node.parent));
                            }
                            let off = node.name_offset() as usize;
                            let len = node.name_len() as usize;
                            let name_os = crate::platform::bytes_to_os_string(&slab[off..off + len]);
                            cached_parent_path.join(name_os)
                        } else {
                            idx.full_path(NodeRef::Base(nid))
                        };
                        if !read_file_fast(&full_path, expected_sz, &mut file_buf) {
                            continue;
                        }
                        let probe_len = file_buf.len().min(8192);
                        if memchr::memchr(0, &file_buf[..probe_len]).is_some() {
                            continue;
                        }
                        let flen = file_buf.len();
                        local_bytes += flen;
                        block_bytes += flen as u64;
                        tri_set.extract(&file_buf);
                        block_docs.push(nid);
                    }

                    if let Some(p) = progress {
                        p.processed
                            .fetch_add((end_idx - start_idx) as u64, Ordering::Relaxed);
                        if !block_docs.is_empty() {
                            p.indexed_docs
                                .fetch_add(block_docs.len() as u64, Ordering::Relaxed);
                        }
                        if block_bytes > 0 {
                            p.bytes_read.fetch_add(block_bytes, Ordering::Relaxed);
                        }
                    }

                    if !block_docs.is_empty() {
                        let tris = tri_set.take_and_clear();
                        local_blocks.push((bi, block_docs, tris));
                    } else {
                        let _ = tri_set.take_and_clear();
                    }
                }

                bytes_ref.fetch_add(local_bytes, Ordering::Relaxed);
                if !local_blocks.is_empty() {
                    out_ref.lock().unwrap().extend(local_blocks);
                }
            });
        }
    });

    if let Some(p) = progress {
        p.phase.store(2, Ordering::Relaxed);
    }

    let mut raw_blocks = valid_docs_per_block.into_inner().unwrap();
    raw_blocks.sort_unstable_by_key(|(bi, _, _)| *bi);

    let block_count = raw_blocks.len();
    let mut doc_node_ids: Vec<u32> = Vec::with_capacity(block_count * BLOCK_SIZE);
    let mut docs_indexed = 0usize;

    // 3. Partition `(trigram, dense_block_id)` into 129 monotonic buckets by first byte `(tri >> 16).min(128)`
    //    so all sorting & delta-varint encoding runs in PARALLEL across `n_threads`!
    const NUM_BUCKETS: usize = 129;
    let mut buckets: Vec<Vec<(u32, u32)>> = (0..NUM_BUCKETS).map(|_| Vec::new()).collect();

    for (dense_bi, (_, docs, tris)) in raw_blocks.into_iter().enumerate() {
        docs_indexed += docs.len();
        for &d in &docs {
            doc_node_ids.push(d);
        }
        for _ in docs.len()..BLOCK_SIZE {
            doc_node_ids.push(crate::format::NO_NODE);
        }
        let b32 = dense_bi as u32;
        for t in tris {
            let bi = ((t >> 16) as usize).min(NUM_BUCKETS - 1);
            buckets[bi].push((t, b32));
        }
    }

    let max_df = ((block_count * MAX_BLOCK_FREQ_NUM) / MAX_BLOCK_FREQ_DEN).max(16);

    struct EncodedBucket {
        keys: Vec<u32>,
        rel_offsets: Vec<u64>,
        postings: Vec<u8>,
        dropped: usize,
    }

    let encoded_buckets: Vec<EncodedBucket> = if block_count >= 16 && n_threads > 1 {
        let next_b = AtomicUsize::new(0);
        let mut results: Vec<Option<EncodedBucket>> = (0..NUM_BUCKETS).map(|_| None).collect();
        let results_mutex = Mutex::new(&mut results);
        let buckets_ref = &mut buckets;

        // Take ownership of bucket Vecs via Mutex<Vec<Option<Vec<(u32, u32)>>>>? Even cleaner: swap!
        let owned_buckets: Vec<Mutex<Vec<(u32, u32)>>> =
            buckets_ref.drain(..).map(Mutex::new).collect();
        let workers = n_threads.min(NUM_BUCKETS);

        std::thread::scope(|s| {
            let owned_ref = &owned_buckets;
            let next_ref = &next_b;
            let res_ref = &results_mutex;
            for _ in 0..workers {
                s.spawn(move || loop {
                    let b = next_ref.fetch_add(1, Ordering::Relaxed);
                    if b >= NUM_BUCKETS {
                        break;
                    }
                    let mut pairs = std::mem::take(&mut *owned_ref[b].lock().unwrap());
                    if pairs.is_empty() {
                        continue;
                    }
                    pairs.sort_unstable();
                    let mut b_keys = Vec::with_capacity(pairs.len() / 8 + 16);
                    let mut b_offs = Vec::with_capacity(pairs.len() / 8 + 16);
                    let mut b_post = Vec::with_capacity(pairs.len() * 2);
                    let mut b_drop = 0usize;

                    let mut i = 0usize;
                    while i < pairs.len() {
                        let tri = pairs[i].0;
                        let mut j = i + 1;
                        while j < pairs.len() && pairs[j].0 == tri {
                            j += 1;
                        }
                        let df = j - i;
                        if block_count >= 64 && df > max_df {
                            b_keys.push(tri);
                            b_offs.push(b_post.len() as u64);
                            b_drop += 1;
                            i = j;
                            continue;
                        }
                        b_keys.push(tri);
                        b_offs.push(b_post.len() as u64);
                        let mut prev = 0u32;
                        for (k, &(_, bid)) in pairs[i..j].iter().enumerate() {
                            let delta = if k == 0 { bid } else { bid - prev };
                            encode_varint(delta, &mut b_post);
                            prev = bid;
                        }
                        i = j;
                    }
                    res_ref.lock().unwrap()[b] = Some(EncodedBucket {
                        keys: b_keys,
                        rel_offsets: b_offs,
                        postings: b_post,
                        dropped: b_drop,
                    });
                });
            }
        });
        drop(owned_buckets);
        results.into_iter().flatten().collect()
    } else {
        let mut out = Vec::new();
        for mut pairs in buckets {
            if pairs.is_empty() {
                continue;
            }
            pairs.sort_unstable();
            let mut b_keys = Vec::new();
            let mut b_offs = Vec::new();
            let mut b_post = Vec::new();
            let mut b_drop = 0usize;
            let mut i = 0usize;
            while i < pairs.len() {
                let tri = pairs[i].0;
                let mut j = i + 1;
                while j < pairs.len() && pairs[j].0 == tri {
                    j += 1;
                }
                let df = j - i;
                if block_count >= 64 && df > max_df {
                    b_keys.push(tri);
                    b_offs.push(b_post.len() as u64);
                    b_drop += 1;
                    i = j;
                    continue;
                }
                b_keys.push(tri);
                b_offs.push(b_post.len() as u64);
                let mut prev = 0u32;
                for (k, &(_, bid)) in pairs[i..j].iter().enumerate() {
                    let delta = if k == 0 { bid } else { bid - prev };
                    encode_varint(delta, &mut b_post);
                    prev = bid;
                }
                i = j;
            }
            out.push(EncodedBucket {
                keys: b_keys,
                rel_offsets: b_offs,
                postings: b_post,
                dropped: b_drop,
            });
        }
        out
    };

    let total_keys: usize = encoded_buckets.iter().map(|b| b.keys.len()).sum();
    let total_post_bytes: usize = encoded_buckets.iter().map(|b| b.postings.len()).sum();
    let mut keys: Vec<u32> = Vec::with_capacity(total_keys);
    let mut offsets: Vec<u64> = Vec::with_capacity(total_keys + 1);
    let mut postings: Vec<u8> = Vec::with_capacity(total_post_bytes);
    let mut dropped_stop = 0usize;

    for b in encoded_buckets {
        let base_off = postings.len() as u64;
        keys.extend_from_slice(&b.keys);
        for ro in b.rel_offsets {
            offsets.push(base_off + ro);
        }
        postings.extend_from_slice(&b.postings);
        dropped_stop += b.dropped;
    }
    offsets.push(postings.len() as u64);

    // Serialize atomically to `<index>.trigram`
    let out_path = trigram_path_for(idx.index_path());
    let tmp_path = out_path.with_extension(format!("trigram.tmp.{}", std::process::id()));

    let header_size = std::mem::size_of::<TrigramHeader>() as u64;
    let docs_offset = align_up_64(header_size);
    let docs_bytes = (doc_node_ids.len() * 4) as u64;
    let keys_offset = align_up_64(docs_offset + docs_bytes);
    let keys_bytes = (keys.len() * 4) as u64;
    let offsets_offset = align_up_64(keys_offset + keys_bytes);
    let offsets_bytes = (offsets.len() * 8) as u64;
    let postings_offset = align_up_64(offsets_offset + offsets_bytes);
    let total_bytes = postings_offset + postings.len() as u64;

    let source_bytes = source_bytes_acc.load(Ordering::Relaxed) as u64;
    let built_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let header = TrigramHeader {
        magic: TRIGRAM_MAGIC,
        version: TRIGRAM_VERSION,
        block_size: BLOCK_SIZE as u32,
        doc_count: doc_node_ids.len() as u32,
        block_count: block_count as u32,
        trigram_count: keys.len() as u32,
        valid_doc_count: docs_indexed as u32,
        docs_offset,
        keys_offset,
        offsets_offset,
        postings_offset,
        source_bytes,
        built_at_unix,
    };

    struct TmpFileGuard {
        path: PathBuf,
        armed: bool,
    }
    impl Drop for TmpFileGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
    let mut tmp_guard = TmpFileGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    let mut f = File::create(&tmp_path)?;
    let write_pad = |f: &mut File, n: u64| -> io::Result<()> {
        const ZEROS: [u8; 64] = [0u8; 64];
        let mut rem = n as usize;
        while rem > 0 {
            let take = rem.min(64);
            f.write_all(&ZEROS[..take])?;
            rem -= take;
        }
        Ok(())
    };

    unsafe {
        f.write_all(slice::from_raw_parts(
            &header as *const TrigramHeader as *const u8,
            std::mem::size_of::<TrigramHeader>(),
        ))?;
        write_pad(&mut f, docs_offset - header_size)?;
        f.write_all(slice::from_raw_parts(
            doc_node_ids.as_ptr() as *const u8,
            doc_node_ids.len() * 4,
        ))?;
        write_pad(&mut f, keys_offset - (docs_offset + docs_bytes))?;
        f.write_all(slice::from_raw_parts(keys.as_ptr() as *const u8, keys.len() * 4))?;
        write_pad(&mut f, offsets_offset - (keys_offset + keys_bytes))?;
        f.write_all(slice::from_raw_parts(
            offsets.as_ptr() as *const u8,
            offsets.len() * 8,
        ))?;
        write_pad(&mut f, postings_offset - (offsets_offset + offsets_bytes))?;
        f.write_all(&postings)?;
    }
    drop(f);
    std::fs::rename(&tmp_path, &out_path)?;
    tmp_guard.armed = false;

    Ok(TrigramBuildStats {
        docs_indexed,
        blocks: block_count,
        unique_trigrams: keys.len(),
        dropped_stop_trigrams: dropped_stop,
        source_bytes,
        index_bytes: total_bytes,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

/// Zero-copy `mmap` reader for `<index>.trigram` (`DQT2`).
pub struct MmapTrigram {
    mmap: Mmap,
    header: TrigramHeader,
}

impl MmapTrigram {
    pub fn open(path: &Path) -> io::Result<Self> {
        let f = File::open(path)?;
        let mmap = unsafe { Mmap::map(&f)? };
        if mmap.len() < std::mem::size_of::<TrigramHeader>() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated trigram index"));
        }
        let header = unsafe { *(mmap.as_ptr() as *const TrigramHeader) };
        if header.magic != TRIGRAM_MAGIC || header.version != TRIGRAM_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid DQT2 trigram magic"));
        }
        Ok(Self { mmap, header })
    }

    #[inline]
    pub fn header(&self) -> &TrigramHeader {
        &self.header
    }

    #[inline]
    fn docs(&self) -> &[u32] {
        unsafe {
            slice::from_raw_parts(
                self.mmap.as_ptr().add(self.header.docs_offset as usize) as *const u32,
                self.header.doc_count as usize,
            )
        }
    }

    #[inline]
    fn keys(&self) -> &[u32] {
        unsafe {
            slice::from_raw_parts(
                self.mmap.as_ptr().add(self.header.keys_offset as usize) as *const u32,
                self.header.trigram_count as usize,
            )
        }
    }

    #[inline]
    fn offsets(&self) -> &[u64] {
        unsafe {
            slice::from_raw_parts(
                self.mmap.as_ptr().add(self.header.offsets_offset as usize) as *const u64,
                self.header.trigram_count as usize + 1,
            )
        }
    }

    #[inline]
    fn postings_blob(&self) -> &[u8] {
        &self.mmap[self.header.postings_offset as usize..]
    }

    /// Return the candidate `dqi` node IDs matching all selective trigrams in `pattern`,
    /// or `None` if all query trigrams were pruned stop-trigrams (caller falls back to full scan).
    pub fn candidate_nodes(&self, pattern: &str) -> Option<Vec<u32>> {
        let pb = pattern.as_bytes();
        if pb.len() < 3 {
            return None;
        }
        let mut qtris: FxHashSet<u32> = FxHashSet::default();
        extract_query_trigrams(pb, &mut qtris);
        if qtris.is_empty() {
            return None;
        }

        let keys = self.keys();
        let offsets = self.offsets();
        let blob = self.postings_blob();

        let mut found: Vec<(usize, &[u8])> = Vec::with_capacity(qtris.len());
        let mut missing = 0usize;
        for tri in qtris {
            match keys.binary_search(&tri) {
                Ok(pos) => {
                    let s = offsets[pos] as usize;
                    let e = offsets[pos + 1] as usize;
                    if s == e {
                        continue;
                    }
                    found.push((e - s, &blob[s..e]));
                }
                Err(_) => {
                    missing += 1;
                }
            }
        }

        if missing > 0 {
            return Some(Vec::new());
        }
        if found.is_empty() {
            return None;
        }

        found.sort_unstable_by_key(|(len, _)| *len);
        let mut acc = Vec::new();
        decode_posting_list(found[0].1, &mut acc);
        let mut scratch = Vec::new();
        let mut next = Vec::new();

        for &(_, slice) in &found[1..] {
            if acc.is_empty() {
                break;
            }
            decode_posting_list(slice, &mut scratch);
            next.clear();
            let (mut a, mut b) = (0usize, 0usize);
            while a < acc.len() && b < scratch.len() {
                if acc[a] == scratch[b] {
                    next.push(acc[a]);
                    a += 1;
                    b += 1;
                } else if acc[a] < scratch[b] {
                    a += 1;
                } else {
                    b += 1;
                }
            }
            std::mem::swap(&mut acc, &mut next);
        }

        let docs = self.docs();
        let bsize = self.header.block_size as usize;
        let mut nodes_out = Vec::with_capacity(acc.len() * bsize);
        for bid in acc {
            let start = (bid as usize) * bsize;
            let end = (start + bsize).min(docs.len());
            for &nid in &docs[start..end] {
                if nid != crate::format::NO_NODE {
                    nodes_out.push(nid);
                }
            }
        }
        Some(nodes_out)
    }
}

/// Ultra-fast content grep backed by `<index>.trigram` (`DQT2`) when available,
/// falling back to parallel SIMD `memmem` over all indexed text files.
pub fn grep_index(
    idx: &MmapIndex,
    pattern: &str,
    ignore_case: bool,
    limit: usize,
    threads: usize,
) -> io::Result<GrepResult> {
    let start = Instant::now();
    if pattern.is_empty() || limit == 0 {
        return Ok(GrepResult {
            matches: Vec::new(),
            candidate_files: 0,
            total_indexed_files: 0,
            used_trigram_index: false,
            duration_us: 0,
        });
    }

    let nodes = idx.nodes();
    let tri_path = trigram_path_for(idx.index_path());
    let trigram = MmapTrigram::open(&tri_path).ok();

    let (candidates, total_indexed_files, used_trigram_index) = if let Some(ref tri) = trigram {
        let total = if tri.header().valid_doc_count > 0 {
            tri.header().valid_doc_count as usize
        } else {
            tri.docs().iter().filter(|&&d| d != crate::format::NO_NODE).count()
        };
        match tri.candidate_nodes(pattern) {
            Some(cands) => (cands, total, true),
            None => {
                let all: Vec<u32> = tri
                    .docs()
                    .iter()
                    .copied()
                    .filter(|&d| d != crate::format::NO_NODE)
                    .collect();
                (all, total, false)
            }
        }
    } else {
        let slab = idx.names_slab();
        let mut all = Vec::new();
        for (id, n) in nodes.iter().enumerate() {
            if n.is_file() && n.size > 0 && n.size <= MAX_INDEXED_FILE_BYTES {
                let off = n.name_offset() as usize;
                let len = n.name_len() as usize;
                if !is_likely_binary_name(&slab[off..off + len]) {
                    all.push(id as u32);
                }
            }
        }
        let total = all.len();
        (all, total, false)
    };

    let candidate_files = candidates.len();
    if candidates.is_empty() {
        return Ok(GrepResult {
            matches: Vec::new(),
            candidate_files: 0,
            total_indexed_files,
            used_trigram_index,
            duration_us: start.elapsed().as_micros() as u64,
        });
    }

    let pat_bytes = pattern.as_bytes();
    let pat_lower: Vec<u8> = pat_bytes.iter().map(|&b| ascii_lower(b)).collect();
    let n_threads = threads.clamp(1, 32).min(candidates.len().max(1));
    let next_idx = AtomicUsize::new(0);
    let found_count = AtomicUsize::new(0);
    let out = Mutex::new(Vec::<GrepMatch>::new());

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            let cands_ref = &candidates;
            let next_ref = &next_idx;
            let count_ref = &found_count;
            let out_ref = &out;
            let pat_lower_ref = &pat_lower;

            s.spawn(move || {
                let finder = if ignore_case {
                    memmem::Finder::new(pat_lower_ref)
                } else {
                    memmem::Finder::new(pat_bytes)
                };
                let mut buf = Vec::with_capacity(64 * 1024);
                let mut lower_buf = Vec::new();
                let mut local_matches = Vec::new();

                loop {
                    if count_ref.load(Ordering::Relaxed) >= limit {
                        break;
                    }
                    let ci = next_ref.fetch_add(1, Ordering::Relaxed);
                    if ci >= cands_ref.len() {
                        break;
                    }
                    let nid = cands_ref[ci];
                    let expected_sz = nodes.get(nid as usize).map(|n| n.size as usize).unwrap_or(0);
                    let path = idx.full_path(NodeRef::Base(nid));
                    if !read_file_fast(&path, expected_sz, &mut buf) {
                        continue;
                    }
                    if !used_trigram_index {
                        let probe = buf.len().min(8192);
                        if memchr::memchr(0, &buf[..probe]).is_some() {
                            continue;
                        }
                    }

                    let hay: &[u8] = if ignore_case {
                        lower_buf.clear();
                        lower_buf.extend(buf.iter().map(|&b| ascii_lower(b)));
                        &lower_buf
                    } else {
                        &buf
                    };

                    if finder.find(hay).is_none() {
                        continue;
                    }

                    // Extract matching lines with line numbers
                    let mut line_num = 1usize;
                    let mut line_start = 0usize;
                    while line_start < buf.len() {
                        let line_end = memchr::memchr(b'\n', &buf[line_start..])
                            .map(|rel| line_start + rel)
                            .unwrap_or(buf.len());
                        let hay_line = &hay[line_start..line_end];
                        if finder.find(hay_line).is_some() {
                            let raw_line = &buf[line_start..line_end];
                            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                            let snippet = if trimmed.len() > 200 {
                                format!("{}...", String::from_utf8_lossy(&trimmed[..200]))
                            } else {
                                String::from_utf8_lossy(trimmed).into_owned()
                            };
                            local_matches.push(GrepMatch {
                                path: path.clone(),
                                line_num,
                                line: snippet,
                            });
                            if count_ref.fetch_add(1, Ordering::Relaxed) + 1 >= limit {
                                break;
                            }
                        }
                        line_num += 1;
                        line_start = line_end + 1;
                    }
                }

                if !local_matches.is_empty() {
                    out_ref.lock().unwrap().extend(local_matches);
                }
            });
        }
    });

    let mut matches = out.into_inner().unwrap();
    matches.truncate(limit);

    Ok(GrepResult {
        matches,
        candidate_files,
        total_indexed_files,
        used_trigram_index,
        duration_us: start.elapsed().as_micros() as u64,
    })
}
