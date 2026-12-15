# Disk Query (`dq`)

Fast full-disk & Git file tree indexer with instant queries, fuzzy search, content grep, snapshot growth diffs, and live incremental updates.

![dq tree, dq top and dq find on a home directory](docs/images/dq-cli.png)

![dq tui: explorer sorted by dq-indexed folder sizes next to the editor](docs/images/dq-tui.png)

![dq tui diffs: side-by-side review of uncommitted changes](docs/images/dq-tui-diffs.png)

## Features

**Scanning**
- Native fast paths per OS: `getattrlistbulk` on macOS, `io_uring` + `statx` on Linux, the raw NTFS `$MFT` on Windows (when elevated). The result is a persistent mmap index answering queries in under a millisecond.
- Indexes stay non-overlapping: rescanning a subfolder refreshes it in place, scanning a parent replaces the narrower indexes, and queries pick the covering index automatically.
- `dq scan --git` indexes a repository from Git metadata and respects nested `.gitignore` files; `--tracked-only` snapshots tracked files in milliseconds.
- Private folders (`.ssh`, `.gnupg`, `.aws`, keychains, password managers, Mail, Messages) and macOS TCC-protected folders are skipped by default, so their names never enter the index and watchers never trigger permission prompts. Scan one explicitly or pass `--include-private`; extra ignores go in `~/.config/dq/ignore`.

**Search**
- `dq find`: substring search over names, with size and file/folder filters.
- `dq fuzzy`: typo-tolerant, path-aware fuzzy file search.
- `dq grep-index` + `dq grep`: content search through a trigram index about 5% of the source size.
- `dq git-status`: parallel modified, deleted and untracked detection for large repositories.

**Disk usage** (every command has `--json`)
- `dq top` / `dq tree`: largest files and folders under any path.
- `dq diff`: what grew or shrank since the last scan, or over the last `24h` / `7d` from rolling snapshots (`dq history`).
- `dq recent`: folders with the most new writes, with no snapshots needed.
- `dq stale`: the largest folders untouched for N days.
- `dq reclaim`: the space deleting a folder would actually free, accounting for hardlinks, APFS clones, Btrfs/XFS reflinks and ZFS snapshots.

**Always live**
- `dq scan` installs a background watcher (launchd on macOS, systemd on Linux) that keeps the index current from filesystem events and records history snapshots. Use `--no-watch` for a one-shot scan; manage watchers with `dq service`.

