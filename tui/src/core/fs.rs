//! Filesystem: listing, reading/writing text, file operations, watching.

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::core::json;
use crate::types::{AppEvent, BgMessage, JsonStyle, LoadedText, ReadError, TextEncoding, TreeFilter, TreeNode};

/// Directories that are never listed, searched or watched as content.
pub const VCS_DIRS: [&str; 4] = [".git", ".svn", ".hg", ".jj"];

/// Files over this size are refused.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes sniffed for NUL when deciding whether a file is binary.
const SNIFF: usize = 8192;

/// Directories the project walk (picker / project search) never descends into.
pub(crate) const SKIPPED_DIRS: [&str; 8] =
    ["node_modules", "dist", "build", "out", "coverage", "target", ".turbo", ".cache"];

fn sort_nodes(nodes: &mut [TreeNode]) {
    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// One directory's entries: dirs first, then files, each case-insensitively sorted;
/// `VCS_DIRS` excluded; `depth` set by the caller's depth.
pub fn list_dir(dir: &Path, depth: usize) -> io::Result<Vec<TreeNode>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        let symlink = ft.is_symlink();
        // A dirent describes the link itself: a symlinked directory needs a stat.
        let is_dir = if symlink { std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false) } else { ft.is_dir() };
        if is_dir && VCS_DIRS.contains(&name.as_str()) {
            continue;
        }
        let size_bytes = if is_dir {
            None
        } else {
            entry.metadata().ok().map(|m| m.len())
        };
        out.push(TreeNode { path, name, depth, is_dir, symlink, size_bytes });
    }
    sort_nodes(&mut out);
    Ok(out)
}

fn hidden_by(filter: &TreeFilter, node: &TreeNode) -> bool {
    (!filter.show_dotfiles && node.name.starts_with('.'))
        || (filter.respect_gitignore && filter.ignored.contains(&node.path))
}

/// The visible tree: children of `root` (depth 0), recursing into `expanded` dirs,
/// rows filtered by `filter` (an ignored dir is pruned at its own row).
pub fn flatten_visible(root: &Path, expanded: &HashSet<PathBuf>, filter: &TreeFilter) -> Vec<TreeNode> {
    fn walk(
        dir: &Path,
        depth: usize,
        expanded: &HashSet<PathBuf>,
        filter: &TreeFilter,
        branch: &mut HashSet<PathBuf>,
        out: &mut Vec<TreeNode>,
    ) {
        // Real paths of the branch being walked: a symlink into an ancestor would recurse forever.
        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !branch.insert(real.clone()) {
            return;
        }
        for node in list_dir(dir, depth).unwrap_or_default() {
            if hidden_by(filter, &node) {
                continue;
            }
            let recurse = node.is_dir && expanded.contains(&node.path);
            let path = node.path.clone();
            out.push(node);
            if recurse {
                walk(&path, depth + 1, expanded, filter, branch, out);
            }
        }
        branch.remove(&real);
    }
    let mut out = Vec::new();
    walk(root, 0, expanded, filter, &mut HashSet::new(), &mut out);
    out
}

/// Split `raw` bytes of `path` into LF text + encoding; Err(Binary) for NUL / invalid
/// UTF-8. Compact `.json` comes back pretty-printed (see [`expand_json`]).
pub(crate) fn decode_text(raw: &[u8], path: &Path) -> Result<(String, TextEncoding), ReadError> {
    let head = &raw[..raw.len().min(SNIFF)];
    if head.contains(&0) {
        return Err(ReadError::Binary);
    }
    let text = std::str::from_utf8(raw).map_err(|_| ReadError::Binary)?;
    let (bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    // Majority, not first-wins: one stray CRLF must not convert the whole file on save.
    let crlf_count = body.matches("\r\n").count();
    let lf_count = body.matches('\n').count();
    let crlf = crlf_count > 0 && crlf_count * 2 >= lf_count;
    // Always stripped: a `\r` left in the buffer breaks indent, folds and comments.
    let text = if crlf_count > 0 { body.replace("\r\n", "\n") } else { body.to_string() };
    let (text, json) = expand_json(path, text);
    Ok((text, TextEncoding { crlf, bom, json }))
}

/// The text of `path` as the editor shows it: a compact `.json` file pretty-printed, with
/// the style that compacts it back byte for byte; anything else unchanged.
pub(crate) fn expand_json(path: &Path, text: String) -> (String, Option<JsonStyle>) {
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
        return (text, None);
    }
    let text = if text.contains('\r') { text.replace("\r\n", "\n") } else { text };
    match json::expand(&text) {
        Some((pretty, style)) => (pretty, Some(style)),
        None => (text, None),
    }
}

