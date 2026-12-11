//! Remote operations over multiplexed OpenSSH (`ControlMaster=auto`, `ControlPersist=120`,
//! `BatchMode=yes`, `ConnectTimeout=5`).
//!
//! All functions are blocking and meant to run on background worker threads.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Deserialize;

use crate::core::fs::{MAX_FILE_BYTES, VCS_DIRS, decode_text, encode_text};
use crate::types::{
    ContainerEntry, LoadedText, ReadError, SearchFileGroup, SearchMatch, SearchOptions,
    TextEncoding, TreeNode,
};

/// Result of probing a remote host on initial connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProbe {
    /// Resolved starting directory (e.g. `$HOME`).
    pub root: PathBuf,
    /// Whether `dq` is installed and callable on the remote host.
    pub dq_available: bool,
    /// Compact disk summary (e.g. from `df -h` or `dq`), if available.
    pub disk_summary: Option<String>,
}

/// Lightweight handle describing a multiplexed SSH connection target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSession {
    pub host: String,
    pub root: PathBuf,
}

impl RemoteSession {
    pub fn new(host: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self { host: host.into(), root: root.into() }
    }

    pub fn ssh_args(&self) -> Vec<String> {
        ssh_base_args(&self.host)
    }
}

/// POSIX single-quote escaping: `'...'` with internal `'` replaced by `'\''`.
pub(crate) fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Quote a remote path so leading `~` or `~/` expands to `$HOME` on the remote host.
pub(crate) fn sh_path_public(path: &Path) -> String {
    sh_path(path)
}

fn sh_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s == "~" {
        "\"$HOME\"".into()
    } else if let Some(rest) = s.strip_prefix("~/") {
        format!("\"$HOME\"/{}", sh_quote(rest))
    } else {
        sh_quote(&s)
    }
}

#[cfg(unix)]
fn control_socket_dir() -> PathBuf {
    let preferred = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(xdg) => PathBuf::from(xdg).join("dq-tui").join("ssh-ctl"),
        None => std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(".cache")
            .join("dq-tui")
            .join("ssh-ctl"),
    };
    // Unix domain socket `sun_path` is limited to 104 bytes on macOS (`%C` is 40 chars).
    let dir = if preferred.to_string_lossy().len() + 42 > 98 {
        std::env::temp_dir().join("dq-tui-ssh")
    } else {
        preferred
    };
    if std::fs::create_dir_all(&dir).is_ok() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// Base arguments for `ssh` targeting `host` with ControlMaster multiplexing,
/// `BatchMode=yes`, and short connect timeout. Does NOT include the remote command.
pub fn ssh_base_args(host: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::with_capacity(14);
    #[cfg(unix)]
    {
        let ctl_path = control_socket_dir().join("%C");
        args.push("-o".into());
        args.push("ControlMaster=auto".into());
        args.push("-o".into());
        args.push(format!("ControlPath={}", ctl_path.display()));
        args.push("-o".into());
        args.push("ControlPersist=120".into());
    }
    args.extend([
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=5".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
        "--".into(),
        host.to_string(),
    ]);
    args
}

pub(crate) fn ssh_bin_public() -> String {
    ssh_bin()
}

fn ssh_bin() -> String {
    std::env::var("DQ_SSH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ssh".into())
}

fn run_ssh(host: &str, remote_cmd: &str, stdin_bytes: Option<&[u8]>) -> io::Result<Output> {
    let mut cmd = Command::new(ssh_bin());
    cmd.args(ssh_base_args(host))
        .arg(remote_cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(bytes)?;
    }
    child.wait_with_output()
}

fn err_text(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !stderr.is_empty() {
        stderr
    } else {
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !stdout.is_empty() {
            stdout
        } else {
            format!("ssh exited with {}", out.status)
        }
    }
}

pub(crate) fn parse_probe_output(stdout: &str) -> RemoteProbe {
    let mut root = PathBuf::from("~");
    let mut dq_available = false;
    let mut disk_summary = None;
    let mut cap_lines: Vec<&str> = Vec::new();
    let mut in_cap = false;

    for line in stdout.lines() {
        if line == "__CAP_BEGIN__" {
            in_cap = true;
            continue;
        }
        if line == "__CAP_END__" {
            in_cap = false;
            continue;
        }
        if in_cap {
            cap_lines.push(line);
            continue;
        }
        if let Some(v) = line.strip_prefix("HOME=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                root = PathBuf::from(trimmed);
            }
        } else if let Some(v) = line.strip_prefix("DQ=") {
            dq_available = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("DF=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                disk_summary = Some(trimmed.to_string());
            }
        }
    }
    if !cap_lines.is_empty()
        && let Some(cap) = parse_capacity_output(&cap_lines.join("\n"))
    {
        disk_summary = Some(cap);
    }
    RemoteProbe { root, dq_available, disk_summary }
}

/// Probe `host`: verify connectivity, resolve `$HOME` (or starting root), check whether
/// `dq` is on `PATH`, and fetch a compact disk summary (`"X.XX/Y.YY TB · P%"`).
pub fn probe(host: &str) -> Result<RemoteProbe, String> {
    let script = concat!(
        "printf 'HOME=%s\\n' \"$HOME\"; ",
        "if command -v dq >/dev/null 2>&1 || [ -x \"$HOME/.local/bin/dq\" ] || [ -x \"$HOME/.cargo/bin/dq\" ]; ",
        "then printf 'DQ=1\\n'; else printf 'DQ=0\\n'; fi; ",
        "printf '__CAP_BEGIN__\\n'; ",
        "if [ \"$(uname -s 2>/dev/null)\" = \"Darwin\" ] && command -v diskutil >/dev/null 2>&1; then ",
        "  (diskutil info /System/Volumes/Data 2>/dev/null || diskutil info / 2>/dev/null) | grep -E 'Container (Total|Free) Space'; ",
        "else ",
        "  df -kP / 2>/dev/null | tail -1; ",
        "fi; ",
        "printf '__CAP_END__\\n'"
    );
    let out = run_ssh(host, script, None).map_err(|e| format!("ssh {host}: {e}"))?;
    if !out.status.success() {
        return Err(err_text(&out));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_probe_output(&stdout))
}

