//! argv → [`CliCommand`]. Mirrors druk's `src/index.tsx` + `src/core/cli.ts`.

use std::path::{Component, Path, PathBuf};

use crate::types::{CliCommand, CliError, EntryMode, Target, VERSION};

/// Printed verbatim by `-h` / `--help`.
pub const HELP: &str = "dq-tui — terminal code editor

Usage: dq-tui [path]
       dq-tui diffs [path]
       dq-tui update

  path            file or directory to open (default: the current directory)
  diffs           open on the uncommitted changes, sidebar hidden
  update          upgrade dq-tui itself, however it was installed

Options:
  -h, --help      show this help
  -v, --version   show the version
";

/// `args` excludes argv[0]. Order of checks (as druk): `args[0]` is `-h/--help` →
/// Help, `-v/--version` → Version, `update` → Update, `diffs` → Diffs mode with
/// `args[1]` as path; otherwise `args[0]` is the path. Missing path →
/// `Err(CliError::NoSuchPath(arg))`. Folder → `EntryMode::Folder`; file (incl.
/// `file:line[:col]`, lazy regex `^(.+?):(\d+)(?::(\d+))?$`, 1-indexed → 0-indexed)
/// → `EntryMode::SingleFile`. Diffs mode drops `open_file/line/col`.
pub fn parse_args(args: &[String], cwd: &Path) -> Result<CliCommand, CliError> {
    let first = args.first().map(String::as_str);
    match first {
        Some("-h" | "--help") => return Ok(CliCommand::Help),
        Some("-v" | "--version") => return Ok(CliCommand::Version),
        Some("update") => return Ok(CliCommand::Update),
        _ => {}
    }
    let diffs = first == Some("diffs");
    let arg = if diffs { args.get(1) } else { args.first() }.map(String::as_str);
    let Some(target) = resolve_target(arg, cwd) else {
        // druk prints `${arg}`, which is the literal "undefined" when absent; a missing
        // cwd is the only way to get here without an argument, so print it instead.
        let shown = arg.map(str::to_string).unwrap_or_else(|| cwd.display().to_string());
        return Err(CliError::NoSuchPath(shown));
    };
    if diffs {
        let target = Target { open_file: None, line: None, col: None, ..target };
        return Ok(CliCommand::Open { target, mode: EntryMode::Diffs });
    }
    let mode = if target.open_file.is_some() { EntryMode::SingleFile } else { EntryMode::Folder };
    Ok(CliCommand::Open { target, mode })
}

/// Lexical `path.resolve(cwd, arg)`: joins and folds `.` / `..` without touching disk.
fn resolve_path(cwd: &Path, arg: &str) -> PathBuf {
    let joined = if arg.is_empty() { cwd.to_path_buf() } else { cwd.join(arg) };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from(".") } else { out }
}