/// Re-spell LF `text` per `encoding` (normalising any CRLF a paste carried in). Expanded
/// JSON is compacted again; if an edit left it invalid it is written as shown.
pub(crate) fn encode_text(text: &str, encoding: TextEncoding) -> String {
    let lf = if text.contains("\r\n") { text.replace("\r\n", "\n") } else { text.to_string() };
    let lf = match encoding.json.and_then(|style| json::compact(&lf, style)) {
        Some(compact) => compact,
        None => lf,
    };
    let body = if encoding.crlf { lf.replace('\n', "\r\n") } else { lf };
    if encoding.bom { format!("\u{FEFF}{body}") } else { body }
}

fn io_to_read_error(e: io::Error) -> ReadError {
    if e.kind() == io::ErrorKind::NotFound { ReadError::NotFound } else { ReadError::Io(e.to_string()) }
}

/// Read as text: refuses binary (NUL in first 8 KiB / invalid UTF-8) and > MAX_FILE_BYTES;
/// strips BOM, normalises CRLF → LF, pretty-prints compact `.json`, and reports all three in
/// `encoding`.
pub fn read_text_file(path: &Path) -> Result<LoadedText, ReadError> {
    let meta = std::fs::metadata(path).map_err(io_to_read_error)?;
    if meta.is_dir() {
        return Err(ReadError::Io(format!("is a directory: {}", path.display())));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ReadError::TooLarge(meta.len()));
    }
    let mut file = std::fs::File::open(path).map_err(io_to_read_error)?;
    let mut raw = Vec::with_capacity(meta.len() as usize);
    // `take`: a file growing while read must not slip past the size cap.
    (&mut file).take(MAX_FILE_BYTES + 1).read_to_end(&mut raw).map_err(io_to_read_error)?;
    if raw.len() as u64 > MAX_FILE_BYTES {
        return Err(ReadError::TooLarge(raw.len() as u64));
    }
    let (text, encoding) = decode_text(&raw, path)?;
    let mtime = meta.modified().ok().map(system_time_ms).unwrap_or(0);
    Ok(LoadedText { text, encoding, mtime })
}