#[derive(Deserialize)]
struct DqTopListOutput {
    #[serde(default)]
    items: Vec<DqTopListItem>,
}

#[derive(Deserialize)]
struct DqTopListItem {
    path: String,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    alloc_bytes: u64,
    #[serde(default)]
    apparent_bytes: u64,
}

/// Remote shells can print banner noise before stdout (e.g. zshenv); the JSON payload
/// is always the final brace-started line.
fn json_payload(out: &str) -> &str {
    out.lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or(out)
        .trim()
}

/// Parse `dq top --json -n 1000 <dir>` output into sorted `TreeNode`s (dirs first,
/// case-insensitive, excluding VCS dirs and respecting `show_dotfiles`), preserving
/// `alloc_bytes` (with `apparent_bytes` fallback) on `size_bytes`.
pub fn parse_dq_top_tree_nodes(
    dir: &Path,
    json_text: &str,
    show_dotfiles: bool,
) -> Option<Vec<TreeNode>> {
    let parsed = serde_json::from_str::<DqTopListOutput>(json_payload(json_text)).ok()?;
    if parsed.items.is_empty() {
        return None;
    }
    let tilde_dir = dir.as_os_str() == "~" || dir.starts_with("~");
    let mut out = Vec::with_capacity(parsed.items.len());
    for item in parsed.items {
        if item.path.is_empty() {
            continue;
        }
        let item_path = Path::new(&item.path);
        let Some(name) = item_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        if !show_dotfiles && name.starts_with('.') {
            continue;
        }
        if item.is_dir && VCS_DIRS.contains(&name) {
            continue;
        }
        let sz = if item.alloc_bytes > 0 { item.alloc_bytes } else { item.apparent_bytes };
        let path = if tilde_dir { PathBuf::from(&item.path) } else { dir.join(name) };
        out.push(TreeNode {
            path,
            name: name.to_string(),
            depth: 0,
            is_dir: item.is_dir,
            symlink: false,
            size_bytes: Some(sz),
        });
    }
    sort_nodes(&mut out);
    Some(out)
}

fn sort_nodes(nodes: &mut [TreeNode]) {
    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn parse_tab_record(dir: &Path, line: &str, show_dotfiles: bool) -> Option<TreeNode> {
    let mut parts = line.splitn(4, '\t');
    let (Some(raw_kind), Some(sym), Some(sz), Some(name)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    // Strip any leading shell banner lines (e.g. zshenv noise before the first record).
    let kind = raw_kind.rsplit('\n').next().unwrap_or(raw_kind);
    let is_dir = match kind {
        "d" => true,
        "f" => false,
        _ => return None,
    };
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if !show_dotfiles && name.starts_with('.') {
        return None;
    }
    if is_dir && VCS_DIRS.contains(&name) {
        return None;
    }
    let symlink = sym == "1";
    let size_bytes = if is_dir { None } else { sz.parse::<u64>().ok() };
    Some(TreeNode {
        path: dir.join(name),
        name: name.to_string(),
        depth: 0,
        is_dir,
        symlink,
        size_bytes,
    })
}

/// Find `marker` at offset 0 or immediately after a `\n` (tolerates remote shell banner
/// noise before the marker line) and return the slice immediately following it.
fn after_marker<'a>(bytes: &'a [u8], marker: &[u8]) -> Option<&'a [u8]> {
    if let Some(rest) = bytes.strip_prefix(marker) {
        return Some(rest);
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n'
            && let Some(rest) = bytes[i + 1..].strip_prefix(marker)
        {
            return Some(rest);
        }
        i += 1;
    }
    None
}

pub(crate) fn parse_list_dir_output(dir: &Path, raw: &[u8], show_dotfiles: bool) -> Vec<TreeNode> {
    let mut out = Vec::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        if let Some(node) = parse_tab_record(dir, &line, show_dotfiles) {
            out.push(node);
        }
    }
    sort_nodes(&mut out);
    out
}

