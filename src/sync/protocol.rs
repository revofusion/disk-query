//! Lean binary Zstd-framed RPC protocol for `dq sync` over SSH stdio (or in-memory pipes).
//!
//! Frame layout: `[u8 tag][u32 little-endian payload_len][payload bytes]`.
//! Bulk file batches and FastCDC chunks are streamed through continuous Zstd frames
//! (solid compression across small files for 5-20x bandwidth savings over Syncthing's
//! per-block LZ4).

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::sync::chunker::ChunkRef;
use crate::sync::tree::{EntryKind, MerkleNode, SyncEntry};

pub const PROTO_VERSION: u32 = 1;
const MAX_FRAME_LEN: usize = 128 * 1024 * 1024; // 128 MiB safety cap per frame

/// Exact byte-counting reader wrapper to measure true wire bandwidth.
pub struct CountingReader<R> {
    pub inner: R,
    pub bytes: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    pub fn new(inner: R, bytes: Arc<AtomicU64>) -> Self {
        Self { inner, bytes }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Exact byte-counting writer wrapper to measure true wire bandwidth.
pub struct CountingWriter<W> {
    pub inner: W,
    pub bytes: Arc<AtomicU64>,
}

impl<W> CountingWriter<W> {
    pub fn new(inner: W, bytes: Arc<AtomicU64>) -> Self {
        Self { inner, bytes }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Metadata-only operation executed directly on the receiver (0 file bytes on wire).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MetaOp {
    Mkdir {
        rel_path: String,
        mode: u32,
    },
    Symlink {
        rel_path: String,
        target: String,
    },
    /// Zero-wire-byte local APFS `clonefile` / Linux `FICLONE` copy (for renames & dedup).
    ReflinkCopy {
        src_rel: String,
        dst_rel: String,
        mode: u32,
        mtime_ns: i64,
    },
    Delete {
        rel_path: String,
        kind: EntryKind,
    },
    SetMeta {
        rel_path: String,
        mode: u32,
        mtime_ns: i64,
    },
}

/// Recipe for assembling a large file from existing local chunks + newly transferred chunks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkSource {
    /// None = take from the accompanying transferred chunk table by `hash`.
    /// Some((src_rel_path, offset)) = reuse existing bytes directly from disk on receiver!
    pub existing: Option<(String, u64)>,
    pub len: u32,
    pub hash: [u8; 16],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LargeFileRecipe {
    pub rel_path: String,
    pub mode: u32,
    pub mtime_ns: i64,
    pub expected_blake3: [u8; 32],
    pub pieces: Vec<ChunkSource>,
}

/// Header for a single file inside a solid Zstd-compressed small-file batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmallFileHeader {
    pub rel_path: String,
    pub mode: u32,
    pub mtime_ns: i64,
    pub len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RpcMessage {
    Hello {
        proto: u32,
        hostname: String,
        ignore_patterns: Vec<String>,
        include_ds_store: bool,
        zstd_level: i32,
    },
    HelloAck {
        proto: u32,
        hostname: String,
        root_canonical: String,
        total_files: u64,
        total_bytes: u64,
        root_hash: [u8; 32],
    },
    /// Request Merkle nodes for the given relative directories (`""` for root).
    MerkleReq {
        dirs: Vec<String>,
    },
    MerkleResp {
        nodes: Vec<MerkleNode>,
    },
    /// Request direct entries (or full subtrees) for diverged directories.
    ListDirsReq {
        dirs: Vec<String>,
        recursive: bool,
    },
    ListDirsResp {
        entries: Vec<SyncEntry>,
    },
    /// Compute full BLAKE3 hashes for candidate conflict / dedup files.
    HashFilesReq {
        paths: Vec<String>,
    },
    HashFilesResp {
        hashes: Vec<(String, [u8; 32])>,
    },
    /// Compute FastCDC chunk tables for large files on remote.
    ChunkIndexReq {
        paths: Vec<String>,
    },
    ChunkIndexResp {
        files: Vec<(String, [u8; 32], Vec<ChunkRef>)>,
    },
    /// Push a solid Zstd-compressed batch of small files to remote.
    PutSmallBatch {
        headers: Vec<SmallFileHeader>,
        zstd_data: Vec<u8>,
    },
    /// Request remote to pack & stream a solid Zstd-compressed batch of small files.
    GetSmallBatchReq {
        paths: Vec<String>,
    },
    GetSmallBatchResp {
        headers: Vec<SmallFileHeader>,
        zstd_data: Vec<u8>,
    },
    /// Push unique missing FastCDC chunks (Zstd-compressed) + large-file recipes.
    PutLargeDelta {
        /// Ordered `(hash16, len)` corresponding to concatenated raw bytes inside `zstd_chunks`.
        chunk_index: Vec<([u8; 16], u32)>,
        zstd_chunks: Vec<u8>,
        recipes: Vec<LargeFileRecipe>,
    },
    /// Request specific byte ranges `(rel_path, offset, len, hash16)` from remote, returned
    /// solid-compressed in one Zstd blob!
    GetChunksReq {
        requests: Vec<(String, u64, u32, [u8; 16])>,
    },
    GetChunksResp {
        chunk_index: Vec<([u8; 16], u32)>,
        zstd_chunks: Vec<u8>,
    },
    /// Execute zero-wire metadata/directory/symlink/reflink/delete operations.
    ApplyMetaOps {
        ops: Vec<MetaOp>,
    },
    /// Ask remote agent to re-scan (e.g. after watch detects changes) and report new root hash.
    RescanReq,
    RescanResp {
        total_files: u64,
        total_bytes: u64,
        root_hash: [u8; 32],
    },
    /// Poll remote native FS watcher (non-blocking or wait up to `timeout_ms`) for dirty dirs.
    WatchPollReq {
        timeout_ms: u64,
    },
    WatchPollResp {
        dirty_dirs: Vec<String>,
    },
    Ack,
    Shutdown,
    Error(String),
}

const TAG_JSON: u8 = 1;
const TAG_ZSTD_JSON: u8 = 2;
const TAG_BINARY_SPLIT: u8 = 3;

/// Write one length-prefixed frame.
/// - Bulk Zstd payloads (`PutSmallBatch`, `GetSmallBatchResp`, `PutLargeDelta`, `GetChunksResp`)
///   use `TAG_BINARY_SPLIT`: `[tag=3][u32 hdr_len][hdr_json][u32 blob_len][raw_zstd_bytes]` so
///   compressed bytes are sent 100% raw with ZERO JSON-array or base64 overhead!
/// - Large control frames (> 2 KiB) are automatically Zstd-compressed via `TAG_ZSTD_JSON`.
pub fn write_msg<W: Write>(w: &mut W, msg: &RpcMessage, zstd_level: i32) -> io::Result<()> {
    let split_blob: Option<(&[u8], RpcMessage)> = match msg {
        RpcMessage::PutSmallBatch { headers, zstd_data } => Some((
            zstd_data.as_slice(),
            RpcMessage::PutSmallBatch {
                headers: headers.clone(),
                zstd_data: Vec::new(),
            },
        )),
        RpcMessage::GetSmallBatchResp { headers, zstd_data } => Some((
            zstd_data.as_slice(),
            RpcMessage::GetSmallBatchResp {
                headers: headers.clone(),
                zstd_data: Vec::new(),
            },
        )),
        RpcMessage::PutLargeDelta {
            chunk_index,
            zstd_chunks,
            recipes,
        } => Some((
            zstd_chunks.as_slice(),
            RpcMessage::PutLargeDelta {
                chunk_index: chunk_index.clone(),
                zstd_chunks: Vec::new(),
                recipes: recipes.clone(),
            },
        )),
        RpcMessage::GetChunksResp {
            chunk_index,
            zstd_chunks,
        } => Some((
            zstd_chunks.as_slice(),
            RpcMessage::GetChunksResp {
                chunk_index: chunk_index.clone(),
                zstd_chunks: Vec::new(),
            },
        )),
        _ => None,
    };

    if let Some((blob, shell_msg)) = split_blob {
        let raw_hdr = serde_json::to_vec(&shell_msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let hdr_bytes = if raw_hdr.len() > 1024 {
            zstd::bulk::compress(&raw_hdr, zstd_level.clamp(1, 19))
                .ok()
                .filter(|c| c.len() < raw_hdr.len())
                .map(|c| (1u8, c))
                .unwrap_or((0u8, raw_hdr))
        } else {
            (0u8, raw_hdr)
        };
        if hdr_bytes.1.len() > MAX_FRAME_LEN || blob.len() > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary split frame exceeds max length",
            ));
        }
        let mut prefix = [0u8; 10];
        prefix[0] = TAG_BINARY_SPLIT;
        prefix[1] = hdr_bytes.0;
        prefix[2..6].copy_from_slice(&(hdr_bytes.1.len() as u32).to_le_bytes());
        prefix[6..10].copy_from_slice(&(blob.len() as u32).to_le_bytes());
        w.write_all(&prefix)?;
        w.write_all(&hdr_bytes.1)?;
        w.write_all(blob)?;
        w.flush()?;
        return Ok(());
    }

    let raw = serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let (tag, payload) = if raw.len() > 2048 {
        let compressed = zstd::bulk::compress(&raw, zstd_level.clamp(1, 19))
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        if compressed.len() < raw.len() {
            (TAG_ZSTD_JSON, compressed)
        } else {
            (TAG_JSON, raw)
        }
    } else {
        (TAG_JSON, raw)
    };

    if payload.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame exceeds max length ({})", payload.len()),
        ));
    }

    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()?;
    Ok(())
}

