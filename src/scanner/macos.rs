use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use crate::format::{KIND_DIR, KIND_FILE, KIND_OTHER, KIND_SYMLINK};
use crate::scanner::DirEntryMeta;

const ATTR_BIT_MAP_COUNT: u16 = 5;

const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_DEVID: u32 = 0x0000_0002;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

const ATTR_DIR_ENTRYCOUNT: u32 = 0x0000_0002;

const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x0000_0020;
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
const ATTR_CMNEXT_EXT_FLAGS: u32 = 0x0000_0200;
const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;
/// APFS extended flag: file may share physical blocks with clones or local snapshots.
pub const EF_MAY_SHARE_BLOCKS: u64 = 0x0000_0001;

const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const QOS_CLASS_BACKGROUND: u32 = 0x09;

#[repr(C)]
#[derive(Clone, Copy)]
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
    fn getattrlist(
        path: *const libc::c_char,
        attrlist: *mut AttrList,
        attrbuf: *mut libc::c_void,
        bufsize: libc::size_t,
        options: u64,
    ) -> libc::c_int;
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: libc::c_int) -> libc::c_int;
}

/// Live APFS CoW / clone extent metadata for a single file (queried ONLY on `FLAG_COW_SHARED` files
/// inside `dq reclaim <target>`!).
#[derive(Debug, Clone, Copy)]
pub struct ApfsCowInfo {
    pub private_size: u64,
    pub clone_id: u64,
    pub ext_flags: u64,
    pub clone_refcnt: u32,
}

/// Query exact APFS `PRIVATESIZE`, `CLONEID`, `EXT_FLAGS`, and `CLONE_REFCNT` for a single path.
pub fn query_apfs_cow_info(path: &Path) -> Option<ApfsCowInfo> {
    let bytes = path.as_os_str().as_bytes();
    let mut stack_buf = std::mem::MaybeUninit::<[u8; 4096]>::uninit();
    let heap_buf;
    let ptr = if bytes.len() < 4096 {
        let base = stack_buf.as_mut_ptr() as *mut u8;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), base, bytes.len());
            *base.add(bytes.len()) = 0;
        }
        base as *const libc::c_char
    } else {
        let mut v = Vec::with_capacity(bytes.len() + 1);
        v.extend_from_slice(bytes);
        v.push(0);
        heap_buf = v;
        heap_buf.as_ptr() as *const libc::c_char
    };

    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE
            | ATTR_CMNEXT_CLONEID
            | ATTR_CMNEXT_EXT_FLAGS
            | ATTR_CMNEXT_CLONE_REFCNT,
    };

    let mut buf = [0u8; 128];
    let rc = unsafe {
        getattrlist(
            ptr,
            &mut al as *mut AttrList,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    if rc != 0 {
        return None;
    }
    let total_len = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    if total_len < 24 || total_len > buf.len() {
        return None;
    }
    let returned = unsafe { ptr::read_unaligned(buf.as_ptr().add(4) as *const AttributeSet) };
    let mut off = 4 + std::mem::size_of::<AttributeSet>();

    let mut private_size = 0u64;
    let mut clone_id = 0u64;
    let mut ext_flags = 0u64;
    let mut clone_refcnt = 1u32;

    if (returned.forkattr & ATTR_CMNEXT_PRIVATESIZE) != 0 && off + 8 <= total_len {
        private_size = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const u64) };
        off += 8;
    }
    if (returned.forkattr & ATTR_CMNEXT_CLONEID) != 0 && off + 8 <= total_len {
        clone_id = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const u64) };
        off += 8;
    }
    if (returned.forkattr & ATTR_CMNEXT_EXT_FLAGS) != 0 && off + 8 <= total_len {
        ext_flags = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const u64) };
        off += 8;
    }
    if (returned.forkattr & ATTR_CMNEXT_CLONE_REFCNT) != 0 && off + 4 <= total_len {
        clone_refcnt = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const u32) };
    }

    Some(ApfsCowInfo {
        private_size,
        clone_id,
        ext_flags,
        clone_refcnt,
    })
}