/// List one directory on `host` (dirs first, then files, sorted case-insensitively;
/// excludes VCS dirs `.git`/`.svn`/`.hg`/`.jj`; populates `size_bytes`).
/// Tries `dq top --json -n 1000 <dir>` first (~1-10 ms straight from remote mmap `.dqi`
/// index) before falling back to Python3/POSIX `sh` listing in the same SSH round-trip.
pub fn list_dir(host: &str, dir: &Path, show_dotfiles: bool) -> io::Result<Vec<TreeNode>> {
    let qdir = sh_path(dir);
    let dots = if show_dotfiles { "1" } else { "0" };
    let py = concat!(
        "import os,sys,stat\n",
        "d=os.path.expanduser(sys.argv[1])\n",
        "dots=sys.argv[2]=='1'\n",
        "vcs={'.git','.svn','.hg','.jj'}\n",
        "out=sys.stdout.buffer\n",
        "for e in os.scandir(d):\n",
        " n=e.name\n",
        " if not dots and n.startswith('.'): continue\n",
        " sym=e.is_symlink()\n",
        " try:\n",
        "  st=os.stat(e.path)\n",
        "  isdir=stat.S_ISDIR(st.st_mode)\n",
        "  sz=st.st_size\n",
        " except OSError:\n",
        "  isdir=False; sz=-1\n",
        " if isdir and n in vcs: continue\n",
        " k='d' if isdir else 'f'\n",
        " s='1' if sym else '0'\n",
        " szs='-' if (isdir or sz<0) else str(sz)\n",
        " out.write(f'{k}\\t{s}\\t{szs}\\t{n}\\0'.encode('utf-8','surrogateescape'))\n"
    );
    let py_q = sh_quote(py);
    let script = format!(
        "d={qdir}; \
         DQ=$(command -v dq 2>/dev/null \
           || ([ -x \"$HOME/.local/bin/dq\" ] && echo \"$HOME/.local/bin/dq\") \
           || ([ -x \"$HOME/.cargo/bin/dq\" ] && echo \"$HOME/.cargo/bin/dq\")); \
         if [ -n \"$DQ\" ]; then \
           out=$(\"$DQ\" top --json -n 1000 \"$d\" 2>/dev/null); \
           case \"$out\" in *'\"items\":[{{'*) printf 'DQ_TOP\\n%s\\n' \"$out\"; exit 0 ;; esac; \
         fi; \
         if command -v python3 >/dev/null 2>&1; then \
           python3 -c {py_q} \"$d\" {dots}; \
         else \
           [ -d \"$d\" ] || exit 2; \
           for p in \"$d\"/* {dot_glob}; do \
             [ -e \"$p\" ] || [ -L \"$p\" ] || continue; \
             n=$(basename \"$p\"); \
             [ \"$n\" = '.' ] || [ \"$n\" = '..' ] && continue; \
             sym=0; [ -L \"$p\" ] && sym=1; \
             if [ -d \"$p\" ]; then \
               case \"$n\" in .git|.svn|.hg|.jj) continue ;; esac; \
               printf 'd\\t%s\\t-\\t%s\\0' \"$sym\" \"$n\"; \
             else \
               sz=$(stat -c %s \"$p\" 2>/dev/null || stat -f %z \"$p\" 2>/dev/null || echo '-'); \
               printf 'f\\t%s\\t%s\\t%s\\0' \"$sym\" \"$sz\" \"$n\"; \
             fi; \
           done; \
         fi",
        dot_glob = if show_dotfiles { "\"$d\"/.*" } else { "" }
    );

    let out = run_ssh(host, &script, None)?;
    if !out.status.success() {
        return Err(io::Error::other(err_text(&out)));
    }
    if let Some(rest) = after_marker(&out.stdout, b"DQ_TOP\n") {
        let json_text = String::from_utf8_lossy(rest);
        if let Some(nodes) = parse_dq_top_tree_nodes(dir, &json_text, show_dotfiles) {
            return Ok(nodes);
        }
    }
    Ok(parse_list_dir_output(dir, &out.stdout, show_dotfiles))
}

/// Prefetch up to 8 directories on `host` in a SINGLE multiplexed SSH `sh` round-trip,
/// trying `dq top --json -n 1000 <dir>` first with lightweight `sh` fallback per directory.
pub fn list_dirs_batch(
    host: &str,
    dirs: &[PathBuf],
    show_dotfiles: bool,
) -> HashMap<PathBuf, Vec<TreeNode>> {
    let slice: &[PathBuf] = &dirs[..dirs.len().min(8)];
    if slice.is_empty() {
        return HashMap::new();
    }
    let dot_glob = if show_dotfiles { "\"$d\"/.*" } else { "" };
    let mut script = String::from(
        "DQ=$(command -v dq 2>/dev/null \
          || ([ -x \"$HOME/.local/bin/dq\" ] && echo \"$HOME/.local/bin/dq\") \
          || ([ -x \"$HOME/.cargo/bin/dq\" ] && echo \"$HOME/.cargo/bin/dq\"))\n",
    );
    for (idx, dir) in slice.iter().enumerate() {
        let qdir = sh_path(dir);
        script.push_str(&format!(
            "printf '===DIR===%d\\n' {idx}\n\
             d={qdir}\n\
             done_dq=0\n\
             if [ -n \"$DQ\" ]; then\n\
               out=$(\"$DQ\" top --json -n 1000 \"$d\" 2>/dev/null)\n\
               case \"$out\" in *'\"items\":[{{'*) printf 'DQ\\n%s\\n' \"$out\"; done_dq=1 ;; esac\n\
             fi\n\
             if [ \"$done_dq\" = 0 ] && [ -d \"$d\" ]; then\n\
               printf 'RAW\\n'\n\
               for p in \"$d\"/* {dot_glob}; do\n\
                 [ -e \"$p\" ] || [ -L \"$p\" ] || continue\n\
                 n=$(basename \"$p\")\n\
                 [ \"$n\" = '.' ] || [ \"$n\" = '..' ] && continue\n\
                 sym=0; [ -L \"$p\" ] && sym=1\n\
                 if [ -d \"$p\" ]; then\n\
                   case \"$n\" in .git|.svn|.hg|.jj) continue ;; esac\n\
                   printf 'd\\t%s\\t-\\t%s\\n' \"$sym\" \"$n\"\n\
                 else\n\
                   sz=$(stat -c %s \"$p\" 2>/dev/null || stat -f %z \"$p\" 2>/dev/null || echo '-')\n\
                   printf 'f\\t%s\\t%s\\t%s\\n' \"$sym\" \"$sz\" \"$n\"\n\
                 fi\n\
               done\n\
             fi\n\
             printf '===END===\\n'\n"
        ));
    }

    let Ok(out) = run_ssh(host, "sh", Some(script.as_bytes())) else {
        return HashMap::new();
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_batch_dirs_output(slice, &stdout, show_dotfiles)
}

pub(crate) fn parse_batch_dirs_output(
    dirs: &[PathBuf],
    stdout: &str,
    show_dotfiles: bool,
) -> HashMap<PathBuf, Vec<TreeNode>> {
    let mut map = HashMap::new();
    let mut cur_idx: Option<usize> = None;
    let mut mode: Option<&str> = None;
    let mut buf: Vec<&str> = Vec::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("===DIR===") {
            cur_idx = rest.trim().parse::<usize>().ok();
            mode = None;
            buf.clear();
            continue;
        }
        if line == "===END===" {
            if let (Some(idx), Some(m)) = (cur_idx, mode)
                && let Some(dir) = dirs.get(idx)
            {
                let nodes = match m {
                    "DQ" => parse_dq_top_tree_nodes(dir, &buf.join("\n"), show_dotfiles),
                    "RAW" => {
                        let mut v: Vec<TreeNode> = buf
                            .iter()
                            .filter_map(|l| parse_tab_record(dir, l, show_dotfiles))
                            .collect();
                        sort_nodes(&mut v);
                        Some(v)
                    }
                    _ => None,
                };
                if let Some(nodes) = nodes {
                    map.insert(dir.clone(), nodes);
                }
            }
            cur_idx = None;
            mode = None;
            buf.clear();
            continue;
        }
        if cur_idx.is_some() {
            if mode.is_none() {
                if line == "DQ" {
                    mode = Some("DQ");
                } else if line == "RAW" {
                    mode = Some("RAW");
                }
            } else {
                buf.push(line);
            }
        }
    }
    map
}

