use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use rustc_hash::FxHashSet;

#[cfg(target_os = "macos")]
use crate::format::FLAG_COW_SHARED;
#[cfg(not(windows))]
use crate::format::{KIND_OTHER, KIND_SYMLINK};
use crate::format::{FLAG_HARDLINK_DEDUP, FLAG_MULTI_LINK, FLAG_READ_ERROR, KIND_DIR, KIND_FILE};
use crate::git::GitIgnoreRules;
use crate::platform::{canonicalize_clean, home_dir, os_str_bytes, path_bytes};

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod fallback;

pub const ROOT_REF: u64 = u64::MAX;

#[inline]
pub fn pack_ref(worker_id: usize, local_idx: usize) -> u64 {
    ((worker_id as u64) << 32) | (local_idx as u64)
}

#[inline]
pub fn unpack_ref(r: u64) -> (usize, usize) {
    ((r >> 32) as usize, (r & 0xFFFF_FFFF) as usize)
}

/// Zero-contention live progress counters updated once per scanned directory (relaxed atomics).
#[derive(Debug, Default)]
pub struct ScanProgress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub one_file_system: bool,
    pub threads: usize,
    pub exclude_paths: Vec<PathBuf>,
    pub skip_virtual_fs: bool,
    /// Strict private-folder skip list ON by default (`.ssh`, `.gnupg`, `.aws`, `.kube`,
    /// `Keychains`, `1Password`, `Messages`, `Mail`, `Cookies`, etc.) so sensitive folder
    /// names never enter the index and non-root scans avoid macOS TCC prompts.
    pub skip_private: bool,
    /// Optional `.gitignore`-style global exclude rules (e.g., `~/.config/dq/ignore` or `--exclude-file`).
    pub ignore_rules: Option<Arc<GitIgnoreRules>>,
    /// Optional live progress counters for terminal spinner/progress bar display.
    pub progress: Option<Arc<ScanProgress>>,
    /// Run worker threads at low background priority (macOS `QOS_CLASS_BACKGROUND` on E-cores /
    /// Linux `nice +15`) and enable root-rescan rate limiting for background watchers.
    pub background: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let threads = macos::default_optimal_threads();
        #[cfg(target_os = "linux")]
        let threads = linux::default_optimal_threads();
        #[cfg(windows)]
        let threads = windows::default_optimal_threads();
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let threads = thread::available_parallelism()
            .map(|n| n.get().clamp(2, 64))
            .unwrap_or(8);

        Self {
            one_file_system: false,
            threads,
            exclude_paths: Vec::new(),
            skip_virtual_fs: true,
            skip_private: true,
            ignore_rules: load_default_sq_ignore(),
            progress: None,
            background: false,
        }
    }
}

/// Demote the calling thread to low background priority (macOS `QOS_CLASS_BACKGROUND` on
/// Efficiency cores / Linux `nice +15`) so background watchers never compete with foreground work.
pub fn set_current_thread_background() {
    #[cfg(target_os = "macos")]
    macos::set_worker_qos(true);
    #[cfg(target_os = "linux")]
    linux::set_worker_qos(true);
    #[cfg(windows)]
    windows::set_worker_qos(true);
}

/// Automatically load `~/.config/dq/ignore` (`.gitignore` syntax) if present.
pub fn load_default_sq_ignore() -> Option<Arc<GitIgnoreRules>> {
    let home = home_dir()?;
    let p = home.join(".config").join("dq").join("ignore");
    if !p.is_file() {
        return None;
    }
    let mut r = GitIgnoreRules::default();
    r.add_file(&p);
    Some(Arc::new(r))
}

/// Strict default private-folder skip list checked *before* `openat()` so sensitive paths
/// are never entered or recorded in `.dqi`.
#[inline]
pub fn is_private_dir_name(name: &[u8]) -> bool {
    matches!(
        name,
        b".ssh"
            | b".gnupg"
            | b".aws"
            | b".kube"
            | b".1password"
            | b".password-store"
            | b"Keychains"
            | b"1Password"
            | b"Bitwarden"
            | b"Cookies"
            | b"Messages"
            | b"Mail"
    )
}

/// Strip optional `/System/Volumes/Data` APFS data-volume prefix on macOS.
#[cfg(target_os = "macos")]
#[inline]
fn strip_macos_data_vol(path: &[u8]) -> &[u8] {
    path.strip_prefix(b"/System/Volumes/Data").unwrap_or(path)
}

/// Returns true if `parent_path` is a macOS user home directory (`/Users/<user>`).
#[cfg(target_os = "macos")]
#[inline]
fn is_macos_user_home_bytes(parent_path: &[u8]) -> bool {
    let p = strip_macos_data_vol(parent_path);
    let Some(rest) = p.strip_prefix(b"/Users/") else {
        return false;
    };
    let rest = rest.strip_suffix(b"/").unwrap_or(rest);
    !rest.is_empty() && !rest.contains(&b'/')
}

/// Returns true if `parent_path` is `/Users/<user>/<subpath>`.
#[cfg(target_os = "macos")]
#[inline]
fn is_macos_user_subpath_bytes(parent_path: &[u8], subpath: &[u8]) -> bool {
    let p = strip_macos_data_vol(parent_path);
    let Some(rest) = p.strip_prefix(b"/Users/") else {
        return false;
    };
    let Some(slash) = rest.iter().position(|&b| b == b'/') else {
        return false;
    };
    if slash == 0 {
        return false;
    }
    let after_user = &rest[slash + 1..];
    let after_user = after_user.strip_suffix(b"/").unwrap_or(after_user);
    after_user == subpath
}

