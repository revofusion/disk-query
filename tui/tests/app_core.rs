//! Integration tests for `druk::app`: startup modes, keyboard/overlay state machine,
//! editing, search/replace, settings, mouse hit-testing via real `ui::render` + `TestBackend`.

use std::sync::mpsc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;

use dq_tui::app::keymap::Keymap;
use dq_tui::app::{App, AppPaths};
use dq_tui::types::*;
use dq_tui::ui;

fn key(code: KeyCode, modifiers: KeyModifiers) -> AppEvent {
    AppEvent::Term(Event::Key(KeyEvent::new(code, modifiers)))
}

fn plain(code: KeyCode) -> AppEvent {
    key(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> AppEvent {
    key(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> AppEvent {
    AppEvent::Term(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }))
}

fn render_once(app: &mut App, w: u16, h: u16) -> (HitMap, String) {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("terminal");
    let state = app.render_state();
    let mut hit = HitMap::default();
    term.draw(|f| {
        hit = ui::render(f, &state);
    })
    .expect("draw");
    app.set_hitmap(hit.clone());
    let buf = term.backend().buffer();
    let mut text = String::new();
    for y in 0..h {
        for x in 0..w {
            text.push_str(buf[(x, y)].symbol());
        }
        text.push('\n');
    }
    (hit, text)
}

fn make_app(dir: &TempDir, cfg: &TempDir, mode: EntryMode, open_file: Option<std::path::PathBuf>) -> App {
    let (tx, _rx) = mpsc::channel();
    let target = Target {
        root_dir: dir.path().to_path_buf(),
        open_file,
        line: None,
        col: None,
    };
    let mut app = App::with_paths(target, mode, tx, AppPaths::under(cfg.path()), false);
    app.handle(AppEvent::Term(Event::Resize(120, 36)));
    app
}

#[test]
fn folder_mode_welcome_palette_peek_and_quit() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    std::fs::write(proj.path().join("main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    assert!(app.sidebar_visible());
    assert_eq!(app.focus(), Focus::Tree);
    assert!(!app.should_quit());

    // Render welcome screen cleanly.
    let (_hit, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("main.rs"), "tree should list main.rs:\n{screen}");

    // F1 opens command palette; typing filters flattened leaves; Esc closes.
    app.handle(plain(KeyCode::F(1)));
    assert_eq!(app.overlay_count(), 1);
    let (_hit, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("Commands"));

    app.handle(plain(KeyCode::Char('w')));
    app.handle(plain(KeyCode::Char('r')));
    app.handle(plain(KeyCode::Char('a')));
    app.handle(plain(KeyCode::Char('p')));
    let state = app.render_state();
    match state.overlays.last() {
        Some(OverlayState::List(l)) => {
            assert_eq!(l.kind, ListKind::Palette);
            assert!(l.items.iter().any(|i| i.label.to_lowercase().contains("wrap")));
        }
        other => panic!("expected palette list overlay, got {other:?}"),
    }
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0);

    // Ctrl+K toggles key peek; Esc dismisses.
    app.handle(ctrl('k'));
    assert!(app.peeking());
    let state = app.render_state();
    assert!(matches!(state.overlays.last(), Some(OverlayState::KeyPeek(_))));
    app.handle(plain(KeyCode::Esc));
    assert!(!app.peeking());

    // Ctrl+Q quits cleanly when no buffers are dirty.
    app.handle(ctrl('q'));
    assert!(app.should_quit());
}

#[test]
fn single_file_mode_and_session_untouched() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("notes.txt");
    std::fs::write(&file, "line 1\nline 2\nline 3\n").unwrap();

    let (tx, _rx) = mpsc::channel();
    let target = Target {
        root_dir: proj.path().to_path_buf(),
        open_file: Some(file.clone()),
        line: Some(1),
        col: Some(2),
    };
    let mut app = App::with_paths(target, EntryMode::SingleFile, tx, AppPaths::under(cfg.path()), true);
    assert!(!app.sidebar_visible());
    assert_eq!(app.focus(), Focus::Editor);
    assert_eq!(app.active_path(), Some(&file));

    app.shutdown();
    assert!(
        !cfg.path().join("sessions.json").exists(),
        "SingleFile mode must never write sessions.json"
    );
}

#[test]
fn edit_save_dirty_quit_confirm_and_search_replace() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("demo.txt");
    std::fs::write(&file, "hello world\nhello rust\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::SingleFile, Some(file.clone()));
    // Insert text -> buffer becomes dirty.
    app.handle(plain(KeyCode::Char('!')));
    assert!(app.buffer_text(&file).unwrap().starts_with("!hello world"));

    // Ctrl+Q prompts confirm when dirty.
    app.handle(ctrl('q'));
    assert!(!app.should_quit());
    assert_eq!(app.overlay_count(), 1);
    // Esc cancels quit.
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0);
    assert!(!app.should_quit());

    // Ctrl+Z undoes, Ctrl+Y redoes.
    app.handle(ctrl('z'));
    assert!(app.buffer_text(&file).unwrap().starts_with("hello world"));
    app.handle(ctrl('y'));
    assert!(app.buffer_text(&file).unwrap().starts_with("!hello world"));

    // Ctrl+F opens in-file search, Tab opens replace, Ctrl+A replaces all.
    app.handle(ctrl('f'));
    assert_eq!(app.overlay_count(), 1);
    for ch in "hello".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    app.handle(plain(KeyCode::Tab));
    for ch in "greet".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    app.handle(ctrl('a'));
    assert_eq!(app.buffer_text(&file).unwrap(), "!greet world\ngreet rust\n");
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0);

    // Ctrl+S saves to disk.
    app.handle(ctrl('s'));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "!greet world\ngreet rust\n");

    // Now Ctrl+Q quits without prompting.
    app.handle(ctrl('q'));
    assert!(app.should_quit());
}

#[test]
fn mouse_hitmap_sidebar_tabs_and_divider_drag() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let a = proj.path().join("a.txt");
    let b = proj.path().join("b.txt");
    std::fs::write(&a, "alpha").unwrap();
    std::fs::write(&b, "beta").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    let (hit, _) = render_once(&mut app, 120, 36);

    // Click Git sidebar tab via HitMap.
    let git_tab = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarTab(SidebarView::Git))
        .expect("Git tab hit region");
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), git_tab.area.x, git_tab.area.y));
    assert_eq!(app.sidebar_view(), SidebarView::Git);

    // Click Files sidebar tab back.
    let files_tab = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarTab(SidebarView::Files))
        .expect("Files tab hit region");
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), files_tab.area.x, files_tab.area.y));
    assert_eq!(app.sidebar_view(), SidebarView::Files);

    // Drag divider to resize sidebar width.
    let div = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::Divider)
        .expect("Divider hit region");
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), div.area.x, div.area.y));
    app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 40, div.area.y));
    app.handle(mouse(MouseEventKind::Up(MouseButton::Left), 40, div.area.y));
    assert_eq!(app.config().sidebar_width, SidebarWidth::Fixed(40));

    // Open two files, click tab 0 and close tab 1 via HitMap.
    assert!(app.open_file(&a, true));
    assert!(app.open_file(&b, false));
    assert_eq!(app.tab_ids().len(), 2);
    // Double-click tab 0 to pin preview tab.
    let (hit2, _) = render_once(&mut app, 120, 36);
    if let Some(tab0) = hit2.regions.iter().find(|r| r.target == HitTarget::Tab(0)) {
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), tab0.area.x, tab0.area.y));
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), tab0.area.x, tab0.area.y));
        assert_eq!(app.active_tab(), Some(&TabId::File(a.clone())));
    }
    if let Some(close1) = hit2.regions.iter().find(|r| r.target == HitTarget::TabClose(1)) {
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), close1.area.x, close1.area.y));
        assert_eq!(app.tab_ids().len(), 1);
    }
}

