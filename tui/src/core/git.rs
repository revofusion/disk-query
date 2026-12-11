//! Git through the `git` CLI (and `gh` for pull requests). Every function is blocking:
//! `app` calls them on worker threads and posts the result as a `BgMessage`.
//! Paths returned are rebased onto the folder the user opened (not git's realpath).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use similar::{Algorithm, DiffOp, TextDiff};

use crate::core::diff::{diff_texts, parse_unified};
use crate::types::{
    BranchInfo, ChangeArea, ChangeRow, CommitRow, DiffDoc, DiffFile, FileChange, FileStatus,
    GitLineMark, GitPanelView, GitRepoState, LineChangeKind, PageKind, PrFile, PrInfo, StashEntry,
    Upstream, Worktree,
};

pub type GitResult = Result<String, String>;

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const FIELD_SEP: char = '\u{1f}';
const MAX_PR_FILE_PAGES: usize = 30;
const PR_FIELDS: &str =
    "id,number,url,title,state,isDraft,author,baseRefName,headRefName,baseRefOid,headRefOid";
const PR_FILES_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      files(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { path additions deletions viewerViewedState }
      }
    }
  }
}";

// ── process execution ──

struct CmdOut {
    ok: bool,
    stdout: String,
    stderr: String,
    stdout_bytes: Vec<u8>,
    spawn_err: Option<String>,
}

fn run_git(cwd: &Path, read_only: bool, args: &[&str]) -> CmdOut {
    let mut cmd = Command::new("git");
    cmd.arg("-c").arg("core.quotepath=false");
    if read_only {
        cmd.arg("--no-optional-locks");
    }
    cmd.args(args)
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0");

    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            CmdOut {
                ok: out.status.success(),
                stdout,
                stderr,
                stdout_bytes: out.stdout,
                spawn_err: None,
            }
        }
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "git is not installed, or not on PATH".to_string()
            } else {
                e.to_string()
            };
            CmdOut {
                ok: false,
                stdout: String::new(),
                stderr: String::new(),
                stdout_bytes: Vec::new(),
                spawn_err: Some(msg),
            }
        }
    }
}

fn git_read(cwd: &Path, args: &[&str]) -> CmdOut {
    run_git(cwd, true, args)
}

fn git_mutate(cwd: &Path, args: &[&str]) -> GitResult {
    let out = run_git(cwd, false, args);
    if let Some(err) = out.spawn_err {
        return Err(err);
    }
    if out.ok {
        let first = first_nonempty_line(if out.stdout.trim().is_empty() {
            &out.stderr
        } else {
            &out.stdout
        });
        Ok(first)
    } else {
        Err(explain_git(&out.stderr, &out.stdout))
    }
}

fn gh_bin() -> String {
    std::env::var("DQ_TUI_GH").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "gh".into())
}

fn run_gh(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let bin = gh_bin();
    let out = Command::new(&bin)
        .args(args)
        .current_dir(cwd)
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .output();

    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
            if o.status.success() {
                Ok(stdout)
            } else {
                Err(explain_gh(if stderr.trim().is_empty() { &stdout } else { &stderr }))
            }
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                Err("GitHub CLI (gh) is not installed — pull requests are read through it".into())
            } else {
                Err(e.to_string())
            }
        }
    }
}

