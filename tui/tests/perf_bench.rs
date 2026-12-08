//! Full-UI and editor frame performance benchmark suite.
//!
//! Run with:
//! `CARGO_BUILD_JOBS=2 cargo test --release --test perf_bench -- --nocapture`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;

use dq_tui::app::{App, AppPaths};
use dq_tui::editor::highlight::{HighlightCache, LanguageRegistry};
use dq_tui::editor::markdown::parse_markdown;
use dq_tui::editor::view::{build_view, scroll_by, total_rows};
use dq_tui::editor::Document;
use dq_tui::types::*;
use dq_tui::ui;

const FRAMES: usize = 200;

struct Stats {
    min_us: f64,
    median_us: f64,
    p95_us: f64,
    mean_us: f64,
}

fn compute_stats(mut samples_ns: Vec<u128>) -> Stats {
    samples_ns.sort_unstable();
    let n = samples_ns.len().max(1);
    let min_us = samples_ns[0] as f64 / 1_000.0;
    let median_us = samples_ns[n / 2] as f64 / 1_000.0;
    let p95_idx = ((n * 95) / 100).min(n - 1);
    let p95_us = samples_ns[p95_idx] as f64 / 1_000.0;
    let sum: u128 = samples_ns.iter().sum();
    let mean_us = (sum as f64 / n as f64) / 1_000.0;
    Stats { min_us, median_us, p95_us, mean_us }
}

fn print_stats(name: &str, samples_ns: Vec<u128>) -> Stats {
    let s = compute_stats(samples_ns);
    println!(
        "[perf] {name:<48} min={:8.1} µs  median={:8.1} µs  p95={:8.1} µs  mean={:8.1} µs",
        s.min_us, s.median_us, s.p95_us, s.mean_us
    );
    s
}

fn key_ev(code: KeyCode, modifiers: KeyModifiers) -> AppEvent {
    AppEvent::Term(Event::Key(KeyEvent::new(code, modifiers)))
}

fn mouse_ev(kind: MouseEventKind, column: u16, row: u16) -> AppEvent {
    AppEvent::Term(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }))
}

fn draw_app_frame(app: &mut App, term: &mut Terminal<TestBackend>) {
    let state = app.render_state();
    let mut hit = HitMap::default();
    term.draw(|f| {
        hit = ui::render(f, &state);
    })
    .expect("draw");
    app.set_hitmap(hit);
}

fn build_large_rust_source(lines: usize) -> String {
    let mut s = String::with_capacity(lines * 56);
    for i in 0..lines {
        if i % 20 == 0 {
            s.push_str(&format!("pub fn compute_item_{i}(val: usize) -> usize {{\n"));
        } else if i % 20 == 19 {
            s.push_str("}\n");
        } else {
            s.push_str(&format!("    let acc_{i}: usize = val.wrapping_add({i}); // step {i}\n"));
        }
    }
    s
}

fn build_flat_log_source(lines: usize) -> String {
    let mut s = String::with_capacity(lines * 64);
    for i in 0..lines {
        s.push_str(&format!("2026-12-08T04:00:00Z INFO worker=core req={i} status=200 latency_us=42\n"));
    }
    s
}