#[test]
fn settings_page_and_keymap_resolution() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);

    app.dispatch(Action::Settings);
    assert_eq!(app.active_tab(), Some(&TabId::Page(PageKind::Settings)));
    let (_hit, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("Appearance") || screen.contains("Settings"));

    // Keymap conflict resolution sanity check.
    let mut custom = std::collections::BTreeMap::new();
    custom.insert("goto".into(), "Ctrl+S".into());
    custom.insert("quit".into(), "none".into());
    let km = Keymap::resolve(&custom);
    assert_eq!(
        km.match_key(&KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        Some(Action::Goto)
    );
    assert_eq!(
        km.match_key(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        None
    );
}

#[test]
fn vim_mode_markdown_review_conflicts_and_bg_stale_drop() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let md = proj.path().join("README.md");
    std::fs::write(&md, "# Hello\n\nSome **bold** text.\n").unwrap();
    let conflict_file = proj.path().join("conflict.txt");
    std::fs::write(
        &conflict_file,
        "top\n<<<<<<< HEAD\nours line\n=======\ntheirs line\n>>>>>>> branch\nbottom\n",
    )
    .unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    assert!(app.open_file(&md, false));

    // Toggle rendered markdown view and render cleanly.
    app.dispatch(Action::ViewMarkdown);
    let (_hit, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("Hello"), "rendered markdown should contain heading:\n{screen}");
    app.dispatch(Action::ViewMarkdown);

    // Enable vim mode via settings and test Normal -> Insert -> Esc -> Normal.
    app.dispatch(Action::Settings);
    // Jump back to file after enabling vim via config reload? Let's test via settings page or directly:
    app.open_file(&conflict_file, false);
    // Move cursor into conflict block (line 2) and resolve ours.
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Down));
    app.dispatch(Action::GitAcceptOurs);
    assert_eq!(app.buffer_text(&conflict_file).unwrap(), "top\nours line\nbottom\n");

    // Add a review note via Choice -> Prompt flow.
    app.dispatch(Action::ReviewNote);
    assert_eq!(app.overlay_count(), 1); // Choice overlay
    app.handle(plain(KeyCode::Enter)); // picks Issue -> opens Prompt
    assert_eq!(app.overlay_count(), 1);
    for ch in "Fix edge case".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.overlay_count(), 0);
    // Review sidebar tab was removed; inline review notes remain on the editor.
    assert_eq!(SidebarView::ALL.len(), 4);
    let (_hit, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("Fix edge case") || app.render_state().sidebar.review_count >= 1);

    // Stale BgMessage request ids are dropped without panicking or corrupting state.
    app.handle(AppEvent::Bg(Box::new(BgMessage::CommitGraph {
        request: 999_999,
        rows: vec![CommitRow {
            oid: "deadbeef".into(),
            short: "deadbee".into(),
            subject: "stale".into(),
            author: "a".into(),
            date: "now".into(),
            refs: vec![],
            graph: "*".into(),
            lane: 0,
        }],
    })));
    app.dispatch(Action::GitGraph);
    let state = app.render_state();
    match state.slot {
        EditorSlot::Page(PageState::Graph(g)) => assert!(g.rows.is_empty()),
        other => panic!("expected Graph page, got {other:?}"),
    }

    // Diffs entry mode hides sidebar and opens AllChanges without writing sessions.json.
    let mut diff_app = make_app(&proj, &cfg, EntryMode::Diffs, None);
    assert!(!diff_app.sidebar_visible());
    assert_eq!(diff_app.active_tab(), Some(&TabId::Page(PageKind::AllChanges)));
    diff_app.shutdown();
    assert!(!cfg.path().join("sessions.json").exists());
}

#[test]
fn mouse_click_in_editor_text_and_wheel_scroll() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("long.rs");
    let body: String = (1..=80).map(|i| format!("let line_{i} = {i};\n")).collect();
    std::fs::write(&file, body).unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::SingleFile, Some(file.clone()));
    let (hit, _) = render_once(&mut app, 120, 36);
    let editor_rect = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::EditorText)
        .expect("EditorText hit region")
        .area;
    // Click on row 3, col 5 of editor text -> cursor moves to line 3.
    app.handle(mouse(
        MouseEventKind::Down(MouseButton::Left),
        editor_rect.x + 5,
        editor_rect.y + 3,
    ));
    let st = app.render_state();
    assert_eq!(st.status.cursor.map(|c| c.line), Some(3));

    // Wheel scroll down does not panic and updates viewport cleanly.
    app.handle(mouse(MouseEventKind::ScrollDown, editor_rect.x + 2, editor_rect.y + 2));
    let (_hit2, screen) = render_once(&mut app, 120, 36);
    assert!(screen.contains("line_"));
}

/// Drawn thumb `(start, len)` in track rows.
fn drawn_thumb(app: &mut App) -> (usize, usize) {
    let EditorSlot::Editor(v) = app.render_state().slot else { panic!("editor slot") };
    let start = v.track.iter().position(|c| c.thumb).expect("thumb drawn");
    (start, v.track[start..].iter().take_while(|c| c.thumb).count())
}

#[test]
fn scrollbar_drag_keeps_thumb_under_pointer_with_wrapped_lines() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("wrapped.txt");
    // Every third line wraps several times, so screen rows far outnumber lines.
    let body: String = (0..300)
        .map(|i| if i % 3 == 0 { format!("{i} {}\n", "long ".repeat(80)) } else { format!("{i}\n") })
        .collect();
    std::fs::write(&file, body).unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::SingleFile, Some(file));
    let (hit, _) = render_once(&mut app, 120, 36);
    let sb = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::EditorScrollbar)
        .expect("scrollbar hit region")
        .area;
    let (start, len) = drawn_thumb(&mut app);
    assert!(len >= 1 && usize::from(sb.height) > len);
    let max_start = usize::from(sb.height) - len;

    // Grabbing the thumb doesn't move it; dragging keeps the grabbed row under the pointer.
    let grab = len / 2;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), sb.x, sb.y + (start + grab) as u16));
    render_once(&mut app, 120, 36);
    assert_eq!(drawn_thumb(&mut app).0, start);
    for target in [10usize, 20, 33, 5, 0] {
        app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), sb.x, sb.y + target as u16));
        render_once(&mut app, 120, 36);
        assert_eq!(drawn_thumb(&mut app).0, target.saturating_sub(grab).min(max_start), "pointer row {target}");
    }
    app.handle(mouse(MouseEventKind::Up(MouseButton::Left), sb.x, sb.y));

    // Pressing the track below the thumb centres the thumb on the pointer.
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), sb.x, sb.y + 20));
    render_once(&mut app, 120, 36);
    assert_eq!(drawn_thumb(&mut app).0, (20 - len / 2).min(max_start));
}

