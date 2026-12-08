//! High-throughput FastCDC content-defined chunking, BLAKE3 hashing, atomic file
//! writes with nanosecond mtime preservation, and zero-copy APFS/FICLONE reflinks.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fastcdc::v2020::FastCDC;
use memmap2::Mmap;
use serde::{Deserialize, Serialize};

/// Files strictly smaller than this threshold are solid-batched into a single
/// continuous Zstd stream (maximizing cross-file compression and eliminating RTTs).
/// Files >= this threshold use FastCDC content-defined chunking for byte-shift-immune
/// delta transfer.
pub const SMALL_FILE_THRESHOLD: u64 = 64 * 1024;

/// FastCDC v2020 parameters: 16 KiB min / 64 KiB avg / 256 KiB max.
pub const CDC_MIN_SIZE: u32 = 16 * 1024;
pub const CDC_AVG_SIZE: u32 = 64 * 1024;
pub const CDC_MAX_SIZE: u32 = 256 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Reference to a single content-defined chunk inside a file.
/// Uses 128-bit truncated BLAKE3 (half the metadata size of SHA-256 while still
/// offering 2^64 collision resistance).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChunkRef {
    pub offset: u64,
    pub len: u32,
    pub hash: [u8; 16],
}

/// Compute full 256-bit BLAKE3 hash of a file using streaming I/O (or mmap for large files).
pub fn hash_file_blake3(path: &Path) -> io::Result<[u8; 32]> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    if len == 0 {
        return Ok(*hasher.finalize().as_bytes());
    }
    if len >= 128 * 1024 {
        // SAFETY: read-only mapping of an immutable/regular file for hashing.
        if let Ok(mmap) = unsafe { Mmap::map(&f) } {
            hasher.update(&mmap);
            return Ok(*hasher.finalize().as_bytes());
        }
    }
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Compute both the full 256-bit BLAKE3 hash AND the FastCDC chunk table for a file.
/// Zero-copy via `mmap` when possible; falls back to buffered read cleanly.
pub fn chunk_file_fastcdc(path: &Path) -> io::Result<([u8; 32], Vec<ChunkRef>)> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    if len == 0 {
        let h = *blake3::hash(&[]).as_bytes();
        return Ok((h, Vec::new()));
    }

    // Try read-only mmap for zero-copy chunking & hashing.
    if let Ok(mmap) = unsafe { Mmap::map(&f) } {
        return Ok(chunk_slice_fastcdc(&mmap));
    }

    let mut data = Vec::with_capacity(len as usize);
    let mut reader = BufReader::new(f);
    reader.read_to_end(&mut data)?;
    Ok(chunk_slice_fastcdc(&data))
}

/// Pure in-memory FastCDC + BLAKE3 chunker (used by both mmap path and tests).
pub fn chunk_slice_fastcdc(data: &[u8]) -> ([u8; 32], Vec<ChunkRef>) {
    let file_hash = *blake3::hash(data).as_bytes();
    if data.is_empty() {
        return (file_hash, Vec::new());
    }
    if data.len() < CDC_MIN_SIZE as usize {
        let mut h16 = [0u8; 16];
        h16.copy_from_slice(&file_hash[..16]);
        return (
            file_hash,
            vec![ChunkRef {
                offset: 0,
                len: data.len() as u32,
                hash: h16,
            }],
        );
    }

    let chunker = FastCDC::new(data, CDC_MIN_SIZE, CDC_AVG_SIZE, CDC_MAX_SIZE);
    let mut chunks = Vec::with_capacity((data.len() / CDC_AVG_SIZE as usize).saturating_add(2));
    for c in chunker {
        let slice = &data[c.offset..c.offset + c.length];
        let digest = blake3::hash(slice);
        let mut h16 = [0u8; 16];
        h16.copy_from_slice(&digest.as_bytes()[..16]);
        chunks.push(ChunkRef {
            offset: c.offset as u64,
            len: c.length as u32,
            hash: h16,
        });
    }
    (file_hash, chunks)
}

/// Create a unique temporary path in the same directory as `dest` so final `rename` is atomic.
pub fn temp_path_for(dest: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".dq-sync-tmp-{pid}-{seq}"))
}

/// Create `dir` and any missing ancestors, temporarily adding owner `rwx` (0o700) to
/// existing read-only intermediate directories (common in CodeQL, Go pkg/mod, Bazel, Lean).
pub fn create_dir_all_writable(dir: &Path) -> io::Result<()> {
    if let Err(e) = fs::create_dir_all(dir) {
        if e.kind() == io::ErrorKind::PermissionDenied {
            // Walk ancestors from shortest existing prefix downward and make them owner-rwx.
            let mut cur = PathBuf::new();
            for comp in dir.components() {
                cur.push(comp);
                if cur.is_dir() {
                    ensure_dir_writable(&cur);
                } else {
                    if let Some(parent) = cur.parent() {
                        ensure_dir_writable(parent);
                    }
                    fs::create_dir(&cur)?;
                }
            }
            return Ok(());
        }
        return Err(e);
    }
    ensure_dir_writable(dir);
    Ok(())
}