fn setup_tree_project(dirs: usize, files_per_dir: usize, dirty_count: usize) -> (TempDir, TempDir, PathBuf, GitRepoState) {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let mut expanded = Vec::with_capacity(dirs);
    let mut status_map: HashMap<PathBuf, FileStatus> = HashMap::with_capacity(dirty_count);

    let big_rs = proj.path().join("big_main.rs");
    std::fs::write(&big_rs, build_large_rust_source(10_000)).unwrap();

    for d in 0..dirs {
        let dir_path = proj.path().join(format!("pkg_{d:03}"));
        std::fs::create_dir(&dir_path).unwrap();
        expanded.push(dir_path.to_string_lossy().into_owned());
        for f in 0..files_per_dir {
            let fp = dir_path.join(format!("mod_{f:02}.rs"));
            std::fs::write(&fp, b"pub fn x() -> u32 { 1 }\n").unwrap();
            if status_map.len() < dirty_count {
                let st = match (d + f) % 3 {
                    0 => FileStatus::Modified,
                    1 => FileStatus::Added,
                    _ => FileStatus::Untracked,
                };
                status_map.insert(fp, st);
            }
        }
    }

    // Seed sessions.json so all directories start expanded.
    let mut sessions = SessionFile::new();
    sessions.insert(
        proj.path().to_string_lossy().into_owned(),
        SessionEntry {
            session: Session {
                tabs: vec![big_rs.to_string_lossy().into_owned()],
                active_path: Some(big_rs.to_string_lossy().into_owned()),
                expanded,
                sidebar: true,
            },
            touched_at: 1,
        },
    );
    std::fs::write(cfg.path().join("sessions.json"), serde_json::to_string(&sessions).unwrap()).unwrap();

    let repo = GitRepoState {
        in_repo: true,
        toplevel: Some(proj.path().to_path_buf()),
        repo_name: None,
        branch: Some("main".into()),
        upstream: Some(Upstream { name: Some("origin/main".into()), ahead: 1, behind: 0 }),
        status: status_map,
        ignored: Default::default(),
        changes: Vec::new(),
        merging: false,
    };

    (proj, cfg, big_rs, repo)
}

#[test]
fn bench_01_files_sidebar_scroll() {
    // 100 dirs × 49 files = 5,000 rows + 2,000 dirty git status entries + open 10,000-line Rust doc
    let (proj, cfg, _big_rs, repo) = setup_tree_project(100, 49, 2_000);
    let (tx, _rx) = mpsc::channel();
    let target = Target { root_dir: proj.path().to_path_buf(), open_file: None, line: None, col: None };
    let mut app = App::with_paths(target, EntryMode::Folder, tx, AppPaths::under(cfg.path()), false);
    app.handle(AppEvent::Term(Event::Resize(120, 36)));
    app.handle(AppEvent::Bg(Box::new(BgMessage::GitState(repo))));
    // Keep focus in Files sidebar.
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    draw_app_frame(&mut app, &mut term);

    // 1a. Down key scrolling (200 frames)
    let mut down_samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let t0 = Instant::now();
        if app.handle(key_ev(KeyCode::Down, KeyModifiers::NONE)) {
            draw_app_frame(&mut app, &mut term);
        }
        down_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("01a. sidebar Down (5k tree, 2k git, 10k doc)", down_samples);

    // 1b. MouseScrollDown over sidebar (200 frames)
    let mut wheel_samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let t0 = Instant::now();
        if app.handle(mouse_ev(MouseEventKind::ScrollDown, 10, 10)) {
            draw_app_frame(&mut app, &mut term);
        }
        wheel_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("01b. sidebar MouseScrollDown (5k tree, 2k git)", wheel_samples);

    // 1c. MouseMoved across editor area (200 frames)
    let mut move_samples = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let t0 = Instant::now();
        let col = 50 + (i % 40) as u16;
        let row = 5 + (i % 20) as u16;
        if app.handle(mouse_ev(MouseEventKind::Moved, col, row)) {
            draw_app_frame(&mut app, &mut term);
        }
        move_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("01c. MouseMoved in editor (5k tree, 2k git)", move_samples);
}