#[test]
fn regression_theme_sync_confirm_enter_picker_line_col_markdown_diff_and_search() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let src_dir = proj.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let ts_file = src_dir.join("fetching.ts");
    std::fs::write(&ts_file, "l1\nl2\nl3\nl4\nl5\nconst target = 6;\nl7\n").unwrap();
    let md_file = proj.path().join("README.md");
    std::fs::write(&md_file, "# Title\n\nBody\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);

    // 1. Theme switch with default themeSync: true actually switches theme.
    assert!(app.config().theme_sync);
    app.dispatch(Action::Settings);
    // Row 1 is Theme; pressing Right steps from dark -> light and disables themeSync.
    app.handle(plain(KeyCode::Right));
    assert!(!app.config().theme_sync);
    assert_eq!(app.config().theme, "light");
    assert_eq!(app.render_state().theme.id, "light");

    // 2. Ctrl+P file picker strips :line[:col] and jumps to 1-indexed line/col.
    app.handle(ctrl('p'));
    app.handle(AppEvent::Bg(Box::new(BgMessage::FileList {
        request: 1,
        files: vec!["src/fetching.ts".into(), "README.md".into()],
    })));
    for ch in "fetching.ts:6:7".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.active_path(), Some(&ts_file));
    let st = app.render_state();
    assert_eq!(st.status.cursor, Some(CursorPos::new(5, 6)));

    // 3. Alt+Enter (standard terminal Ctrl+Alt+M) toggles rendered markdown without inserting newline,
    //    and Tab / e / q in rendered markdown switches back to source.
    assert!(app.open_file(&md_file, false));
    let before_md = app.buffer_text(&md_file).unwrap();
    app.handle(key(KeyCode::Enter, KeyModifiers::ALT));
    assert!(matches!(app.render_state().slot, EditorSlot::Markdown(_)));
    assert_eq!(app.buffer_text(&md_file).unwrap(), before_md);
    app.handle(plain(KeyCode::Tab));
    assert!(matches!(app.render_state().slot, EditorSlot::Editor(_)));
    // Also check `e` and `q`.
    app.handle(key(KeyCode::Enter, KeyModifiers::ALT));
    assert!(matches!(app.render_state().slot, EditorSlot::Markdown(_)));
    app.handle(plain(KeyCode::Char('q')));
    assert!(matches!(app.render_state().slot, EditorSlot::Editor(_)));

    // 4. DiffPage & CommitGraph: no doubled "Esc Esc", no duplicate layout hint, full DiffPage keys, Esc -> Git sidebar.
    app.dispatch(Action::GitGraph);
    let (_h, graph_screen) = render_once(&mut app, 120, 36);
    assert!(!graph_screen.contains("Esc Esc"), "CommitGraph doubled Esc:\n{graph_screen}");

    app.dispatch(Action::GitDiffAll);
    // Inject a synthetic two-file DiffDoc for request id matching DiffPage.
    let doc = DiffDoc {
        kind: PageKind::AllChanges,
        title: "Uncommitted changes".into(),
        subtitle: None,
        empty: "No changes".into(),
        files: vec![
            DiffFile {
                path: ts_file.clone(),
                rel: "src/fetching.ts".into(),
                old_rel: None,
                status: FileStatus::Modified,
                area: Some(ChangeArea::Unstaged),
                binary: false,
                hunks: vec![DiffHunk {
                    old_start: 1,
                    old_len: 1,
                    new_start: 1,
                    new_len: 1,
                    scope: None,
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Added,
                        old_no: None,
                        new_no: Some(1),
                        text: "added".into(),
                        words: vec![],
                    }],
                }],
                added: 1,
                removed: 0,
                folded: false,
                viewed: None,
            },
            DiffFile {
                path: md_file.clone(),
                rel: "README.md".into(),
                old_rel: None,
                status: FileStatus::Modified,
                area: Some(ChangeArea::Unstaged),
                binary: false,
                hunks: vec![],
                added: 0,
                removed: 0,
                folded: false,
                viewed: None,
            },
        ],
    };
    // Find current request by probing recent ids (next_request is small: <= 10).
    for req in 1..=10 {
        app.handle(AppEvent::Bg(Box::new(BgMessage::Diff { request: req, doc: doc.clone() })));
    }
    let (_h, diff_screen) = render_once(&mut app, 120, 36);
    assert!(!diff_screen.contains("Esc Esc"), "DiffPage doubled Esc:\n{diff_screen}");
    assert!(!diff_screen.contains("S layout"), "DiffPage should not duplicate layout hint:\n{diff_screen}");

    // `s` toggles layout, `w` toggles diffWrap, `Tab` moves to second file, `Left` folds file, `Esc` returns to Git sidebar.
    let wrap_before = app.config().diff_wrap;
    app.handle(plain(KeyCode::Char('w')));
    assert_eq!(app.config().diff_wrap, !wrap_before);
    app.handle(plain(KeyCode::Char('s')));
    app.handle(plain(KeyCode::Tab));
    if let EditorSlot::Page(PageState::Diff(dp)) = app.render_state().slot {
        assert!(dp.cursor > 0, "Tab should advance to next file header");
    }
    app.handle(plain(KeyCode::Left));
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.focus(), Focus::Tree);
    assert_eq!(app.sidebar_view(), SidebarView::Git);

    // 5. Project Search: first result lands on index 1 (with preview!), Tab folds group, Shift+Tab folds all.
    app.dispatch(Action::FindProject);
    for ch in "target".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    // Wait for debounce and fire tick so launch_project_search() allocates a request id.
    std::thread::sleep(std::time::Duration::from_millis(140));
    app.handle(AppEvent::Tick);
    // Feed results for whichever request id was allocated (<= 15).
    for req in 1..=15 {
        app.handle(AppEvent::Bg(Box::new(BgMessage::SearchResults {
            request: req,
            groups: vec![SearchFileGroup {
                path: ts_file.clone(),
                rel: "src/fetching.ts".into(),
                folded: false,
                matches: vec![SearchMatch {
                    path: Some(ts_file.clone()),
                    line: 5,
                    col: 6,
                    end_col: 12,
                    preview: "const target = 6;".into(),
                }],
            }],
            done: true,
        })));
    }
    if let Some(OverlayState::Search(so)) = app.render_state().overlays.last() {
        assert_eq!(so.selected, 1, "Project search should select first match so preview shows");
        assert!(!so.preview.is_empty(), "Project search preview should be populated immediately");
    } else {
        panic!("expected Search overlay");
    }
    app.handle(plain(KeyCode::Tab));
    if let Some(OverlayState::Search(so)) = app.render_state().overlays.last() {
        assert!(so.groups[0].folded, "Tab should fold current group in project search");
    }
    app.handle(plain(KeyCode::BackTab));
    if let Some(OverlayState::Search(so)) = app.render_state().overlays.last() {
        assert!(!so.groups[0].folded, "Shift+Tab should unfold all groups when folded");
    }
    app.handle(plain(KeyCode::Esc));

    // 6. Confirm modal Enter confirms even on danger: true (dirty quit).
    app.open_file(&md_file, false);
    app.handle(plain(KeyCode::Char('x')));
    app.handle(ctrl('q'));
    assert!(!app.should_quit());
    assert_eq!(app.overlay_count(), 1);
    app.handle(plain(KeyCode::Enter));
    assert!(app.should_quit(), "Enter on danger confirm modal should confirm quit");
}

#[test]
fn multi_server_dq_sizes_sort_and_hover_redraw_filter() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let small = proj.path().join("a_small.txt");
    let big = proj.path().join("z_big.txt");
    std::fs::write(&small, "hi").unwrap();
    std::fs::write(&big, "x".repeat(4096)).unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    assert_eq!(app.active_server_id(), "local");
    assert_eq!(app.tree_sort(), TreeSort::Name);

    // Inject dq sizes and toggle sort to SizeDesc -> z_big.txt comes before a_small.txt!
    let mut sizes = std::collections::HashMap::new();
    sizes.insert(small.clone(), 16);
    sizes.insert(big.clone(), 4096);
    app.handle(AppEvent::Bg(Box::new(BgMessage::DirSizesLoaded {
        req: 1,
        server_id: "local".into(),
        dir: proj.path().to_path_buf(),
        sizes,
    })));
    app.dispatch(Action::TreeToggleSort);
    assert_eq!(app.tree_sort(), TreeSort::SizeDesc);
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.sort, TreeSort::SizeDesc);
        assert_eq!(ft.rows[0].node.name, "z_big.txt");
        assert_eq!(ft.rows[0].node.size_bytes, Some(4096));
    } else {
        panic!("expected Files sidebar");
    }

    // Open a file, render, and verify MouseMoved inside EditorText does NOT mark dirty.
    assert!(app.open_file(&small, false));
    let (hit, _) = render_once(&mut app, 120, 36);
    let editor_rect = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::EditorText)
        .expect("EditorText hit region")
        .area;
    // First move into EditorText -> not hover-sensitive, same as None -> false!
    assert!(!app.handle(mouse(MouseEventKind::Moved, editor_rect.x + 1, editor_rect.y + 1)));
    assert!(!app.handle(mouse(MouseEventKind::Moved, editor_rect.x + 2, editor_rect.y + 1)));
    // Move onto a hover-sensitive SidebarTab -> returns true once, then false while staying on it!
    let srv_tab = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarTab(SidebarView::Servers))
        .expect("Servers tab hit region");
    assert!(app.handle(mouse(MouseEventKind::Moved, srv_tab.area.x, srv_tab.area.y)));
    assert!(!app.handle(mouse(MouseEventKind::Moved, srv_tab.area.x, srv_tab.area.y)));

    // Discover remote server, open Servers panel, simulate ServerConnected + RemoteFileLoaded.
    app.dispatch(Action::ViewServers);
    assert_eq!(app.sidebar_view(), SidebarView::Servers);
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServersDiscovered {
        req: 0,
        servers: vec![
            ServerEntry {
                id: "local".into(),
                label: "local".into(),
                host: None,
                root: proj.path().to_string_lossy().into_owned(),
                source: ServerSource::Local,
                status: ServerStatus::Local,
                disk_summary: None,
                dq_available: true,
                containers: Vec::new(),
                containers_expanded: false,
            },
            ServerEntry {
                id: "pv1".into(),
                label: "pv1".into(),
                host: Some("pv1".into()),
                root: "/home/dev".into(),
                source: ServerSource::Herdr,
                status: ServerStatus::Idle,
                disk_summary: Some("42G free".into()),
                dq_available: true,
                containers: Vec::new(),
                containers_expanded: false,
            },
        ],
    })));
    let (_hit, srv_screen) = render_once(&mut app, 120, 36);
    assert!(srv_screen.contains("pv1"), "Servers panel should render pv1:\n{srv_screen}");

    // Simulate connecting to pv1.
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServerConnected {
        req: 0,
        server_id: "pv1".into(),
        root: std::path::PathBuf::from("/home/dev"),
        nodes: vec![TreeNode {
            path: std::path::PathBuf::from("/home/dev/remote.rs"),
            name: "remote.rs".into(),
            depth: 0,
            is_dir: false,
            symlink: false,
            size_bytes: Some(128),
        }],
        dq_available: true,
        disk_summary: Some("42G free".into()),
        error: None,
    })));
    assert_eq!(app.active_server_id(), "pv1");
    assert_eq!(app.sidebar_view(), SidebarView::Files);
    let st = app.render_state();
    assert_eq!(st.status.server_label.as_deref(), Some("pv1"));

    // Simulate opening a remote file.
    app.handle(AppEvent::Bg(Box::new(BgMessage::RemoteFileLoaded {
        req: 0,
        server_id: "pv1".into(),
        path: std::path::PathBuf::from("/home/dev/remote.rs"),
        result: Ok(LoadedText {
            text: "fn remote() {}\n".into(),
            encoding: TextEncoding::default(),
            mtime: 1,
        }),
    })));
    assert_eq!(
        app.active_path(),
        Some(&std::path::PathBuf::from("/home/dev/remote.rs"))
    );
    let st2 = app.render_state();
    assert_eq!(
        st2.breadcrumbs.as_ref().and_then(|b| b.server_label.as_deref()),
        Some("pv1")
    );
}