fn first_nonempty_line(text: &str) -> String {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

fn failure_line(text: &str) -> String {
    static NOISE: OnceLock<Regex> = OnceLock::new();
    let noise = NOISE
        .get_or_init(|| Regex::new(r"(?i)^(?:hint|warning|note):|^To\s|^remote:\s*$").unwrap());

    let all: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let signal: Vec<&str> = all.iter().copied().filter(|l| !noise.is_match(l)).collect();
    let chosen = signal
        .iter()
        .copied()
        .find(|l| l.starts_with("fatal:"))
        .or_else(|| signal.first().copied())
        .or_else(|| all.first().copied())
        .unwrap_or("");
    chosen
        .strip_prefix("fatal:")
        .or_else(|| chosen.strip_prefix("error:"))
        .map_or(chosen, str::trim_start)
        .to_string()
}

fn explain_git(stderr: &str, stdout: &str) -> String {
    static KNOWN: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let known = KNOWN.get_or_init(|| {
        let specs: &[(&str, &'static str)] = &[
            (
                r"(?i)Not possible to fast-forward|Need to specify how to reconcile",
                "Branch and origin have both moved on — merge or rebase in a terminal",
            ),
            (
                r"(?i)\[rejected\].*(?:non-fast-forward|fetch first)",
                "origin has commits you don't — pull first, then push",
            ),
            (
                r"(?i)local changes to the following files would be overwritten",
                "Commit or stash your changes first — this would overwrite them",
            ),
            (
                r"(?ims)(?:^CONFLICT|Merge conflict in)[\s\S]*stash entry is kept",
                "Conflicts in the working tree — the stash was kept, resolve them first",
            ),
            (
                r"(?im)^CONFLICT|Merge conflict in",
                "Conflicts in the working tree — resolve them, then commit the merge",
            ),
            (
                r"(?i)unmerged files|needs merge|unresolved conflict",
                "Resolve the merge conflicts in your working tree first",
            ),
            (r"(?i)nothing to commit|no changes added to commit", "Nothing to commit"),
            (r"(?i)branch named '.*' already exists", "A branch of that name already exists"),
            (
                r"(?i)is not fully merged",
                "Branch has unmerged commits — a force delete discards them",
            ),
            (
                r"(?i)Cannot delete branch .* checked out",
                "That is the branch you are on — switch to another one first",
            ),
            (r"(?i)is not a valid branch name", "Not a valid branch name"),
            (
                r"(?i)ambiguous argument 'HEAD~1'",
                "Nothing to undo — this is the only commit",
            ),
            (r"(?i)No stash entries found", "No stash to pop"),
            (
                r"(?i)No configured push destination|does not appear to be a git repository",
                "No remote — add an 'origin' in a terminal",
            ),
            (
                r"(?i)Could not resolve host|unable to access.*(?:Couldn't connect|Connection refused|Operation timed out)",
                "Can't reach the remote — check your network",
            ),
            (
                r"(?i)terminal prompts disabled|could not read (?:Username|Password)",
                "No stored credentials for the remote — dq-tui can't prompt for them",
            ),
            (r"(?i)Permission denied \(publickey\)", "The remote rejected your SSH key"),
            (
                r"(?i)Authentication failed|Invalid username or password|Access denied",
                "Authentication failed — check your credentials for the remote",
            ),
            (
                r"(?i)(?:repository|Repository) .*not found|remote: Not Found",
                "Remote repository not found — check the 'origin' URL",
            ),
            (
                r"(?i)index\.lock.*File exists|Another git process seems to be running",
                "Another git process is running in this repository — let it finish",
            ),
        ];
        specs.iter().map(|(pat, msg)| (Regex::new(pat).unwrap(), *msg)).collect()
    });

    let both = format!("{stderr}\n{stdout}");
    for (re, msg) in known {
        if re.is_match(&both) {
            return (*msg).to_string();
        }
    }
    let primary = if stderr.trim().is_empty() { stdout } else { stderr };
    failure_line(primary)
}

fn explain_gh(stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("no pull request found") || lower.contains("no pull requests found") {
        return "No pull request for this branch".into();
    }
    if lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("authentication required")
    {
        return "gh is not signed in — run gh auth login".into();
    }
    if lower.contains("could not determine current branch") || lower.contains("not on any branch") {
        return "Pull requests need a checked-out branch".into();
    }
    let line = first_nonempty_line(stderr);
    if line.is_empty() { "gh failed".into() } else { line }
}

fn literal(rel: &str) -> String {
    format!(":(literal){rel}")
}

fn plural(n: usize, singular: &str) -> String {
    if n == 1 { format!("1 {singular}") } else { format!("{n} {singular}s") }
}

// ── path rebasing ──

/// Rebase git's realpath toplevel (e.g. `/private/var/…`) back onto the spelling the user
/// opened (`/var/…`) so returned paths match tree and buffer keys.
fn rebase_toplevel(root: &Path, raw_top: &Path) -> PathBuf {
    let (Ok(canon_root), Ok(canon_top)) = (fs::canonicalize(root), fs::canonicalize(raw_top))
    else {
        return raw_top.to_path_buf();
    };
    if canon_root == canon_top {
        return root.to_path_buf();
    }
    if let Ok(rel_inside) = canon_root.strip_prefix(&canon_top) {
        let depth = rel_inside.components().count();
        let mut cur = root;
        let mut ok = true;
        for _ in 0..depth {
            if let Some(p) = cur.parent() {
                cur = p;
            } else {
                ok = false;
                break;
            }
        }
        if ok && fs::canonicalize(cur).ok().as_ref() == Some(&canon_top) {
            return cur.to_path_buf();
        }
    }
    raw_top.to_path_buf()
}

fn toplevel_for(root: &Path) -> Option<PathBuf> {
    let out = git_read(root, &["rev-parse", "--show-toplevel"]);
    if !out.ok {
        return None;
    }
    let raw = out.stdout.trim();
    if raw.is_empty() {
        return None;
    }
    Some(rebase_toplevel(root, Path::new(raw)))
}

fn path_to_slash(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

/// Canonicalize a path even when its leaf (or nested leaves) does not exist on disk
/// (for deleted files or renamed sources).
fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(c) = fs::canonicalize(path) {
        return Some(c);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        let name = cur.file_name()?;
        tail.push(name.to_os_string());
        cur = cur.parent()?;
        if let Ok(mut base) = fs::canonicalize(cur) {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return Some(base);
        }
    }
}

/// Convert `path` (absolute or relative to `root`) into a `/`-separated path relative to `toplevel`.
fn repo_rel(root: &Path, toplevel: &Path, path: &Path) -> Option<String> {
    let abs = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
    if let Ok(rel) = abs.strip_prefix(toplevel) {
        if let Some(s) = path_to_slash(rel) {
            return Some(s);
        }
    }
    let canon_top = fs::canonicalize(toplevel).ok()?;
    let canon_abs = canonicalize_best_effort(&abs)?;
    let rel = canon_abs.strip_prefix(&canon_top).ok()?;
    path_to_slash(rel)
}

fn has_commits(cwd: &Path) -> bool {
    git_read(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok
}

fn path_in_head(cwd: &Path, rel: &str) -> bool {
    git_read(cwd, &["cat-file", "-e", &format!("HEAD:./{rel}")]).ok
}

fn current_branch_name(cwd: &Path) -> Option<String> {
    let sym = git_read(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    if sym.ok {
        let name = sym.stdout.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

// ── porcelain parsing ──

#[derive(Debug, Clone)]
struct PorcelainEntry {
    xy: [u8; 2],
    rel: String,
    source: Option<String>,
}

fn parse_porcelain_entries(stdout: &str) -> Vec<PorcelainEntry> {
    let mut out = Vec::new();
    let parts: Vec<&str> = stdout.split('\0').collect();
    let mut i = 0;
    while i < parts.len() {
        let entry = parts[i];
        i += 1;
        if entry.len() < 4 {
            continue;
        }
        let b = entry.as_bytes();
        let xy = [b[0], b[1]];
        let rel = entry[3..].to_string();
        let source = if xy[0] == b'R' || xy[0] == b'C' {
            let src = parts.get(i).copied().filter(|s| !s.is_empty()).map(str::to_string);
            i += 1;
            src
        } else {
            None
        };
        out.push(PorcelainEntry { xy, rel, source });
    }
    out
}

fn porcelain_entries(cwd: &Path) -> Vec<PorcelainEntry> {
    let out = git_read(cwd, &["status", "--porcelain", "-z", "-uall"]);
    if out.ok { parse_porcelain_entries(&out.stdout) } else { Vec::new() }
}

fn is_conflict_xy(xy: [u8; 2]) -> bool {
    matches!(xy, [b'D', b'D'] | [b'A', b'U'] | [b'U', b'D'] | [b'U', b'A'] | [b'D', b'U'] | [b'A', b'A'] | [b'U', b'U'])
}

fn status_from_code(code: u8) -> Option<FileStatus> {
    match code {
        b'?' => Some(FileStatus::Untracked),
        b'A' => Some(FileStatus::Added),
        b'D' => Some(FileStatus::Deleted),
        b'M' | b'R' | b'C' | b'T' | b'U' => Some(FileStatus::Modified),
        _ => None,
    }
}

fn status_rank(st: FileStatus) -> u8 {
    match st {
        FileStatus::Modified => 1,
        FileStatus::Deleted => 2,
        FileStatus::Added => 3,
        FileStatus::Untracked => 4,
    }
}

fn merge_status(map: &mut HashMap<PathBuf, FileStatus>, path: PathBuf, st: FileStatus) {
    map.entry(path)
        .and_modify(|cur| {
            if status_rank(st) > status_rank(*cur) {
                *cur = st;
            }
        })
        .or_insert(st);
}

fn detect_merging(cwd: &Path) -> bool {
    let out = git_read(cwd, &["rev-parse", "--git-dir"]);
    if !out.ok {
        return false;
    }
    let raw = out.stdout.trim();
    if raw.is_empty() {
        return false;
    }
    let git_dir = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { cwd.join(raw) };
    ["MERGE_HEAD", "REBASE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD", "REVERT_HEAD"]
        .iter()
        .any(|marker| git_dir.join(marker).exists())
}

fn upstream_for(cwd: &Path, has_branch: bool) -> Option<Upstream> {
    if !has_branch {
        return None;
    }
    let u = git_read(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]);
    if !u.ok {
        return Some(Upstream { name: None, ahead: 0, behind: 0 });
    }
    let name = u.stdout.trim();
    if name.is_empty() {
        return Some(Upstream { name: None, ahead: 0, behind: 0 });
    }
    let counts = git_read(cwd, &["rev-list", "--left-right", "--count", "@{u}...HEAD"]);
    let (behind, ahead) = if counts.ok {
        let mut nums = counts.stdout.split_whitespace().filter_map(|s| s.parse::<usize>().ok());
        (nums.next().unwrap_or(0), nums.next().unwrap_or(0))
    } else {
        (0, 0)
    };
    Some(Upstream { name: Some(name.to_string()), ahead, behind })
}

fn ignored_paths(toplevel: &Path) -> HashSet<PathBuf> {
    let out = git_read(
        toplevel,
        &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"],
    );
    let mut set = HashSet::new();
    if !out.ok {
        return set;
    }
    for rel in out.stdout.split('\0') {
        if rel.is_empty() {
            continue;
        }
        let clean = rel.strip_suffix('/').unwrap_or(rel);
        set.insert(toplevel.join(clean));
    }
    set
}

// ── public API ──

/// Branch, upstream ahead/behind, status marks, ignored set, change list.
/// `in_repo: false` (and everything empty) outside a repository.
pub fn repo_state(root: &Path) -> GitRepoState {
    let Some(toplevel) = toplevel_for(root) else {
        return GitRepoState::default();
    };

    let branch = current_branch_name(&toplevel);
    let upstream = upstream_for(&toplevel, branch.is_some());
    let mut merging = detect_merging(&toplevel);

    let mut status: HashMap<PathBuf, FileStatus> = HashMap::new();
    let mut changes: Vec<FileChange> = Vec::new();

    for entry in porcelain_entries(&toplevel) {
        let path = toplevel.join(&entry.rel);
        if is_conflict_xy(entry.xy) {
            merging = true;
            merge_status(&mut status, path.clone(), FileStatus::Modified);
            changes.push(FileChange {
                path,
                rel: entry.rel,
                status: FileStatus::Modified,
                area: ChangeArea::Conflicted,
                old_rel: None,
            });
            continue;
        }
        if entry.xy == *b"??" {
            merge_status(&mut status, path.clone(), FileStatus::Untracked);
            changes.push(FileChange {
                path,
                rel: entry.rel,
                status: FileStatus::Untracked,
                area: ChangeArea::Untracked,
                old_rel: None,
            });
            continue;
        }
        if let Some(st) = status_from_code(entry.xy[0]) {
            merge_status(&mut status, path.clone(), st);
            changes.push(FileChange {
                path: path.clone(),
                rel: entry.rel.clone(),
                status: st,
                area: ChangeArea::Staged,
                old_rel: entry.source.clone(),
            });
        }
        if let Some(st) = status_from_code(entry.xy[1]) {
            merge_status(&mut status, path.clone(), st);
            changes.push(FileChange {
                path,
                rel: entry.rel,
                status: st,
                area: ChangeArea::Unstaged,
                old_rel: None,
            });
        }
    }

    changes.sort_by(|a, b| a.rel.cmp(&b.rel));
    let ignored = ignored_paths(&toplevel);

    GitRepoState {
        in_repo: true,
        toplevel: Some(toplevel),
        repo_name: None,
        branch,
        upstream,
        status,
        ignored,
        changes,
        merging,
    }
}

/// Normalize blob text to LF-only without UTF-8 BOM.
fn normalize_text(raw: &str) -> String {
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if without_bom.contains('\r') {
        without_bom.replace("\r\n", "\n")
    } else {
        without_bom.to_string()
    }
}

/// HEAD's version of `path` (None for untracked/new).
pub fn head_text(root: &Path, path: &Path) -> Option<String> {
    let toplevel = toplevel_for(root)?;
    let rel = repo_rel(root, &toplevel, path)?;
    let spec = format!("HEAD:{rel}");
    let out = git_read(&toplevel, &["cat-file", "blob", &spec]);
    if !out.ok {
        return None;
    }
    let check_len = out.stdout_bytes.len().min(8192);
    if out.stdout_bytes[..check_len].contains(&0) {
        return None;
    }
    let text = String::from_utf8(out.stdout_bytes).ok()?;
    Some(normalize_text(&text))
}

fn split_lines_lf(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// Line marks for `path` comparing `current_text` (the live buffer) against HEAD.
pub fn line_marks(root: &Path, path: &Path, current_text: &str) -> Vec<GitLineMark> {
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let Some(rel) = repo_rel(root, &toplevel, path) else {
        return Vec::new();
    };

    // Compare like with like: the buffer of a compact `.json` file is pretty-printed.
    let head = head_text(root, path).map(|t| crate::core::fs::expand_json(path, t).0);
    let new_lines = split_lines_lf(current_text);

    let Some(old_text) = head else {
        // Not in HEAD: if staged/tracked in the index, every line is Added; if untracked, none.
        let tracked = git_read(&toplevel, &["ls-files", "--error-unmatch", "--", &literal(&rel)]).ok;
        if tracked {
            return (0..new_lines.len())
                .map(|line| GitLineMark { line, kind: LineChangeKind::Added })
                .collect();
        }
        return Vec::new();
    };

    let old_lines = split_lines_lf(&old_text);
    let diff = TextDiff::configure().algorithm(Algorithm::Myers).diff_slices(&old_lines, &new_lines);

    let mut marks = Vec::new();
    for op in diff.ops() {
        match *op {
            DiffOp::Equal { .. } => {}
            DiffOp::Insert { new_index, new_len, .. } => {
                for i in 0..new_len {
                    marks.push(GitLineMark { line: new_index + i, kind: LineChangeKind::Added });
                }
            }
            DiffOp::Replace { old_len, new_index, new_len, .. } => {
                for i in 0..new_len {
                    let kind =
                        if i < old_len { LineChangeKind::Modified } else { LineChangeKind::Added };
                    marks.push(GitLineMark { line: new_index + i, kind });
                }
            }
            DiffOp::Delete { new_index, .. } => {
                let line = if new_lines.is_empty() {
                    0
                } else {
                    new_index.min(new_lines.len() - 1)
                };
                marks.push(GitLineMark { line, kind: LineChangeKind::DeletedAbove });
            }
        }
    }
    marks
}

// ── change_rows (ported from changeTree.ts) ──

fn area_slug(area: ChangeArea) -> &'static str {
    match area {
        ChangeArea::Conflicted => "conflicts",
        ChangeArea::Staged => "staged",
        ChangeArea::Unstaged => "unstaged",
        ChangeArea::Untracked => "untracked",
    }
}

fn is_section_collapsed(area: ChangeArea, collapsed: &HashSet<String>) -> bool {
    collapsed.contains(area.title())
        || collapsed.contains(area_slug(area))
        || collapsed.contains(&format!("{}:", area.title()))
        || collapsed.contains(&format!("{}:", area_slug(area)))
}

fn is_dir_collapsed(area: ChangeArea, dir: &str, collapsed: &HashSet<String>) -> bool {
    collapsed.contains(&format!("{}:{dir}", area.title()))
        || collapsed.contains(&format!("{}:{dir}", area_slug(area)))
}

fn ancestor_dirs(rel: &str) -> Vec<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return Vec::new();
    }
    (0..parts.len() - 1).map(|i| parts[..=i].join("/")).collect()
}

/// Compact chains of single-child directories (e.g. `src/core` when `src` has only `core/`).
fn foldable_dir(changes: &[&FileChange], dir: &str) -> String {
    let mut at = dir.to_string();
    loop {
        let prefix = format!("{at}/");
        let mut next_segments: HashSet<&str> = HashSet::new();
        let mut direct_file = false;
        for c in changes {
            if let Some(rest) = c.rel.strip_prefix(&prefix) {
                if let Some((seg, _)) = rest.split_once('/') {
                    next_segments.insert(seg);
                } else {
                    direct_file = true;
                    break;
                }
            }
        }
        if direct_file || next_segments.len() != 1 {
            return at;
        }
        let only = next_segments.into_iter().next().unwrap();
        at.push('/');
        at.push_str(only);
    }
}

/// Panel rows: sections Conflicts/Staged/Changes/Untracked (empty ones omitted), files
/// grouped into collapsible dirs in `Tree` view, flat `rel` labels in `List` view.
/// `collapsed` holds section titles and `"<area>:<dir>"` keys.
pub fn change_rows(
    changes: &[FileChange],
    view: GitPanelView,
    collapsed: &HashSet<String>,
) -> Vec<ChangeRow> {
    const AREAS: [ChangeArea; 4] = [
        ChangeArea::Conflicted,
        ChangeArea::Staged,
        ChangeArea::Unstaged,
        ChangeArea::Untracked,
    ];

    let mut rows = Vec::new();

    for area in AREAS {
        let mut mine: Vec<&FileChange> = changes.iter().filter(|c| c.area == area).collect();
        if mine.is_empty() {
            continue;
        }
        mine.sort_by(|a, b| a.rel.cmp(&b.rel));

        let shut = is_section_collapsed(area, collapsed);
        rows.push(ChangeRow::Section { area, count: mine.len(), collapsed: shut });
        if shut {
            continue;
        }

        if view == GitPanelView::List {
            for change in mine {
                rows.push(ChangeRow::File {
                    change: change.clone(),
                    label: change.rel.clone(),
                    depth: 1,
                });
            }
            continue;
        }

        // Tree view with single-child folder compaction.
        let mut emitted: HashMap<String, (usize, bool)> = HashMap::new();
        for change in &mine {
            let dirs = ancestor_dirs(&change.rel);
            let mut hidden = false;
            let mut depth = 1usize;

            for dir in &dirs {
                if let Some(&(seen_depth, seen_collapsed)) = emitted.get(dir) {
                    depth = seen_depth + 1;
                    if seen_collapsed {
                        hidden = true;
                        break;
                    }
                    continue;
                }

                let folded = foldable_dir(&mine, dir);
                let dir_shut = is_dir_collapsed(area, dir, collapsed)
                    || is_dir_collapsed(area, &folded, collapsed);
                let label_start = dir.rfind('/').map_or(0, |idx| idx + 1);
                let label = folded[label_start..].to_string();

                rows.push(ChangeRow::Dir {
                    area,
                    path: folded.clone(),
                    label,
                    depth,
                    collapsed: dir_shut,
                });

                emitted.insert(dir.clone(), (depth, dir_shut));
                if folded != *dir {
                    for intermediate in ancestor_dirs(&format!("{folded}/x")) {
                        if intermediate.len() > dir.len() {
                            emitted.insert(intermediate, (depth, dir_shut));
                        }
                    }
                }

                if dir_shut {
                    hidden = true;
                    break;
                }
                depth += 1;
            }

            if hidden {
                continue;
            }
            let file_label =
                change.rel.rsplit_once('/').map_or(change.rel.as_str(), |(_, f)| f).to_string();
            rows.push(ChangeRow::File { change: (*change).clone(), label: file_label, depth });
        }
    }

    rows
}

// ── diffs ──

fn untracked_diff_file(change: &FileChange) -> DiffFile {
    match fs::read(&change.path) {
        Ok(bytes) => {
            let check_len = bytes.len().min(8192);
            if bytes[..check_len].contains(&0) {
                return DiffFile {
                    path: change.path.clone(),
                    rel: change.rel.clone(),
                    old_rel: None,
                    status: FileStatus::Untracked,
                    area: Some(ChangeArea::Untracked),
                    binary: true,
                    hunks: Vec::new(),
                    added: 0,
                    removed: 0,
                    folded: false,
                    viewed: None,
                };
            }
            match String::from_utf8(bytes) {
                Ok(raw) => {
                    let text = normalize_text(&raw);
                    let mut file =
                        diff_texts(&change.path, &change.rel, FileStatus::Untracked, "", &text);
                    file.area = Some(ChangeArea::Untracked);
                    file
                }
                Err(_) => DiffFile {
                    path: change.path.clone(),
                    rel: change.rel.clone(),
                    old_rel: None,
                    status: FileStatus::Untracked,
                    area: Some(ChangeArea::Untracked),
                    binary: true,
                    hunks: Vec::new(),
                    added: 0,
                    removed: 0,
                    folded: false,
                    viewed: None,
                },
            }
        }
        Err(_) => DiffFile {
            path: change.path.clone(),
            rel: change.rel.clone(),
            old_rel: None,
            status: FileStatus::Untracked,
            area: Some(ChangeArea::Untracked),
            binary: false,
            hunks: Vec::new(),
            added: 0,
            removed: 0,
            folded: false,
            viewed: None,
        },
    }
}

/// Working tree + index vs HEAD as a diff page (`Uncommitted changes`); `paths` limits it.
pub fn working_diff(root: &Path, paths: Option<&[PathBuf]>) -> DiffDoc {
    let Some(toplevel) = toplevel_for(root) else {
        return DiffDoc {
            kind: PageKind::AllChanges,
            title: "Uncommitted changes".into(),
            subtitle: None,
            files: Vec::new(),
            empty: "Not a git repository.".into(),
        };
    };

    if matches!(paths, Some([])) {
        return DiffDoc {
            kind: PageKind::AllChanges,
            title: "Uncommitted changes".into(),
            subtitle: None,
            files: Vec::new(),
            empty: "No file changes.".into(),
        };
    }

    let filter_rels: Option<HashSet<String>> = paths.map(|ps| {
        ps.iter().filter_map(|p| repo_rel(root, &toplevel, p)).collect::<HashSet<String>>()
    });

    let state = repo_state(root);
    let area_by_rel: HashMap<&str, ChangeArea> =
        state.changes.iter().map(|c| (c.rel.as_str(), c.area)).collect();

    let base_ref = if has_commits(&toplevel) { "HEAD" } else { EMPTY_TREE };
    let mut args: Vec<String> = vec![
        "diff".into(),
        "--no-color".into(),
        "--find-renames".into(),
        "--unified=3".into(),
        base_ref.into(),
    ];
    if let Some(ref rels) = filter_rels {
        args.push("--".into());
        let mut sorted: Vec<&String> = rels.iter().collect();
        sorted.sort();
        for rel in sorted {
            args.push(literal(rel));
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git_read(&toplevel, &arg_refs);
    let mut files = if out.ok { parse_unified(&toplevel, &out.stdout) } else { Vec::new() };

    let mut seen_rels: HashSet<String> = files.iter().map(|f| f.rel.clone()).collect();
    for file in &mut files {
        if let Some(&area) = area_by_rel.get(file.rel.as_str()) {
            file.area = Some(area);
        }
    }

    // Include untracked files (git diff HEAD does not list them).
    for change in &state.changes {
        if change.area != ChangeArea::Untracked {
            continue;
        }
        if let Some(ref rels) = filter_rels {
            if !rels.contains(&change.rel) {
                continue;
            }
        }
        if seen_rels.insert(change.rel.clone()) {
            files.push(untracked_diff_file(change));
        }
    }

    files.sort_by(|a, b| a.rel.cmp(&b.rel));

    DiffDoc {
        kind: PageKind::AllChanges,
        title: "Uncommitted changes".into(),
        subtitle: None,
        files,
        empty: "No file changes.".into(),
    }
}

/// One commit vs its first parent (root commit vs the empty tree).
pub fn commit_diff(root: &Path, oid: &str) -> DiffDoc {
    let Some(toplevel) = toplevel_for(root) else {
        return DiffDoc {
            kind: PageKind::Commit,
            title: format!("Commit {oid}"),
            subtitle: None,
            files: Vec::new(),
            empty: "Not a git repository.".into(),
        };
    };

    let fmt = format!("--format=%H{FIELD_SEP}%h{FIELD_SEP}%s{FIELD_SEP}%an{FIELD_SEP}%ad{FIELD_SEP}%P");
    let meta = git_read(&toplevel, &["log", "-1", "--date=short", &fmt, oid]);
    if !meta.ok {
        return DiffDoc {
            kind: PageKind::Commit,
            title: format!("Commit {oid}"),
            subtitle: None,
            files: Vec::new(),
            empty: format!("Commit \"{oid}\" does not exist."),
        };
    }

    let line = meta.stdout.trim_end_matches(['\r', '\n']);
    let fields: Vec<&str> = line.split(FIELD_SEP).collect();
    if fields.len() < 6 {
        return DiffDoc {
            kind: PageKind::Commit,
            title: format!("Commit {oid}"),
            subtitle: None,
            files: Vec::new(),
            empty: format!("Commit \"{oid}\" does not exist."),
        };
    }
    let full_oid = fields[0];
    let short = fields[1];
    let subject = fields[2];
    let author = fields[3];
    let date = fields[4];
    let parent = fields[5].split_whitespace().next().unwrap_or(EMPTY_TREE);

    let diff_out = git_read(
        &toplevel,
        &["diff", "--no-color", "--find-renames", "--unified=3", parent, full_oid],
    );
    let files = if diff_out.ok { parse_unified(&toplevel, &diff_out.stdout) } else { Vec::new() };

    let title = if subject.is_empty() { short.to_string() } else { format!("{short} {subject}") };
    let subtitle = if author.is_empty() && date.is_empty() {
        None
    } else {
        Some(format!("{author} · {date}"))
    };

    DiffDoc {
        kind: PageKind::Commit,
        title,
        subtitle,
        files,
        empty: "No file changes.".into(),
    }
}

/// `base...HEAD` (merge-base) comparison, resolved to OIDs before diffing.
pub fn compare_diff(root: &Path, base: &str) -> DiffDoc {
    let title = format!("Changes against {base}");
    let Some(toplevel) = toplevel_for(root) else {
        return DiffDoc {
            kind: PageKind::Compare,
            title,
            subtitle: None,
            files: Vec::new(),
            empty: "Not a git repository.".into(),
        };
    };

    let base_rev = git_read(&toplevel, &["rev-parse", "--verify", &format!("{base}^{{commit}}")]);
    if !base_rev.ok {
        return DiffDoc {
            kind: PageKind::Compare,
            title,
            subtitle: None,
            files: Vec::new(),
            empty: format!("Base branch \"{base}\" does not exist."),
        };
    }
    let head_rev = git_read(&toplevel, &["rev-parse", "--verify", "HEAD^{commit}"]);
    if !head_rev.ok {
        return DiffDoc {
            kind: PageKind::Compare,
            title,
            subtitle: None,
            files: Vec::new(),
            empty: "Current branch has no commits yet.".into(),
        };
    }

    let base_oid = base_rev.stdout.trim();
    let head_oid = head_rev.stdout.trim();

    let mb = git_read(&toplevel, &["merge-base", base_oid, head_oid]);
    if !mb.ok {
        return DiffDoc {
            kind: PageKind::Compare,
            title,
            subtitle: None,
            files: Vec::new(),
            empty: "The branches have no common ancestor.".into(),
        };
    }
    let merge_base = mb.stdout.trim();

    let diff_out = git_read(
        &toplevel,
        &["diff", "--no-color", "--find-renames", "--unified=3", merge_base, head_oid],
    );
    let files = if diff_out.ok { parse_unified(&toplevel, &diff_out.stdout) } else { Vec::new() };

    let counts = git_read(
        &toplevel,
        &["rev-list", "--left-right", "--count", &format!("{base_oid}...{head_oid}")],
    );
    let subtitle = if counts.ok {
        let mut nums = counts.stdout.split_whitespace().filter_map(|s| s.parse::<usize>().ok());
        let behind = nums.next().unwrap_or(0);
        let ahead = nums.next().unwrap_or(0);
        let head_label = current_branch_name(&toplevel).unwrap_or_else(|| "HEAD".into());
        Some(format!("{head_label} vs {base} · {ahead} ahead, {behind} behind"))
    } else {
        None
    };

    DiffDoc { kind: PageKind::Compare, title, subtitle, files, empty: "No file changes.".into() }
}

// ── staging, discarding, committing ──

fn to_rel_specs(root: &Path, toplevel: &Path, paths: &[PathBuf]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut rels = Vec::new();
    for p in paths {
        if let Some(rel) = repo_rel(root, toplevel, p) {
            if seen.insert(rel.clone()) {
                rels.push(rel);
            }
        }
    }
    rels
}

pub fn stage(root: &Path, paths: &[PathBuf]) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let rels = to_rel_specs(root, &toplevel, paths);
    if rels.is_empty() {
        return Ok("Nothing to stage".into());
    }
    let specs: Vec<String> = rels.iter().map(|r| literal(r)).collect();
    let mut args = vec!["add", "-A", "--"];
    args.extend(specs.iter().map(String::as_str));
    git_mutate(&toplevel, &args)?;
    Ok(format!("Staged {}", plural(rels.len(), "file")))
}

fn rename_sources_for(toplevel: &Path, rels: &[String]) -> Vec<String> {
    let mut sources = Vec::new();
    for entry in porcelain_entries(toplevel) {
        if let Some(src) = entry.source {
            if (entry.xy[0] == b'R' || entry.xy[0] == b'C')
                && rels
                    .iter()
                    .any(|p| entry.rel == *p || entry.rel.starts_with(&format!("{p}/")))
            {
                sources.push(src);
            }
        }
    }
    sources
}

pub fn unstage(root: &Path, paths: &[PathBuf]) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let rels = to_rel_specs(root, &toplevel, paths);
    if rels.is_empty() {
        return Ok("Nothing to unstage".into());
    }
    let mut all = rels.clone();
    for src in rename_sources_for(&toplevel, &rels) {
        if !all.contains(&src) {
            all.push(src);
        }
    }
    let specs: Vec<String> = all.iter().map(|r| literal(r)).collect();
    if has_commits(&toplevel) {
        let mut args = vec!["restore", "--staged", "--"];
        args.extend(specs.iter().map(String::as_str));
        git_mutate(&toplevel, &args)?;
    } else {
        let mut args = vec!["rm", "-q", "--cached", "-r", "--"];
        args.extend(specs.iter().map(String::as_str));
        git_mutate(&toplevel, &args)?;
    }
    Ok(format!("Unstaged {}", plural(rels.len(), "file")))
}

/// Restore tracked files from the index/HEAD; delete untracked ones.
pub fn discard(root: &Path, changes: &[FileChange]) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    if changes.is_empty() {
        return Ok("Nothing to discard".into());
    }

    let entries = porcelain_entries(&toplevel);
    let mut seen = HashSet::new();
    let mut count = 0usize;

    for change in changes {
        let rel = if !change.rel.is_empty() {
            change.rel.clone()
        } else if let Some(r) = repo_rel(root, &toplevel, &change.path) {
            r
        } else {
            continue;
        };
        if !seen.insert(rel.clone()) {
            continue;
        }
        count += 1;

        let current = entries.iter().find(|e| e.rel == rel);
        let source = change.old_rel.clone().or_else(|| current.and_then(|e| e.source.clone()));
        let is_rename = current.is_some_and(|e| e.xy[0] == b'R') && source.is_some();

        if is_rename {
            let src = source.unwrap();
            let src_lit = literal(&src);
            let rel_lit = literal(&rel);
            git_mutate(&toplevel, &["reset", "-q", "--", &src_lit, &rel_lit])?;
            git_mutate(&toplevel, &["checkout", "-q", "HEAD", "--", &src_lit])?;
            let _ = git_mutate(&toplevel, &["clean", "-q", "-f", "--", &rel_lit]);
            continue;
        }

        let is_untracked = current.is_some_and(|e| e.xy == *b"??")
            || (current.is_none()
                && (change.area == ChangeArea::Untracked
                    || change.status == FileStatus::Untracked));

        if is_untracked {
            let rel_lit = literal(&rel);
            let cleaned = git_mutate(&toplevel, &["clean", "-q", "-f", "-d", "--", &rel_lit]);
            if cleaned.is_err() || toplevel.join(&rel).exists() {
                let target = toplevel.join(&rel);
                if target.is_dir() {
                    fs::remove_dir_all(&target).map_err(|e| e.to_string())?;
                } else if target.exists() {
                    fs::remove_file(&target).map_err(|e| e.to_string())?;
                }
            }
            continue;
        }

        let rel_lit = literal(&rel);
        if path_in_head(&toplevel, &rel) {
            git_mutate(&toplevel, &["checkout", "-q", "HEAD", "--", &rel_lit])?;
        } else {
            // Newly staged file not in HEAD: remove from index and working tree.
            let _ = git_mutate(&toplevel, &["rm", "-q", "--cached", "-f", "--", &rel_lit]);
            let cleaned = git_mutate(&toplevel, &["clean", "-q", "-f", "-d", "--", &rel_lit]);
            if cleaned.is_err() {
                let target = toplevel.join(&rel);
                if target.exists() {
                    fs::remove_file(&target).map_err(|e| e.to_string())?;
                }
            }
        }
    }

    Ok(format!("Discarded {}", plural(count, "file")))
}

/// Commit the index (`paths` None) or exactly `paths` (staging them first); `amend`
/// rewrites HEAD. Ok(message like `Committed 3 files`).
pub fn commit(root: &Path, message: &str, paths: Option<&[PathBuf]>, amend: bool) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let msg = message.trim();
    if msg.is_empty() {
        return Err("Enter a commit message first".into());
    }

    let specs: Vec<String> = match paths {
        Some(ps) if !ps.is_empty() => {
            let rels = to_rel_specs(root, &toplevel, ps);
            if rels.is_empty() {
                return Err("Nothing to commit".into());
            }
            let lits: Vec<String> = rels.iter().map(|r| literal(r)).collect();
            let mut add_args = vec!["add", "-A", "--"];
            add_args.extend(lits.iter().map(String::as_str));
            git_mutate(&toplevel, &add_args)?;
            lits
        }
        _ => Vec::new(),
    };

    let mut args = vec!["commit"];
    if amend {
        args.push("--amend");
    }
    args.push("-m");
    args.push(msg);
    if !specs.is_empty() {
        args.push("--");
        args.extend(specs.iter().map(String::as_str));
    }
    git_mutate(&toplevel, &args)?;

    if amend {
        return Ok("Amended commit".into());
    }

    let changed = git_read(&toplevel, &["diff-tree", "--no-commit-id", "--name-only", "-r", "--root", "HEAD"]);
    let n = if changed.ok {
        changed.stdout.lines().filter(|l| !l.is_empty()).count()
    } else {
        0
    };
    if n > 0 {
        Ok(format!("Committed {}", plural(n, "file")))
    } else {
        Ok("Committed".into())
    }
}

/// `git reset --soft HEAD~1`.
pub fn undo_commit(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    git_mutate(&toplevel, &["reset", "--soft", "HEAD~1"])?;
    Ok("Undid last commit".into())
}

// ── remotes: push, pull, fetch, sync ──

/// Push; sets upstream (`-u origin <branch>`) when there is none.
pub fn push(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let branch = current_branch_name(&toplevel)
        .ok_or_else(|| "Detached HEAD — check out a branch to push".to_string())?;
    let has_upstream = upstream_for(&toplevel, true).and_then(|u| u.name).is_some();
    let detail = if has_upstream {
        git_mutate(&toplevel, &["push"])?
    } else {
        git_mutate(&toplevel, &["push", "--set-upstream", "origin", &branch])?
    };
    Ok(if detail.is_empty() { format!("Pushed {branch}") } else { detail })
}

/// `git pull --ff-only`.
pub fn pull(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let detail = git_mutate(&toplevel, &["pull", "--ff-only"])?;
    Ok(if detail.is_empty() { "Pulled".into() } else { detail })
}

pub fn fetch(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let detail = git_mutate(&toplevel, &["fetch"])?;
    Ok(if detail.is_empty() { "Fetched".into() } else { detail })
}

/// Pull (ff-only) then push.
pub fn sync(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let has_branch = current_branch_name(&toplevel).is_some();
    let has_upstream = upstream_for(&toplevel, has_branch).and_then(|u| u.name).is_some();
    if has_upstream {
        pull(&toplevel)?;
    }
    push(&toplevel)?;
    Ok("Synced".into())
}

// ── branches ──

/// Local then remote branches, current first.
pub fn branches(root: &Path) -> Vec<BranchInfo> {
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let out = git_read(
        &toplevel,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)\t%(refname:short)\t%(HEAD)\t%(upstream:short)",
            "refs/heads",
            "refs/remotes",
        ],
    );
    if !out.ok {
        return Vec::new();
    }

    let mut list = Vec::new();
    for line in out.stdout.lines() {
        let mut parts = line.split('\t');
        let Some(refname) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let head = parts.next().unwrap_or("");
        let upstream = parts.next().unwrap_or("");
        if refname.is_empty() || name.is_empty() || name.ends_with("/HEAD") {
            continue;
        }
        list.push(BranchInfo {
            name: name.to_string(),
            current: head == "*",
            remote: refname.starts_with("refs/remotes/"),
            upstream: if upstream.is_empty() { None } else { Some(upstream.to_string()) },
        });
    }

    // Current first, then local, then remote (stable sort preserves -committerdate within each).
    list.sort_by_key(|b| (!b.current, b.remote));
    list
}