#[test]
fn bench_02_files_sidebar_scroll_with_preview() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    for i in 0..250 {
        let p = proj.path().join(format!("file_{i:03}.rs"));
        if i < 5 {
            std::fs::write(&p, build_large_rust_source(2_000)).unwrap();
        } else {
            std::fs::write(&p, b"pub fn quick() -> usize { 42 }\n").unwrap();
        }
    }
    let (tx, _rx) = mpsc::channel();
    let target = Target { root_dir: proj.path().to_path_buf(), open_file: None, line: None, col: None };
    let mut app = App::with_paths(target, EntryMode::Folder, tx, AppPaths::under(cfg.path()), false);
    app.handle(AppEvent::Term(Event::Resize(120, 36)));
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    draw_app_frame(&mut app, &mut term);

    // Open quick-look preview with Space on file_000.rs (2,000 lines).
    app.handle(key_ev(KeyCode::Char(' '), KeyModifiers::NONE));
    draw_app_frame(&mut app, &mut term);

    // Scroll preview / sidebar wheel while preview is open (same file stayed open).
    let mut samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let t0 = Instant::now();
        if app.handle(mouse_ev(MouseEventKind::ScrollDown, 60, 10)) {
            draw_app_frame(&mut app, &mut term);
        }
        samples.push(t0.elapsed().as_nanos());
    }
    print_stats("02. preview open MouseScrollDown (2k rs file)", samples);
}

#[test]
fn bench_03_editor_20k_scroll_and_typing() {
    let reg = LanguageRegistry::builtin();
    let lang = reg.by_name("rust").unwrap();
    let src = build_large_rust_source(20_000);
    let mut doc = Document::new(&src);

    // Cold highlight via HighlightCache
    let mut cache = HighlightCache::new();
    let t_cold = Instant::now();
    let _ = cache.highlight(&reg, &lang, doc.version(), doc.lines());
    println!(
        "[perf] {:<48} {:8.1} µs",
        "03a. HighlightCache cold (20k Rust lines)",
        t_cold.elapsed().as_nanos() as f64 / 1_000.0
    );

    let dec = Decorations {
        diagnostics: (0..200)
            .map(|i| Diagnostic {
                path: "big.rs".into(),
                line: i * 100,
                col: 4,
                end_line: i * 100,
                end_col: 12,
                severity: if i % 3 == 0 { Severity::Error } else { Severity::Warning },
                message: "unused variable".into(),
                source: Some("rustc".into()),
                code: None,
            })
            .collect(),
        git: (0..500).map(|i| GitLineMark { line: i * 40, kind: LineChangeKind::Modified }).collect(),
        ..Decorations::default()
    };

    let theme = Arc::new(ui::theme::resolve(&ui::theme::github_dark(), false, None));
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();

    // 3b. Editor build_view + ui::render scroll (wrap = true)
    let opts_wrap = ViewOptions {
        width: 80,
        height: 32,
        wrap: true,
        tab_size: 2,
        scroll_past_end: true,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll::default();
    let mut wrap_samples = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let t0 = Instant::now();
        doc.apply(EditCommand::SetCursor { pos: CursorPos::new(i * 50, 8), extend: false });
        let hl = cache.highlight(&reg, &lang, doc.version(), doc.lines());
        let view = build_view(Path::new("big.rs"), &doc, Some(hl), &dec, &opts_wrap, &mut scroll);
        let state = minimal_render_state(theme.clone(), EditorSlot::Editor(view));
        term.draw(|f| {
            let _ = ui::render(f, &state);
        })
        .unwrap();
        wrap_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("03b. editor scroll+render (20k rs, wrap=on)", wrap_samples);

    // 3c. Editor typing (InsertChar + incremental HighlightCache + build_view)
    let mut type_samples = Vec::with_capacity(FRAMES);
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(10_000, 10), extend: false });
    for i in 0..FRAMES {
        let t0 = Instant::now();
        let ch = if i % 2 == 0 { 'a' } else { 'b' };
        doc.apply(EditCommand::InsertChar(ch));
        let hl = cache.highlight(&reg, &lang, doc.version(), doc.lines());
        let view = build_view(Path::new("big.rs"), &doc, Some(hl), &dec, &opts_wrap, &mut scroll);
        let _ = view.rows.len();
        type_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("03c. editor type+inc-hl+build_view (20k rs)", type_samples);

    // 3d. Flat unindented 50k-line log file build_view (stresses has_foldable cache!)
    let flat = Document::new(&build_flat_log_source(50_000));
    let empty_dec = Decorations::default();
    let mut flat_scroll = EditorScroll::default();
    let mut flat_samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let t0 = Instant::now();
        scroll_by(&flat, &opts_wrap, &mut flat_scroll, 3);
        let view = build_view(Path::new("server.log"), &flat, None, &empty_dec, &opts_wrap, &mut flat_scroll);
        let _ = view.rows.len();
        flat_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("03d. build_view+scroll_by (50k flat log)", flat_samples);

    let t_tot = Instant::now();
    let rows = total_rows(&flat, &opts_wrap);
    println!(
        "[perf] {:<48} {:8.1} µs (rows={rows})",
        "03e. total_rows (50k flat log, wrap=on)",
        t_tot.elapsed().as_nanos() as f64 / 1_000.0
    );
}