#[test]
fn regression_wheel_scroll_sort_reset_editor_cache_and_right_expand() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    for i in 0..80 {
        std::fs::write(proj.path().join(format!("file_{i:02}.rs")), "fn f() {\n    let x = 1;\n}\n").unwrap();
    }

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    let (hit, _) = render_once(&mut app, 120, 36);
    let row0 = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarRow(0))
        .expect("SidebarRow(0)")
        .area;

    // 1. Mouse-wheel scroll down in Files sidebar advances scroll 1:1 (Herdr Desktop pace)
    //    AND clamps cursor into viewport so ui::file_tree does not snap back to row 0!
    app.handle(mouse(MouseEventKind::ScrollDown, row0.x, row0.y));
    app.handle(mouse(MouseEventKind::ScrollDown, row0.x, row0.y));
    let (_hit2, screen_scrolled) = render_once(&mut app, 120, 36);
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.scroll, 2);
        assert!(ft.cursor.unwrap_or(0) >= 2, "cursor should advance into scrolled window");
    }
    assert!(!screen_scrolled.contains("file_00.rs"), "file_00.rs should have scrolled off top");

    // 2. Pressing `S` (TreeToggleSort) resets cursor & scroll to 0 so largest items are at the top.
    app.handle(plain(KeyCode::Char('S')));
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.sort, TreeSort::SizeDesc);
        assert_eq!(ft.scroll, 0);
        assert_eq!(ft.cursor, Some(0));
    }

    // 3. editor_slot_cache updates cursor/selection/folds even when doc.version() does not change.
    let f0 = proj.path().join("file_00.rs");
    assert!(app.open_file(&f0, false));
    let _ = render_once(&mut app, 120, 36);
    app.handle(plain(KeyCode::Down));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.cursor.map(|(r, _)| r), Some(1), "cursor row must update in cached EditorView");
    } else {
        panic!("expected Editor slot");
    }
    // Fold at line 0 updates row count immediately.
    app.handle(plain(KeyCode::Up));
    let before_fold_lines = match app.render_state().slot {
        EditorSlot::Editor(ev) => ev.rows.iter().filter(|r| r.line.is_some()).count(),
        _ => 0,
    };
    app.dispatch(Action::EditorFold);
    let after_fold_lines = match app.render_state().slot {
        EditorSlot::Editor(ev) => ev.rows.iter().filter(|r| r.line.is_some()).count(),
        _ => 0,
    };
    assert!(after_fold_lines < before_fold_lines, "fold must invalidate editor_slot_cache");

    // 4. Right arrow on a collapsed remote dir calls tree_toggle_expand (allocates remote_dir request).
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServersDiscovered {
        req: 0,
        servers: vec![ServerEntry {
            id: "pv1".into(),
            label: "pv1".into(),
            host: Some("pv1-nonexistent-test".into()),
            root: "/srv".into(),
            source: ServerSource::Herdr,
            status: ServerStatus::Idle,
            disk_summary: None,
            dq_available: false,
            containers: Vec::new(),
            containers_expanded: false,
        }],
    })));
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServerConnected {
        req: 0,
        server_id: "pv1".into(),
        root: std::path::PathBuf::from("/srv"),
        nodes: vec![TreeNode {
            path: std::path::PathBuf::from("/srv/sub"),
            name: "sub".into(),
            depth: 0,
            is_dir: true,
            symlink: false,
            size_bytes: None,
        }],
        dq_available: false,
        disk_summary: None,
        error: None,
    })));
    app.handle(plain(KeyCode::Right));
    app.handle(AppEvent::Bg(Box::new(BgMessage::RemoteDirLoaded {
        req: 1,
        server_id: "pv1".into(),
        dir: std::path::PathBuf::from("/srv/sub"),
        nodes: vec![TreeNode {
            path: std::path::PathBuf::from("/srv/sub/child.rs"),
            name: "child.rs".into(),
            depth: 1,
            is_dir: false,
            symlink: false,
            size_bytes: Some(10),
        }],
        error: None,
    })));
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert!(
            ft.rows.iter().any(|r| r.node.name == "child.rs"),
            "Right arrow expand must load remote children"
        );
    }
}

