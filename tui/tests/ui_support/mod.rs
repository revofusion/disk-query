//! Shared fixtures for the `tests/ui_*.rs` render tests.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use dq_tui::types::*;
use dq_tui::ui;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

pub fn theme(dark: bool, transparent: bool) -> Arc<ResolvedTheme> {
    let t = if dark { ui::theme::github_dark() } else { ui::theme::github_light() };
    Arc::new(ui::theme::resolve(&t, transparent, None))
}

pub fn hex(rgb: u32) -> Color {
    Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn node(path: &str, depth: usize, is_dir: bool) -> TreeNode {
    let p = PathBuf::from(format!("/proj/{path}"));
    TreeNode {
        name: p.file_name().unwrap().to_string_lossy().into(),
        path: p,
        depth,
        is_dir,
        symlink: false,
        size_bytes: None,
    }
}

pub fn tree_row(path: &str, depth: usize, is_dir: bool, expanded: bool) -> TreeRow {
    TreeRow { node: node(path, depth, is_dir), expanded, selected: false, cut: false, status: None, ignored: false }
}

pub fn file_tree() -> FileTreeState {
    let mut rows = vec![
        tree_row("src", 0, true, true),
        tree_row("src/hooks", 1, true, true),
        tree_row("src/hooks/fetching.ts", 2, false, false),
        tree_row("src/hooks/helpers.ts", 2, false, false),
        tree_row("src/components", 1, true, false),
        tree_row(".env", 0, false, false),
        tree_row("README.md", 0, false, false),
    ];
    rows[2].status = Some(FileStatus::Modified);
    rows[2].selected = true;
    rows[0].status = Some(FileStatus::Modified);
    FileTreeState {
        root_name: "tamery".into(),
        rows,
        cursor: Some(2),
        scroll: 0,
        can_collapse: true,
        sort: TreeSort::Name,
        show_sizes: true,
    }
}

pub fn tab(name: &str) -> TabEntry {
    TabEntry {
        id: TabId::File(PathBuf::from(format!("/proj/{name}"))),
        title: name.into(),
        dirty: false,
        preview: false,
        severity: None,
        icon: None,
    }
}

pub fn welcome() -> EditorSlot {
    EditorSlot::Welcome(WelcomeState {
        version: "1.40.1".into(),
        root_name: "tamery".into(),
        branch: Some("main".into()),
        keys: vec![
            ("Enter".into(), "open file".into()),
            ("Ctrl+P".into(), "find file".into()),
            ("F1".into(), "commands".into()),
            ("Ctrl+Alt+F".into(), "search project".into()),
            ("Ctrl+Alt+G".into(), "source control".into()),
            ("Ctrl+K".into(), "keys".into()),
        ],
    })
}

pub fn status() -> StatusBarState {
    StatusBarState {
        server_label: None,
        message: Some(StatusMessage { text: "Saved fetching.ts".into(), tone: Tone::Info }),
        busy: None,
        vim_mode: None,
        repo: None,
        branch: Some("main".into()),
        ahead: 2,
        behind: 1,
        changed: 3,
        problems: Some((2, 1)),
        dirty: false,
        cursor: Some(CursorPos::new(21, 4)),
        line_count: Some(420),
        filetype: Some("ts".into()),
        hints: vec![
            Hint { key: "F1".into(), label: "commands".into(), action: Some(Action::ALL[0]), rank: 0 },
            Hint { key: "Ctrl+K".into(), label: "keys".into(), action: None, rank: 1 },
        ],
    }
}

/// A plausible full-screen state: Files sidebar, three tabs (one active), welcome slot.
pub fn base_state(dark: bool) -> RenderState {
    RenderState {
        theme: theme(dark, false),
        layout: LayoutState {
            sidebar_visible: true,
            sidebar_position: SidebarPosition::Left,
            sidebar_width: 30,
            resizing: false,
        },
        focus: Focus::Tree,
        sidebar: SidebarState {
            view: SidebarView::Files,
            focused: true,
            review_count: 0,
            body: SidebarBody::Files(file_tree()),
        },
        tabs: TabStripState {
            tabs: vec![tab("kbd.tsx"), tab("README.md"), tab("fetching.ts")],
            active: Some(2),
            scroll_x: 0,
            can_back: true,
            can_forward: false,
            markdown: None,
        },
        breadcrumbs: None,
        slot: welcome(),
        status: status(),
        overlays: vec![],
        mouse: None,
    }
}

/// A minimal editor view of `lines` (no decorations), caret at row 0 col 0.
pub fn editor_view(lines: &[&str]) -> EditorView {
    let rows = lines
        .iter()
        .enumerate()
        .map(|(i, l)| EditorRow {
            kind: EditorRowKind::Text,
            line: Some(i),
            col_offset: 0,
            text: (*l).to_string(),
            spans: vec![],
            current_line: i == 0,
            fold: None,
            sign: None,
            git: None,
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        })
        .collect::<Vec<_>>();
    EditorView {
        path: PathBuf::from("/proj/src/hooks/fetching.ts"),
        track: vec![TrackCell::default(); rows.len()],
        rows,
        number_width: 3,
        fold_column: true,
        cursor: Some((0, 0)),
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        tab_size: 2,
        wrap: true,
        hscroll: 0,
        notice: None,
        scroll_lines: lines.len(),
        max_top: lines.len().saturating_sub(1),
    }
}

pub fn render(state: &RenderState, w: u16, h: u16) -> (Buffer, HitMap) {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut hits = HitMap::default();
    term.draw(|f| hits = ui::render(f, state)).unwrap();
    (term.backend().buffer().clone(), hits)
}

/// Row `y` as a string (wide-char trailing cells contribute nothing).
pub fn row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()
}

pub fn screen_text(buf: &Buffer) -> String {
    (0..buf.area.height).map(|y| row(buf, y)).collect::<Vec<_>>().join("\n")
}

/// Cell position of the first occurrence of `needle` (searching row strings by cell).
pub fn find(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buf.area.height {
        let cells: Vec<String> = (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect();
        for x in 0..cells.len() {
            let mut s = String::new();
            for c in &cells[x..] {
                s.push_str(c);
                if s.len() >= needle.len() {
                    break;
                }
            }
            if s.starts_with(needle) {
                return Some((x as u16, y));
            }
        }
    }
    None
}

pub fn has(buf: &Buffer, needle: &str) -> bool {
    find(buf, needle).is_some()
}