/// List all files under `root` on `host` (relative, `/`-separated, capped at `cap`)
/// for remote fuzzy file picking (`Ctrl+P`).
pub fn list_all_files(host: &str, root: &Path, cap: usize) -> Vec<String> {
    if cap == 0 {
        return Vec::new();
    }
    let qroot = sh_path(root);
    let script = format!(
        "cd {qroot} 2>/dev/null || exit 1; \
         (if command -v rg >/dev/null 2>&1; then \
            rg --files --hidden --glob '!.git' --glob '!.svn' --glob '!.hg' --glob '!.jj' --glob '!node_modules' --glob '!target'; \
          elif command -v fd >/dev/null 2>&1; then \
            fd --type f --hidden --exclude .git --exclude .svn --exclude .hg --exclude .jj --exclude node_modules --exclude target; \
          else \
            find . -maxdepth 12 \\( -name .git -o -name .svn -o -name .hg -o -name .jj -o -name node_modules -o -name target -o -name dist -o -name build \\) -prune -o -type f -print; \
          fi) | head -n {cap}"
    );
    let Ok(out) = run_ssh(host, &script, None) else {
        return Vec::new();
    };
    if !out.status.success() && out.stdout.is_empty() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut files: Vec<String> = text
        .lines()
        .map(|l| l.trim().trim_start_matches("./"))
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .take(cap)
        .collect();
    files.sort();
    files
}

pub(crate) fn parse_read_output(stdout: &[u8], path: &Path) -> Result<LoadedText, ReadError> {
    let Some(nl) = stdout.iter().position(|&b| b == b'\n') else {
        return Err(ReadError::Io("malformed remote read header".into()));
    };
    let header = std::str::from_utf8(&stdout[..nl]).unwrap_or("");
    let mtime = header
        .strip_prefix("MTIME:")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or_else(crate::core::now_ms);
    let body = &stdout[nl + 1..];
    if body.len() as u64 > MAX_FILE_BYTES {
        return Err(ReadError::TooLarge(body.len() as u64));
    }
    let (text, encoding) = decode_text(body, path)?;
    Ok(LoadedText { text, encoding, mtime })
}

/// Parse a Proxmox LXC subvolume host path like
/// `/nvme/guests/subvol-503-disk-0/root/.gemini/...` into `(503, "/root/.gemini/...")`.
/// Used as a transparent fallback (`nsenter -t <ct_pid> -m -r`) when a path inside a
/// Proxmox LXC container traverses a container-internal bind mount (`mp0`/`mp1`/`mp2`),
/// `tmpfs`, or absolute symlink (e.g. `brain -> /var/lib/agy-workspace/brain`).
pub(crate) fn parse_lxc_subvol_path(path: &Path) -> Option<(u32, String)> {
    let raw = path.to_string_lossy();
    let norm = raw.replace('\\', "/");
    let mut parts = norm.split('/').filter(|s| !s.is_empty());
    while let Some(comp) = parts.next() {
        if let Some(rest) = comp.strip_prefix("subvol-")
            && let Some((id_part, disk_part)) = rest.split_once("-disk-")
            && !id_part.is_empty()
            && !disk_part.is_empty()
            && disk_part.bytes().all(|b| b.is_ascii_digit())
            && let Ok(vmid) = id_part.parse::<u32>()
        {
            let tail: Vec<&str> = parts.collect();
            let inner = if tail.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", tail.join("/"))
            };
            return Some((vmid, inner));
        }
    }
    None
}

/// Read a remote text file (enforcing binary & `MAX_FILE_BYTES` guards, stripping BOM,
/// normalizing CRLF → LF, pretty-printing compact `.json` into `LoadedText`).
pub fn read_text_file(host: &str, path: &Path) -> Result<LoadedText, ReadError> {
    let qpath = sh_path(path);
    let max = MAX_FILE_BYTES;
    let lxc_fallback = match parse_lxc_subvol_path(path) {
        Some((vmid, inner)) => {
            let qinner = sh_quote(&inner);
            format!(
                "if [ ! -e \"$p\" ]; then \
                   ctpid=$(lxc-info -n {vmid} -pH 2>/dev/null || true); \
                   if [ -n \"$ctpid\" ] && [ \"$ctpid\" -gt 0 ] 2>/dev/null; then \
                     exec nsenter -t \"$ctpid\" -m -r -- sh -c \
                       'ip=\"$1\"; [ -e \"$ip\" ] || exit 44; [ -d \"$ip\" ] && exit 45; \
                        sz=$(stat -c %s \"$ip\" 2>/dev/null || wc -c < \"$ip\"); sz=$(echo \"$sz\" | tr -d \" \"); \
                        if [ \"$sz\" -gt {max} ] 2>/dev/null; then printf \"%s\\n\" \"$sz\" >&2; exit 46; fi; \
                        mt=$(stat -c %Y \"$ip\" 2>/dev/null || echo 0); \
                        printf \"MTIME:%s000\\n\" \"$mt\"; cat -- \"$ip\"' _ {qinner}; \
                   fi; \
                 fi; "
            )
        }
        None => String::new(),
    };
    let script = format!(
        "p={qpath}; \
         {lxc_fallback}\
         [ -e \"$p\" ] || exit 44; \
         [ -d \"$p\" ] && exit 45; \
         sz=$(stat -c %s \"$p\" 2>/dev/null || stat -f %z \"$p\" 2>/dev/null || wc -c < \"$p\"); \
         sz=$(echo \"$sz\" | tr -d ' '); \
         if [ \"$sz\" -gt {max} ] 2>/dev/null; then printf '%s\\n' \"$sz\" >&2; exit 46; fi; \
         mt=$(stat -c %Y \"$p\" 2>/dev/null || stat -f %m \"$p\" 2>/dev/null || echo 0); \
         printf 'MTIME:%s000\\n' \"$mt\"; \
         cat -- \"$p\""
    );
    let out = run_ssh(host, &script, None).map_err(|e| ReadError::Io(e.to_string()))?;
    match out.status.code() {
        Some(0) => parse_read_output(&out.stdout, path),
        Some(44) => Err(ReadError::NotFound),
        Some(45) => Err(ReadError::Io(format!("is a directory: {}", path.display()))),
        Some(46) => {
            let sz = String::from_utf8_lossy(&out.stderr)
                .trim()
                .parse::<u64>()
                .unwrap_or(MAX_FILE_BYTES + 1);
            Err(ReadError::TooLarge(sz))
        }
        _ => Err(ReadError::Io(err_text(&out))),
    }
}