fn parent_dir(file: &Path) -> PathBuf {
    file.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Candidate `file:line[:col]` splits in lazy order (earliest colon first, matching
/// `^(.+?):(\d+)(?::(\d+))?$`, falling back to later colons if the earlier path doesn't exist).
fn split_positions(arg: &str) -> Vec<(&str, usize, Option<usize>)> {
    let parse = |s: &str| -> Option<usize> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Saturate absurd numbers instead of failing: `x:99999999999999999999`.
        Some(s.parse::<usize>().unwrap_or(usize::MAX))
    };
    let mut out = Vec::new();
    for (i, _) in arg.char_indices().filter(|&(_, c)| c == ':') {
        if i == 0 {
            continue;
        }
        let (file, rest) = (&arg[..i], &arg[i + 1..]);
        let mut parts = rest.splitn(2, ':');
        let Some(line) = parts.next().and_then(parse) else { continue };
        match parts.next() {
            None => out.push((file, line, None)),
            Some(col) => {
                if let Some(col) = parse(col) {
                    out.push((file, line, Some(col)));
                }
            }
        }
    }
    out
}

/// `druk [arg]` resolution relative to `cwd`; None when nothing exists there.
pub fn resolve_target(arg: Option<&str>, cwd: &Path) -> Option<Target> {
    let raw = arg.unwrap_or(".");
    let target = resolve_path(cwd, raw);
    if target.exists() {
        if target.is_dir() {
            return Some(Target { root_dir: target, open_file: None, line: None, col: None });
        }
        let root_dir = parent_dir(&target);
        return Some(Target { root_dir, open_file: Some(target), line: None, col: None });
    }
    for (file, line, col) in split_positions(arg.unwrap_or("")) {
        let file = resolve_path(cwd, file);
        if file.exists() && !file.is_dir() {
            return Some(Target {
                root_dir: parent_dir(&file),
                open_file: Some(file),
                line: Some(line.saturating_sub(1)),
                col: col.map(|c| c.saturating_sub(1)),
            });
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Install {
    Cargo,
    Brew,
    Script,
    Other,
}

fn detect_install(exe: &str, home: &str) -> Install {
    let has = |needle: &str| exe.contains(needle);
    if has("/.cargo/bin/") || std::env::var_os("CARGO_HOME").is_some_and(|h| {
        let h = h.to_string_lossy().to_string();
        !h.is_empty() && exe.starts_with(&h)
    }) {
        return Install::Cargo;
    }
    if has("/Cellar/") || has("/homebrew/") || has("/linuxbrew/") {
        return Install::Brew;
    }
    if !home.is_empty() && exe.starts_with(&format!("{home}/.dq-tui")) {
        return Install::Script;
    }
    Install::Other
}

const RELEASES_URL: &str = "https://github.com/revofusion/disk-query/releases/latest";

/// Text printed by `dq-tui update`: how this binary was installed (cargo / path) and the
/// command that upgrades it. Never runs anything.
pub fn update_instructions() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "dq-tui".into());
    let home = std::env::var("HOME").unwrap_or_default();
    let (how, command) = match detect_install(&exe, &home) {
        Install::Cargo => ("Installed with cargo.", "cargo install --locked --force dq-tui"),
        Install::Brew => ("Installed with Homebrew.", "brew upgrade disk-query"),
        Install::Script => ("Installed by the install script.", "curl -fsSL https://raw.githubusercontent.com/revofusion/disk-query/main/install.sh | sh"),
        Install::Other => (
            "Installed from a release or a local build.",
            "cargo install --locked --force --path <disk-query/tui checkout>",
        ),
    };
    format!(
        "dq-tui {VERSION} ({exe})\n{how}\n\nTo upgrade, run:\n  {command}\n\nReleases: {RELEASES_URL}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn flags() {
        let cwd = std::env::temp_dir();
        assert_eq!(parse_args(&s(&["-h"]), &cwd), Ok(CliCommand::Help));
        assert_eq!(parse_args(&s(&["--help", "x"]), &cwd), Ok(CliCommand::Help));
        assert_eq!(parse_args(&s(&["-v"]), &cwd), Ok(CliCommand::Version));
        assert_eq!(parse_args(&s(&["--version"]), &cwd), Ok(CliCommand::Version));
        assert_eq!(parse_args(&s(&["update"]), &cwd), Ok(CliCommand::Update));
        // Only args[0] is a flag.
        assert!(matches!(parse_args(&s(&["missing", "-h"]), &cwd), Err(CliError::NoSuchPath(_))));
    }

    #[test]
    fn help_text_exact() {
        assert!(HELP.starts_with("dq-tui — terminal code editor\n\nUsage: dq-tui [path]\n"));
        assert!(HELP.ends_with("  -v, --version   show the version\n"));
    }

    #[test]
    fn folder_default_and_relative() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("sub")).unwrap();
        let got = parse_args(&[], root).unwrap();
        assert_eq!(
            got,
            CliCommand::Open {
                target: Target { root_dir: root.to_path_buf(), open_file: None, line: None, col: None },
                mode: EntryMode::Folder
            }
        );
        let got = parse_args(&s(&["sub/../sub/."]), root).unwrap();
        let CliCommand::Open { target, mode } = got else { panic!() };
        assert_eq!(target.root_dir, root.join("sub"));
        assert_eq!(mode, EntryMode::Folder);
    }

    #[test]
    fn single_file_and_position() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.ts"), "x").unwrap();
        let CliCommand::Open { target, mode } = parse_args(&s(&["a.ts"]), root).unwrap() else { panic!() };
        assert_eq!(mode, EntryMode::SingleFile);
        assert_eq!(target.open_file, Some(root.join("a.ts")));
        assert_eq!(target.root_dir, root.to_path_buf());
        assert_eq!((target.line, target.col), (None, None));

        let CliCommand::Open { target, .. } = parse_args(&s(&["a.ts:42:7"]), root).unwrap() else { panic!() };
        assert_eq!((target.line, target.col), (Some(41), Some(6)));
        let CliCommand::Open { target, .. } = parse_args(&s(&["a.ts:1"]), root).unwrap() else { panic!() };
        assert_eq!((target.line, target.col), (Some(0), None));
        let CliCommand::Open { target, .. } = parse_args(&s(&["a.ts:0:0"]), root).unwrap() else { panic!() };
        assert_eq!((target.line, target.col), (Some(0), Some(0)));
    }

    #[test]
    fn colon_in_filename_prefers_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("x:1"), "x").unwrap();
        // The literal file exists: it wins.
        let CliCommand::Open { target, .. } = parse_args(&s(&["x:1"]), root).unwrap() else { panic!() };
        assert_eq!(target.open_file, Some(root.join("x:1")));
        assert_eq!(target.line, None);
        // `x:1:5` — lazy: file `x` (missing) fails, then `x:1` with line 5.
        let CliCommand::Open { target, .. } = parse_args(&s(&["x:1:5"]), root).unwrap() else { panic!() };
        assert_eq!(target.open_file, Some(root.join("x:1")));
        assert_eq!(target.line, Some(4));
    }

    #[test]
    fn position_on_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("d")).unwrap();
        assert_eq!(
            parse_args(&s(&["d:3"]), dir.path()),
            Err(CliError::NoSuchPath("d:3".into()))
        );
    }

    #[test]
    fn missing_path_error_text() {
        let dir = tempfile::tempdir().unwrap();
        let err = parse_args(&s(&["nope.txt"]), dir.path()).unwrap_err();
        assert_eq!(err.to_string(), "dq-tui: no such file or directory: nope.txt");
    }

    #[test]
    fn diffs_mode_drops_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.ts"), "x").unwrap();
        let got = parse_args(&s(&["diffs"]), root).unwrap();
        assert_eq!(
            got,
            CliCommand::Open {
                target: Target { root_dir: root.to_path_buf(), open_file: None, line: None, col: None },
                mode: EntryMode::Diffs
            }
        );
        let CliCommand::Open { target, mode } = parse_args(&s(&["diffs", "a.ts:3"]), root).unwrap() else {
            panic!()
        };
        assert_eq!(mode, EntryMode::Diffs);
        assert_eq!(target, Target { root_dir: root.to_path_buf(), open_file: None, line: None, col: None });
        assert!(parse_args(&s(&["diffs", "missing"]), root).is_err());
    }

    #[test]
    fn absolute_path_arg() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.rs");
        fs::write(&file, "").unwrap();
        let t = resolve_target(Some(file.to_str().unwrap()), Path::new("/")).unwrap();
        assert_eq!(t.open_file, Some(file));
    }

    #[test]
    fn update_text() {
        let text = update_instructions();
        assert!(text.contains(VERSION));
        assert!(text.ends_with('\n'));
        assert_eq!(detect_install("/Users/x/.cargo/bin/dq-tui", "/Users/x"), Install::Cargo);
        assert_eq!(detect_install("/opt/homebrew/Cellar/dq-tui/1/bin/dq-tui", "/Users/x"), Install::Brew);
        assert_eq!(detect_install("/Users/x/.dq-tui/bin/dq-tui", "/Users/x"), Install::Script);
    }
}