fn ref_exists(cwd: &Path, full_ref: &str) -> bool {
    git_read(cwd, &["rev-parse", "--verify", "--quiet", full_ref]).ok
}

/// Switch; a remote branch creates a tracking local branch.
pub fn switch_branch(root: &Path, name: &str) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    if ref_exists(&toplevel, &format!("refs/heads/{name}")) {
        git_mutate(&toplevel, &["checkout", name])?;
        return Ok(format!("Switched to {name}"));
    }
    if ref_exists(&toplevel, &format!("refs/remotes/{name}")) {
        let local = name.split_once('/').map_or(name, |(_, rest)| rest);
        if ref_exists(&toplevel, &format!("refs/heads/{local}")) {
            git_mutate(&toplevel, &["checkout", local])?;
        } else {
            git_mutate(&toplevel, &["checkout", "-b", local, "--track", name])?;
        }
        return Ok(format!("Switched to {local}"));
    }
    git_mutate(&toplevel, &["checkout", name])?;
    Ok(format!("Switched to {name}"))
}

pub fn create_branch(root: &Path, name: &str, from: Option<&str>) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    match from.filter(|s| !s.is_empty()) {
        Some(base) => git_mutate(&toplevel, &["checkout", "-b", name, base])?,
        None => git_mutate(&toplevel, &["checkout", "-b", name])?,
    };
    Ok(format!("Created branch {name}"))
}