#[test]
fn bench_04_diff_page_5k_split_scroll() {
    let theme = Arc::new(ui::theme::resolve(&ui::theme::github_dark(), false, None));
    let mut rows = Vec::with_capacity(5_000);
    for f in 0..50 {
        rows.push(DiffRow::FileHeader {
            file: f,
            rel: format!("src/module_{f:02}/handler.rs"),
            old_rel: None,
            status: FileStatus::Modified,
            added: 45,
            removed: 45,
            folded: false,
            viewed: None,
        });
        rows.push(DiffRow::HunkHeader { file: f, text: "@@ -10,50 +10,50 @@ fn process()".into() });
        for l in 0..98 {
            let left = DiffLine {
                kind: if l % 3 == 0 { DiffLineKind::Removed } else { DiffLineKind::Context },
                old_no: Some(l + 10),
                new_no: None,
                text: format!("    let old_val_{l} = compute_something_long_enough_to_wrap_on_split({l});"),
                words: if l % 3 == 0 { vec![WordSpan { start: 8, end: 18 }] } else { Vec::new() },
            };
            let right = DiffLine {
                kind: if l % 3 == 0 { DiffLineKind::Added } else { DiffLineKind::Context },
                old_no: None,
                new_no: Some(l + 10),
                text: format!("    let new_val_{l} = compute_something_long_enough_to_wrap_on_split({l});"),
                words: if l % 3 == 0 { vec![WordSpan { start: 8, end: 18 }] } else { Vec::new() },
            };
            rows.push(DiffRow::Split { file: f, left: Some(left), right: Some(right) });
        }
    }

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();

    for wrap in [false, true] {
        let mut page = DiffPageState {
            kind: PageKind::AllChanges,
            title: "Uncommitted changes".into(),
            subtitle: None,
            layout: DiffLayout::Split,
            rows: rows.clone(),
            scroll: 0,
            cursor: 0,
            empty: String::new(),
            loading: false,
            keys: vec![("r".into(), "refresh".into())],
            esc_label: "close".into(),
            wrap,
        };
        let mut samples = Vec::with_capacity(FRAMES);
        for i in 0..FRAMES {
            page.cursor = (i * 10).min(page.rows.len() - 1);
            page.scroll = page.cursor.saturating_sub(5);
            let t0 = Instant::now();
            let state = minimal_render_state(theme.clone(), EditorSlot::Page(PageState::Diff(page.clone())));
            term.draw(|f| {
                let _ = ui::render(f, &state);
            })
            .unwrap();
            samples.push(t0.elapsed().as_nanos());
        }
        let label = if wrap {
            "04b. DiffPage 5k split scroll (wrap=on)"
        } else {
            "04a. DiffPage 5k split scroll (wrap=off)"
        };
        print_stats(label, samples);
    }
}