/// macOS TCC-protected directories (folders + macOS 15+ App Container / Media Library data)
/// that trigger interactive system consent popups ("“dq” would like to access files in your
/// Desktop/Music/Documents/Downloads folder" or "access data from other apps — Apple Music")
/// when opened by background LaunchAgents or unbundled CLI tools.
/// Checked *before* `openat()` / `read_dir_entries()` when `skip_private` is enabled.
#[cfg(target_os = "macos")]
#[inline]
pub fn is_macos_tcc_dir(parent_path: &[u8], name: &[u8]) -> bool {
    if name.ends_with(b".photoslibrary")
        || name.ends_with(b".musiclibrary")
        || name.ends_with(b".tvlibrary")
    {
        return true;
    }
    if is_macos_user_home_bytes(parent_path) {
        return matches!(
            name,
            b"Desktop" | b"Documents" | b"Downloads" | b"Music" | b"Pictures" | b"Movies"
        );
    }
    if is_macos_user_subpath_bytes(parent_path, b"Library") {
        if name.starts_with(b"com.apple.") {
            return true;
        }
        return matches!(
            name,
            b"Accounts"
                | b"AppleMediaServices"
                | b"Application Scripts"
                | b"Assistant"
                | b"Assistants"
                | b"Biome"
                | b"Calendars"
                | b"CloudStorage"
                | b"Contacts"
                | b"ContainerManager"
                | b"Containers"
                | b"CoreDuet"
                | b"CoreFollowUp"
                | b"Daemon Containers"
                | b"DataDeliveryServices"
                | b"DoNotDisturb"
                | b"DuetExpertCenter"
                | b"Finance"
                | b"FinanceBackup"
                | b"FrontBoard"
                | b"GameKit"
                | b"Group Containers"
                | b"Health"
                | b"HomeKit"
                | b"HTTPStorages"
                | b"IdentityServices"
                | b"IntelligencePlatform"
                | b"iTunes"
                | b"Maps"
                | b"Media"
                | b"Metadata"
                | b"Mobile Documents"
                | b"Music"
                | b"Notes"
                | b"PassKit"
                | b"PersonalizationPortrait"
                | b"Photos"
                | b"Podcasts"
                | b"Preferences"
                | b"Reminders"
                | b"Safari"
                | b"Saved Application State"
                | b"ScreenTime"
                | b"Sharing"
                | b"StatusKit"
                | b"Suggestions"
                | b"SyncedPreferences"
                | b"SyncServices"
                | b"Trial"
                | b"TV"
                | b"VoiceTrigger"
                | b"Weather"
                | b"WebKit"
        );
    }
    if is_macos_user_subpath_bytes(parent_path, b"Library/Application Support") {
        if name.starts_with(b"com.apple.") {
            return true;
        }
        return matches!(
            name,
            b"AddressBook"
                | b"CallHistoryDB"
                | b"CallHistoryTransactions"
                | b"CloudDocs"
                | b"FileProvider"
                | b"iLifeAssetManagement"
                | b"Knowledge"
                | b"MobileSync"
                | b"SyncServices"
        );
    }
    if is_macos_user_subpath_bytes(parent_path, b"Library/Caches") {
        if name.starts_with(b"com.apple.") {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
#[inline]
pub fn is_macos_tcc_dir(_parent_path: &[u8], _name: &[u8]) -> bool {
    false
}

/// Returns true if `path` enters any private or macOS TCC-protected directory strictly below
/// `root_path`. Checking only components under `root_path` ensures an explicit `dq scan ~/Downloads`
/// still works while `dq scan ~` / `dq watch ~` never trigger macOS TCC popups.
pub fn is_private_or_tcc_under_root(root_path: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root_path) else {
        return false;
    };
    let mut cur = root_path.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(name_os) = comp else {
            continue;
        };
        let name_cow = os_str_bytes(name_os);
        let name = name_cow.as_ref();
        if is_private_dir_name(name) || is_macos_tcc_dir(path_bytes(&cur).as_ref(), name) {
            return true;
        }
        cur.push(name_os);
    }
    false
}

/// Compact scan-time node stored in per-thread local slabs (zero global mutex contention).
#[derive(Debug, Clone, Copy)]
pub struct RawNode {
    pub parent_ref: u64,
    pub name_offset: u64,
    pub name_len: u16,
    pub flags: u8,
    pub self_alloc: u64,
    pub self_size: u64,
    pub mtime_sec: i64,
    pub inode: u64,
    pub dev: u64,
}

pub struct WorkerSlab {
    pub nodes: Vec<RawNode>,
    pub names: Vec<u8>,
}

impl WorkerSlab {
    pub fn with_capacity(nodes_cap: usize, names_cap: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(nodes_cap),
            names: Vec::with_capacity(names_cap),
        }
    }

    #[inline]
    pub fn push_node(&mut self, name: &[u8], mut node: RawNode) -> usize {
        let off = self.names.len() as u64;
        let len = name.len().min(u16::MAX as usize);
        self.names.extend_from_slice(&name[..len]);
        node.name_offset = off;
        node.name_len = len as u16;
        let idx = self.nodes.len();
        self.nodes.push(node);
        idx
    }
}

/// Entry returned by single-directory native OS readers (reused by incremental updater).
#[derive(Debug, Clone)]
pub struct DirEntryMeta {
    pub name: Vec<u8>,
    pub kind: u8,
    pub self_alloc: u64,
    pub self_size: u64,
    pub mtime_sec: i64,
    pub inode: u64,
    pub dev: u64,
    pub nlink: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct RootMeta {
    pub kind: u8,
    pub self_alloc: u64,
    pub self_size: u64,
    pub mtime_sec: i64,
    pub inode: u64,
    pub dev: u64,
}

pub struct ScanResult {
    pub root_path: PathBuf,
    pub root_meta: RootMeta,
    pub slabs: Vec<WorkerSlab>,
    pub total_nodes: usize,
    pub read_errors: usize,
    pub duration_ms: u64,
    pub one_file_system: bool,
    pub has_multilink: bool,
    pub has_cow_bit: bool,
}

/// 64-shard concurrent set for deduplicating hardlinks (ONLY touched when `nlink > 1`)
/// and detecting cross-device / firmlink directory cycles.
pub struct ShardedInodeSet {
    shards: Vec<Mutex<FxHashSet<(u64, u64)>>>,
}

impl ShardedInodeSet {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(64);
        for _ in 0..64 {
            shards.push(Mutex::new(FxHashSet::default()));
        }
        Self { shards }
    }

    #[inline]
    pub fn insert(&self, dev: u64, ino: u64) -> bool {
        let h = (ino.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ dev) as usize;
        let shard = &self.shards[h & 63];
        shard.lock().unwrap().insert((dev, ino))
    }
}