pub fn rename_branch(root: &Path, from: &str, to: &str) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    git_mutate(&toplevel, &["branch", "-m", from, to])?;
    Ok(format!("Renamed {from} to {to}"))
}

pub fn delete_branch(root: &Path, name: &str, force: bool) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    git_mutate(&toplevel, &["branch", if force { "-D" } else { "-d" }, name])?;
    Ok(format!("Deleted branch {name}"))
}

pub fn merge_branch(root: &Path, name: &str) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let detail = git_mutate(&toplevel, &["merge", "--no-edit", name])?;
    Ok(if detail.is_empty() { format!("Merged {name}") } else { detail })
}

// ── history & graph ──

fn graph_glyphs(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '*' => '●',
            '|' => '│',
            '/' => '╱',
            '\\' => '╲',
            '-' | '_' => '─',
            other => other,
        })
        .collect()
}

/// `git log --graph`-style rows with lane glyphs, newest first, at most `limit`.
pub fn commit_graph(root: &Path, limit: usize) -> Vec<CommitRow> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let limit_s = limit.to_string();
    let fmt = format!(
        "--format={FIELD_SEP}%H{FIELD_SEP}%h{FIELD_SEP}%s{FIELD_SEP}%D{FIELD_SEP}%an{FIELD_SEP}%ad"
    );
    let out = git_read(
        &toplevel,
        &[
            "log",
            "--graph",
            "--all",
            "--topo-order",
            "--decorate=short",
            "--date=relative",
            "-n",
            &limit_s,
            &fmt,
        ],
    );
    if !out.ok {
        return Vec::new();
    }

    let mut rows = Vec::new();
    for line in out.stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(at) = line.find(FIELD_SEP) {
            let raw_graph = &line[..at];
            let lane = raw_graph.chars().position(|c| c == '*').map_or(0, |col| col / 2);
            let mut fields = line[at + FIELD_SEP.len_utf8()..].split(FIELD_SEP);
            let oid = fields.next().unwrap_or("").to_string();
            let short = fields.next().unwrap_or("").to_string();
            let subject = fields.next().unwrap_or("").to_string();
            let refs_raw = fields.next().unwrap_or("");
            let author = fields.next().unwrap_or("").to_string();
            let date = fields.next().unwrap_or("").to_string();
            let refs = if refs_raw.is_empty() {
                Vec::new()
            } else {
                refs_raw.split(", ").filter(|s| !s.is_empty()).map(str::to_string).collect()
            };
            rows.push(CommitRow {
                oid,
                short,
                subject,
                author,
                date,
                refs,
                graph: graph_glyphs(raw_graph),
                lane,
            });
        } else {
            rows.push(CommitRow {
                oid: String::new(),
                short: String::new(),
                subject: String::new(),
                author: String::new(),
                date: String::new(),
                refs: Vec::new(),
                graph: graph_glyphs(line),
                lane: 0,
            });
        }
    }
    rows
}