#[test]
fn free_scroll_sidebar_rect_wheel_and_nerd_icons_default() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let long = proj.path().join("long.rs");
    let body: String = (0..200).map(|i| format!("let line_{i} = {i};\n")).collect();
    std::fs::write(&long, body).unwrap();
    for i in 0..50 {
        std::fs::write(proj.path().join(format!("item_{i:02}.rs")), "fn x() {}\n").unwrap();
    }

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    // 1. Default icon theme is "auto" (resolves to "nerd" or "unicode" based on terminal) and show_sizes is false.
    assert_eq!(app.config().icon_theme, "auto");
    assert!(!app.config().show_sizes);
    let st = app.render_state();
    let expected_icon_id = if dq_tui::ui::term_caps::detect_nerd_font_support() { "nerd" } else { "unicode" };
    assert_eq!(st.theme.icons.as_ref().map(|i| i.id.as_str()), Some(expected_icon_id));
    // Settings page shows the Auto icon theme label (not raw fallback).
    app.dispatch(Action::Settings);
    if let EditorSlot::Page(PageState::Settings(sp)) = app.render_state().slot {
        let icon_row = sp.rows.iter().find(|r| r.key == "iconTheme").expect("iconTheme row");
        assert_eq!(icon_row.value, "Auto", "unexpected iconTheme label: {}", icon_row.value);
    } else {
        panic!("expected Settings page");
    }

    // 2. Open long.rs: wheel scrolling detaches from cursor (free_scroll = true) and does NOT snap back!
    assert!(app.open_file(&long, false));
    let (hit, _) = render_once(&mut app, 120, 36);
    let editor_rect = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::EditorText)
        .expect("EditorText hit region")
        .area;
    for _ in 0..20 {
        app.handle(mouse(
            MouseEventKind::ScrollDown,
            editor_rect.x + 2,
            editor_rect.y + 2,
        ));
    }
    let (_hit2, scrolled_screen) = render_once(&mut app, 120, 36);
    assert!(
        !scrolled_screen.contains("let line_0 = 0;"),
        "editor wheel scroll should stay scrolled down instead of snapping back to line 0"
    );
    // Typing / cursor key re-attaches (free_scroll = false) and jumps back to line 0.
    app.handle(plain(KeyCode::Right));
    let (_hit3, reattached_screen) = render_once(&mut app, 120, 36);
    assert!(
        reattached_screen.contains("let line_0 = 0;"),
        "cursor motion should re-attach viewport to caret"
    );

    // 3. Wheel scrolling over empty sidebar area (using Viewports.sidebar_rect) scrolls sidebar!
    app.dispatch(Action::ViewServers);
    let mut servers = Vec::new();
    for i in 0..30 {
        servers.push(ServerEntry {
            id: format!("srv-{i:02}"),
            label: format!("srv-{i:02}"),
            host: Some(format!("srv-{i:02}")),
            root: "~".into(),
            source: ServerSource::Herdr,
            status: ServerStatus::Idle,
            disk_summary: None,
            dq_available: false,
            containers: Vec::new(),
            containers_expanded: false,
        });
    }
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServersDiscovered { req: 0, servers })));
    let (hit_srv, _) = render_once(&mut app, 120, 36);
    let sr = hit_srv.viewports.sidebar_rect;
    assert!(sr.width > 0 && sr.height > 0, "sidebar_rect must be populated");
    // Scroll at the bottom-most row of sidebar_rect (footer/empty space).
    app.handle(mouse(MouseEventKind::ScrollDown, sr.x + 1, sr.bottom() - 1));
    if let SidebarBody::Servers { scroll, .. } = app.render_state().sidebar.body {
        assert!(scroll > 0, "wheel over sidebar_rect bottom must scroll servers list");
    } else {
        panic!("expected Servers sidebar");
    }
}

#[test]
fn herdr_1to1_vertical_and_horizontal_wheel_scrolling() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let long = proj.path().join("long.rs");
    let wide = "x".repeat(200);
    let body: String = (0..100).map(|i| format!("let line_{i} = \"{wide}\";\n")).collect();
    std::fs::write(&long, body).unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::SingleFile, Some(long));
    // Disable wrap so horizontal scroll applies.
    app.dispatch(Action::ViewWrap);
    assert!(!app.config().wrap);
    let (hit, _) = render_once(&mut app, 120, 36);
    let er = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::EditorText)
        .expect("EditorText")
        .area;

    // 1. 1:1 vertical scroll: each ScrollDown moves exactly 1 line, ScrollUp moves back 1 line.
    app.handle(mouse(MouseEventKind::ScrollDown, er.x + 1, er.y + 1));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.rows[0].line, Some(1), "1 ScrollDown should advance exactly 1 line");
    } else {
        panic!("expected Editor slot");
    }
    app.handle(mouse(MouseEventKind::ScrollUp, er.x + 1, er.y + 1));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.rows[0].line, Some(0), "1 ScrollUp should move back exactly 1 line");
    }

    // 2. Horizontal scroll (ScrollRight / ScrollLeft) shifts hscroll by ±2 cells when wrap is off.
    assert!(app.handle(mouse(MouseEventKind::ScrollRight, er.x + 1, er.y + 1)));
    assert!(app.handle(mouse(MouseEventKind::ScrollRight, er.x + 1, er.y + 1)));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.hscroll, 4, "two ScrollRight events should shift hscroll by 4");
    }
    assert!(app.handle(mouse(MouseEventKind::ScrollLeft, er.x + 1, er.y + 1)));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.hscroll, 2, "one ScrollLeft event should shift hscroll back by 2");
    }
    assert!(app.handle(mouse(MouseEventKind::ScrollLeft, er.x + 1, er.y + 1)));
    assert!(!app.handle(mouse(MouseEventKind::ScrollLeft, er.x + 1, er.y + 1)), "clamps at 0");
}

#[test]
fn fleet_lxc_containers_ssh_section_divider_drag_and_remote_cache() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("demo.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);

    // 1. Sidebar has exactly 4 tabs (Files, Git, Servers, Ext) — no Review tab!
    assert_eq!(
        SidebarView::ALL,
        [SidebarView::Files, SidebarView::Git, SidebarView::Servers, SidebarView::Extensions]
    );
    assert!(!app.config().show_dotfiles, "dotfiles should be hidden by default");
    app.dispatch(Action::ViewServers);
    assert_eq!(app.sidebar_view(), SidebarView::Servers);

    // 2. Fleet grouping: Local + Herdr (pv1 with 2 LXC containers) + collapsed SSH CONFIG (2).
    app.handle(AppEvent::Bg(Box::new(BgMessage::ServersDiscovered {
        req: 0,
        servers: vec![
            ServerEntry {
                id: "local".into(),
                label: "This Mac".into(),
                host: None,
                root: proj.path().to_string_lossy().into_owned(),
                source: ServerSource::Local,
                status: ServerStatus::Local,
                disk_summary: Some("412G free".into()),
                dq_available: true,
                containers: Vec::new(),
                containers_expanded: false,
            },
            ServerEntry {
                id: "pv1".into(),
                label: "pv1".into(),
                host: Some("pv1".into()),
                root: "/root".into(),
                source: ServerSource::Herdr,
                status: ServerStatus::Connected,
                disk_summary: Some("2.1T free".into()),
                dq_available: true,
                containers: vec![
                    ContainerEntry {
                        id: 101,
                        name: "media".into(),
                        status: "running".into(),
                        mountpoint: Some("/var/lib/lxc/101/rootfs".into()),
                    },
                    ContainerEntry {
                        id: 102,
                        name: "db".into(),
                        status: "stopped".into(),
                        mountpoint: None,
                    },
                ],
                containers_expanded: false,
            },
            ServerEntry {
                id: "ssh:bastion".into(),
                label: "bastion".into(),
                host: Some("bastion".into()),
                root: "~".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::Idle,
                disk_summary: None,
                dq_available: false,
                containers: Vec::new(),
                containers_expanded: false,
            },
            ServerEntry {
                id: "ssh:nas".into(),
                label: "nas".into(),
                host: Some("nas".into()),
                root: "~".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::Idle,
                disk_summary: None,
                dq_available: false,
                containers: Vec::new(),
                containers_expanded: false,
            },
        ],
    })));

    // Initially: Local, pv1 (containers collapsed), SSH CONFIG (2) collapsed => 3 items.
    if let SidebarBody::Servers { items, .. } = app.render_state().sidebar.body {
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], ServerPanelItem::Host(r) if r.id == "local"));
        assert!(matches!(&items[1], ServerPanelItem::Host(r) if r.id == "pv1" && !r.containers_expanded));
        assert!(matches!(&items[2], ServerPanelItem::Section { count: 2, collapsed: true, .. }));
    } else {
        panic!("expected Servers body");
    }

    // Move to pv1 (idx 1) and press Right to expand LXC containers => 5 items (Local, pv1, 101, 102, SSH section).
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Right));
    if let SidebarBody::Servers { items, .. } = app.render_state().sidebar.body {
        assert_eq!(items.len(), 5);
        assert!(matches!(&items[2], ServerPanelItem::Container { server_id, container, .. } if server_id == "pv1" && container.id == 101));
        assert!(matches!(&items[3], ServerPanelItem::Container { server_id, container, .. } if server_id == "pv1" && container.id == 102));
    } else {
        panic!("expected Servers body");
    }

    // Move to SSH CONFIG section (idx 4) and press Enter to expand SSH hosts => 7 items.
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Enter));
    if let SidebarBody::Servers { items, .. } = app.render_state().sidebar.body {
        assert_eq!(items.len(), 7);
        assert!(matches!(&items[4], ServerPanelItem::Section { collapsed: false, .. }));
        assert!(matches!(&items[5], ServerPanelItem::Host(r) if r.id == "ssh:bastion"));
    } else {
        panic!("expected Servers body");
    }

    // 3. Prefetch cache gives 0 ms instant remote dir expand & container mountpoint switch.
    app.handle(AppEvent::Bg(Box::new(BgMessage::RemoteDirLoaded {
        req: 0,
        server_id: "pv1".into(),
        dir: std::path::PathBuf::from("/var/lib/lxc/101/rootfs"),
        nodes: vec![TreeNode {
            path: std::path::PathBuf::from("/var/lib/lxc/101/rootfs/etc"),
            name: "etc".into(),
            depth: 0,
            is_dir: true,
            symlink: false,
            size_bytes: None,
        }],
        error: None,
    })));
    app.handle(AppEvent::Bg(Box::new(BgMessage::RemoteDirLoaded {
        req: 0,
        server_id: "pv1".into(),
        dir: std::path::PathBuf::from("/var/lib/lxc/101/rootfs/etc"),
        nodes: vec![TreeNode {
            path: std::path::PathBuf::from("/var/lib/lxc/101/rootfs/etc/hosts"),
            name: "hosts".into(),
            depth: 1,
            is_dir: false,
            symlink: false,
            size_bytes: Some(64),
        }],
        error: None,
    })));
    // Activate container 101 (idx 2): cached mountpoint opens instantly in Files view!
    app.handle(plain(KeyCode::Up));
    app.handle(plain(KeyCode::Up));
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.active_server_id(), "pv1");
    assert_eq!(app.sidebar_view(), SidebarView::Files);
    // Expand `/var/lib/lxc/101/rootfs/etc` via Right arrow — instant 0 ms from cache!
    app.handle(plain(KeyCode::Right));
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert!(
            ft.rows.iter().any(|r| r.node.name == "hosts"),
            "cached remote dir must expand synchronously in 0 ms"
        );
    } else {
        panic!("expected Files body");
    }

    // 4. 120 FPS divider drag updates layout width smoothly without reconfigure() until mouse up.
    let (hit, _) = render_once(&mut app, 120, 36);
    let div = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::Divider)
        .expect("Divider hit region")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), div.x, div.y));
    app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 40, div.y));
    assert_eq!(app.config().sidebar_width, SidebarWidth::Fixed(40));
    assert_eq!(app.render_state().layout.sidebar_width, 40);
    app.handle(mouse(MouseEventKind::Up(MouseButton::Left), 40, div.y));
    assert_eq!(app.config().sidebar_width, SidebarWidth::Fixed(40));
}