/// Read one length-prefixed frame.
pub fn read_msg<R: Read>(r: &mut R) -> io::Result<RpcMessage> {
    let mut tag_buf = [0u8; 1];
    r.read_exact(&mut tag_buf)?;
    let tag = tag_buf[0];

    if tag == TAG_BINARY_SPLIT {
        let mut meta = [0u8; 9];
        r.read_exact(&mut meta)?;
        let hdr_zstd = meta[0];
        let hdr_len = u32::from_le_bytes([meta[1], meta[2], meta[3], meta[4]]) as usize;
        let blob_len = u32::from_le_bytes([meta[5], meta[6], meta[7], meta[8]]) as usize;
        if hdr_len > MAX_FRAME_LEN || blob_len > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incoming binary split frame too large",
            ));
        }
        let mut hdr_payload = vec![0u8; hdr_len];
        r.read_exact(&mut hdr_payload)?;
        let mut blob = vec![0u8; blob_len];
        r.read_exact(&mut blob)?;

        let json_bytes = if hdr_zstd != 0 {
            zstd::stream::decode_all(&hdr_payload[..])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        } else {
            hdr_payload
        };
        let mut msg: RpcMessage = serde_json::from_slice(&json_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        match &mut msg {
            RpcMessage::PutSmallBatch { zstd_data, .. }
            | RpcMessage::GetSmallBatchResp { zstd_data, .. } => *zstd_data = blob,
            RpcMessage::PutLargeDelta { zstd_chunks, .. }
            | RpcMessage::GetChunksResp { zstd_chunks, .. } => *zstd_chunks = blob,
            _ => {}
        }
        return Ok(msg);
    }

    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("incoming frame too large ({len} bytes)"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;

    let json_bytes = match tag {
        TAG_JSON => payload,
        TAG_ZSTD_JSON => zstd::stream::decode_all(&payload[..])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown protocol frame tag {other}"),
            ))
        }
    };

    serde_json::from_slice(&json_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Pack a list of small files from `root` into one continuous Zstd-compressed solid stream,
/// reading files and computing BLAKE3 hashes in parallel in a single pass (zero double-reads!).
pub fn pack_small_batch(
    root: &std::path::Path,
    entries: &[SyncEntry],
    zstd_level: i32,
) -> io::Result<(Vec<SmallFileHeader>, Vec<u8>, u64, Vec<(String, [u8; 32])>)> {
    if entries.is_empty() {
        return Ok((Vec::new(), Vec::new(), 0, Vec::new()));
    }

    // Parallel single-pass file read + in-memory BLAKE3 hash for batches of >= 16 files.
    let read_items: Vec<Option<(SmallFileHeader, Vec<u8>, [u8; 32])>> = if entries.len() >= 16 {
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4)
            .min(entries.len());
        let chunk = entries.len().div_ceil(n_threads);
        let mut out: Vec<Option<(SmallFileHeader, Vec<u8>, [u8; 32])>> = Vec::with_capacity(entries.len());
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(n_threads);
            for slice in entries.chunks(chunk) {
                handles.push(s.spawn(move || {
                    let mut local = Vec::with_capacity(slice.len());
                    for e in slice {
                        let abs = root.join(&e.rel_path);
                        let Ok(bytes) = std::fs::read(&abs) else {
                            local.push(None);
                            continue;
                        };
                        let hash = *blake3::hash(&bytes).as_bytes();
                        let len = bytes.len() as u64;
                        local.push(Some((
                            SmallFileHeader {
                                rel_path: e.rel_path.clone(),
                                mode: e.mode,
                                mtime_ns: e.mtime_ns,
                                len,
                            },
                            bytes,
                            hash,
                        )));
                    }
                    local
                }));
            }
            for h in handles {
                if let Ok(part) = h.join() {
                    out.extend(part);
                }
            }
        });
        out
    } else {
        entries
            .iter()
            .map(|e| {
                let abs = root.join(&e.rel_path);
                let bytes = std::fs::read(&abs).ok()?;
                let hash = *blake3::hash(&bytes).as_bytes();
                let len = bytes.len() as u64;
                Some((
                    SmallFileHeader {
                        rel_path: e.rel_path.clone(),
                        mode: e.mode,
                        mtime_ns: e.mtime_ns,
                        len,
                    },
                    bytes,
                    hash,
                ))
            })
            .collect()
    };

    let mut headers = Vec::with_capacity(read_items.len());
    let mut hashes = Vec::with_capacity(read_items.len());
    let mut enc = zstd::stream::Encoder::new(Vec::new(), zstd_level.clamp(1, 19))?;
    let mut raw_total = 0u64;

    for item in read_items.into_iter().flatten() {
        let (hdr, bytes, hash) = item;
        enc.write_all(&bytes)?;
        raw_total += hdr.len;
        hashes.push((hdr.rel_path.clone(), hash));
        headers.push(hdr);
    }

    let zstd_data = enc.finish()?;
    Ok((headers, zstd_data, raw_total, hashes))
}