/// Commits touching `path`: (oid, subject).
pub fn file_history(root: &Path, path: &Path, limit: usize) -> Vec<(String, String)> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let Some(rel) = repo_rel(root, &toplevel, path) else {
        return Vec::new();
    };
    let limit_s = limit.to_string();
    let fmt = format!("--format=%H{FIELD_SEP}%s");
    let lit = literal(&rel);
    let out = git_read(&toplevel, &["log", "--follow", "-n", &limit_s, &fmt, "--", &lit]);
    if !out.ok {
        return Vec::new();
    }
    out.stdout
        .lines()
        .filter_map(|line| {
            let (oid, subj) = line.split_once(FIELD_SEP)?;
            if oid.is_empty() { None } else { Some((oid.to_string(), subj.to_string())) }
        })
        .collect()
}

// ── stash & worktrees ──

pub fn stash(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let detail = git_mutate(&toplevel, &["stash", "push", "-u"])?;
    Ok(if detail.is_empty() { "Stashed changes".into() } else { detail })
}

pub fn stash_pop(root: &Path) -> GitResult {
    let toplevel = toplevel_for(root).ok_or_else(|| "Not a git repository".to_string())?;
    let detail = git_mutate(&toplevel, &["stash", "pop"])?;
    Ok(if detail.is_empty() { "Popped stash".into() } else { detail })
}