fn system_time_ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Write `text` (LF) re-spelled per `encoding`, atomically. Returns the new mtime (ms).
pub fn write_text_file(path: &Path, text: &str, encoding: TextEncoding) -> io::Result<u64> {
    // Write through a symlink to its target: renaming over the link would replace it.
    let target = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    };
    write_atomic(&target, encode_text(text, encoding).as_bytes())?;
    Ok(mtime_ms(&target).unwrap_or(0))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write to a sibling temp file then rename over `path` (creating parent dirs).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let result = (|| {
        std::fs::write(&tmp, bytes)?;
        // Keep the file's mode (an executable script stays executable).
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// mtime in ms, None if missing.
pub fn mtime_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok()?.modified().ok().map(system_time_ms)
}

fn already_exists(path: &Path) -> io::Error {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
    io::Error::new(io::ErrorKind::AlreadyExists, format!("already exists: {name}"))
}

fn taken(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Create an empty file (and parents). Err(AlreadyExists) if taken.
pub fn create_file(path: &Path) -> io::Result<()> {
    if taken(path) {
        return Err(already_exists(path));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new().write(true).create_new(true).open(path).map(|_| ())
}

pub fn create_dir(path: &Path) -> io::Result<()> {
    if taken(path) {
        return Err(already_exists(path));
    }
    std::fs::create_dir_all(path)
}

/// Same file under two spellings (a case-only rename on a case-insensitive disk).
fn same_entry(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Rename/move; Err(AlreadyExists) when `to` exists.
pub fn rename_path(from: &Path, to: &Path) -> io::Result<()> {
    if from == to {
        return Ok(());
    }
    if taken(to) && !(same_entry(from, to) && from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase()) {
        return Err(already_exists(to));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        // Across filesystems: copy, then remove the original.
        Err(e) if e.raw_os_error() == Some(18) => {
            copy_recursive(from, to)?;
            remove_path(from)
        }
        Err(e) => Err(e),
    }
}

fn remove_path(path: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// Remove files and directories (recursively).
pub fn delete_paths(paths: &[PathBuf]) -> io::Result<()> {
    let mut first_err = None;
    for path in paths {
        match remove_path(path) {
            Ok(()) => {}
            // Already gone (e.g. a child of a dir deleted earlier in the same batch).
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// A free name in `dir` for `name`: `name`, then `name copy`, `name copy 2`, … (the
/// suffix goes before the extension: `a copy.ts`).
pub fn unique_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    // `dot > 0`: a leading dot is a dotfile's whole name, not an extension.
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    let mut n = 1usize;
    loop {
        let suffix = if n == 1 { String::new() } else { format!(" {n}") };
        let candidate = dir.join(format!("{stem} copy{suffix}{ext}"));
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn copy_recursive(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let link = std::fs::read_link(src)?;
            return std::os::unix::fs::symlink(link, dest);
        }
        #[cfg(not(unix))]
        {
            std::fs::copy(src, dest)?;
            return Ok(());
        }
    }
    if meta.is_dir() {
        std::fs::create_dir(dest)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dest.join(entry.file_name()))?;
        }
        let _ = std::fs::set_permissions(dest, meta.permissions());
        Ok(())
    } else {
        std::fs::copy(src, dest).map(|_| ())
    }
}

fn file_name_of(src: &Path) -> io::Result<String> {
    src.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("no file name: {}", src.display())))
}

/// Refuse to put a folder inside itself.
fn check_not_into_self(src: &Path, dest_dir: &Path) -> io::Result<()> {
    let s = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let d = std::fs::canonicalize(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());
    if std::fs::symlink_metadata(src).map(|m| m.is_dir()).unwrap_or(false) && d.starts_with(&s) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot put {} inside itself", src.file_name().unwrap_or_default().to_string_lossy()),
        ));
    }
    Ok(())
}

/// Copy `src` (file or dir, recursively) into `dest_dir` under a unique name.
pub fn copy_into(src: &Path, dest_dir: &Path) -> io::Result<PathBuf> {
    check_not_into_self(src, dest_dir)?;
    let dest = unique_name(dest_dir, &file_name_of(src)?);
    if let Err(e) = copy_recursive(src, &dest) {
        let _ = remove_path(&dest);
        return Err(e);
    }
    Ok(dest)
}

/// Move `src` into `dest_dir` under a unique name.
pub fn move_into(src: &Path, dest_dir: &Path) -> io::Result<PathBuf> {
    // Already there: nothing to do (a cut pasted back into its own folder).
    if src.parent() == Some(dest_dir) {
        return Ok(src.to_path_buf());
    }
    check_not_into_self(src, dest_dir)?;
    let dest = unique_name(dest_dir, &file_name_of(src)?);
    rename_path(src, &dest)?;
    Ok(dest)
}

/// The `ignore` walker druk-rs uses for the whole-project views (picker, search):
/// gitignore applied inside repositories only, dotfiles included, VCS and bulky
/// build/dependency dirs skipped, symlinks followed (with loop detection).
pub(crate) fn project_walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(true)
        .ignore(false)
        .parents(true)
        .follow_links(true)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            !(is_dir && (VCS_DIRS.contains(&name.as_ref()) || SKIPPED_DIRS.contains(&name.as_ref())))
        })
        .build()
}

/// `root`-relative, `/`-separated.
pub(crate) fn rel_slash(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    parts.join("/")
}

/// Every file under `root` (respecting .gitignore, skipping VCS dirs), relative and
/// `/`-separated, sorted — the fuzzy picker's haystack.
pub fn list_all_files(root: &Path, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    for entry in project_walker(root).flatten() {
        if out.len() >= limit {
            break;
        }
        if entry.depth() == 0 || !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        out.push(rel_slash(root, entry.path()));
    }
    out.sort();
    out
}

const IMAGE_EXTS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg"];