/// Atomically write a file by invoking `write_fn` on a sibling temp file, setting
/// permissions and nanosecond mtime on the open fd, and renaming into place.
pub fn atomic_write_file<F>(dest: &Path, mode: u32, mtime_ns: i64, write_fn: F) -> io::Result<()>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let tmp = temp_path_for(dest);
    let mut f = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
        Ok(f) => f,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || e.kind() == io::ErrorKind::PermissionDenied =>
        {
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    create_dir_all_writable(parent)?;
                }
            }
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e2| {
                    io::Error::new(e2.kind(), format!("create {}: {e2}", tmp.display()))
                })?
        }
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("create {}: {e}", tmp.display()),
            ))
        }
    };
    let res = (|| -> io::Result<()> {
        write_fn(&mut f)?;
        f.flush()?;
        set_fd_mode_and_mtime(&f, mode, mtime_ns);
        drop(f);
        if let Err(e) = fs::rename(&tmp, dest) {
            if e.kind() == io::ErrorKind::PermissionDenied {
                ensure_writable(dest);
                if let Some(parent) = dest.parent() {
                    ensure_dir_writable(parent);
                }
                fs::rename(&tmp, dest).map_err(|e2| {
                    io::Error::new(e2.kind(), format!("rename -> {}: {e2}", dest.display()))
                })?;
            } else {
                return Err(io::Error::new(
                    e.kind(),
                    format!("rename -> {}: {e}", dest.display()),
                ));
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// High-speed file writer for unpacked small-file batches:
/// - For brand-new files (`O_CREAT | O_EXCL`), writes directly with `open` + `write_all` +
///   `fchmod`/`futimens` (3 syscalls total, zero temp file or rename lock!).
/// - If the destination already exists (`AlreadyExists`), automatically falls back to
///   `atomic_write_file` for 100% crash-safe atomic replacement.
pub fn fast_write_file_bytes(
    dest: &Path,
    data: &[u8],
    mode: u32,
    mtime_ns: i64,
) -> io::Result<()> {
    let open_new = |p: &Path| -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let perm = mode & 0o777;
            if perm != 0 {
                opts.mode(perm);
            }
        }
        opts.open(p)
    };

    let f_res = match open_new(dest) {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return atomic_write_file(dest, mode, mtime_ns, |out| out.write_all(data));
        }
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || e.kind() == io::ErrorKind::PermissionDenied =>
        {
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    create_dir_all_writable(parent)?;
                }
            }
            match open_new(dest) {
                Ok(f) => Ok(f),
                Err(e2) if e2.kind() == io::ErrorKind::AlreadyExists => {
                    return atomic_write_file(dest, mode, mtime_ns, |out| out.write_all(data));
                }
                Err(e2) => Err(e2),
            }
        }
        Err(e) => Err(e),
    };

    let mut f = f_res?;
    if let Err(e) = (|| -> io::Result<()> {
        if !data.is_empty() {
            f.write_all(data)?;
        }
        set_fd_mode_and_mtime(&f, mode, mtime_ns);
        Ok(())
    })() {
        drop(f);
        let _ = fs::remove_file(dest);
        return Err(e);
    }
    Ok(())
}

/// Apply POSIX permissions and nanosecond mtime directly on an open file descriptor
/// (`fchmod` + `futimens` — zero path lookups!).
#[inline]
pub fn set_fd_mode_and_mtime(file: &File, mode: u32, mtime_ns: i64) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        let perm_bits = mode & 0o7777;
        if perm_bits != 0 {
            // SAFETY: valid open file descriptor.
            unsafe {
                libc::fchmod(fd, perm_bits as libc::mode_t);
            }
        }
        if mtime_ns > 0 {
            let secs = mtime_ns.div_euclid(1_000_000_000) as libc::time_t;
            let nsecs = mtime_ns.rem_euclid(1_000_000_000) as libc::c_long;
            let times = [
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: nsecs,
                },
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: nsecs,
                },
            ];
            // SAFETY: valid open file descriptor and initialized timespec[2].
            unsafe {
                libc::futimens(fd, times.as_ptr());
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = mode;
        if mtime_ns > 0 {
            let secs = mtime_ns.div_euclid(1_000_000_000) as u64;
            let nsecs = mtime_ns.rem_euclid(1_000_000_000) as u32;
            let st = std::time::UNIX_EPOCH + std::time::Duration::new(secs, nsecs);
            let _ = file.set_modified(st);
        }
    }
}