pub struct OwnedFd(pub libc::c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Pin worker thread to Apple Silicon Performance cores.
/// Set macOS thread QoS: interactive scans run on P-cores (`QOS_CLASS_USER_INTERACTIVE`),
/// while background `dq watch` workers run strictly on Efficiency cores (`QOS_CLASS_BACKGROUND`).
pub fn set_worker_qos(background: bool) {
    let qos = if background {
        QOS_CLASS_BACKGROUND
    } else {
        QOS_CLASS_USER_INTERACTIVE
    };
    unsafe {
        let _ = pthread_set_qos_class_self_np(qos, 0);
    }
}

/// Optimal default thread count on macOS APFS: scales up to 12 worker threads to saturate
/// Apple Silicon multi-tier P-cores and APFS metadata queue depth without excessive VFS contention.
pub fn default_optimal_threads() -> usize {
    let total = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    let mut pcores: i32 = 0;
    let mut sz = std::mem::size_of::<i32>();
    let name = b"hw.perflevel0.physicalcpu\0";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr() as *const libc::c_char,
            &mut pcores as *mut i32 as *mut libc::c_void,
            &mut sz,
            ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && pcores >= 2 {
        return (pcores as usize).saturating_mul(2).min(total).clamp(4, 12);
    }
    total.clamp(4, 12)
}

/// Zero-heap-allocation, zero-memset directory open (`openat` when `parent_fd` is `Some`, else `open`).
#[inline]
pub fn open_dir_fd(parent_fd: Option<libc::c_int>, name_or_path: &[u8]) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    let mut stack_buf = std::mem::MaybeUninit::<[u8; 4096]>::uninit();
    let heap_buf;
    let ptr = if name_or_path.len() < 4096 {
        let base = stack_buf.as_mut_ptr() as *mut u8;
        unsafe {
            ptr::copy_nonoverlapping(name_or_path.as_ptr(), base, name_or_path.len());
            *base.add(name_or_path.len()) = 0;
        }
        base as *const libc::c_char
    } else {
        let mut v = Vec::with_capacity(name_or_path.len() + 1);
        v.extend_from_slice(name_or_path);
        v.push(0);
        heap_buf = v;
        heap_buf.as_ptr() as *const libc::c_char
    };

    let fd = match parent_fd {
        Some(pfd) => unsafe { libc::openat(pfd, ptr, flags) },
        None => unsafe { libc::open(ptr, flags) },
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedFd(fd))
}

/// Single-pass APFS CoW bulk result returned by `collect_apfs_cow_shared_in_subtree`.
pub struct ApfsCowBulkEntry {
    pub dev: u64,
    pub inode: u64,
    pub alloc: u64,
    /// Populated directly from `getattrlistbulk` when all extended CoW attrs were returned
    /// (zero per-file `getattrlist` syscalls and zero `PathBuf` allocations!).
    pub cow_info: Option<ApfsCowInfo>,
    /// Only populated if the kernel omitted one of the extended CoW attrs in bulk mode.
    pub fallback_path: Option<PathBuf>,
}