/// Is `path` an image the viewer placeholder handles (png/jpg/jpeg/gif/webp/bmp/ico/svg)?
pub fn is_image(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .is_some_and(|e| IMAGE_EXTS.contains(&e.as_str()))
}

/// The git dir and common dir of a checkout: a linked worktree or submodule has `.git`
/// as a file naming the real directory, whose refs live in the common dir.
pub(crate) fn git_dirs(repo: &Path) -> (PathBuf, PathBuf) {
    let dot = repo.join(".git");
    let mut dir = dot.clone();
    if std::fs::metadata(&dot).map(|m| m.is_file()).unwrap_or(false)
        && let Ok(text) = std::fs::read_to_string(&dot)
        && let Some(line) = text.lines().find_map(|l| l.strip_prefix("gitdir:"))
    {
        dir = repo.join(line.trim());
    }
    let common = std::fs::read_to_string(dir.join("commondir"))
        .map(|c| dir.join(c.trim()))
        .unwrap_or_else(|_| dir.clone());
    (dir, common)
}

/// What a raw watcher path means: Some(git_history) to report, None to drop.
fn classify(path: &Path, git_dir: &Path, common_dir: &Path) -> Option<bool> {
    if path.starts_with(git_dir) || path.starts_with(common_dir) {
        let base = if path.starts_with(git_dir) { git_dir } else { common_dir };
        let rel = path.strip_prefix(base).unwrap_or(path);
        let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned());
        return match first.as_deref() {
            // `HEAD.lock` renamed over HEAD: the directory event may name either.
            Some("HEAD") | Some("HEAD.lock") | Some("refs") | Some("packed-refs") => Some(true),
            None => Some(true),
            _ => None,
        };
    }
    // Any other VCS dir component: never content.
    if path.components().any(|c| VCS_DIRS.contains(&c.as_os_str().to_string_lossy().as_ref())) {
        return None;
    }
    Some(false)
}

struct TreeWatch {
    _watcher: notify::RecommendedWatcher,
}

/// A burst ends after this much silence…
const COALESCE_QUIET: Duration = Duration::from_millis(100);
/// …or this long after it began, so a sustained stream of changes (a build, a large delete)
/// still refreshes the UI instead of holding it back until the stream stops.
const COALESCE_MAX: Duration = Duration::from_secs(1);

/// What one coalesced burst of watcher events touched.
#[derive(Debug, Default, PartialEq)]
struct Burst {
    /// Content (not VCS-internal) changed, or the backend gave no paths.
    any: bool,
    /// `.git/HEAD` or `.git/refs` moved.
    git_history: bool,
}

/// Block for the next event, then fold in everything that arrives until `quiet` passes with
/// no event or `max` passes in total. None once the watcher (the sender) is gone. Each event
/// costs time linear in its own paths, so a burst of any size drains in linear time.
fn coalesce(
    rx: &mpsc::Receiver<notify::Result<notify::Event>>,
    quiet: Duration,
    max: Duration,
    classify: &dyn Fn(&Path) -> Option<bool>,
) -> Option<Burst> {
    let first = rx.recv().ok()?;
    let deadline = Instant::now() + max;
    let mut burst = Burst::default();
    let mut take = |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        // Nothing later can add to a burst that already moved git history.
        if burst.git_history || matches!(ev.kind, notify::EventKind::Access(_)) {
            return;
        }
        if ev.paths.is_empty() {
            burst.any = true;
        }
        for p in &ev.paths {
            match classify(p) {
                Some(true) => {
                    burst.git_history = true;
                    burst.any = true;
                }
                Some(false) => burst.any = true,
                None => {}
            }
        }
    };
    take(first);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(quiet.min(left)) {
            Ok(res) => take(res),
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
    Some(burst)
}