/// Zero-copy clone (`clonefile` on macOS APFS, `FICLONE` on Linux Btrfs/XFS) with
/// automatic fallback to normal copy, followed by atomic rename and metadata preservation.
pub fn reflink_or_copy(src: &Path, dest: &Path, mode: u32, mtime_ns: i64) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir_all_writable(parent)?;
        }
    }
    let tmp = temp_path_for(dest);
    let res = (|| -> io::Result<()> {
        if !try_reflink(src, &tmp) {
            fs::copy(src, &tmp).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("copy {} -> {}: {e}", src.display(), tmp.display()),
                )
            })?;
        }
        set_mode_and_mtime(&tmp, mode, mtime_ns)?;
        if let Err(e) = fs::rename(&tmp, dest) {
            if e.kind() == io::ErrorKind::PermissionDenied {
                ensure_writable(dest);
                fs::rename(&tmp, dest)?;
            } else {
                return Err(e);
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(unix)]
fn ensure_dir_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(dir) {
        let m = meta.permissions().mode();
        if (m & 0o700) != 0o700 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(m | 0o700));
        }
    }
}

#[cfg(not(unix))]
fn ensure_dir_writable(_dir: &Path) {}

#[cfg(unix)]
fn ensure_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() {
            let m = meta.permissions().mode();
            if (m & 0o200) == 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(m | 0o200));
            }
        }
    }
}

#[cfg(not(unix))]
fn ensure_writable(_path: &Path) {}

#[cfg(target_os = "macos")]
fn try_reflink(src: &Path, dst: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_src) = CString::new(src.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(c_dst) = CString::new(dst.as_os_str().as_bytes()) else {
        return false;
    };
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }
    // SAFETY: both paths are valid NUL-terminated C strings.
    unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) == 0 }
}

#[cfg(target_os = "linux")]
fn try_reflink(src: &Path, dst: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let Ok(src_f) = File::open(src) else {
        return false;
    };
    let Ok(dst_f) = OpenOptions::new().write(true).create_new(true).open(dst) else {
        return false;
    };
    // SAFETY: standard Linux FICLONE ioctl on two valid open regular file descriptors.
    let ok = unsafe { libc::ioctl(dst_f.as_raw_fd(), FICLONE as _, src_f.as_raw_fd()) == 0 };
    if !ok {
        drop(dst_f);
        let _ = fs::remove_file(dst);
    }
    ok
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn try_reflink(_src: &Path, _dst: &Path) -> bool {
    false
}

/// Apply POSIX permission bits (when non-zero on Unix) and nanosecond mtime.
pub fn set_mode_and_mtime(path: &Path, mode: u32, mtime_ns: i64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let perm_bits = mode & 0o7777;
        if perm_bits != 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(perm_bits));
        }

        if mtime_ns > 0 {
            if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
                let secs = mtime_ns.div_euclid(1_000_000_000) as libc::time_t;
                let nsecs = mtime_ns.rem_euclid(1_000_000_000) as libc::c_long;
                let times = [
                    libc::timespec {
                        tv_sec: secs,
                        tv_nsec: nsecs,
                    },
                    libc::timespec {
                        tv_sec: secs,
                        tv_nsec: nsecs,
                    },
                ];
                // SAFETY: valid NUL-terminated path and two initialized timespecs.
                unsafe {
                    libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = mode;
        if mtime_ns > 0 {
            let secs = mtime_ns.div_euclid(1_000_000_000) as u64;
            let nsecs = mtime_ns.rem_euclid(1_000_000_000) as u32;
            let st = std::time::UNIX_EPOCH + std::time::Duration::new(secs, nsecs);
            if let Ok(f) = OpenOptions::new().write(true).open(path) {
                let _ = f.set_modified(st);
            }
        }
    }
    Ok(())
}

/// Extract nanosecond mtime from `fs::Metadata`.
pub fn metadata_mtime_ns(meta: &fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64).saturating_mul(1_000_000_000) + d.subsec_nanos() as i64)
            .unwrap_or(0)
    }
}

/// Extract POSIX mode bits (0 on Windows).
pub fn metadata_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_shift_resilience() {
        // 512 KiB pseudo-random deterministic buffer
        let mut base = vec![0u8; 512 * 1024];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for b in &mut base {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (state >> 56) as u8;
        }
        let (_, chunks_a) = chunk_slice_fastcdc(&base);
        assert!(chunks_a.len() >= 4);

        // Prepend 37 bytes at the start (Syncthing fixed-size blocks would invalidate 100% of blocks!)
        let mut shifted = Vec::with_capacity(base.len() + 37);
        shifted.extend_from_slice(&[0xAB; 37]);
        shifted.extend_from_slice(&base);
        let (_, chunks_b) = chunk_slice_fastcdc(&shifted);

        let set_a: rustc_hash::FxHashSet<[u8; 16]> = chunks_a.iter().map(|c| c.hash).collect();
        let reused_bytes: u64 = chunks_b
            .iter()
            .filter(|c| set_a.contains(&c.hash))
            .map(|c| c.len as u64)
            .sum();
        // FastCDC must preserve the vast majority of chunks despite the front insertion!
        assert!(
            reused_bytes > (base.len() as u64) * 7 / 10,
            "expected >70% chunk reuse on front insert, got {reused_bytes}/{}",
            base.len()
        );
    }
}