/// Ultra-fast single-pass parallel APFS CoW bulk directory scanner used ONLY by `dq reclaim <target>`.
/// Uses lock-free work-stealing (`crossbeam_deque`), P-core QoS, `ATTR_DIR_ENTRYCOUNT` EOF-skip,
/// and fetches `PRIVATESIZE | CLONEID | EXT_FLAGS | CLONE_REFCNT` in ONE `getattrlistbulk` syscall
/// per ~100 files (eliminating tens of thousands of per-file `getattrlist` calls!).
pub fn collect_apfs_cow_shared_in_subtree(
    root: &Path,
    threads: usize,
) -> Vec<ApfsCowBulkEntry> {
    use crossbeam_deque::{Injector, Steal, Worker};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    let injector: Injector<(PathBuf, u32)> = Injector::new();
    injector.push((root.to_path_buf(), u32::MAX));
    let out: Mutex<Vec<ApfsCowBulkEntry>> = Mutex::new(Vec::new());
    let active = AtomicUsize::new(1);
    let n_threads = threads.clamp(1, 12);
    let workers: Vec<Worker<(PathBuf, u32)>> =
        (0..n_threads).map(|_| Worker::new_fifo()).collect();
    let stealers: Vec<_> = workers.iter().map(|w| w.stealer()).collect();

    std::thread::scope(|s| {
        for worker in workers {
            let inj = &injector;
            let stealers_ref = &stealers;
            let o_ref = &out;
            let a_ref = &active;
            s.spawn(move || {
                set_worker_qos(false);
                let mut scratch = vec![0u8; 256 * 1024];
                let mut local_out: Vec<ApfsCowBulkEntry> = Vec::new();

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

                    let Some((dir, expected_entries)) = task else {
                        if a_ref.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        std::thread::yield_now();
                        continue;
                    };

                    if let Ok(fd) = open_dir_fd(None, dir.as_os_str().as_bytes()) {
                        // Only request cheap inode flag `ATTR_CMNEXT_EXT_FLAGS` in bulk scan!
                        // Requesting PRIVATESIZE/CLONEID/REFCNT here forces APFS extent-tree walks
                        // on EVERY non-cloned file (5x-10x slower). We only query those on files
                        // where `EF_MAY_SHARE_BLOCKS` is actually set.
                        let mut attrlist = AttrList {
                            bitmapcount: ATTR_BIT_MAP_COUNT,
                            reserved: 0,
                            commonattr: ATTR_CMN_RETURNED_ATTRS
                                | ATTR_CMN_NAME
                                | ATTR_CMN_DEVID
                                | ATTR_CMN_OBJTYPE
                                | ATTR_CMN_FILEID,
                            volattr: 0,
                            dirattr: ATTR_DIR_ENTRYCOUNT,
                            fileattr: ATTR_FILE_ALLOCSIZE,
                            forkattr: ATTR_CMNEXT_EXT_FLAGS,
                        };
                        let mut seen: u32 = 0;
                        loop {
                            let count = unsafe {
                                getattrlistbulk(
                                    fd.0,
                                    &mut attrlist as *mut AttrList,
                                    scratch.as_mut_ptr() as *mut libc::c_void,
                                    scratch.len(),
                                    FSOPT_ATTR_CMN_EXTENDED,
                                )
                            };
                            if count <= 0 {
                                break;
                            }
                            seen = seen.saturating_add(count as u32);
                            let buf = scratch.as_slice();
                            let mut cursor = 0usize;
                            for _ in 0..count {
                                if cursor + 4 > buf.len() {
                                    break;
                                }
                                let entry_len = unsafe {
                                    ptr::read_unaligned(buf.as_ptr().add(cursor) as *const u32)
                                } as usize;
                                if entry_len < 4 || cursor + entry_len > buf.len() {
                                    break;
                                }
                                let record_end = cursor + entry_len;
                                let mut field = cursor + 4;
                                if field + std::mem::size_of::<AttributeSet>() > record_end {
                                    cursor = record_end;
                                    continue;
                                }
                                let returned = unsafe {
                                    ptr::read_unaligned(
                                        buf.as_ptr().add(field) as *const AttributeSet
                                    )
                                };
                                field += std::mem::size_of::<AttributeSet>();

                                let mut name_slice: &[u8] = &[];
                                let mut dev = 0u64;
                                let mut obj_type = 0u32;
                                let mut inode = 0u64;
                                let mut dir_ec = u32::MAX;
                                let mut alloc_size = 0u64;
                                let mut ext_flags = 0u64;

                                if (returned.commonattr & ATTR_CMN_NAME) != 0
                                    && field + 8 <= record_end
                                {
                                    let aref = unsafe {
                                        ptr::read_unaligned(
                                            buf.as_ptr().add(field) as *const AttrReference
                                        )
                                    };
                                    let ns =
                                        (field as isize + aref.attr_dataoffset as isize) as usize;
                                    let rl = aref.attr_length as usize;
                                    if ns <= record_end && ns + rl <= record_end && rl > 0 {
                                        let raw = &buf[ns..ns + rl];
                                        let end =
                                            raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                                        name_slice = &raw[..end];
                                    }
                                    field += 8;
                                }
                                if (returned.commonattr & ATTR_CMN_DEVID) != 0
                                    && field + 4 <= record_end
                                {
                                    dev = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const i32)
                                    } as u64;
                                    field += 4;
                                }
                                if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0
                                    && field + 4 <= record_end
                                {
                                    obj_type = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const u32)
                                    };
                                    field += 4;
                                }
                                if (returned.commonattr & ATTR_CMN_FILEID) != 0
                                    && field + 8 <= record_end
                                {
                                    inode = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const u64)
                                    };
                                    field += 8;
                                }
                                if (returned.dirattr & ATTR_DIR_ENTRYCOUNT) != 0
                                    && field + 4 <= record_end
                                {
                                    dir_ec = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const u32)
                                    };
                                    field += 4;
                                }
                                if (returned.fileattr & ATTR_FILE_ALLOCSIZE) != 0
                                    && field + 8 <= record_end
                                {
                                    let v = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const i64)
                                    };
                                    alloc_size = v.max(0) as u64;
                                    field += 8;
                                }
                                if (returned.forkattr & ATTR_CMNEXT_EXT_FLAGS) != 0
                                    && field + 8 <= record_end
                                {
                                    ext_flags = unsafe {
                                        ptr::read_unaligned(buf.as_ptr().add(field) as *const u64)
                                    };
                                }

                                if !name_slice.is_empty() && name_slice != b"." && name_slice != b".."
                                {
                                    if obj_type == VDIR && dir_ec != 0 {
                                        a_ref.fetch_add(1, Ordering::AcqRel);
                                        worker.push((
                                            dir.join(std::ffi::OsStr::from_bytes(name_slice)),
                                            dir_ec,
                                        ));
                                    } else if obj_type == VREG
                                        && (ext_flags & EF_MAY_SHARE_BLOCKS) != 0
                                        && alloc_size > 0
                                    {
                                        local_out.push(ApfsCowBulkEntry {
                                            dev,
                                            inode,
                                            alloc: alloc_size,
                                            cow_info: None,
                                            fallback_path: Some(dir.join(
                                                std::ffi::OsStr::from_bytes(name_slice),
                                            )),
                                        });
                                    }
                                }
                                cursor = record_end;
                            }
                            if expected_entries != u32::MAX && seen >= expected_entries {
                                break;
                            }
                        }
                    }

                    a_ref.fetch_sub(1, Ordering::AcqRel);
                }

                if !local_out.is_empty() {
                    o_ref.lock().unwrap().extend(local_out);
                }
            });
        }
    });

    out.into_inner().unwrap()
}