struct DirTask {
    parent_ref: u64,
    path_bytes: Vec<u8>,
    #[cfg_attr(windows, allow(dead_code))]
    expected_entries: u32,
    #[cfg(target_os = "linux")]
    parent_dev: u64,
    #[cfg(target_os = "linux")]
    is_root: bool,
}

/// Read a single directory using the fastest available OS syscall (`getattrlistbulk` on macOS,
/// `getdents64` + `statx` on Linux).
pub fn read_dir_entries(path: &Path, scratch: &mut Vec<u8>) -> Result<Vec<DirEntryMeta>, std::io::Error> {
    #[cfg(target_os = "macos")]
    {
        macos::read_dir_bulk(path, scratch)
    }
    #[cfg(target_os = "linux")]
    {
        linux::read_dir_fast(path, scratch)
    }
    #[cfg(windows)]
    {
        windows::read_dir_bulk_win(path, scratch)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = scratch;
        fallback::read_dir_posix(path)
    }
}

/// Stat a single path (non-following) to get root or entry metadata.
pub fn stat_path(path: &Path) -> Result<RootMeta, std::io::Error> {
    #[cfg(windows)]
    {
        return windows::stat_path_win(path);
    }
    #[cfg(not(windows))]
    {
        use std::ffi::CString;
        let cpath = CString::new(path_bytes(path).as_ref()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "interior NUL in path")
        })?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::lstat(cpath.as_ptr(), &mut st) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => KIND_FILE,
            libc::S_IFDIR => KIND_DIR,
            libc::S_IFLNK => KIND_SYMLINK,
            _ => KIND_OTHER,
        };
        let alloc = (st.st_blocks.max(0) as u64).saturating_mul(512);
        let size = st.st_size.max(0) as u64;
        Ok(RootMeta {
            kind,
            self_alloc: if kind == KIND_FILE { alloc } else { 0 },
            self_size: if kind == KIND_FILE { size } else { 0 },
            mtime_sec: st.st_mtime as i64,
            inode: st.st_ino as u64,
            dev: st.st_dev as u64,
        })
    }
}