**Also built in**
- `dq tui`: a terminal code editor whose explorer shows dq folder sizes, with Git diffs, search and LSP ([below](#terminal-code-editor-dq-tui)).
- `dq sync`: low-bandwidth bidirectional folder sync over SSH, one-shot or live.

## Install

### Homebrew (macOS & Linux)

```bash
brew install revofusion/tap/disk-query
```

Installs `dq` from the prebuilt release binaries. Update it with `brew upgrade disk-query`; `dq update` defers to Homebrew for a Homebrew install.

### Quick install (no Rust required)

**macOS & Linux:**
```bash
curl -fsSL https://raw.githubusercontent.com/revofusion/disk-query/main/install.sh | sh
```

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/revofusion/disk-query/main/install.ps1 | iex
```

Installs a prebuilt `dq` binary to `~/.local/bin/dq` on macOS/Linux (`%LOCALAPPDATA%\dq\bin\dq.exe` on Windows; override with `DQ_INSTALL_DIR` or pin a release with `DQ_VERSION`).

### With Cargo

```bash
cargo install --git https://github.com/revofusion/disk-query
```

Or build locally from a clone:

```bash
cargo build --release   # binary at ./target/release/dq
```

### Cross-machine deployment note (macOS 27.0 beta)

macOS 27.0 intermittently SIGKILLs linker-signed Rust binaries — even trivial
ones, before `main` runs. When deploying to those hosts, strip and re-sign
adhoc on the target machine:

```bash
xcrun strip dq && codesign -s - --force dq
```

macOS 27.2+ is unaffected.


## Usage

```bash
# Scan once — auto-installs the background live watcher (use --no-watch to skip)
dq scan ~
dq scan ~/Projects/repo --git --tracked-only   # isolated repo index (never touches disk index)
dq indexes                                     # list all cached tree & repo indexes
dq service status                              # check active background watcher(s)

# Disk usage & server-ops analytics (all support --json; auto-selects the covering index)
dq top ~ -n 20
dq tree ~ --depth 2 --limit 10
dq diff --min-delta 100M --json            # what grew/shrank since last scan
dq diff --since 24h --min-delta 100M       # what grew/shrank over the last 24h (or 7d)
dq history                                 # list rolling snapshots
dq recent --since 24h --min-size 100M      # largest folders with recent writes (no history needed)
dq stale --days 7 --min-size 100M --json   # biggest untouched folders
dq reclaim ~/caches/model --json           # true space freed (hardlink + CoW + snapshot aware)

# File search, fuzzy search, Git status, and content grep
dq find ".gguf" --min-size 100M
dq fuzzy "engine/main.rs" --files -n 20
dq git-status ~/Projects/repo --json
dq grep-index && dq grep "BlockHeader" -n 50 --json

# Incremental updates & compaction
dq update /
dq update /data --zfs-dataset tank/data
dq watch / --interval 120
dq compact
```

Use `-i <path>` to target a specific `.dqi` file, `-x` (`--one-file-system`) to stay on one mount, and `-j <N>` to pin worker threads.

---

## Benchmarks (Matched Cores)

### 1. Full-Tree Disk Scan — macOS APFS (1.23M nodes, 165 GiB, all tools pinned to **12 threads**)

| Tool | Time (`12` threads) | vs `dq` | Output | Follow-up `top` / `find` |
|---|---:|---:|---|---:|
| **`dq -j 12`** | **`3.94s` walk / `4.31s` total** | **`1.0×`** | **Persistent `.dqi` + `.meta` + `.fmask` mmap index** | **`98 µs` `top` / `1.39 ms` `find`** |
| `dua -t 12` (v3.1.0) | `5.95s` | `1.4× slower` | Top-level aggregate only | re-walk |
| `dumac` (`RAYON_NUM_THREADS=12`) | `7.54s` | `1.7× slower` | Single total size only | re-walk |
| `diskus -j 12` (v0.9.0) | `20.72s` | `4.8× slower` | Single total size only | re-walk |
| `dust -T 12` (v1.2.8) | `30.46s` | `7.1× slower` | Printed tree only | re-walk |
| `ncdu` v2.9.2 (Zig, 1 thread) | `42.82s` | `9.9× slower` | JSON dump (`87 MiB`) | re-parse JSON |
| `gdu` (`GOMAXPROCS=12`, v5.39.0) | `43.54s` | `10.1× slower` | In-memory tree only | re-walk |
| `/usr/bin/du -sk` (1 thread) | `50.89s` | `11.8× slower` | Single total size | re-walk |

### 2. Full-Tree Disk Scan — Linux NVMe ZFS (8.75M nodes, 537 GiB, all tools pinned to **16 threads**)

| Tool | Time (`16` threads) | vs `dq` | Output | Follow-up `top` / `find` / `fuzzy` |
|---|---:|---:|---|---:|
| **`dq -j 16`** | **`7.18s` walk / `10.22s` total** | **`1.0×`** | **Persistent `.dqi` + `.meta` + `.fmask` (`685 MiB`)** | **`55 µs` `top` / `10.9 ms` `find` / `7.3 ms` `fuzzy`** |
| `gdu` (`GOMAXPROCS=16`, v5.39.0) | `21.15s` | `2.1× slower` | In-memory tree only | re-walk |
| `diskus -j 16` (v0.9.0) | `24.10s` | `2.4× slower` | Single total size only | re-walk |
| `dua -t 16` (v3.1.0) | `34.86s` | `3.4× slower` | Top-level aggregate only | re-walk |
| `dust -t 16` (v1.2.8) | `189.99s` | `18.6× slower` | Printed tree only | re-walk |
| `GNU du -skx` (1 thread) | `225.40s` | `22.1× slower` | Single total size | re-walk |

### 3. File Search & Fuzzy Search — macOS APFS (1.23M nodes, **12 threads**)

| Query | **`dq fuzzy`** (`.fmask` v2) | Speedup vs `fff` | `fff` (`neo_frizbee`, 1.07M files) | `dq find` (SIMD substr) |
|---|---:|---:|---:|---:|
| `Cargo.toml` | **`2.47 ms`** (`0.80 ms` on 58k git) | **`5.5× faster`** | `13.62 ms` | `1.39 ms` |
| `main.rs` | **`2.37 ms`** (`0.72 ms` on 58k git) | **`32.7× faster`** | `77.54 ms` | `1.59 ms` |
| `config` | **`4.18 ms`** (`0.78 ms` on 58k git) | **`12.8× faster`** | `53.44 ms` | `2.16 ms` |

*(In-process mmap timings; `fff` exact-parity full scan on the same 1.07M-file tree took `5.63s` with its Zig `zlob` walker vs `dq` `3.94s` walk / `4.31s` total — `1.3×` faster.)*

### 4. Git Indexing, `git-status`, Content `grep`, and Ops Analytics (macOS **12 threads** / Linux **16 threads**)

| Operation | **`dq`** | Speedup | Baseline (matched cores) | Notes |
|---|---:|---:|---:|---|
| Git repo indexing (`Ethereum`, 58k tracked, macOS) | **`87 ms`** (`10 ms` walk, `--tracked-only`) | **`6.2×` vs `fff` / `2.2×` vs `fd`** | `fff` (`ripgrep`): `543 ms` / `fd -j 12`: `193 ms` | Zero-walk `.git/index` mmap |
| Git repo indexing (`rust-closure-proofs`, 60k, Linux) | **`46 ms`** (`22 ms` walk, `--tracked-only`) | **`10.0×` vs `--git`** | `dq --git` (with untracked): `459 ms` | `2.93M entries/sec` |
| `git status` (`erigon` 8.5k macOS / 60k Linux) | **`38 ms` / `50 ms`** | **`0.9×–4.8× faster`** | `git status --porcelain`: `35–183 ms` | Exact parity |
| Content grep (`BlockHeader`, 46k files / `447 MiB`, macOS) | **`3.35 ms`** (`3.31 ms` on 60k Linux) | **`367×–1,368× faster`** | `rg -j 12`: `1,228–4,582 ms` | `.trigram` = **`20.47 MiB` (`4.58%` of source)** |
| Content grep (`ExecutionPayload`, macOS) | **`4.11 ms`** | **`244×–874× faster`** | `rg -j 12`: `1,001–3,593 ms` | Block postings + SIMD verify |
| Content grep (absent symbol, 0 hits, macOS) | **`0.81 ms`** | **`1,225×–2,653× faster`** | `rg -j 12`: `992–2,149 ms` | `0` candidate files opened |
| Snapshot `dq diff --json` (`1.23M` / `8.75M`) | **`3.12 ms` / `32.0 ms`** (`1.92 / 20.7 ms` `--since 24h`) | **`1,381×` / `319× faster`** | full re-scan (`4.31s` / `10.22s`) | Lockstep pruned DFS |
| `dq stale --days 7 --json` (`1.23M` / `8.75M`) | **`3.79 ms` / `34.5 ms`** | **`1,040×` / `208× faster`** | full walk (`3.94s` / `7.18s`) | Parallel dir rollup |
| `dq recent --since 24h --json` (`1.23M` / `8.75M`) | **`3.09 ms` / `23.9 ms`** | **`1,275×` / `300× faster`** | full walk (`3.94s` / `7.18s`) | Single-index recent writes |
| `dq reclaim --json` (macOS 81k APFS / Linux 6.45M ZFS) | **`691 ms` / `207 ms`** | **`6.2×` / `49.4× faster`** | full disk scan (`4.31s` / `10.22s`) | Live APFS CoW (`1,569` clones) + ZFS snapshots (`427 GiB`) |

---

## Terminal Code Editor (`dq tui`)

`dq` includes a built-in Rust + [Ratatui](https://github.com/ratatui/ratatui) terminal code editor under [`tui/`](./tui/README.md) (file tree, tabs, syntax highlighting for 25+ languages, Vim mode, fuzzy file picker, in-file & project search/replace, Git diffs/commit graph, review notes, Markdown preview, settings, and LSP support):

```bash
dq tui                  # open current directory in the terminal editor
dq tui src/main.rs:42:7 # open a file at line 42, column 7
dq tui diffs            # open straight on uncommitted Git changes
dq tui --help           # editor usage & flags
```

You can also build or run it standalone from `tui/` (`cargo run --manifest-path tui/Cargo.toml -- .` → binary `dq-tui`).

### Attribution & License (`tui/`)

The [`tui/`](./tui/) terminal editor (`dq tui` / `dq-tui`) was **heavily inspired by [`letstri/druk`](https://github.com/letstri/druk)** by **Valerii Strilets** (UX, TUI layout, color palettes, keybindings, and config/session/review schemas).

Its original MIT License is included in [`tui/LICENSE-DRUK`](./tui/LICENSE-DRUK):

> MIT License — Copyright (c) 2026 Valerii Strilets. See [`tui/LICENSE-DRUK`](./tui/LICENSE-DRUK) for the full license text.