pub fn stashes(root: &Path) -> Vec<StashEntry> {
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let fmt = format!("--format=%gd{FIELD_SEP}%gs");
    let out = git_read(&toplevel, &["stash", "list", &fmt]);
    if !out.ok {
        return Vec::new();
    }
    out.stdout
        .lines()
        .filter_map(|line| {
            let (reference, message) = line.split_once(FIELD_SEP)?;
            Some(StashEntry { reference: reference.to_string(), message: message.to_string() })
        })
        .collect()
}

pub fn worktrees(root: &Path) -> Vec<Worktree> {
    let Some(toplevel) = toplevel_for(root) else {
        return Vec::new();
    };
    let out = git_read(&toplevel, &["worktree", "list", "--porcelain"]);
    if !out.ok {
        return Vec::new();
    }

    let mut found: Vec<Worktree> = Vec::new();
    for line in out.stdout.lines() {
        if let Some(raw_path) = line.strip_prefix("worktree ") {
            let path = rebase_toplevel(root, Path::new(raw_path));
            found.push(Worktree { path, branch: None, head: String::new() });
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            if let Some(wt) = found.last_mut() {
                wt.head = head.to_string();
            }
        } else if let Some(branch) = line.strip_prefix("branch ") {
            if let Some(wt) = found.last_mut() {
                let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
                wt.branch = Some(short.to_string());
            }
        } else if line == "bare" {
            found.pop();
        }
    }
    found
}