#[inline]
fn is_skipped_bytes(full_path: &[u8], options: &ScanOptions, _root_is_slash: bool) -> bool {
    if options.skip_virtual_fs {
        #[cfg(target_os = "linux")]
        {
            if full_path == b"/proc"
                || full_path == b"/sys"
                || full_path == b"/dev"
                || full_path == b"/run"
            {
                return true;
            }
        }
        #[cfg(target_os = "macos")]
        {
            // Skip /dev, external /Volumes, and /System/Volumes (which holds both the Data
            // firmlink duplicate AND read-only Apple Preboot/Update/VM/xarts cryptex mounts).
            if full_path == b"/dev"
                || (_root_is_slash && full_path == b"/System/Volumes")
                || (_root_is_slash && full_path == b"/Volumes")
            {
                return true;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = _root_is_slash;
            if full_path == b"/proc" || full_path == b"/sys" || full_path == b"/dev" {
                return true;
            }
        }
    }
    if !options.exclude_paths.is_empty() {
        for ex in &options.exclude_paths {
            if full_path == path_bytes(ex).as_ref() {
                return true;
            }
        }
    }
    false
}

/// Local DFS child descriptor referencing bytes directly inside the worker's own `slab.names`.
#[derive(Clone, Copy)]
struct LocalChildDir {
    node_local_idx: usize,
    name_off: usize,
    name_len: usize,
    #[cfg_attr(windows, allow(dead_code))]
    expected_entries: u32,
    #[cfg(target_os = "linux")]
    inode: u64,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct WorkerCtx<'a> {
    worker_id: usize,
    num_threads: usize,
    root_dev: u64,
    root_is_slash: bool,
    #[cfg(target_os = "linux")]
    root_is_zfs: bool,
    opts: &'a ScanOptions,
    local_q: &'a Worker<DirTask>,
    hardlinks: &'a ShardedInodeSet,
    visited_cross_dirs: &'a ShardedInodeSet,
    pending: &'a AtomicUsize,
    idle_workers: &'a AtomicUsize,
    read_errors: &'a AtomicUsize,
    slab: &'a mut WorkerSlab,
    scratch: &'a mut Vec<u8>,
    #[cfg(target_os = "linux")]
    linux_state: &'a mut linux::LinuxWorkerState,
    path_buf: &'a mut Vec<u8>,
    /// Reusable stack-frame arena of child directories across recursion depths (ZERO per-dir Vec allocs!)
    dir_stack: &'a mut Vec<LocalChildDir>,
}

/// Hybrid local `openat` DFS + demand-driven work-stealing walk:
/// - Keeps parent `dirfd` open on the stack up to depth 40 -> eliminates ~99% of root-to-leaf
///   `namei()` VFS lock walks!
/// - Uses a single reusable `dir_stack` Vec across all depths -> ZERO heap allocs per directory!
/// - Skips empty subdirs (`expected_entries == 0`) with ZERO syscalls!
/// - Skips 2nd EOF `getattrlistbulk` call whenever `seen >= expected_entries`!
/// - Demand-driven stealing: checks `idle_workers > 0` dynamically on every sibling so idle
///   cores get fed immediately while busy periods keep 99%+ of opens on fast `openat()`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn walk_open_fd(
    ctx: &mut WorkerCtx<'_>,
    dirfd: libc::c_int,
    parent_ref: u64,
    parent_dev: u64,
    expected_entries: u32,
    depth: usize,
) {
    let sub_start = ctx.dir_stack.len();
    let base_path_len = ctx.path_buf.len();
    let has_exclusions = ctx.root_is_slash || !ctx.opts.exclude_paths.is_empty();
    let mut dir_files = 0u64;
    let mut dir_dirs = 0u64;
    let mut dir_bytes = 0u64;

    let res = {
        #[cfg(target_os = "macos")]
        {
            macos::read_dir_fd_visit(
                dirfd,
                expected_entries,
                ctx.scratch,
                |name, kind, mut self_alloc, mut self_size, mtime_sec, inode, dev, nlink, dir_ec, cow_shared| {
                    if ctx.opts.one_file_system && dev != 0 && dev != ctx.root_dev {
                        return;
                    }
                    let mut flags = kind;
                    if kind == KIND_FILE {
                        if cow_shared {
                            flags |= FLAG_COW_SHARED;
                        }
                        if nlink > 1 {
                            flags |= FLAG_MULTI_LINK;
                            if inode != 0 && !ctx.hardlinks.insert(dev, inode) {
                                flags |= FLAG_HARDLINK_DEDUP;
                                self_alloc = 0;
                                self_size = 0;
                            }
                        }
                        dir_files += 1;
                        dir_bytes = dir_bytes.saturating_add(self_alloc);
                        ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags,
                                self_alloc,
                                self_size,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                    } else if kind == KIND_DIR {
                        if ctx.opts.skip_private
                            && (is_private_dir_name(name)
                                || is_macos_tcc_dir(&ctx.path_buf[..base_path_len], name))
                        {
                            return;
                        }
                        if let Some(ref rules) = ctx.opts.ignore_rules {
                            if rules.is_ignored(name, name, true) {
                                return;
                            }
                        }
                        // Only check path skip rules when scanning `/` or explicit `--exclude` is set
                        if has_exclusions {
                            ctx.path_buf.truncate(base_path_len);
                            if base_path_len > 1 {
                                ctx.path_buf.push(b'/');
                            }
                            ctx.path_buf.extend_from_slice(name);
                            let skip = is_skipped_bytes(ctx.path_buf, ctx.opts, ctx.root_is_slash);
                            ctx.path_buf.truncate(base_path_len);
                            if skip {
                                return;
                            }
                        }
                        // Only touch visited_cross_dirs mutex when crossing devices or scanning `/` (firmlinks)
                        if (ctx.root_is_slash || (dev != 0 && dev != ctx.root_dev))
                            && inode != 0
                            && !ctx.visited_cross_dirs.insert(dev, inode)
                        {
                            return;
                        }
                        let name_off = ctx.slab.names.len();
                        dir_dirs += 1;
                        let local_idx = ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags: KIND_DIR,
                                self_alloc: 0,
                                self_size: 0,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                        // Fast skip: empty directory needs ZERO openat/getattrlistbulk syscalls!
                        // Note: on macOS sealed `/` volume, APFS firmlinks (/Users, /Applications,
                        // /Library, /opt, /usr/local, /private) report dir_ec == 0 on the sealed
                        // stub even though the firmlinked target on Data volume is non-empty!
                        let on_sealed_root = ctx.root_is_slash && (dev == 0 || dev == ctx.root_dev);
                        let effective_ec = if on_sealed_root { u32::MAX } else { dir_ec };
                        if effective_ec != 0 {
                            ctx.dir_stack.push(LocalChildDir {
                                node_local_idx: local_idx,
                                name_off,
                                name_len: name.len().min(u16::MAX as usize),
                                expected_entries: effective_ec,
                            });
                        }
                    } else {
                        ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags,
                                self_alloc,
                                self_size,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                    }
                },
            )
        }
        #[cfg(target_os = "linux")]
        {
            linux::read_dir_fd_visit(
                dirfd,
                parent_dev,
                expected_entries,
                true,
                ctx.scratch,
                ctx.linux_state,
                |name, kind, mut self_alloc, mut self_size, mtime_sec, inode, dev, nlink, dir_ec| {
                    if ctx.opts.one_file_system && dev != 0 && dev != ctx.root_dev {
                        return;
                    }
                    let mut flags = kind;
                    if kind == KIND_FILE {
                        if nlink > 1 {
                            flags |= FLAG_MULTI_LINK;
                            if inode != 0 && !ctx.hardlinks.insert(dev, inode) {
                                flags |= FLAG_HARDLINK_DEDUP;
                                self_alloc = 0;
                                self_size = 0;
                            }
                        }
                        dir_files += 1;
                        dir_bytes = dir_bytes.saturating_add(self_alloc);
                        ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags,
                                self_alloc,
                                self_size,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                    } else if kind == KIND_DIR {
                        if ctx.opts.skip_private
                            && (is_private_dir_name(name)
                                || is_macos_tcc_dir(&ctx.path_buf[..base_path_len], name))
                        {
                            return;
                        }
                        if let Some(ref rules) = ctx.opts.ignore_rules {
                            if rules.is_ignored(name, name, true) {
                                return;
                            }
                        }
                        if has_exclusions {
                            ctx.path_buf.truncate(base_path_len);
                            if base_path_len > 1 {
                                ctx.path_buf.push(b'/');
                            }
                            ctx.path_buf.extend_from_slice(name);
                            let skip = is_skipped_bytes(ctx.path_buf, ctx.opts, ctx.root_is_slash);
                            ctx.path_buf.truncate(base_path_len);
                            if skip {
                                return;
                            }
                        }
                        let name_off = ctx.slab.names.len();
                        dir_dirs += 1;
                        let local_idx = ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags: KIND_DIR,
                                self_alloc: 0,
                                self_size: 0,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                        ctx.dir_stack.push(LocalChildDir {
                            node_local_idx: local_idx,
                            name_off,
                            name_len: name.len().min(u16::MAX as usize),
                            expected_entries: dir_ec,
                            inode,
                        });
                    } else {
                        ctx.slab.push_node(
                            name,
                            RawNode {
                                parent_ref,
                                name_offset: 0,
                                name_len: 0,
                                flags,
                                self_alloc,
                                self_size,
                                mtime_sec,
                                inode,
                                dev,
                            },
                        );
                    }
                },
            )
        }
    };

    let sub_end = ctx.dir_stack.len();
    if let Some(ref prog) = ctx.opts.progress {
        if dir_files > 0 {
            prog.files.fetch_add(dir_files, Ordering::Relaxed);
        }
        if dir_dirs > 0 {
            prog.dirs.fetch_add(dir_dirs, Ordering::Relaxed);
        }
        if dir_bytes > 0 {
            prog.bytes.fetch_add(dir_bytes, Ordering::Relaxed);
        }
    }
    if res.is_err() {
        ctx.dir_stack.truncate(sub_start);
        ctx.read_errors.fetch_add(1, Ordering::Relaxed);
        let (pw, pidx) = unpack_ref(parent_ref);
        if pw == ctx.worker_id && pidx < ctx.slab.nodes.len() {
            ctx.slab.nodes[pidx].flags |= FLAG_READ_ERROR;
        }
        return;
    }

    if sub_end == sub_start {
        return;
    }

    #[cfg(target_os = "linux")]
    if sub_end - sub_start > 2 {
        ctx.dir_stack[sub_start..sub_end].sort_unstable_by_key(|d| d.inode);
    }

    // Demand-driven sharing with a small 2x-thread work buffer (capped at 2 spills/dir):
    // eliminates idle worker sleep (`__semwait_signal == 0`) while keeping >95% opens on `openat()`.
    let mut spilled = 0usize;
    for idx in sub_start..sub_end {
        let sd = ctx.dir_stack[idx];
        let child_ref = pack_ref(ctx.worker_id, sd.node_local_idx);
        let remaining = sub_end - idx;

        let idle_now = ctx.idle_workers.load(Ordering::Relaxed);
        let want_spill = depth >= 40
            || (remaining > 1
                && (idle_now > 0
                    || (spilled < 2
                        && ctx.pending.load(Ordering::Relaxed) < ctx.num_threads * 2)));

        if want_spill {
            let mut full = Vec::with_capacity(base_path_len + 1 + sd.name_len);
            full.extend_from_slice(&ctx.path_buf[..base_path_len]);
            if base_path_len > 1 || (base_path_len == 1 && ctx.path_buf[0] != b'/') {
                full.push(b'/');
            }
            full.extend_from_slice(&ctx.slab.names[sd.name_off..sd.name_off + sd.name_len]);
            ctx.pending.fetch_add(1, Ordering::AcqRel);
            ctx.local_q.push(DirTask {
                parent_ref: child_ref,
                path_bytes: full,
                expected_entries: sd.expected_entries,
                #[cfg(target_os = "linux")]
                parent_dev,
                #[cfg(target_os = "linux")]
                is_root: false,
            });
            spilled += 1;
            continue;
        }

        // Fast local path: openat(parent_fd, child_name) — ZERO root-to-leaf namei walk, ZERO heap alloc!
        let opened = {
            let child_name = &ctx.slab.names[sd.name_off..sd.name_off + sd.name_len];
            #[cfg(target_os = "macos")]
            {
                macos::open_dir_fd(Some(dirfd), child_name)
            }
            #[cfg(target_os = "linux")]
            {
                linux::open_dir_fd(Some(dirfd), child_name)
            }
        };

        match opened {
            Ok(child_fd) => {
                #[cfg(target_os = "linux")]
                let (child_dev, child_expected) = match linux::fstat_dir_fd(child_fd.0) {
                    Ok((mtime, ino, dev, st_size)) => {
                        let node = &mut ctx.slab.nodes[sd.node_local_idx];
                        node.mtime_sec = mtime;
                        node.inode = ino;
                        node.dev = dev;
                        if ctx.opts.one_file_system && dev != 0 && dev != ctx.root_dev {
                            drop(child_fd);
                            continue;
                        }
                        if (ctx.root_is_slash || (dev != 0 && dev != ctx.root_dev))
                            && ino != 0
                            && !ctx.visited_cross_dirs.insert(dev, ino)
                        {
                            drop(child_fd);
                            continue;
                        }
                        let ec = if ctx.root_is_zfs && dev == ctx.root_dev && st_size >= 2 {
                            (st_size - 2).min(u32::MAX as i64) as u32
                        } else {
                            u32::MAX
                        };
                        // Empty OpenZFS directory: zero getdents64 syscalls needed!
                        if ec == 0 {
                            drop(child_fd);
                            continue;
                        }
                        (dev, ec)
                    }
                    Err(_) => (parent_dev, u32::MAX),
                };
                #[cfg(not(target_os = "linux"))]
                let (child_dev, child_expected) = (parent_dev, sd.expected_entries);

                ctx.path_buf.truncate(base_path_len);
                if base_path_len > 1 || (base_path_len == 1 && ctx.path_buf[0] != b'/') {
                    ctx.path_buf.push(b'/');
                }
                let child_name = &ctx.slab.names[sd.name_off..sd.name_off + sd.name_len];
                ctx.path_buf.extend_from_slice(child_name);

                walk_open_fd(
                    ctx,
                    child_fd.0,
                    child_ref,
                    child_dev,
                    child_expected,
                    depth + 1,
                );
                drop(child_fd);
                ctx.path_buf.truncate(base_path_len);
            }
            Err(_) => {
                ctx.read_errors.fetch_add(1, Ordering::Relaxed);
                ctx.slab.nodes[sd.node_local_idx].flags |= FLAG_READ_ERROR;
            }
        }
    }
    ctx.dir_stack.truncate(sub_start);
}