/// Write LF `text` re-spelled per `encoding` to `path` on `host` (atomically via temp+mv).
/// Returns remote mtime in ms (or current timestamp if unavailable).
pub fn write_text_file(host: &str, path: &Path, text: &str, enc: TextEncoding) -> io::Result<u64> {
    let encoded = encode_text(text, enc);
    let qpath = sh_path(path);
    let lxc_fallback = match parse_lxc_subvol_path(path) {
        Some((vmid, inner)) => {
            let qinner = sh_quote(&inner);
            format!(
                "if [ ! -e \"$p\" ] && [ ! -d \"$(dirname \"$p\")\" ]; then \
                   ctpid=$(lxc-info -n {vmid} -pH 2>/dev/null || true); \
                   if [ -n \"$ctpid\" ] && [ \"$ctpid\" -gt 0 ] 2>/dev/null; then \
                     exec nsenter -t \"$ctpid\" -m -r -- sh -c \
                       'ip=\"$1\"; \
                        if [ -L \"$ip\" ]; then t=$(readlink -f \"$ip\" 2>/dev/null || true); [ -n \"$t\" ] && ip=\"$t\"; fi; \
                        d=$(dirname \"$ip\"); b=$(basename \"$ip\"); mkdir -p \"$d\" || exit 1; \
                        tmp=\"$d/.$b.$$.tmp\"; \
                        if cat > \"$tmp\"; then \
                          if [ -e \"$ip\" ]; then chmod --reference=\"$ip\" \"$tmp\" 2>/dev/null || true; fi; \
                          mv -f \"$tmp\" \"$ip\" || {{ rm -f \"$tmp\"; exit 1; }}; \
                          mt=$(stat -c %Y \"$ip\" 2>/dev/null || echo 0); printf \"%s000\\n\" \"$mt\"; \
                        else rm -f \"$tmp\"; exit 1; fi' _ {qinner}; \
                   fi; \
                 fi; "
            )
        }
        None => String::new(),
    };
    // Write through a symlink to its target (matches local `fs::write_text_file`).
    let script = format!(
        "p={qpath}; \
         {lxc_fallback}\
         if [ -L \"$p\" ]; then \
           t=$(readlink -f \"$p\" 2>/dev/null || realpath \"$p\" 2>/dev/null || true); \
           [ -n \"$t\" ] && p=\"$t\"; \
         fi; \
         d=$(dirname \"$p\"); \
         b=$(basename \"$p\"); \
         mkdir -p \"$d\" || exit 1; \
         tmp=\"$d/.$b.$$.tmp\"; \
         if cat > \"$tmp\"; then \
           if [ -e \"$p\" ]; then chmod --reference=\"$p\" \"$tmp\" 2>/dev/null || true; fi; \
           mv -f \"$tmp\" \"$p\" || {{ rm -f \"$tmp\"; exit 1; }}; \
           mt=$(stat -c %Y \"$p\" 2>/dev/null || stat -f %m \"$p\" 2>/dev/null || echo 0); \
           printf '%s000\\n' \"$mt\"; \
         else \
           rm -f \"$tmp\"; exit 1; \
         fi"
    );
    let out = run_ssh(host, &script, Some(encoded.as_bytes()))?;
    if !out.status.success() {
        return Err(io::Error::other(err_text(&out)));
    }
    let mtime = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|&m| m > 0)
        .unwrap_or_else(crate::core::now_ms);
    Ok(mtime)
}

/// Create an empty file (and parent directories) on `host`.
pub fn create_file(host: &str, path: &Path) -> io::Result<()> {
    let qpath = sh_path(path);
    let script = format!(
        "p={qpath}; \
         if [ -e \"$p\" ] || [ -L \"$p\" ]; then exit 17; fi; \
         mkdir -p \"$(dirname \"$p\")\" && : > \"$p\""
    );
    let out = run_ssh(host, &script, None)?;
    match out.status.code() {
        Some(0) => Ok(()),
        Some(17) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("already exists: {}", path.display()),
        )),
        _ => Err(io::Error::other(err_text(&out))),
    }
}

/// Create a directory (and parent directories) on `host`.
pub fn create_dir(host: &str, path: &Path) -> io::Result<()> {
    let qpath = sh_path(path);
    let script = format!(
        "p={qpath}; \
         if [ -e \"$p\" ] || [ -L \"$p\" ]; then exit 17; fi; \
         mkdir -p \"$p\""
    );
    let out = run_ssh(host, &script, None)?;
    match out.status.code() {
        Some(0) => Ok(()),
        Some(17) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("already exists: {}", path.display()),
        )),
        _ => Err(io::Error::other(err_text(&out))),
    }
}

/// Rename/move `from` → `to` on `host`.
pub fn rename_path(host: &str, from: &Path, to: &Path) -> io::Result<()> {
    if from == to {
        return Ok(());
    }
    let qfrom = sh_path(from);
    let qto = sh_path(to);
    let script = format!(
        "src={qfrom}; dst={qto}; \
         if [ -e \"$dst\" ] || [ -L \"$dst\" ]; then exit 17; fi; \
         mkdir -p \"$(dirname \"$dst\")\" && mv -- \"$src\" \"$dst\""
    );
    let out = run_ssh(host, &script, None)?;
    match out.status.code() {
        Some(0) => Ok(()),
        Some(17) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("already exists: {}", to.display()),
        )),
        _ => Err(io::Error::other(err_text(&out))),
    }
}