// ── remote web URLs ──

/// Parse a git remote URL (SCP-like SSH, `ssh://`, `git://`, `http://`, `https://`)
/// into `(scheme, host_with_optional_http_port, host_only, path)`.
fn parse_remote_web_root(remote: &str) -> Option<(String, String)> {
    let clean = remote.trim().trim_end_matches('/');
    let clean = clean.strip_suffix(".git").unwrap_or(clean).trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }

    // Scheme URL: `https://...`, `http://...`, `ssh://...`, `git://...`
    if let Some((scheme, rest)) = clean.split_once("://") {
        let scheme_lc = scheme.to_ascii_lowercase();
        let (authority, path) = rest.split_once('/')?;
        let path = path.trim_matches('/');
        if authority.is_empty() || path.is_empty() {
            return None;
        }
        // Strip user[:pass]@
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        if hostport.is_empty() {
            return None;
        }
        let web_scheme = if scheme_lc == "http" { "http" } else { "https" };
        let (host, keep_port) = if let Some((h, p)) = hostport.rsplit_once(':') {
            if p.chars().all(|c| c.is_ascii_digit()) && !h.is_empty() {
                (h, matches!(scheme_lc.as_str(), "http" | "https"))
            } else {
                (hostport, false)
            }
        } else {
            (hostport, false)
        };
        let authority_out = if keep_port { hostport } else { host };
        return Some((host.to_ascii_lowercase(), format!("{web_scheme}://{authority_out}/{path}")));
    }

    // SCP-like SSH: `[user@]host:owner/repo` (colon not followed by `/`).
    if let Some((left, right)) = clean.split_once(':') {
        if !right.starts_with('/') && !left.contains('/') && !right.is_empty() {
            let host = left.rsplit_once('@').map_or(left, |(_, h)| h);
            let path = right.trim_matches('/');
            if !host.is_empty() && !path.is_empty() {
                return Some((host.to_ascii_lowercase(), format!("https://{host}/{path}")));
            }
        }
    }

    None
}

fn forge_commit_url(remote: &str, oid: &str) -> Option<String> {
    let (host, root) = parse_remote_web_root(remote)?;
    let segment = if host.contains("bitbucket") {
        "commits"
    } else if host.contains("gitlab") {
        "-/commit"
    } else {
        "commit"
    };
    Some(format!("{root}/{segment}/{oid}"))
}

/// `https://github.com/o/r/commit/<oid>` (or the remote's web equivalent), if derivable.
pub fn commit_web_url(root: &Path, oid: &str) -> Option<String> {
    let toplevel = toplevel_for(root)?;
    let out = git_read(&toplevel, &["remote", "-v"]);
    if !out.ok {
        return None;
    }
    let mut first: Option<String> = None;
    let mut origin: Option<String> = None;
    for line in out.stdout.lines() {
        let Some((name, rest)) = line.split_once('\t') else { continue };
        let Some(url) = rest.strip_suffix(" (fetch)") else { continue };
        if name == "origin" {
            origin = Some(url.to_string());
            break;
        }
        if first.is_none() {
            first = Some(url.to_string());
        }
    }
    let url = origin.or(first)?;
    forge_commit_url(&url, oid)
}

// ── GitHub pull requests via `gh` ──

struct PrUrlParts {
    host: String,
    owner: String,
    name: String,
    number: u64,
}

fn parse_pr_url(url: &str) -> Option<PrUrlParts> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let mut parts = rest.split('/');
    let host = parts.next()?.to_string();
    let owner = parts.next()?.to_string();
    let name = parts.next()?.to_string();
    let pull = parts.next()?;
    let num_s = parts.next()?;
    if pull != "pull" || host.is_empty() || owner.is_empty() || name.is_empty() {
        return None;
    }
    let number = num_s.parse::<u64>().ok()?;
    Some(PrUrlParts { host, owner, name, number })
}

fn fetch_pr_files(cwd: &Path, loc: &PrUrlParts) -> Result<Vec<PrFile>, String> {
    let mut files = Vec::new();
    let mut after: Option<String> = None;
    let number_arg = format!("number={}", loc.number);
    let owner_arg = format!("owner={}", loc.owner);
    let name_arg = format!("name={}", loc.name);
    let query_arg = format!("query={PR_FILES_QUERY}");

    for _ in 0..MAX_PR_FILE_PAGES {
        let mut args: Vec<String> = vec![
            "api".into(),
            "graphql".into(),
            "--hostname".into(),
            loc.host.clone(),
            "-f".into(),
            query_arg.clone(),
            "-f".into(),
            owner_arg.clone(),
            "-f".into(),
            name_arg.clone(),
            "-F".into(),
            number_arg.clone(),
        ];
        if let Some(ref cursor) = after {
            args.push("-f".into());
            args.push(format!("after={cursor}"));
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let stdout = run_gh(cwd, &refs)?;
        let val: serde_json::Value = serde_json::from_str(&stdout)
            .map_err(|_| "GitHub returned an unreadable file list".to_string())?;
        let Some(files_obj) = val.pointer("/data/repository/pullRequest/files") else {
            return Err("GitHub returned no file list for this pull request".into());
        };
        let Some(nodes) = files_obj.get("nodes").and_then(|n| n.as_array()) else {
            return Err("GitHub returned no file list for this pull request".into());
        };
        for node in nodes {
            if let Some(path) = node.get("path").and_then(|p| p.as_str()) {
                let viewed = node
                    .get("viewerViewedState")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s == "VIEWED");
                files.push(PrFile { rel: path.to_string(), viewed });
            }
        }
        let has_next =
            files_obj.pointer("/pageInfo/hasNextPage").and_then(|v| v.as_bool()).unwrap_or(false);
        let cursor = files_obj
            .pointer("/pageInfo/endCursor")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if has_next {
            if let Some(c) = cursor {
                after = Some(c.to_string());
                continue;
            }
        }
        break;
    }
    Ok(files)
}

/// The current branch's PR via `gh pr view --json …` (Err with gh's message otherwise).
pub fn pull_request(root: &Path) -> Result<PrInfo, String> {
    let cwd = toplevel_for(root).unwrap_or_else(|| root.to_path_buf());
    let stdout = run_gh(&cwd, &["pr", "view", "--json", PR_FIELDS])?;
    let val: serde_json::Value = serde_json::from_str(&stdout)
        .map_err(|_| "gh returned an unreadable answer".to_string())?;

    let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let loc = parse_pr_url(&url).ok_or_else(|| "gh returned an unreadable answer".to_string())?;
    let number = val.get("number").and_then(|v| v.as_u64()).unwrap_or(loc.number);
    let title = val.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let is_draft = val.get("isDraft").and_then(|v| v.as_bool()).unwrap_or(false);
    let raw_state = val.get("state").and_then(|v| v.as_str()).unwrap_or("OPEN");
    let state = if is_draft { "DRAFT".to_string() } else { raw_state.to_ascii_uppercase() };
    let base = val.get("baseRefName").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let head = val.get("headRefName").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let author = val.pointer("/author/login").and_then(|v| v.as_str()).unwrap_or("").to_string();

    let files = fetch_pr_files(&cwd, &loc).unwrap_or_default();

    Ok(PrInfo { number, title, url, state, base, head, author, files })
}