#[cfg(windows)]
struct WinWorkerCtx<'a> {
    worker_id: usize,
    num_threads: usize,
    root_dev: u64,
    opts: &'a ScanOptions,
    local_q: &'a Worker<DirTask>,
    hardlinks: &'a ShardedInodeSet,
    pending: &'a AtomicUsize,
    idle_workers: &'a AtomicUsize,
    read_errors: &'a AtomicUsize,
    slab: &'a mut WorkerSlab,
    scratch: &'a mut Vec<u8>,
    path_buf: &'a mut Vec<u8>,
    dir_stack: &'a mut Vec<LocalChildDir>,
}

/// Hybrid local `NtCreateFile(RootDirectory)` DFS + demand-driven work-stealing walk on Windows.
/// Uses `NtQueryDirectoryFile(FileIdFullDirectoryInformation)` (128 KiB buffer) so every directory
/// returns filename, allocated size, apparent size, mtime, and 64-bit FileId in one kernel call!
#[cfg(windows)]
fn walk_open_win_handle(
    ctx: &mut WinWorkerCtx<'_>,
    handle: windows_sys::Win32::Foundation::HANDLE,
    parent_ref: u64,
    depth: usize,
) {
    let sub_start = ctx.dir_stack.len();
    let base_path_len = ctx.path_buf.len();
    let has_exclusions = !ctx.opts.exclude_paths.is_empty();
    let mut dir_files = 0u64;
    let mut dir_dirs = 0u64;
    let mut dir_bytes = 0u64;

    let res = windows::read_dir_handle_visit(
        handle,
        ctx.scratch,
        |name, kind, mut self_alloc, mut self_size, mtime_sec, inode| {
            if kind == KIND_FILE {
                let mut flags = KIND_FILE;
                if inode != 0 && !ctx.hardlinks.insert(ctx.root_dev, inode) {
                    flags |= FLAG_HARDLINK_DEDUP | FLAG_MULTI_LINK;
                    self_alloc = 0;
                    self_size = 0;
                }
                dir_files += 1;
                dir_bytes = dir_bytes.saturating_add(self_alloc);
                ctx.slab.push_node(
                    name,
                    RawNode {
                        parent_ref,
                        name_offset: 0,
                        name_len: 0,
                        flags,
                        self_alloc,
                        self_size,
                        mtime_sec,
                        inode,
                        dev: ctx.root_dev,
                    },
                );
            } else if kind == KIND_DIR {
                if ctx.opts.skip_private && is_private_dir_name(name) {
                    return;
                }
                if let Some(ref rules) = ctx.opts.ignore_rules {
                    if rules.is_ignored(name, name, true) {
                        return;
                    }
                }
                if has_exclusions {
                    ctx.path_buf.truncate(base_path_len);
                    if !ctx.path_buf.ends_with(b"\\") && !ctx.path_buf.ends_with(b"/") {
                        ctx.path_buf.push(b'\\');
                    }
                    ctx.path_buf.extend_from_slice(name);
                    let skip = is_skipped_bytes(ctx.path_buf, ctx.opts, false);
                    ctx.path_buf.truncate(base_path_len);
                    if skip {
                        return;
                    }
                }
                let name_off = ctx.slab.names.len();
                dir_dirs += 1;
                let local_idx = ctx.slab.push_node(
                    name,
                    RawNode {
                        parent_ref,
                        name_offset: 0,
                        name_len: 0,
                        flags: KIND_DIR,
                        self_alloc: 0,
                        self_size: 0,
                        mtime_sec,
                        inode,
                        dev: ctx.root_dev,
                    },
                );
                ctx.dir_stack.push(LocalChildDir {
                    node_local_idx: local_idx,
                    name_off,
                    name_len: name.len().min(u16::MAX as usize),
                    expected_entries: u32::MAX,
                });
            } else {
                ctx.slab.push_node(
                    name,
                    RawNode {
                        parent_ref,
                        name_offset: 0,
                        name_len: 0,
                        flags: kind,
                        self_alloc: 0,
                        self_size: 0,
                        mtime_sec,
                        inode,
                        dev: ctx.root_dev,
                    },
                );
            }
        },
    );

    let sub_end = ctx.dir_stack.len();
    if let Some(ref prog) = ctx.opts.progress {
        if dir_files > 0 {
            prog.files.fetch_add(dir_files, Ordering::Relaxed);
        }
        if dir_dirs > 0 {
            prog.dirs.fetch_add(dir_dirs, Ordering::Relaxed);
        }
        if dir_bytes > 0 {
            prog.bytes.fetch_add(dir_bytes, Ordering::Relaxed);
        }
    }
    if res.is_err() {
        ctx.dir_stack.truncate(sub_start);
        ctx.read_errors.fetch_add(1, Ordering::Relaxed);
        let (pw, pidx) = unpack_ref(parent_ref);
        if pw == ctx.worker_id && pidx < ctx.slab.nodes.len() {
            ctx.slab.nodes[pidx].flags |= FLAG_READ_ERROR;
        }
        return;
    }

    let mut spilled = 0usize;
    for idx in sub_start..sub_end {
        let sd = ctx.dir_stack[idx];
        let child_ref = pack_ref(ctx.worker_id, sd.node_local_idx);
        let remaining = sub_end - idx;

        let idle_now = ctx.idle_workers.load(Ordering::Relaxed);
        let want_spill = depth >= 40
            || (remaining > 1
                && (idle_now > 0
                    || (spilled < 2
                        && ctx.pending.load(Ordering::Relaxed) < ctx.num_threads * 2)));

        if want_spill {
            let mut full = Vec::with_capacity(base_path_len + 1 + sd.name_len);
            full.extend_from_slice(&ctx.path_buf[..base_path_len]);
            if !full.ends_with(b"\\") && !full.ends_with(b"/") {
                full.push(b'\\');
            }
            full.extend_from_slice(&ctx.slab.names[sd.name_off..sd.name_off + sd.name_len]);
            ctx.pending.fetch_add(1, Ordering::AcqRel);
            ctx.local_q.push(DirTask {
                parent_ref: child_ref,
                path_bytes: full,
                expected_entries: u32::MAX,
            });
            spilled += 1;
            continue;
        }

        let child_name = &ctx.slab.names[sd.name_off..sd.name_off + sd.name_len];
        match windows::open_dir_handle_rel(handle, child_name) {
            Ok(child_h) => {
                ctx.path_buf.truncate(base_path_len);
                if !ctx.path_buf.ends_with(b"\\") && !ctx.path_buf.ends_with(b"/") {
                    ctx.path_buf.push(b'\\');
                }
                ctx.path_buf.extend_from_slice(child_name);

                walk_open_win_handle(ctx, child_h.0, child_ref, depth + 1);
                drop(child_h);
                ctx.path_buf.truncate(base_path_len);
            }
            Err(_) => {
                ctx.read_errors.fetch_add(1, Ordering::Relaxed);
                ctx.slab.nodes[sd.node_local_idx].flags |= FLAG_READ_ERROR;
            }
        }
    }
    ctx.dir_stack.truncate(sub_start);
}

