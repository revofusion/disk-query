# `dq tui` / `dq-tui` (Rust + Ratatui Terminal Code Editor)

A Rust + [Ratatui](https://github.com/ratatui/ratatui) terminal code editor built into Disk Query (`dq tui`), located at `disk-query/tui/` (crate `dq-tui`, standalone binary `dq-tui`).

## Features

- **Workspace & Files**: File explorer tree with git status marks (`M`/`A`/`U`/`D`), symlinks, range selection, cut/copy/paste/rename/delete, quick preview (`Space`), and resizable sidebar (`Ctrl+B`, `[`/`]`, mouse drag).
- **Editor**: Multi-tab editing with preview tabs, breadcrumbs, coalesced undo/redo, syntax highlighting across 25+ languages, indent guides, code folding, auto-pairs/auto-indent, line comment toggling, clipboard + OSC52 over SSH, and full Vim modal editing (`NORMAL`/`INSERT`/`VISUAL`, counts, operators, motions, text objects, registers).
- **Compact JSON**: A one-line (minified) `.json` file opens pretty-printed (2-space indent) and saves back compact in its original separator style (`","` or `", "`, `":"` or `": "`). This happens only when compacting the pretty text reproduces the file byte for byte; other JSON opens as-is. An edit that leaves the JSON invalid is saved as shown.
- **Search & Navigation**: Command palette (`F1` / `Ctrl+Opt+P`), fuzzy file picker (`Ctrl+P` / `Ctrl+O`, supporting `file:line:col`), key peek (`Ctrl+K`), in-file find/replace (`Ctrl+F`), and project-wide search/replace (`Ctrl+Opt+F`).
- **Git & Review**: Source control panel (`Ctrl+Opt+G`), inline & split Myers diffs (`dq tui diffs`), commit graph, branch switching/comparison, GitHub PR diff support via `gh`, and agent-compatible review notes (`Ctrl+Opt+R` / `Ctrl+Opt+A`, stored in `review.json`).
- **Customization**: GitHub Dark and GitHub Light themes, transparent terminal mode, Unicode icons, two-layer configuration (`~/.config/dq-tui/config.json` + `<project>/.dq-tui/settings.json`), session persistence (`sessions.json`), extension manifests, Markdown rendered preview (`Ctrl+Opt+M`), and best-effort LSP stdio client.

## Usage

Through `dq` (recommended):

```bash
dq tui                  # open current directory
dq tui src/main.rs:42:7 # open a file at line 42, column 7
dq tui diffs            # open uncommitted changes diff view
dq tui --help           # show usage
```

Or standalone from `tui/`:

```bash
cargo build --release     # binary at ./target/release/dq-tui
cargo run -- .            # open current directory
cargo run -- diffs        # open uncommitted changes diff view
```

## Attribution & License

This terminal code editor (`tui/` / `dq tui` / `dq-tui`) was **heavily inspired by [`letstri/druk`](https://github.com/letstri/druk)** by **Valerii Strilets** — including its UX, visual layout, color palettes, keybindings, configuration/session/review schemas, and feature design.

The original `druk` MIT License is included verbatim in [`LICENSE-DRUK`](./LICENSE-DRUK).