/// Unpack a solid Zstd-compressed small-file batch onto disk under `root`.
/// Decompresses the bounded batch in one streaming pass, creates unique parent directories
/// once, and writes files in parallel across worker threads.
pub fn unpack_small_batch(
    root: &std::path::Path,
    headers: &[SmallFileHeader],
    zstd_data: &[u8],
) -> io::Result<u64> {
    if headers.is_empty() {
        return Ok(0);
    }

    let total_raw: usize = headers.iter().map(|h| h.len as usize).sum();
    let mut dec = zstd::stream::Decoder::new(zstd_data)?;

    // Fast single-file or tiny-batch path: stream straight into memory & write.
    if headers.len() < 16 {
        let mut total_written = 0u64;
        let mut buf = Vec::new();
        for h in headers {
            let len = h.len as usize;
            buf.resize(len, 0);
            if len > 0 {
                dec.read_exact(&mut buf)?;
            }
            let dest = root.join(&h.rel_path);
            crate::sync::chunker::fast_write_file_bytes(&dest, &buf, h.mode, h.mtime_ns)?;
            total_written += h.len;
        }
        return Ok(total_written);
    }

    // Bounded batch (<= 16 MiB): decompress into one contiguous slab (1 allocation!),
    // pre-create unique parent dirs once, then fan out file writes across 8 threads.
    let mut slab = vec![0u8; total_raw];
    if total_raw > 0 {
        dec.read_exact(&mut slab)?;
    }

    let mut offsets: Vec<(usize, usize)> = Vec::with_capacity(headers.len());
    let mut cursor = 0usize;
    let mut unique_dirs: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();
    for h in headers {
        let len = h.len as usize;
        offsets.push((cursor, cursor + len));
        cursor += len;
        if let Some(slash) = h.rel_path.rfind('/') {
            unique_dirs.insert(&h.rel_path[..slash]);
        }
    }

    for rel_dir in unique_dirs {
        let dir_abs = root.join(rel_dir);
        crate::sync::chunker::create_dir_all_writable(&dir_abs)?;
    }

    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
        .min(headers.len());
    let chunk = headers.len().div_ceil(n_threads);
    let first_err: std::sync::Mutex<Option<io::Error>> = std::sync::Mutex::new(None);
    let slab_ref = slab.as_slice();
    let offsets_ref = offsets.as_slice();
    let err_ref = &first_err;

    std::thread::scope(|s| {
        for t in 0..n_threads {
            let lo = t * chunk;
            if lo >= headers.len() {
                break;
            }
            let hi = ((t + 1) * chunk).min(headers.len());
            s.spawn(move || {
                for i in lo..hi {
                    let h = &headers[i];
                    let (a, b) = offsets_ref[i];
                    let dest = root.join(&h.rel_path);
                    if let Err(e) = crate::sync::chunker::fast_write_file_bytes(
                        &dest,
                        &slab_ref[a..b],
                        h.mode,
                        h.mtime_ns,
                    ) {
                        let mut g = err_ref.lock().unwrap();
                        if g.is_none() {
                            *g = Some(e);
                        }
                        break;
                    }
                }
            });
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    Ok(total_raw as u64)
}