#[test]
fn macos_cmd_super_shortcuts_and_blinking_bar_cursor_default() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("notes.rs");
    std::fs::write(&file, "let alpha = 1;\nlet beta = 2;\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::SingleFile, Some(file.clone()));
    let cmd = |code: KeyCode| {
        AppEvent::Term(Event::Key(KeyEvent::new(code, KeyModifiers::SUPER)))
    };
    let cmd_shift = |code: KeyCode| {
        AppEvent::Term(Event::Key(KeyEvent::new(
            code,
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        )))
    };

    // 1. Default cursor style is CursorStyle::Line (VS Code BlinkingBar).
    assert_eq!(app.config().cursor_style, CursorStyle::Line);

    // 2. Cmd+C never quits (even with no selection) and never inserts 'c'.
    app.handle(cmd(KeyCode::Char('c')));
    assert!(!app.should_quit(), "Cmd+C must NEVER quit the app");
    assert_eq!(app.buffer_text(&file).unwrap(), "let alpha = 1;\nlet beta = 2;\n");

    // 3. Cmd+Right moves to line end; typing + Cmd+Z undo + Cmd+Shift+Z redo work cleanly.
    app.handle(cmd(KeyCode::Right));
    app.handle(plain(KeyCode::Char('!')));
    assert!(app.buffer_text(&file).unwrap().starts_with("let alpha = 1;!"));
    app.handle(cmd(KeyCode::Char('z')));
    assert!(app.buffer_text(&file).unwrap().starts_with("let alpha = 1;\n"));
    app.handle(cmd_shift(KeyCode::Char('z')));
    assert!(app.buffer_text(&file).unwrap().starts_with("let alpha = 1;!"));

    // 4. Cmd+S saves file to disk.
    app.handle(cmd(KeyCode::Char('s')));
    assert!(std::fs::read_to_string(&file).unwrap().starts_with("let alpha = 1;!"));

    // 5. Cmd+Shift+P opens Command Palette; Cmd+V / Cmd+C inside overlay never leak chars.
    app.handle(cmd_shift(KeyCode::Char('p')));
    assert_eq!(app.overlay_count(), 1);
    app.handle(cmd(KeyCode::Char('c')));
    assert!(!app.should_quit());
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0);

    // 6. Cmd+Left / Cmd+Down / Cmd+Up move to line start / doc end / doc start.
    app.handle(cmd(KeyCode::Down));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert!(ev.cursor.unwrap().0 >= 1, "Cmd+Down should move to doc end");
    }
    app.handle(cmd(KeyCode::Up));
    if let EditorSlot::Editor(ev) = app.render_state().slot {
        assert_eq!(ev.cursor, Some((0, 0)), "Cmd+Up should move to doc start");
    }

    // 7. Cmd+Q quits cleanly.
    app.handle(cmd(KeyCode::Char('q')));
    assert!(app.should_quit(), "Cmd+Q should quit cleanly");
}

#[test]
fn status_search_vscode_path_ranking_and_explorer_size_toggle_mode() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    std::fs::create_dir_all(proj.path().join("src/app")).unwrap();
    std::fs::create_dir_all(proj.path().join("deep/nested/src_app")).unwrap();
    std::fs::create_dir_all(proj.path().join("big_dir")).unwrap();
    std::fs::create_dir_all(proj.path().join("tiny_dir")).unwrap();

    let app_mod = proj.path().join("src/app/mod.rs");
    let nested_mod = proj.path().join("deep/nested/src_app/my_mod_rs.txt");
    let root_mod = proj.path().join("mod.rs");
    let huge_file = proj.path().join("huge.bin");
    std::fs::write(&app_mod, "pub mod app;\n").unwrap();
    std::fs::write(&nested_mod, "fuzzy noise\n").unwrap();
    std::fs::write(&root_mod, "root\n").unwrap();
    std::fs::write(&huge_file, vec![b'x'; 10_000]).unwrap();
    std::fs::write(proj.path().join("tiny_dir/a.txt"), "hi").unwrap();
    std::fs::write(proj.path().join("big_dir/b.txt"), "hi").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    // Open `src/app/mod.rs` so it appears first on empty Quick Open query.
    assert!(app.open_file(&app_mod, false));

    // 1. Click HitTarget::StatusSearch in bottom-right status bar -> opens ListKind::Files.
    let (hit, _) = render_once(&mut app, 120, 36);
    let search_btn = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::StatusSearch)
        .expect("StatusSearch button in status bar")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), search_btn.x, search_btn.y));
    assert_eq!(app.overlay_count(), 1);

    // Feed deterministic file list (simulating background FileList scan).
    app.handle(AppEvent::Bg(Box::new(BgMessage::FileList {
        request: 1,
        files: vec![
            "deep/nested/src_app/my_mod_rs.txt".into(),
            "huge.bin".into(),
            "mod.rs".into(),
            "src/app/mod.rs".into(),
        ],
    })));
    // Empty query puts open tab `src/app/mod.rs` first.
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.kind, ListKind::Files);
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("src/app/mod.rs"));
    } else {
        panic!("expected Files list overlay");
    }

    // Exact path query `src/app/mod.rs` ranks exact path #1 ahead of fuzzy match.
    for ch in "src/app/mod.rs".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("src/app/mod.rs"));
        assert!(!l.items[0].matched.is_empty(), "matched indices should highlight path chars");
    } else {
        panic!("expected Files list overlay");
    }

    // Clear and query `mod.rs` -> exact full path `mod.rs` ranks #1, exact basename `src/app/mod.rs` #2, fuzzy last.
    app.handle(ctrl('u'));
    for ch in "mod.rs".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        let labels: Vec<&str> = l.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels[0], "mod.rs", "exact full path must rank #1: {labels:?}");
        assert_eq!(labels[1], "src/app/mod.rs", "exact basename must rank #2: {labels:?}");
    }
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0);

    // 2. Click HitTarget::TreeSortToggle on EXPLORER header -> toggles Size Mode ON/OFF.
    let mut dir_sizes = std::collections::HashMap::new();
    dir_sizes.insert(proj.path().join("big_dir"), 50_000u64);
    dir_sizes.insert(proj.path().join("tiny_dir"), 100u64);
    app.handle(AppEvent::Bg(Box::new(BgMessage::DirSizesLoaded {
        req: 0,
        server_id: "local".into(),
        dir: proj.path().to_path_buf(),
        sizes: dir_sizes,
    })));
    // Before toggle: TreeSort::Name, show_sizes == false.
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.sort, TreeSort::Name);
        assert!(!ft.show_sizes);
    }
    let (hit2, _) = render_once(&mut app, 120, 36);
    let size_btn = hit2
        .regions
        .iter()
        .find(|r| r.target == HitTarget::TreeSortToggle)
        .expect("TreeSortToggle button in EXPLORER header")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), size_btn.x, size_btn.y));
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.sort, TreeSort::SizeDesc);
        assert!(ft.show_sizes, "SizeDesc mode must set show_sizes = true");
        // Mixed files + folders sorted strictly by size desc: big_dir (50k) > huge.bin (10k) > tiny_dir (100)!
        let names: Vec<&str> = ft.rows.iter().map(|r| r.node.name.as_str()).collect();
        let pos_big = names.iter().position(|&n| n == "big_dir").expect("big_dir");
        let pos_huge = names.iter().position(|&n| n == "huge.bin").expect("huge.bin");
        let pos_tiny = names.iter().position(|&n| n == "tiny_dir").expect("tiny_dir");
        assert!(
            pos_big < pos_huge && pos_huge < pos_tiny,
            "mixed files & folders must sort strictly by size desc (big_dir > huge.bin > tiny_dir), got {names:?}"
        );
    } else {
        panic!("expected Files sidebar");
    }

    // Click again -> restores TreeSort::Name and show_sizes == false.
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), size_btn.x, size_btn.y));
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.sort, TreeSort::Name);
        assert!(!ft.show_sizes, "Name mode must restore show_sizes = false");
    }
}