#[test]
fn bench_05_picker_10k_and_markdown_500_blocks() {
    let theme = Arc::new(ui::theme::resolve(&ui::theme::github_dark(), false, None));
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();

    // 5a. 10,000-file Ctrl+P ListOverlay scroll
    let items: Vec<ListItem> = (0..10_000)
        .map(|i| ListItem {
            label: format!("component_{i:04}.tsx"),
            detail: format!("src/features/group_{:02}/sub", i / 100),
            hint: String::new(),
            checked: false,
            has_children: false,
            matched: vec![0, 1, 2],
        })
        .collect();
    let mut list = ListOverlay {
        kind: ListKind::Files,
        title: " Open file ".into(),
        query: TextField { value: "com".into(), cursor: 3, placeholder: String::new() },
        trail: Vec::new(),
        items,
        selected: 0,
        scroll: 0,
        empty: "No matching files".into(),
    };
    let mut picker_samples = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        list.selected = i * 5;
        list.scroll = list.selected.saturating_sub(4);
        let t0 = Instant::now();
        let mut state = minimal_render_state(
            theme.clone(),
            EditorSlot::Welcome(WelcomeState {
                version: VERSION.into(),
                root_name: "bench".into(),
                branch: Some("main".into()),
                keys: Vec::new(),
            }),
        );
        state.overlays.push(OverlayState::List(list.clone()));
        term.draw(|f| {
            let _ = ui::render(f, &state);
        })
        .unwrap();
        picker_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("05a. Ctrl+P ListOverlay (10k items, ui+clone)", picker_samples);

    // 5b. 500-block Markdown parse + render scroll
    let reg = LanguageRegistry::builtin();
    let mut md_text = String::with_capacity(64 * 1024);
    for i in 0..100 {
        md_text.push_str(&format!("# Section {i}\n\n"));
        md_text.push_str("Paragraph with **bold**, *italic*, `inline_code`, and [link](https://example.com).\n\n");
        md_text.push_str("- [x] First task item\n- [ ] Second task item\n\n");
        md_text.push_str("```rust\nfn demo() -> usize { 42 }\n```\n\n");
        md_text.push_str("> A quoted block line for testing wrapping.\n\n");
    }
    let t_parse = Instant::now();
    let blocks = parse_markdown(&md_text, &reg);
    println!(
        "[perf] {:<48} {:8.1} µs (blocks={})",
        "05b. parse_markdown (500+ blocks)",
        t_parse.elapsed().as_nanos() as f64 / 1_000.0,
        blocks.len()
    );

    let mut md_samples = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let t0 = Instant::now();
        let state = minimal_render_state(
            theme.clone(),
            EditorSlot::Markdown(MarkdownViewState {
                path: PathBuf::from("README.md"),
                name: "README.md".into(),
                blocks: blocks.clone(),
                scroll: i * 3,
            }),
        );
        term.draw(|f| {
            let _ = ui::render(f, &state);
        })
        .unwrap();
        md_samples.push(t0.elapsed().as_nanos());
    }
    print_stats("05c. MarkdownView render scroll (500+ blocks)", md_samples);
}

fn minimal_render_state(theme: Arc<ResolvedTheme>, slot: EditorSlot) -> RenderState {
    RenderState {
        theme,
        layout: LayoutState {
            sidebar_visible: false,
            sidebar_position: SidebarPosition::Left,
            sidebar_width: 30,
            resizing: false,
        },
        focus: Focus::Editor,
        sidebar: SidebarState {
            view: SidebarView::Files,
            focused: false,
            review_count: 0,
            body: SidebarBody::Files(FileTreeState {
                root_name: "bench".into(),
                rows: Vec::new(),
                cursor: None,
                scroll: 0,
                can_collapse: false,
                sort: TreeSort::Name,
                show_sizes: true,
            }),
        },
        tabs: TabStripState {
            tabs: Vec::new(),
            active: None,
            scroll_x: 0,
            can_back: false,
            can_forward: false,
            markdown: None,
        },
        breadcrumbs: None,
        slot,
        status: StatusBarState {
            server_label: None,
            message: None,
            busy: None,
            vim_mode: None,
            repo: None,
            branch: Some("main".into()),
            ahead: 0,
            behind: 0,
            changed: 0,
            problems: None,
            dirty: false,
            cursor: None,
            line_count: None,
            filetype: Some("rust".into()),
            hints: Vec::new(),
        },
        overlays: Vec::new(),
        mouse: None,
    }
}