/// The PR's diff (`gh pr diff`) as a diff page with `viewed` flags filled.
pub fn pull_request_diff(root: &Path, pr: &PrInfo) -> DiffDoc {
    let cwd = toplevel_for(root).unwrap_or_else(|| root.to_path_buf());
    let title = format!("#{} {}", pr.number, pr.title);
    let who = if pr.author.is_empty() { "someone" } else { &pr.author };
    let subtitle = Some(format!("@{who} wants to merge {} into {} · {}", pr.head, pr.base, pr.state));

    let num_s = pr.number.to_string();
    match run_gh(&cwd, &["pr", "diff", &num_s]) {
        Ok(patch) => {
            let viewed_map: HashMap<&str, bool> =
                pr.files.iter().map(|f| (f.rel.as_str(), f.viewed)).collect();
            let mut files = parse_unified(&cwd, &patch);
            for file in &mut files {
                let viewed = viewed_map.get(file.rel.as_str()).copied().unwrap_or(false);
                file.viewed = Some(viewed);
            }
            DiffDoc {
                kind: PageKind::PullRequest,
                title,
                subtitle,
                files,
                empty: "No file changes.".into(),
            }
        }
        Err(detail) => DiffDoc {
            kind: PageKind::PullRequest,
            title,
            subtitle,
            files: Vec::new(),
            empty: detail,
        },
    }
}

/// Mark/unmark a PR file as viewed (GraphQL through `gh api`).
pub fn set_pr_file_viewed(root: &Path, pr: &PrInfo, rel: &str, viewed: bool) -> GitResult {
    let cwd = toplevel_for(root).unwrap_or_else(|| root.to_path_buf());
    let loc = parse_pr_url(&pr.url).ok_or_else(|| "Invalid pull request URL".to_string())?;
    let num_s = pr.number.to_string();
    let id_json = run_gh(&cwd, &["pr", "view", &num_s, "--json", "id"])?;
    let val: serde_json::Value = serde_json::from_str(&id_json)
        .map_err(|_| "gh returned an unreadable answer".to_string())?;
    let node_id = val
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Could not resolve pull request node id".to_string())?;

    let mutation_name = if viewed { "markFileAsViewed" } else { "unmarkFileAsViewed" };
    let query = format!(
        "query=mutation($id: ID!, $path: String!) {{ {mutation_name}(input: {{ pullRequestId: $id, path: $path }}) {{ clientMutationId }} }}"
    );
    let id_arg = format!("id={node_id}");
    let path_arg = format!("path={rel}");

    run_gh(
        &cwd,
        &["api", "graphql", "--hostname", &loc.host, "-f", &query, "-f", &id_arg, "-f", &path_arg],
    )?;

    Ok(format!("{}: {rel}", if viewed { "Viewed" } else { "Not viewed" }))
}

/// Open a URL in the browser (`open` / `xdg-open` / `start`).
pub fn open_url(url: &str) -> GitResult {
    if matches!(std::env::var("DQ_TUI_BROWSER").as_deref(), Ok("0" | "off")) {
        return Err("Browser opening is disabled (DQ_TUI_BROWSER)".into());
    }
    if url.trim().is_empty() {
        return Err("Empty URL".into());
    }

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/c", "start", "", url]);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    match cmd.output() {
        Ok(out) if out.status.success() => Ok(format!("Opened {url}")),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() { "Failed to open browser".into() } else { err })
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forge_commit_urls_handle_ssh_https_gitlab_bitbucket_and_ports() {
        assert_eq!(
            forge_commit_url("git@github.com:letstri/druk.git", "abc123").as_deref(),
            Some("https://github.com/letstri/druk/commit/abc123")
        );
        assert_eq!(
            forge_commit_url("https://github.com/letstri/druk/", "abc123").as_deref(),
            Some("https://github.com/letstri/druk/commit/abc123")
        );
        assert_eq!(
            forge_commit_url("ssh://git@github.com:22/letstri/druk.git", "abc123").as_deref(),
            Some("https://github.com/letstri/druk/commit/abc123")
        );
        assert_eq!(
            forge_commit_url("http://localhost:3000/org/repo.git", "abc123").as_deref(),
            Some("http://localhost:3000/org/repo/commit/abc123")
        );
        assert_eq!(
            forge_commit_url("git@gitlab.com:group/sub/repo.git", "abc123").as_deref(),
            Some("https://gitlab.com/group/sub/repo/-/commit/abc123")
        );
        assert_eq!(
            forge_commit_url("git@bitbucket.org:team/repo.git", "abc123").as_deref(),
            Some("https://bitbucket.org/team/repo/commits/abc123")
        );
        assert_eq!(forge_commit_url("/tmp/bare.git", "abc123"), None);
    }

    #[test]
    fn explain_git_maps_known_errors_and_strips_noise() {
        assert_eq!(
            explain_git("fatal: Not possible to fast-forward, aborting.\n", ""),
            "Branch and origin have both moved on — merge or rebase in a terminal"
        );
        assert_eq!(
            explain_git(" ! [rejected] main -> main (non-fast-forward)\n", ""),
            "origin has commits you don't — pull first, then push"
        );
        assert_eq!(
            explain_git("hint: something\nwarning: meh\nfatal: custom boom\n", ""),
            "custom boom"
        );
    }

    #[test]
    fn change_rows_groups_sections_compacts_dirs_and_honors_collapsed() {
        let mk = |rel: &str, status: FileStatus, area: ChangeArea| FileChange {
            path: PathBuf::from(format!("/repo/{rel}")),
            rel: rel.into(),
            status,
            area,
            old_rel: None,
        };
        let changes = vec![
            mk("src/core/git.rs", FileStatus::Modified, ChangeArea::Staged),
            mk("src/core/diff.rs", FileStatus::Modified, ChangeArea::Staged),
            mk("README.md", FileStatus::Modified, ChangeArea::Unstaged),
            mk("new.txt", FileStatus::Untracked, ChangeArea::Untracked),
        ];

        let rows = change_rows(&changes, GitPanelView::Tree, &HashSet::new());
        // Expect: Section(Staged), Dir(src/core), File(diff.rs), File(git.rs), Section(Changes), File(README.md), Section(Untracked), File(new.txt)
        assert_eq!(rows.len(), 8);
        assert!(matches!(rows[0], ChangeRow::Section { area: ChangeArea::Staged, count: 2, collapsed: false }));
        assert!(matches!(&rows[1], ChangeRow::Dir { area: ChangeArea::Staged, path, label, depth: 1, collapsed: false } if path == "src/core" && label == "src/core"));
        assert!(matches!(&rows[2], ChangeRow::File { label, depth: 2, .. } if label == "diff.rs"));
        assert!(matches!(&rows[3], ChangeRow::File { label, depth: 2, .. } if label == "git.rs"));

        let mut collapsed = HashSet::new();
        collapsed.insert("Staged:src/core".to_string());
        collapsed.insert("Untracked".to_string());
        let collapsed_rows = change_rows(&changes, GitPanelView::Tree, &collapsed);
        assert!(collapsed_rows.iter().any(|r| matches!(r, ChangeRow::Dir { path, collapsed: true, .. } if path == "src/core")));
        assert!(!collapsed_rows.iter().any(|r| matches!(r, ChangeRow::File { label, .. } if label == "git.rs")));
        assert!(!collapsed_rows.iter().any(|r| matches!(r, ChangeRow::File { label, .. } if label == "new.txt")));

        let list_rows = change_rows(&changes, GitPanelView::List, &HashSet::new());
        assert!(list_rows.iter().any(|r| matches!(r, ChangeRow::File { label, depth: 1, .. } if label == "src/core/git.rs")));
    }
}