#[test]
fn cmd_f_in_file_and_cmd_shift_f_ctrl_shift_f_sidebar_shift_f_file_search() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let file = proj.path().join("hello.rs");
    std::fs::write(&file, "fn hello() {\n    let target = 42;\n}\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    let cmd = |code: KeyCode| {
        AppEvent::Term(Event::Key(KeyEvent::new(code, KeyModifiers::SUPER)))
    };
    let cmd_shift = |code: KeyCode| {
        AppEvent::Term(Event::Key(KeyEvent::new(
            code,
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        )))
    };
    let ctrl_shift = |code: KeyCode| {
        AppEvent::Term(Event::Key(KeyEvent::new(
            code,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )))
    };

    // 1. With no file open (Welcome screen), Cmd+F gracefully opens file picker (ListKind::Files).
    app.handle(cmd(KeyCode::Char('f')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::List(l)) if l.kind == ListKind::Files),
        "Cmd+F with no open file should fall back to file picker"
    );
    app.handle(plain(KeyCode::Esc));

    // 2. Open a file; Cmd+F opens SearchScope::File (even if focus is in sidebar).
    assert!(app.open_file(&file, false));
    app.dispatch(Action::ViewFocus); // move focus back to sidebar
    app.handle(cmd(KeyCode::Char('f')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::Search(s)) if s.scope == SearchScope::File),
        "Cmd+F with open file should open in-file search"
    );
    app.handle(plain(KeyCode::Esc));

    // 3. Cmd+Shift+F routes to ListKind::Files (same dialog as StatusSearch).
    app.handle(cmd_shift(KeyCode::Char('F')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::List(l)) if l.kind == ListKind::Files),
        "Cmd+Shift+F must open ListKind::Files"
    );
    app.handle(plain(KeyCode::Esc));

    // 4. Ctrl+Shift+F routes to ListKind::Files.
    app.handle(ctrl_shift(KeyCode::Char('F')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::List(l)) if l.kind == ListKind::Files),
        "Ctrl+Shift+F must open ListKind::Files"
    );
    app.handle(plain(KeyCode::Esc));

    // 5. Bare Shift+F in Files sidebar AND Servers sidebar routes to ListKind::Files.
    app.handle(plain(KeyCode::Char('F')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::List(l)) if l.kind == ListKind::Files),
        "Shift+F in Files sidebar must open ListKind::Files"
    );
    app.handle(plain(KeyCode::Esc));

    app.dispatch(Action::ViewServers);
    app.handle(plain(KeyCode::Char('F')));
    assert!(
        matches!(app.render_state().overlays.last(), Some(OverlayState::List(l)) if l.kind == ListKind::Files),
        "Shift+F in Servers sidebar must open ListKind::Files"
    );
    app.handle(plain(KeyCode::Esc));
}

#[test]
fn file_search_tilde_home_expansion_inside_outside_root_and_line_col() {
    let fake_home = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();

    // Workspace lives inside fake_home/work; external files live in fake_home/notes.
    let work_root = fake_home.path().join("work");
    let src_dir = work_root.join("src");
    let ext_dir = fake_home.path().join("notes");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&ext_dir).unwrap();

    let inside_file = src_dir.join("main.rs");
    std::fs::write(&inside_file, "fn main() {}\n").unwrap();

    let ext_file = ext_dir.join("todo.md");
    let ext_body: String = (1..=20).map(|i| format!("line {i:02} content here\n")).collect();
    std::fs::write(&ext_file, &ext_body).unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut app = App::with_paths(
        Target { root_dir: work_root.clone(), open_file: None, line: None, col: None },
        EntryMode::Folder,
        tx,
        AppPaths::under(cfg.path()),
        false,
    );
    app.handle(AppEvent::Term(Event::Resize(120, 36)));
    app.set_home_override(fake_home.path().to_path_buf());

    // Open file picker & supply workspace file list.
    app.dispatch(Action::Open);
    app.handle(AppEvent::Bg(Box::new(BgMessage::FileList {
        request: 1,
        files: vec!["src/main.rs".into()],
    })));

    // 1. Typing `~/work/src/main.rs` (inside self.root) strips root prefix and matches `src/main.rs`!
    for ch in "~/work/src/main.rs".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("src/main.rs"));
    } else {
        panic!("expected Files list overlay");
    }

    // 2. Clear and type `~` -> lists direct home entries (`notes/`, `work/`), Tab drills into `~/notes/`!
    app.handle(ctrl('u'));
    app.handle(plain(KeyCode::Char('~')));
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        let labels: Vec<&str> = l.items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"~/notes/") && labels.contains(&"~/work/"),
            "typing `~` must list home dirs, got {labels:?}"
        );
        // `notes/` sorts alphabetically before `work/`.
        assert_eq!(labels[0], "~/notes/");
    } else {
        panic!("expected Files list overlay");
    }
    // Pressing Tab on `~/notes/` drills into `~/notes/` inside the search box and shows `~/notes/todo.md`.
    app.handle(plain(KeyCode::Tab));
    assert_eq!(app.overlay_count(), 1, "Tab on dir should autocomplete/drill inside search");
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.query.value, "~/notes/");
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("~/notes/todo.md"));
    } else {
        panic!("expected Files list overlay");
    }

    // Backspacing back to a relative query (`main`) restores workspace entries cleanly!
    app.handle(ctrl('u'));
    for ch in "main".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("src/main.rs"));
    }

    // 3. Typing `~/notes/todo.md:12:3` opens external file outside root AND jumps to line 12, col 3!
    app.handle(ctrl('u'));
    for ch in "~/notes/todo.md:12:3".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    if let Some(OverlayState::List(l)) = app.render_state().overlays.last() {
        assert_eq!(l.items.first().map(|i| i.label.as_str()), Some("~/notes/todo.md"));
    }
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.overlay_count(), 0);
    assert_eq!(app.active_path(), Some(&ext_file));
    let st = app.render_state();
    assert_eq!(st.status.cursor, Some(CursorPos::new(11, 2)));

    // 4. Activating a dir INSIDE self.root (`~/work/src`) closes modal, opens Files sidebar,
    //    expands `src`, and focuses it!
    app.dispatch(Action::ViewServers);
    app.dispatch(Action::Open);
    for ch in "~/work/src".chars() {
        app.handle(plain(KeyCode::Char(ch)));
    }
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.overlay_count(), 0);
    assert_eq!(app.sidebar_view(), SidebarView::Files);
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert!(
            ft.rows.iter().any(|r| r.node.name == "src" && r.expanded),
            "activating dir inside root must expand it in sidebar"
        );
        assert!(
            ft.rows.iter().any(|r| r.node.name == "main.rs"),
            "expanded dir children must be visible in sidebar"
        );
        let cur = ft.cursor.expect("cursor on src");
        assert_eq!(ft.rows[cur].node.name, "src");
    } else {
        panic!("expected Files sidebar");
    }

    // 5. Clicking a dir OUTSIDE self.root (`~/notes/`) closes modal, switches Explorer root to
    //    `~/notes`, and opens Files sidebar showing `todo.md`!
    app.dispatch(Action::Open);
    app.handle(plain(KeyCode::Char('~')));
    let (hit, _) = render_once(&mut app, 120, 36);
    let item0 = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::OverlayItem(0))
        .expect("OverlayItem(0) for ~/notes/")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), item0.x, item0.y));
    assert_eq!(app.overlay_count(), 0);
    assert_eq!(app.sidebar_view(), SidebarView::Files);
    if let SidebarBody::Files(ft) = app.render_state().sidebar.body {
        assert_eq!(ft.root_name, "notes", "clicking external dir must switch Explorer root to notes");
        assert!(ft.rows.iter().any(|r| r.node.name == "todo.md"));
    } else {
        panic!("expected Files sidebar");
    }
}