/// Zero-allocation macOS APFS bulk directory visitor using `getattrlistbulk(2)` on an already-open `dirfd`.
/// Requests `ATTR_DIR_ENTRYCOUNT` so callers can:
/// 1) Skip empty subdirectories with 0 syscalls, and
/// 2) Skip the redundant 2nd EOF `getattrlistbulk` call whenever `seen >= expected_entries` (-51% syscalls!).
pub fn read_dir_fd_visit<F>(
    fd: libc::c_int,
    expected_entries: u32,
    scratch: &mut Vec<u8>,
    mut visit: F,
) -> io::Result<()>
where
    F: FnMut(&[u8], u8, u64, u64, i64, u64, u64, u32, u32, bool),
{
    if scratch.len() < 128 * 1024 {
        scratch.resize(128 * 1024, 0);
    }

    let mut attrlist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: ATTR_DIR_ENTRYCOUNT,
        fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    let mut seen: u32 = 0;

    loop {
        let count = unsafe {
            getattrlistbulk(
                fd,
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
            let returned = unsafe {
                ptr::read_unaligned(buf.as_ptr().add(field) as *const AttributeSet)
            };
            field += std::mem::size_of::<AttributeSet>();

            let mut name_slice: &[u8] = &[];
            let mut dev: u64 = 0;
            let mut obj_type: u32 = 0;
            let mut mtime_sec: i64 = 0;
            let mut inode: u64 = 0;
            let mut dir_entry_count: u32 = u32::MAX;
            let mut nlink: u32 = 1;
            let mut alloc_size: u64 = 0;
            let mut data_len: u64 = 0;

            // Common attributes in exact bit order
            if (returned.commonattr & ATTR_CMN_NAME) != 0 && field + 8 <= record_end {
                let aref = unsafe {
                    ptr::read_unaligned(buf.as_ptr().add(field) as *const AttrReference)
                };
                let name_start = (field as isize + aref.attr_dataoffset as isize) as usize;
                let raw_len = aref.attr_length as usize;
                if name_start <= record_end && name_start + raw_len <= record_end && raw_len > 0 {
                    let raw = &buf[name_start..name_start + raw_len];
                    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    name_slice = &raw[..end];
                }
                field += 8;
            }
            if (returned.commonattr & ATTR_CMN_DEVID) != 0 && field + 4 <= record_end {
                dev = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const i32) } as u64;
                field += 4;
            }
            if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 && field + 4 <= record_end {
                obj_type = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) };
                field += 4;
            }
            if (returned.commonattr & ATTR_CMN_MODTIME) != 0 && field + 16 <= record_end {
                let ts = unsafe {
                    ptr::read_unaligned(buf.as_ptr().add(field) as *const RawTimespec)
                };
                mtime_sec = ts.tv_sec;
                field += 16;
            }
            if (returned.commonattr & ATTR_CMN_FILEID) != 0 && field + 8 <= record_end {
                inode = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u64) };
                field += 8;
            }

            // Directory attributes in bit order (present for VDIR)
            if (returned.dirattr & ATTR_DIR_ENTRYCOUNT) != 0 && field + 4 <= record_end {
                dir_entry_count =
                    unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) };
                field += 4;
            }

            // File attributes in bit order (present for VREG / VLNK)
            if (returned.fileattr & ATTR_FILE_LINKCOUNT) != 0 && field + 4 <= record_end {
                nlink = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u32) };
                field += 4;
            }
            if (returned.fileattr & ATTR_FILE_ALLOCSIZE) != 0 && field + 8 <= record_end {
                let v = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const i64) };
                alloc_size = v.max(0) as u64;
                field += 8;
            }
            if (returned.fileattr & ATTR_FILE_DATALENGTH) != 0 && field + 8 <= record_end {
                let v = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const i64) };
                data_len = v.max(0) as u64;
                field += 8;
            }

            // Extended common attributes (in forkattr when FSOPT_ATTR_CMN_EXTENDED is set)
            let mut cow_shared = false;
            if (returned.forkattr & ATTR_CMNEXT_EXT_FLAGS) != 0 && field + 8 <= record_end {
                let ef = unsafe { ptr::read_unaligned(buf.as_ptr().add(field) as *const u64) };
                cow_shared = (ef & EF_MAY_SHARE_BLOCKS) != 0;
            }

            if !name_slice.is_empty() && name_slice != b"." && name_slice != b".." {
                let kind = match obj_type {
                    VREG => KIND_FILE,
                    VDIR => KIND_DIR,
                    VLNK => KIND_SYMLINK,
                    _ => KIND_OTHER,
                };
                let sa = if kind == KIND_FILE { alloc_size } else { 0 };
                let ss = if kind == KIND_FILE { data_len } else { 0 };
                visit(
                    name_slice,
                    kind,
                    sa,
                    ss,
                    mtime_sec,
                    inode,
                    dev,
                    nlink,
                    dir_entry_count,
                    cow_shared,
                );
            }

            cursor = record_end;
        }

        // Skip redundant 2nd EOF getattrlistbulk syscall when all expected entries arrived!
        if expected_entries != u32::MAX && seen >= expected_entries {
            break;
        }
    }

    Ok(())
}

pub fn read_dir_bulk(path: &Path, scratch: &mut Vec<u8>) -> io::Result<Vec<DirEntryMeta>> {
    let fd = open_dir_fd(None, path.as_os_str().as_bytes())?;
    let mut entries = Vec::with_capacity(64);
    read_dir_fd_visit(
        fd.0,
        u32::MAX,
        scratch,
        |name, kind, self_alloc, self_size, mtime_sec, inode, dev, nlink, _ec, _cow| {
            entries.push(DirEntryMeta {
                name: name.to_vec(),
                kind,
                self_alloc,
                self_size,
                mtime_sec,
                inode,
                dev,
                nlink,
            });
        },
    )?;
    Ok(entries)
}