/// Watch `root` recursively (ignoring VCS dirs) plus `.git/HEAD` and `.git/refs`.
/// Bursts are coalesced (see [`coalesce`]) into one `BgMessage::FsChanged` sent on `tx`.
/// Dropping the returned handle stops watching.
pub fn watch_tree(root: &Path, tx: Sender<AppEvent>) -> Option<Box<dyn std::any::Any + Send>> {
    use notify::{RecursiveMode, Watcher};
    let (raw_tx, raw_rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = raw_tx.send(res);
    })
    .ok()?;
    watcher.watch(root, RecursiveMode::Recursive).ok()?;
    let (git_dir, common_dir) = git_dirs(root);
    // A linked worktree's git dir lives outside the tree; watch it explicitly.
    if !git_dir.starts_with(root) && git_dir.exists() {
        let _ = watcher.watch(&git_dir, RecursiveMode::NonRecursive);
    }
    let refs = common_dir.join("refs");
    if !refs.starts_with(root) && refs.exists() {
        let _ = watcher.watch(&refs, RecursiveMode::Recursive);
    }

    // FSEvents reports real paths (`/private/var/…`): classify against both spellings.
    let real_git = std::fs::canonicalize(&git_dir).unwrap_or_else(|_| git_dir.clone());
    let real_common = std::fs::canonicalize(&common_dir).unwrap_or_else(|_| common_dir.clone());
    std::thread::Builder::new()
        .name("dq-tui-watch-tree".into())
        .spawn(move || {
            let classify_any = |p: &Path| -> Option<bool> {
                let a = classify(p, &git_dir, &common_dir);
                let b = classify(p, &real_git, &real_common);
                if a == Some(true) || b == Some(true) {
                    Some(true)
                } else if a.is_none() || b.is_none() {
                    None
                } else {
                    Some(false)
                }
            };
            // Exits when the watcher (and its sender) drop.
            while let Some(burst) = coalesce(&raw_rx, COALESCE_QUIET, COALESCE_MAX, &classify_any) {
                if burst.any
                    && tx
                        .send(AppEvent::Bg(Box::new(BgMessage::FsChanged { git_history: burst.git_history })))
                        .is_err()
                {
                    return;
                }
            }
        })
        .ok()?;
    Some(Box::new(TreeWatch { _watcher: watcher }))
}

/// `~`-shortened display path.
pub fn shorten_home(path: &Path) -> String {
    let shown = path.display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    shorten_with(&shown, &home)
}