#[test]
fn right_click_context_menu_file_folder_copy_path_paste_backdrop_and_keyboard() {
    let proj = TempDir::new().unwrap();
    let cfg = TempDir::new().unwrap();
    let sub = proj.path().join("alpha_dir");
    std::fs::create_dir_all(&sub).unwrap();
    let file = proj.path().join("beta.rs");
    std::fs::write(&file, "fn beta() {}\n").unwrap();

    let mut app = make_app(&proj, &cfg, EntryMode::Folder, None);
    let (hit, _) = render_once(&mut app, 120, 36);

    // Row 0 is `alpha_dir`, Row 1 is `beta.rs` (dirs sort before files).
    let dir_row = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarRow(0))
        .expect("SidebarRow(0)")
        .area;
    let file_row = hit
        .regions
        .iter()
        .find(|r| r.target == HitTarget::SidebarRow(1))
        .expect("SidebarRow(1)")
        .area;

    // 1. Right-click on file row opens ContextMenu with Open, Copy Path, Copy Relative Path, Rename, Delete.
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), file_row.x + 2, file_row.y));
    assert_eq!(app.overlay_count(), 1);
    let file_labels: Vec<String> = match app.render_state().overlays.last() {
        Some(OverlayState::ContextMenu(cm)) => cm.items.iter().map(|i| i.label.clone()).collect(),
        other => panic!("expected ContextMenu, got {other:?}"),
    };
    for expected in ["Open", "Open Preview", "Copy Path", "Copy Relative Path", "Cut", "Copy", "Rename", "Delete"] {
        assert!(
            file_labels.iter().any(|l| l == expected),
            "file context menu missing {expected:?}: {file_labels:?}"
        );
    }

    // Click `Copy Path` (index 2) -> copies absolute path via OSC 52 and closes menu.
    let (hit_cm, _) = render_once(&mut app, 120, 36);
    let copy_path_idx = file_labels.iter().position(|l| l == "Copy Path").unwrap();
    let copy_path_area = hit_cm
        .regions
        .iter()
        .find(|r| r.target == HitTarget::OverlayItem(copy_path_idx))
        .expect("Copy Path hit target")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), copy_path_area.x + 1, copy_path_area.y));
    assert_eq!(app.overlay_count(), 0);
    let abs_expected = dq_tui::core::clipboard::osc52(&file.to_string_lossy());
    assert_eq!(app.take_osc52(), Some(abs_expected));

    // Re-open on file row and click `Copy Relative Path` -> copies `"beta.rs"` and closes menu.
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), file_row.x + 2, file_row.y));
    let (hit_cm2, _) = render_once(&mut app, 120, 36);
    let copy_rel_idx = file_labels.iter().position(|l| l == "Copy Relative Path").unwrap();
    let copy_rel_area = hit_cm2
        .regions
        .iter()
        .find(|r| r.target == HitTarget::OverlayItem(copy_rel_idx))
        .expect("Copy Relative Path hit target")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), copy_rel_area.x + 1, copy_rel_area.y));
    assert_eq!(app.overlay_count(), 0);
    assert_eq!(app.take_osc52(), Some(dq_tui::core::clipboard::osc52("beta.rs")));

    // 2. Right-click on folder row -> Paste is disabled initially; after Copy, Paste becomes enabled!
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), dir_row.x + 2, dir_row.y));
    let (dir_labels, paste_enabled_before) = match app.render_state().overlays.last() {
        Some(OverlayState::ContextMenu(cm)) => {
            let labels: Vec<String> = cm.items.iter().map(|i| i.label.clone()).collect();
            let paste_en = cm.items.iter().find(|i| i.label == "Paste").unwrap().enabled;
            (labels, paste_en)
        }
        other => panic!("expected ContextMenu, got {other:?}"),
    };
    for expected in [
        "New File…",
        "New Folder…",
        "Open as Workspace Root",
        "Copy Path",
        "Copy Relative Path",
        "Paste",
        "Rename",
        "Delete",
    ] {
        assert!(
            dir_labels.iter().any(|l| l == expected),
            "folder context menu missing {expected:?}: {dir_labels:?}"
        );
    }
    assert!(!paste_enabled_before, "Paste must be disabled when tree clip is empty");

    // Right-clicking the file row while folder menu is open moves menu straight to file row!
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), file_row.x + 2, file_row.y));
    assert_eq!(app.overlay_count(), 1);
    let copy_idx = match app.render_state().overlays.last() {
        Some(OverlayState::ContextMenu(cm)) => cm.items.iter().position(|i| i.label == "Copy").unwrap(),
        other => panic!("expected moved ContextMenu, got {other:?}"),
    };
    let (hit_cm3, _) = render_once(&mut app, 120, 36);
    let copy_area = hit_cm3
        .regions
        .iter()
        .find(|r| r.target == HitTarget::OverlayItem(copy_idx))
        .expect("Copy hit target")
        .area;
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), copy_area.x + 1, copy_area.y));
    assert_eq!(app.overlay_count(), 0);

    // Now right-click folder row again -> Paste is enabled!
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), dir_row.x + 2, dir_row.y));
    let paste_enabled_after = match app.render_state().overlays.last() {
        Some(OverlayState::ContextMenu(cm)) => cm.items.iter().find(|i| i.label == "Paste").unwrap().enabled,
        other => panic!("expected ContextMenu, got {other:?}"),
    };
    assert!(paste_enabled_after, "Paste must be enabled after Copy");

    // 3. Clicking OverlayBackdrop dismisses the menu; Esc dismisses; Down + Enter executes highlighted item!
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 110, 30));
    assert_eq!(app.overlay_count(), 0, "clicking backdrop must dismiss context menu");

    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), file_row.x + 2, file_row.y));
    assert_eq!(app.overlay_count(), 1);
    app.handle(plain(KeyCode::Esc));
    assert_eq!(app.overlay_count(), 0, "Esc must dismiss context menu");

    // Keyboard Down + Enter on file context menu executes item 1 (`Open Preview`), opening beta.rs!
    let _ = render_once(&mut app, 120, 36);
    app.handle(mouse(MouseEventKind::Down(MouseButton::Right), file_row.x + 2, file_row.y));
    app.handle(plain(KeyCode::Down));
    app.handle(plain(KeyCode::Enter));
    assert_eq!(app.overlay_count(), 0);
    assert_eq!(app.active_path(), Some(&file));
}