/// Recursively remove `paths` on `host`.
pub fn delete_paths(host: &str, paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut quoted = Vec::with_capacity(paths.len());
    for p in paths {
        let s = p.to_string_lossy();
        if s.is_empty() || s == "/" || s == "~" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to delete unsafe path: {s}"),
            ));
        }
        quoted.push(sh_path(p));
    }
    let script = format!("rm -rf -- {}", quoted.join(" "));
    let out = run_ssh(host, &script, None)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(err_text(&out)))
    }
}

/// Run a `git` subcommand in `root` on `host`, returning stdout on exit 0 or stderr on error.
pub fn git_run(host: &str, root: &Path, args: &[&str]) -> Result<String, String> {
    let qroot = sh_path(root);
    let qargs: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    let script = format!(
        "LC_ALL=C GIT_TERMINAL_PROMPT=0 git -C {qroot} -c core.quotepath=false {}",
        qargs.join(" ")
    );
    let out = run_ssh(host, &script, None).map_err(|e| format!("ssh {host}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(err_text(&out))
    }
}

pub(crate) fn parse_remote_grep_output(
    root: &Path,
    stdout: &str,
    query: &str,
    opts: SearchOptions,
    max_hits: usize,
) -> Result<Vec<SearchFileGroup>, String> {
    let mut grouped: BTreeMap<String, Vec<SearchMatch>> = BTreeMap::new();
    let mut total = 0usize;

    for raw_line in stdout.lines() {
        if total >= max_hits {
            break;
        }
        // Format: <rel>:<1-based line>:<line text>
        let Some((rel_raw, rest)) = raw_line.split_once(':') else {
            continue;
        };
        let Some((line_str, preview)) = rest.split_once(':') else {
            continue;
        };
        let Ok(line_no_1) = line_str.parse::<usize>() else {
            continue;
        };
        let line_idx = line_no_1.saturating_sub(1);
        let rel = rel_raw.trim_start_matches("./").to_string();
        if rel.is_empty() {
            continue;
        }
        let abs = root.join(&rel);
        let mut line_hits = crate::core::search::find_in_text(preview, query, opts)?;
        if line_hits.is_empty() {
            // Remote regex matched even if local syntax differed slightly: keep line hit at col 0.
            line_hits.push(SearchMatch {
                path: Some(abs.clone()),
                line: line_idx,
                col: 0,
                end_col: preview.chars().count().min(1),
                preview: preview.to_string(),
            });
        }
        let entry = grouped.entry(rel).or_default();
        for mut hit in line_hits {
            if total >= max_hits {
                break;
            }
            hit.path = Some(abs.clone());
            hit.line = line_idx;
            entry.push(hit);
            total += 1;
        }
    }

    Ok(grouped
        .into_iter()
        .map(|(rel, matches)| SearchFileGroup {
            path: root.join(&rel),
            rel,
            matches,
            folded: false,
        })
        .collect())
}

/// Project-wide content search on `host` under `root` (prefers `rg` / `grep`),
/// returning grouped matches capped at `max_hits`.
pub fn search_project(
    host: &str,
    root: &Path,
    query: &str,
    opts: SearchOptions,
    max_hits: usize,
) -> Result<Vec<SearchFileGroup>, String> {
    if query.is_empty() || max_hits == 0 {
        return Ok(Vec::new());
    }
    // Validate regex upfront before hitting the network.
    let _ = crate::core::search::build_regex(query, opts)?;

    let qroot = sh_path(root);
    let qpat = sh_quote(query);

    let mut rg_flags = String::from("-n --no-heading --with-filename --color=never");
    if !opts.regex {
        rg_flags.push_str(" -F");
    }
    if !opts.case_sensitive {
        rg_flags.push_str(" -i");
    }
    if opts.whole_word {
        rg_flags.push_str(" -w");
    }

    let mut grep_flags = String::from("-rnI --color=never");
    if opts.regex {
        grep_flags.push_str(" -E");
    } else {
        grep_flags.push_str(" -F");
    }
    if !opts.case_sensitive {
        grep_flags.push_str(" -i");
    }
    if opts.whole_word {
        grep_flags.push_str(" -w");
    }
    grep_flags.push_str(
        " --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.jj \
         --exclude-dir=node_modules --exclude-dir=target --exclude-dir=dist --exclude-dir=build",
    );

    // Cap raw lines remotely so huge matches don't flood the SSH pipe; preserve exit code
    // distinguishing "no matches" (1) from real errors (>1).
    let line_cap = max_hits.saturating_mul(2).max(100);
    let script = format!(
        "cd {qroot} || exit 2; \
         if command -v rg >/dev/null 2>&1; then \
           rg {rg_flags} -- {qpat} . | head -n {line_cap}; \
         else \
           grep {grep_flags} -- {qpat} . | head -n {line_cap}; \
         fi"
    );

    let out = run_ssh(host, &script, None).map_err(|e| format!("ssh {host}: {e}"))?;
    if !out.status.success() && out.stdout.is_empty() {
        // Exit code 1 means zero matches in both rg and grep.
        if out.status.code() == Some(1) {
            return Ok(Vec::new());
        }
        return Err(err_text(&out));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_remote_grep_output(root, &stdout, query, opts, max_hits)
}

/// Parse pipe-delimited Proxmox LXC output (`id|status|name|mountpoint`) sorted by numeric `id`.
pub fn parse_containers_output(stdout: &str) -> Vec<ContainerEntry> {
    let mut result = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.splitn(4, '|');
        let (Some(id), Some(status), Some(name), Some(mp)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(id) = id.trim().parse::<u32>() else {
            continue;
        };
        let mp = mp.trim();
        result.push(ContainerEntry {
            id,
            status: status.trim().to_string(),
            name: name.trim().to_string(),
            mountpoint: if mp.is_empty() { None } else { Some(mp.to_string()) },
        });
    }
    result.sort_by_key(|c| c.id);
    result
}

/// Enumerate Proxmox LXC containers on `host` (if `/etc/pve/lxc` exists) and resolve
/// each container's host-side rootfs mountpoint from `/proc/mounts` + `pct list`.
/// Returns an empty `Ok(vec![])` on non-Proxmox hosts.
pub fn list_containers(host: &str) -> Result<Vec<ContainerEntry>, String> {
    const SCRIPT: &str = r#"if [ ! -d /etc/pve/lxc ]; then exit 0; fi
statuses=$(pct list 2>/dev/null | awk 'NR>1{print $1" "$2}')
mounts=$(cat /proc/mounts 2>/dev/null)
for conf in /etc/pve/lxc/*.conf; do
  [ -e "$conf" ] || continue
  id=${conf##*/}; id=${id%.conf}
  name=$(sed -n 's/^hostname: *//p' "$conf" 2>/dev/null | head -1)
  [ -z "$name" ] && name="ct$id"
  vol=$(sed -n 's/^rootfs: *//p' "$conf" 2>/dev/null | head -1)
  vol=${vol#*:}; vol=${vol%%,*}
  mp=""
  if [ -n "$vol" ]; then
    mp=$(printf '%s\n' "$mounts" | awk -v vol="$vol" '{ n=split($1,p,"/"); if (p[n]==vol) {print $2; exit} }')
  fi
  status=$(printf '%s\n' "$statuses" | awk -v id="$id" '$1==id {print $2}')
  [ -z "$status" ] && status="unknown"
  printf '%s|%s|%s|%s\n' "$id" "$status" "$name" "$mp"
done
"#;
    let out = run_ssh(host, "sh", Some(SCRIPT.as_bytes()))
        .map_err(|e| format!("ssh {host}: {e}"))?;
    if !out.status.success() {
        return Err(err_text(&out));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_containers_output(&stdout))
}

/// Format decimal disk usage `"X.XX/Y.YY TB · P%"` (or GB / MB / KB) in the capacity's
/// own unit, matching `file-explorer`.
pub fn format_capacity(used_kib: u64, total_kib: u64) -> String {
    let units = [
        (1_000_000_000_000f64, "TB"),
        (1_000_000_000f64, "GB"),
        (1_000_000f64, "MB"),
    ];
    let total_bytes = total_kib as f64 * 1024.0;
    let used_bytes = used_kib as f64 * 1024.0;
    let (divisor, suffix) = units
        .iter()
        .copied()
        .find(|(size, _)| total_bytes >= *size)
        .unwrap_or((1_000f64, "KB"));
    let percent = if total_bytes > 0.0 { used_bytes / total_bytes * 100.0 } else { 0.0 };
    format!(
        "{:.2}/{:.2} {} · {:.0}%",
        used_bytes / divisor,
        total_bytes / divisor,
        suffix,
        percent
    )
}

/// Extract the exact 512-byte-unit count from a `diskutil info` line like
/// `"... (exactly 7805228320 512-Byte-Units)"`.
fn parse_512_units(line: &str) -> Option<u64> {
    let marker = "exactly ";
    let start = line.find(marker)? + marker.len();
    let digits: String = line[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Parse either macOS `diskutil info` APFS container space or POSIX `df -kP /` output.
pub fn parse_capacity_output(stdout: &str) -> Option<String> {
    let mut total_units = 0u64;
    let mut free_units = 0u64;
    for line in stdout.lines() {
        if let Some(value) = parse_512_units(line) {
            if line.contains("Total Space") {
                total_units = value;
            } else if line.contains("Free Space") {
                free_units = value;
            }
        }
    }
    if total_units > 0 {
        let total_kib = total_units / 2;
        let free_kib = free_units / 2;
        let used_kib = total_kib.saturating_sub(free_kib);
        return Some(format_capacity(used_kib, total_kib));
    }

    // Fallback: POSIX `df -kP /` (last line with >= 4 whitespace-separated columns).
    for line in stdout.lines().rev() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4
            && let (Ok(total_kib), Ok(used_kib)) =
                (parts[1].parse::<u64>(), parts[2].parse::<u64>())
            && total_kib > 0
        {
            return Some(format_capacity(used_kib, total_kib));
        }
    }
    None
}

/// Query primary disk usage locally (`host == None`) or on `host` (`diskutil` APFS
/// container on macOS, `df -kP /` on Linux), formatted as `"X.XX/Y.YY TB · P%"`.
pub fn query_capacity(host: Option<&str>) -> Option<String> {
    match host {
        None => query_local_capacity(),
        Some(h) => {
            let script = concat!(
                "if [ \"$(uname -s 2>/dev/null)\" = \"Darwin\" ] && command -v diskutil >/dev/null 2>&1; then ",
                "  (diskutil info /System/Volumes/Data 2>/dev/null || diskutil info / 2>/dev/null) | grep -E 'Container (Total|Free) Space'; ",
                "else ",
                "  df -kP / 2>/dev/null | tail -1; ",
                "fi"
            );
            let out = run_ssh(h, script, None).ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_capacity_output(&stdout)
        }
    }
}

fn query_local_capacity() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        for vol in ["/System/Volumes/Data", "/"] {
            if let Ok(out) = Command::new("diskutil")
                .args(["info", vol])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                && out.status.success()
            {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Some(cap) = parse_capacity_output(&stdout) {
                    return Some(cap);
                }
            }
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let out = Command::new("df")
            .args(["-kP", "/"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_capacity_output(&stdout)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_base_args_contains_required_options() {
        let args = ssh_base_args("pv1");
        assert!(args.iter().any(|a| a == "BatchMode=yes"));
        assert!(args.iter().any(|a| a == "ConnectTimeout=5"));
        assert!(args.iter().any(|a| a == "StrictHostKeyChecking=accept-new"));
        assert_eq!(args.last().map(String::as_str), Some("pv1"));
        #[cfg(unix)]
        {
            assert!(args.iter().any(|a| a == "ControlMaster=auto"));
            assert!(args.iter().any(|a| a.starts_with("ControlPath=") && a.ends_with("/%C")));
            assert!(args.iter().any(|a| a == "ControlPersist=120"));
        }
    }

    #[test]
    fn shell_quoting_handles_quotes_and_tilde() {
        assert_eq!(sh_quote("a'b c"), "'a'\\''b c'");
        assert_eq!(sh_path(Path::new("~")), "\"$HOME\"");
        assert_eq!(sh_path(Path::new("~/proj/a b")), "\"$HOME\"/'proj/a b'");
        assert_eq!(sh_path(Path::new("/etc/hosts")), "'/etc/hosts'");
    }

    #[test]
    fn parse_probe_and_list_dir_and_read_and_grep() {
        let p = parse_probe_output("HOME=/home/alice\nDQ=1\nDF=120G / 500G\n");
        assert_eq!(p.root, PathBuf::from("/home/alice"));
        assert!(p.dq_available);
        assert_eq!(p.disk_summary.as_deref(), Some("120G / 500G"));

        let raw = b"f\t0\t1234\tz.rs\0d\t0\t-\tsrc\0d\t0\t-\t.git\0f\t1\t99\t.env\0";
        let all = parse_list_dir_output(Path::new("/srv"), raw, true);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "src");
        assert!(all[0].is_dir && all[0].size_bytes.is_none());
        assert_eq!(all[1].name, ".env");
        assert!(all[1].symlink && all[1].size_bytes == Some(99));
        assert_eq!(all[2].name, "z.rs");
        assert_eq!(all[2].size_bytes, Some(1234));

        let no_dots = parse_list_dir_output(Path::new("/srv"), raw, false);
        assert_eq!(no_dots.len(), 2);

        let loaded = parse_read_output(b"MTIME:1700000000000\n\xEF\xBB\xBFhello\r\nworld\r\n", Path::new("a.txt")).unwrap();
        assert_eq!(loaded.text, "hello\nworld\n");
        assert_eq!(loaded.encoding, TextEncoding { crlf: true, bom: true, json: None });
        assert_eq!(loaded.mtime, 1700000000000);
        assert_eq!(parse_read_output(b"MTIME:1\nabc\0def", Path::new("a.txt")), Err(ReadError::Binary));

        let grep_out = "./src/lib.rs:10:fn hello_world() {}\n./src/lib.rs:20:let hello = 1;\n";
        let groups = parse_remote_grep_output(
            Path::new("/srv"),
            grep_out,
            "hello",
            SearchOptions::default(),
            10,
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].rel, "src/lib.rs");
        assert_eq!(groups[0].matches.len(), 2);
        assert_eq!((groups[0].matches[0].line, groups[0].matches[0].col, groups[0].matches[0].end_col), (9, 3, 8));
        assert_eq!((groups[0].matches[1].line, groups[0].matches[1].col, groups[0].matches[1].end_col), (19, 4, 9));
    }

    #[test]
    fn parse_batch_dirs_handles_dq_and_raw_fallback() {
        let dirs = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let stdout = "\
===DIR===0
DQ
{\"items\":[{\"path\":\"/a/sub\",\"is_dir\":true,\"alloc_bytes\":4096},{\"path\":\"/a/f.txt\",\"is_dir\":false,\"alloc_bytes\":12}]}
===END===
===DIR===1
RAW
f\t0\t55\thello.rs
d\t1\t-\tlinkdir
===END===
";
        let res = parse_batch_dirs_output(&dirs, stdout, true);
        assert_eq!(res.len(), 2);
        let a = &res[Path::new("/a")];
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].name, "sub");
        assert_eq!(a[0].size_bytes, Some(4096));
        assert_eq!(a[1].name, "f.txt");
        let b = &res[Path::new("/b")];
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].name, "linkdir");
        assert!(b[0].is_dir && b[0].symlink);
        assert_eq!(b[1].name, "hello.rs");
        assert_eq!(b[1].size_bytes, Some(55));
    }

    #[test]
    fn banner_noise_handled_for_dq_top_and_tab_fallback() {
        // 1. DQ_TOP marker after remote shell banner noise
        let dq_raw = b"Welcome from bork zshenv\nDQ_TOP\n{\"query_us\":10,\"items\":[{\"path\":\"/b/src\",\"is_dir\":true,\"alloc_bytes\":4096},{\"path\":\"/b/a.rs\",\"is_dir\":false,\"alloc_bytes\":99}]}\n";
        let rest = after_marker(dq_raw, b"DQ_TOP\n").expect("DQ_TOP marker should be found after banner");
        let nodes = parse_dq_top_tree_nodes(Path::new("/b"), &String::from_utf8_lossy(rest), true).unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].is_dir && nodes[0].name == "src");
        assert!(!nodes[1].is_dir && nodes[1].name == "a.rs");

        // 2. Fallback tab-delimited output with leading banner noise on first record
        let tab_raw = b"Welcome from bork zshenv\nd\t0\t-\tsub\0f\t0\t42\thello.txt\0bad\t0\t0\tignored\0";
        let nodes = parse_list_dir_output(Path::new("/b"), tab_raw, true);
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].is_dir && nodes[0].name == "sub");
        assert!(!nodes[1].is_dir && nodes[1].name == "hello.txt" && nodes[1].size_bytes == Some(42));
    }

    #[test]
    fn parse_lxc_subvol_path_extracts_vmid_and_inner_path() {
        assert_eq!(
            parse_lxc_subvol_path(Path::new(
                "/nvme/guests/subvol-503-disk-0/root/.gemini/antigravity-cli/brain/123be5aa/arch.md"
            )),
            Some((
                503,
                "/root/.gemini/antigravity-cli/brain/123be5aa/arch.md".to_string()
            ))
        );
        assert_eq!(
            parse_lxc_subvol_path(Path::new("/nvme/guests/subvol-403-disk-0")),
            Some((403, "/".to_string()))
        );
        assert_eq!(parse_lxc_subvol_path(Path::new("/home/orca/aeneas")), None);
    }
}