fn shorten_with(path: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return path.to_string();
    }
    if path == home {
        return "~".into();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(nodes: &[TreeNode]) -> Vec<String> {
        nodes.iter().map(|n| format!("{}{}{}", "  ".repeat(n.depth), n.name, if n.is_dir { "/" } else { "" })).collect()
    }

    #[test]
    fn list_dir_sorts_and_skips_vcs() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir(r.join(".git")).unwrap();
        fs::create_dir(r.join(".jj")).unwrap();
        fs::create_dir(r.join("src")).unwrap();
        fs::create_dir(r.join("Zed")).unwrap();
        fs::write(r.join("b.txt"), "").unwrap();
        fs::write(r.join("A.txt"), "").unwrap();
        fs::write(r.join(".env"), "").unwrap();
        let nodes = list_dir(r, 2).unwrap();
        assert_eq!(names(&nodes), vec!["    src/", "    Zed/", "    .env", "    A.txt", "    b.txt"]);
        assert!(nodes.iter().all(|n| n.depth == 2));
        assert!(list_dir(&r.join("missing"), 0).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_marked_and_loops_safe() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir(r.join("a")).unwrap();
        std::os::unix::fs::symlink(r, r.join("a/loop")).unwrap();
        std::os::unix::fs::symlink(r.join("nowhere"), r.join("broken")).unwrap();
        let nodes = list_dir(&r.join("a"), 0).unwrap();
        assert!(nodes[0].symlink && nodes[0].is_dir);
        let broken = list_dir(r, 0).unwrap().into_iter().find(|n| n.name == "broken").unwrap();
        assert!(broken.symlink && !broken.is_dir);
        let expanded: HashSet<PathBuf> = [r.join("a"), r.join("a/loop")].into_iter().collect();
        let rows = flatten_visible(r, &expanded, &TreeFilter { show_dotfiles: true, ..Default::default() });
        // root → a → loop(=root) is not walked again.
        assert!(rows.len() < 10);
    }

    #[test]
    fn flatten_expands_and_filters() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("src/inner")).unwrap();
        fs::create_dir_all(r.join("node_modules/x")).unwrap();
        fs::write(r.join("src/main.rs"), "").unwrap();
        fs::write(r.join("src/inner/x.rs"), "").unwrap();
        fs::write(r.join(".hidden"), "").unwrap();
        let expanded: HashSet<PathBuf> = [r.join("src"), r.join("node_modules")].into_iter().collect();
        let all = TreeFilter { show_dotfiles: true, ..Default::default() };
        assert_eq!(
            names(&flatten_visible(r, &expanded, &all)),
            vec!["node_modules/", "  x/", "src/", "  inner/", "  main.rs", ".hidden"]
        );
        let mut ignored = HashSet::new();
        ignored.insert(r.join("node_modules"));
        let f = TreeFilter { show_dotfiles: false, ignored, respect_gitignore: true };
        assert_eq!(names(&flatten_visible(r, &expanded, &f)), vec!["src/", "  inner/", "  main.rs"]);
        // respect_gitignore off: the ignored set is not applied.
        let f2 = TreeFilter { respect_gitignore: false, ..f };
        assert_eq!(names(&flatten_visible(r, &expanded, &f2))[0], "node_modules/");
    }

    /// A compact `.json` file is edited pretty-printed and saved compact again, in its own
    /// separator style; the same bytes in another file type stay as they are.
    #[test]
    fn compact_json_reads_pretty_and_saves_compact() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("data.json");
        fs::write(&p, "\u{FEFF}{\"a\": [1, 2], \"b\": {\"c\": \"x, y\"}}\r\n").unwrap();
        let t = read_text_file(&p).unwrap();
        assert_eq!(t.text, "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": {\n    \"c\": \"x, y\"\n  }\n}\n");
        assert!(t.encoding.json.is_some());
        write_text_file(&p, &t.text.replace("2\n", "3\n"), t.encoding).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "\u{FEFF}{\"a\": [1, 3], \"b\": {\"c\": \"x, y\"}}\r\n");

        let txt = d.path().join("data.txt");
        fs::write(&txt, r#"{"a":[1,2]}"#).unwrap();
        let t = read_text_file(&txt).unwrap();
        assert_eq!((t.text.as_str(), t.encoding.json), (r#"{"a":[1,2]}"#, None));
    }

    #[test]
    fn read_write_round_trip_encodings() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.txt");
        fs::write(&p, b"\xEF\xBB\xBFa\r\nb\r\n").unwrap();
        let t = read_text_file(&p).unwrap();
        assert_eq!(t.text, "a\nb\n");
        assert_eq!(t.encoding, TextEncoding { crlf: true, bom: true, json: None });
        assert!(t.mtime > 0);
        let m = write_text_file(&p, "a\nb\nc", t.encoding).unwrap();
        assert!(m > 0);
        assert_eq!(fs::read(&p).unwrap(), b"\xEF\xBB\xBFa\r\nb\r\nc");

        // Minority CRLF: stays LF, but the stray \r is still stripped.
        fs::write(&p, "a\nb\nc\r\nd\n").unwrap();
        let t = read_text_file(&p).unwrap();
        assert_eq!(t.text, "a\nb\nc\nd\n");
        assert_eq!(t.encoding, TextEncoding { crlf: false, bom: false, json: None });
        // Pasted CRLF into an LF buffer is normalised; CRLF buffer never doubles CRs.
        write_text_file(&p, "x\r\ny\n", TextEncoding { crlf: true, bom: false, json: None }).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"x\r\ny\r\n");
    }

    #[test]
    fn read_refuses_binary_large_missing() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("b.bin");
        fs::write(&bin, b"abc\0def").unwrap();
        assert_eq!(read_text_file(&bin), Err(ReadError::Binary));
        let bad = d.path().join("bad.txt");
        fs::write(&bad, b"ok \xff\xfe").unwrap();
        assert_eq!(read_text_file(&bad), Err(ReadError::Binary));
        assert_eq!(read_text_file(&d.path().join("nope")), Err(ReadError::NotFound));
        let big = d.path().join("big.txt");
        let f = fs::File::create(&big).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert!(matches!(read_text_file(&big), Err(ReadError::TooLarge(_))));
        // NUL beyond the sniff window but valid UTF-8 → still read (NUL is valid UTF-8).
        let late = d.path().join("late.txt");
        let mut body = vec![b'a'; SNIFF + 10];
        body[SNIFF + 5] = 0;
        fs::write(&late, &body).unwrap();
        assert!(read_text_file(&late).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn write_keeps_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("run.sh");
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        write_text_file(&p, "#!/bin/sh\necho\n", TextEncoding::default()).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o755);
        let link = d.path().join("link.sh");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        write_text_file(&link, "new\n", TextEncoding::default()).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&p).unwrap(), "new\n");
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(d.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn atomic_creates_parents() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/y/z.json");
        write_atomic(&p, b"{}").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{}");
        assert!(mtime_ms(&p).is_some());
        assert!(mtime_ms(&d.path().join("none")).is_none());
    }

    #[test]
    fn create_rename_delete() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        create_file(&r.join("a/b/c.txt")).unwrap();
        assert_eq!(create_file(&r.join("a/b/c.txt")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        create_dir(&r.join("dir/sub")).unwrap();
        assert_eq!(create_dir(&r.join("dir")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        fs::write(r.join("x.txt"), "x").unwrap();
        assert_eq!(rename_path(&r.join("x.txt"), &r.join("a/b/c.txt")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        rename_path(&r.join("x.txt"), &r.join("new/place/y.txt")).unwrap();
        assert_eq!(fs::read_to_string(r.join("new/place/y.txt")).unwrap(), "x");
        delete_paths(&[r.join("a"), r.join("new/place/y.txt"), r.join("a/b")]).unwrap();
        assert!(!r.join("a").exists() && !r.join("new/place/y.txt").exists());
    }

    #[test]
    fn case_only_rename() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::write(r.join("readme.md"), "x").unwrap();
        rename_path(&r.join("readme.md"), &r.join("README.md")).unwrap();
        let names: Vec<String> = fs::read_dir(r).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["README.md"]);
    }

    #[test]
    fn unique_names() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        assert_eq!(unique_name(r, "a.ts"), r.join("a.ts"));
        fs::write(r.join("a.ts"), "").unwrap();
        assert_eq!(unique_name(r, "a.ts"), r.join("a copy.ts"));
        fs::write(r.join("a copy.ts"), "").unwrap();
        assert_eq!(unique_name(r, "a.ts"), r.join("a copy 2.ts"));
        fs::write(r.join(".env"), "").unwrap();
        assert_eq!(unique_name(r, ".env"), r.join(".env copy"));
        fs::create_dir(r.join("dir")).unwrap();
        assert_eq!(unique_name(r, "dir"), r.join("dir copy"));
        fs::write(r.join("x.tar.gz"), "").unwrap();
        assert_eq!(unique_name(r, "x.tar.gz"), r.join("x.tar copy.gz"));
    }

    #[test]
    fn copy_and_move_never_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("src/deep")).unwrap();
        fs::write(r.join("src/deep/f.txt"), "f").unwrap();
        fs::create_dir(r.join("dst")).unwrap();
        let c1 = copy_into(&r.join("src"), &r.join("dst")).unwrap();
        assert_eq!(c1, r.join("dst/src"));
        assert_eq!(fs::read_to_string(r.join("dst/src/deep/f.txt")).unwrap(), "f");
        let c2 = copy_into(&r.join("src"), &r.join("dst")).unwrap();
        assert_eq!(c2, r.join("dst/src copy"));
        // Copy a file into its own folder → ` copy`.
        let c3 = copy_into(&r.join("src/deep/f.txt"), &r.join("src/deep")).unwrap();
        assert_eq!(c3, r.join("src/deep/f copy.txt"));
        // Into itself is refused.
        assert!(copy_into(&r.join("src"), &r.join("src/deep")).is_err());
        assert!(move_into(&r.join("src"), &r.join("src/deep")).is_err());
        // Move.
        let m = move_into(&r.join("src"), &r.join("dst")).unwrap();
        assert_eq!(m, r.join("dst/src copy 2"));
        assert!(!r.join("src").exists());
        // Move into own parent is a no-op.
        assert_eq!(move_into(&m, &r.join("dst")).unwrap(), m);
    }

    #[test]
    fn all_files_respects_gitignore_in_repos() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join(".git")).unwrap();
        fs::write(r.join(".git/config"), "").unwrap();
        fs::write(r.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(r.join("ignored.txt"), "").unwrap();
        fs::create_dir_all(r.join("src")).unwrap();
        fs::write(r.join("src/b.rs"), "").unwrap();
        fs::write(r.join("a.rs"), "").unwrap();
        fs::create_dir_all(r.join("node_modules/p")).unwrap();
        fs::write(r.join("node_modules/p/i.js"), "").unwrap();
        fs::write(r.join(".env"), "").unwrap();
        assert_eq!(list_all_files(r, 100), vec![".env", ".gitignore", "a.rs", "src/b.rs"]);
        assert_eq!(list_all_files(r, 2).len(), 2);
    }

    #[test]
    fn images_and_home() {
        assert!(is_image(Path::new("a/b.PNG")));
        assert!(is_image(Path::new("x.svg")));
        assert!(!is_image(Path::new("x.ts")));
        assert!(!is_image(Path::new("png")));
        assert_eq!(shorten_with("/Users/me/code", "/Users/me"), "~/code");
        assert_eq!(shorten_with("/Users/me", "/Users/me"), "~");
        assert_eq!(shorten_with("/Users/meow/x", "/Users/me"), "/Users/meow/x");
        assert_eq!(shorten_with("/tmp/x", ""), "/tmp/x");
    }

    #[test]
    fn classify_git_paths() {
        let g = Path::new("/r/.git");
        assert_eq!(classify(Path::new("/r/.git/HEAD"), g, g), Some(true));
        assert_eq!(classify(Path::new("/r/.git/refs/heads/main"), g, g), Some(true));
        assert_eq!(classify(Path::new("/r/.git/index"), g, g), None);
        assert_eq!(classify(Path::new("/r/.git/objects/ab/cd"), g, g), None);
        assert_eq!(classify(Path::new("/r/sub/.git/index"), g, g), None);
        assert_eq!(classify(Path::new("/r/src/a.rs"), g, g), Some(false));
    }

    #[test]
    fn watcher_reports_changes() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let handle = watch_tree(&r, tx);
        assert!(handle.is_some());
        std::thread::sleep(Duration::from_millis(300));
        while rx.try_recv().is_ok() {}
        fs::write(r.join("new.txt"), "x").unwrap();
        let mut got = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(AppEvent::Bg(msg)) = rx.recv_timeout(Duration::from_millis(200))
                && let BgMessage::FsChanged { git_history: false } = *msg
            {
                got = true;
                break;
            }
        }
        assert!(got, "no FsChanged for new.txt");
        drop(handle);
    }

    fn file_event(path: PathBuf) -> notify::Result<notify::Event> {
        Ok(notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File)).add_path(path))
    }

    /// Deleting a large directory queues one event per file at once. The burst must drain in
    /// linear time; deduplicating paths in a Vec made this quadratic and pinned a core for hours.
    #[test]
    fn coalesce_drains_a_huge_burst_quickly() {
        let (tx, rx) = mpsc::channel();
        for i in 0..200_000 {
            tx.send(file_event(PathBuf::from(format!("/r/big/d{}/f{i}.txt", i % 100)))).unwrap();
        }
        tx.send(file_event(PathBuf::from("/r/.git/refs/heads/main"))).unwrap();
        let started = Instant::now();
        let classify_r = |p: &Path| classify(p, Path::new("/r/.git"), Path::new("/r/.git"));
        let burst = coalesce(&rx, Duration::from_millis(50), Duration::from_secs(60), &classify_r);
        assert_eq!(burst, Some(Burst { any: true, git_history: true }));
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        drop(tx);
    }

    /// A steady stream of changes never leaves a quiet gap; the burst must still end at `max`
    /// so the UI refreshes while the stream lasts.
    #[test]
    fn coalesce_ends_a_sustained_stream_at_max() {
        let (tx, rx) = mpsc::channel();
        let feeder = std::thread::spawn(move || {
            for i in 0..300 {
                if tx.send(file_event(PathBuf::from(format!("/r/f{i}")))).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let started = Instant::now();
        let classify_r = |p: &Path| classify(p, Path::new("/r/.git"), Path::new("/r/.git"));
        let burst = coalesce(&rx, Duration::from_millis(100), Duration::from_millis(300), &classify_r);
        assert_eq!(burst, Some(Burst { any: true, git_history: false }));
        assert!(started.elapsed() < Duration::from_millis(1500), "took {:?}", started.elapsed());
        drop(rx);
        feeder.join().unwrap();
    }
}