/// Full parallel work-stealing + local-openat-DFS scan of `root`.
/// On Windows volume roots (with admin rights), uses the direct raw NTFS `$MFT` reader first!
pub fn scan_tree(root: &Path, options: &ScanOptions) -> Result<ScanResult, std::io::Error> {
    #[cfg(windows)]
    {
        if let Some(mft_res) = windows::try_scan_ntfs_mft(root, options)? {
            return Ok(mft_res);
        }
    }

    let start = Instant::now();
    let canonical_root = canonicalize_clean(root);
    let root_meta = stat_path(&canonical_root)?;
    let root_dev = root_meta.dev;
    let root_is_slash = path_bytes(&canonical_root).as_ref() == b"/";
    #[cfg(target_os = "linux")]
    let root_is_zfs = linux::is_zfs_path(&canonical_root);

    let num_threads = options.threads.max(1);
    let injector = Arc::new(Injector::<DirTask>::new());
    let hardlinks = Arc::new(ShardedInodeSet::new());
    let visited_cross_dirs = Arc::new(ShardedInodeSet::new());
    let pending = Arc::new(AtomicUsize::new(0));
    let idle_workers = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let read_errors = Arc::new(AtomicUsize::new(0));

    visited_cross_dirs.insert(root_meta.dev, root_meta.inode);
    if root_meta.kind == KIND_DIR {
        pending.fetch_add(1, Ordering::AcqRel);
        injector.push(DirTask {
            parent_ref: pack_ref(0, 0),
            path_bytes: path_bytes(&canonical_root).into_owned(),
            expected_entries: u32::MAX,
            #[cfg(target_os = "linux")]
            parent_dev: root_dev,
            #[cfg(target_os = "linux")]
            is_root: true,
        });
    }

    let mut workers: Vec<Worker<DirTask>> = Vec::with_capacity(num_threads);
    let mut stealers_vec: Vec<Stealer<DirTask>> = Vec::with_capacity(num_threads);
    for _ in 0..num_threads {
        let w = Worker::new_lifo();
        stealers_vec.push(w.stealer());
        workers.push(w);
    }
    let stealers = Arc::new(stealers_vec);

    let slabs: Vec<WorkerSlab> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(num_threads);
        for (worker_id, local_q) in workers.into_iter().enumerate() {
            let injector = Arc::clone(&injector);
            let stealers = Arc::clone(&stealers);
            let hardlinks = Arc::clone(&hardlinks);
            let visited_cross_dirs = Arc::clone(&visited_cross_dirs);
            let pending = Arc::clone(&pending);
            let idle_workers = Arc::clone(&idle_workers);
            let done = Arc::clone(&done);
            let read_errors = Arc::clone(&read_errors);
            let opts = options.clone();
            let root_name_bytes = canonical_root
                .file_name()
                .map(|s| os_str_bytes(s).into_owned())
                .unwrap_or_else(|| path_bytes(&canonical_root).into_owned());

            handles.push(scope.spawn(move || {
                #[cfg(target_os = "macos")]
                macos::set_worker_qos(opts.background);
                #[cfg(target_os = "linux")]
                linux::set_worker_qos(opts.background);
                #[cfg(windows)]
                windows::set_worker_qos(opts.background);

                let mut slab = WorkerSlab::with_capacity(1_024, 16 * 1024);
                let mut scratch = vec![0u8; 128 * 1024];
                #[cfg(target_os = "linux")]
                let mut linux_state = linux::LinuxWorkerState::new();
                let mut path_buf = Vec::with_capacity(4096);
                let mut dir_stack: Vec<LocalChildDir> = Vec::with_capacity(512);

                if worker_id == 0 {
                    slab.push_node(
                        &root_name_bytes,
                        RawNode {
                            parent_ref: ROOT_REF,
                            name_offset: 0,
                            name_len: 0,
                            flags: root_meta.kind,
                            self_alloc: root_meta.self_alloc,
                            self_size: root_meta.self_size,
                            mtime_sec: root_meta.mtime_sec,
                            inode: root_meta.inode,
                            dev: root_meta.dev,
                        },
                    );
                }

                let mut idle_spins: u32 = 0;
                let mut marked_idle = false;

                loop {
                    let task = pop_task(&local_q, &injector, &stealers, worker_id);
                    let Some(task) = task else {
                        if pending.load(Ordering::Acquire) == 0 || done.load(Ordering::Acquire) {
                            if marked_idle {
                                idle_workers.fetch_sub(1, Ordering::Relaxed);
                            }
                            break;
                        }
                        if !marked_idle {
                            idle_workers.fetch_add(1, Ordering::Relaxed);
                            marked_idle = true;
                        }
                        idle_spins += 1;
                        if idle_spins < 64 {
                            std::hint::spin_loop();
                        } else if idle_spins < 256 {
                            thread::yield_now();
                        } else {
                            thread::sleep(std::time::Duration::from_micros(50));
                        }
                        continue;
                    };
                    if marked_idle {
                        idle_workers.fetch_sub(1, Ordering::Relaxed);
                        marked_idle = false;
                    }
                    idle_spins = 0;

                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        let opened = {
                            #[cfg(target_os = "macos")]
                            {
                                macos::open_dir_fd(None, &task.path_bytes)
                            }
                            #[cfg(target_os = "linux")]
                            {
                                linux::open_dir_fd(None, &task.path_bytes)
                            }
                        };
                        match opened {
                            Ok(fd) => {
                                #[cfg(target_os = "linux")]
                                let (task_dev, task_expected) = if task.is_root {
                                    (root_dev, task.expected_entries)
                                } else {
                                    match linux::fstat_dir_fd(fd.0) {
                                        Ok((mtime, ino, dev, st_size)) => {
                                            let (pw, pidx) = unpack_ref(task.parent_ref);
                                            if pw == worker_id && pidx < slab.nodes.len() {
                                                slab.nodes[pidx].mtime_sec = mtime;
                                                slab.nodes[pidx].inode = ino;
                                                slab.nodes[pidx].dev = dev;
                                            }
                                            if opts.one_file_system && dev != 0 && dev != root_dev {
                                                drop(fd);
                                                if pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                                                    done.store(true, Ordering::Release);
                                                }
                                                continue;
                                            }
                                            if (root_is_slash || (dev != 0 && dev != root_dev))
                                                && ino != 0
                                                && !visited_cross_dirs.insert(dev, ino)
                                            {
                                                drop(fd);
                                                if pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                                                    done.store(true, Ordering::Release);
                                                }
                                                continue;
                                            }
                                            let ec = if root_is_zfs && dev == root_dev && st_size >= 2 {
                                                (st_size - 2).min(u32::MAX as i64) as u32
                                            } else {
                                                u32::MAX
                                            };
                                            if ec == 0 {
                                                drop(fd);
                                                if pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                                                    done.store(true, Ordering::Release);
                                                }
                                                continue;
                                            }
                                            (dev, ec)
                                        }
                                        Err(_) => (task.parent_dev, u32::MAX),
                                    }
                                };
                                #[cfg(not(target_os = "linux"))]
                                let (task_dev, task_expected) = (root_dev, task.expected_entries);

                                path_buf.clear();
                                path_buf.extend_from_slice(&task.path_bytes);
                                let mut ctx = WorkerCtx {
                                    worker_id,
                                    num_threads,
                                    root_dev,
                                    root_is_slash,
                                    #[cfg(target_os = "linux")]
                                    root_is_zfs,
                                    opts: &opts,
                                    local_q: &local_q,
                                    hardlinks: &hardlinks,
                                    visited_cross_dirs: &visited_cross_dirs,
                                    pending: &pending,
                                    idle_workers: &idle_workers,
                                    read_errors: &read_errors,
                                    slab: &mut slab,
                                    scratch: &mut scratch,
                                    #[cfg(target_os = "linux")]
                                    linux_state: &mut linux_state,
                                    path_buf: &mut path_buf,
                                    dir_stack: &mut dir_stack,
                                };
                                walk_open_fd(
                                    &mut ctx,
                                    fd.0,
                                    task.parent_ref,
                                    task_dev,
                                    task_expected,
                                    0,
                                );
                            }
                            Err(_) => {
                                read_errors.fetch_add(1, Ordering::Relaxed);
                                let (pw, pidx) = unpack_ref(task.parent_ref);
                                if pw == worker_id && pidx < slab.nodes.len() {
                                    slab.nodes[pidx].flags |= FLAG_READ_ERROR;
                                }
                            }
                        }
                    }

                    #[cfg(windows)]
                    {
                        let _ = (&visited_cross_dirs, root_is_slash);
                        let p = PathBuf::from(crate::platform::bytes_to_os_string(&task.path_bytes));
                        match windows::open_dir_handle_abs(&p) {
                            Ok(dir_h) => {
                                path_buf.clear();
                                path_buf.extend_from_slice(&task.path_bytes);
                                let mut ctx = WinWorkerCtx {
                                    worker_id,
                                    num_threads,
                                    root_dev,
                                    opts: &opts,
                                    local_q: &local_q,
                                    hardlinks: &hardlinks,
                                    pending: &pending,
                                    idle_workers: &idle_workers,
                                    read_errors: &read_errors,
                                    slab: &mut slab,
                                    scratch: &mut scratch,
                                    path_buf: &mut path_buf,
                                    dir_stack: &mut dir_stack,
                                };
                                walk_open_win_handle(&mut ctx, dir_h.0, task.parent_ref, 0);
                            }
                            Err(_) => {
                                read_errors.fetch_add(1, Ordering::Relaxed);
                                let (pw, pidx) = unpack_ref(task.parent_ref);
                                if pw == worker_id && pidx < slab.nodes.len() {
                                    slab.nodes[pidx].flags |= FLAG_READ_ERROR;
                                }
                            }
                        }
                    }

                    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                    {
                        use std::ffi::OsStr;
                        let p = Path::new(OsStr::from_bytes(&task.path_bytes));
                        if let Ok(entries) = fallback::read_dir_posix(p) {
                            for entry in entries {
                                if opts.one_file_system && entry.dev != 0 && entry.dev != root_dev {
                                    continue;
                                }
                                let mut flags = entry.kind;
                                let mut self_alloc = entry.self_alloc;
                                let mut self_size = entry.self_size;
                                if entry.kind == KIND_FILE {
                                    if entry.nlink > 1 && entry.inode != 0 && !hardlinks.insert(entry.dev, entry.inode) {
                                        flags |= FLAG_HARDLINK_DEDUP;
                                        self_alloc = 0;
                                        self_size = 0;
                                    }
                                    slab.push_node(&entry.name, RawNode {
                                        parent_ref: task.parent_ref, name_offset: 0, name_len: 0,
                                        flags, self_alloc, self_size, mtime_sec: entry.mtime_sec,
                                        inode: entry.inode, dev: entry.dev,
                                    });
                                } else if entry.kind == KIND_DIR {
                                    let child_path = p.join(OsStr::from_bytes(&entry.name));
                                    if is_skipped_bytes(child_path.as_os_str().as_bytes(), &opts, root_is_slash) {
                                        continue;
                                    }
                                    let local_idx = slab.push_node(&entry.name, RawNode {
                                        parent_ref: task.parent_ref, name_offset: 0, name_len: 0,
                                        flags: KIND_DIR, self_alloc: 0, self_size: 0,
                                        mtime_sec: entry.mtime_sec, inode: entry.inode, dev: entry.dev,
                                    });
                                    pending.fetch_add(1, Ordering::AcqRel);
                                    local_q.push(DirTask {
                                        parent_ref: pack_ref(worker_id, local_idx),
                                        path_bytes: child_path.as_os_str().as_bytes().to_vec(),
                                        expected_entries: u32::MAX,
                                    });
                                }
                            }
                        }
                    }

                    if pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                        done.store(true, Ordering::Release);
                    }
                }

                slab
            }));
        }

        handles
            .into_iter()
            .map(|h| h.join().expect("scanner worker panicked"))
            .collect()
    });

    let total_nodes: usize = slabs.iter().map(|s| s.nodes.len()).sum();
    let duration_ms = start.elapsed().as_millis() as u64;

    Ok(ScanResult {
        root_path: canonical_root,
        root_meta,
        slabs,
        total_nodes,
        read_errors: read_errors.load(Ordering::Relaxed),
        duration_ms,
        one_file_system: options.one_file_system,
        has_multilink: !cfg!(windows),
        has_cow_bit: false,
    })
}

#[inline]
fn pop_task(
    local: &Worker<DirTask>,
    injector: &Injector<DirTask>,
    stealers: &[Stealer<DirTask>],
    self_id: usize,
) -> Option<DirTask> {
    if let Some(t) = local.pop() {
        return Some(t);
    }
    loop {
        match injector.steal_batch_and_pop(local) {
            Steal::Success(t) => return Some(t),
            Steal::Empty => break,
            Steal::Retry => continue,
        }
    }
    let n = stealers.len();
    for offset in 1..n {
        let idx = (self_id + offset) % n;
        loop {
            match stealers[idx].steal_batch_and_pop(local) {
                Steal::Success(t) => return Some(t),
                Steal::Empty => break,
                Steal::Retry => continue,
            }
        }
    }
    None
}
