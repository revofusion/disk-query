//! Whole-screen render tests (TestBackend) for druk-rs's ui:
//! chrome, sidebars, tabs, breadcrumbs, status bar, editor pane,
//! markdown view, previews, images, and all 10 overlay variants.
mod ui_support;

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use dq_tui::types::*;
use dq_tui::ui;
use dq_tui::ui::theme::blend;
use ratatui::style::{Color, Modifier};
use ui_support::*;

fn rich_editor_view() -> EditorView {
    let rows = vec![
        EditorRow {
            kind: EditorRowKind::Text,
            line: Some(0),
            col_offset: 0,
            text: "import { foo } from './bar'".into(),
            spans: vec![
                StyledSpan { start: 0, end: 6, style: SpanStyle::Syntax, group: Some(Cow::Borrowed("keyword")) },
                StyledSpan { start: 20, end: 27, style: SpanStyle::Syntax, group: Some(Cow::Borrowed("string")) },
                StyledSpan { start: 9, end: 12, style: SpanStyle::WordHighlight, group: None },
            ],
            current_line: false,
            fold: Some(false),
            sign: None,
            git: Some(LineChangeKind::Added),
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Text,
            line: Some(1),
            col_offset: 0,
            text: "  const x = badName + foo".into(),
            spans: vec![
                StyledSpan { start: 2, end: 7, style: SpanStyle::Syntax, group: Some(Cow::Borrowed("keyword")) },
                StyledSpan { start: 12, end: 19, style: SpanStyle::Diagnostic(Severity::Error), group: None },
                StyledSpan { start: 22, end: 25, style: SpanStyle::SearchCurrent, group: None },
            ],
            current_line: true,
            fold: Some(true),
            sign: Some(GutterSign::Diagnostic(Severity::Error)),
            git: Some(LineChangeKind::Modified),
            indent_guides: vec![0],
            virtual_text: Some(("Cannot find name 'badName'".into(), CardTone::Diagnostic(Severity::Error))),
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Card {
                tone: CardTone::Diagnostic(Severity::Error),
                part: CardPart::Top { title: " ● error ".into() },
            },
            line: None,
            col_offset: 0,
            text: String::new(),
            spans: vec![],
            current_line: false,
            fold: None,
            sign: None,
            git: None,
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Card {
                tone: CardTone::Diagnostic(Severity::Error),
                part: CardPart::Body("Cannot find name 'badName'. Did you mean 'goodName'?".into()),
            },
            line: None,
            col_offset: 0,
            text: String::new(),
            spans: vec![],
            current_line: false,
            fold: None,
            sign: None,
            git: None,
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Card {
                tone: CardTone::Diagnostic(Severity::Error),
                part: CardPart::Bottom,
            },
            line: None,
            col_offset: 0,
            text: String::new(),
            spans: vec![],
            current_line: false,
            fold: None,
            sign: None,
            git: None,
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Text,
            line: Some(2),
            col_offset: 0,
            text: "\treturn x // selected".into(),
            spans: vec![
                StyledSpan { start: 1, end: 7, style: SpanStyle::Selection, group: None },
                StyledSpan { start: 10, end: 21, style: SpanStyle::SearchMatch, group: None },
            ],
            current_line: false,
            fold: None,
            sign: Some(GutterSign::Review),
            git: None,
            indent_guides: vec![0],
            virtual_text: Some(("◆ NOTE Check nullability".into(), CardTone::Review(NoteKind::Note))),
            selected_eol: true,
        },
        EditorRow {
            kind: EditorRowKind::Text,
            line: Some(3),
            col_offset: 0,
            text: "<<<<<<< HEAD".into(),
            spans: vec![StyledSpan { start: 0, end: 12, style: SpanStyle::ConflictMarker, group: None }],
            current_line: false,
            fold: None,
            sign: None,
            git: Some(LineChangeKind::DeletedAbove),
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
        EditorRow {
            kind: EditorRowKind::Filler,
            line: None,
            col_offset: 0,
            text: String::new(),
            spans: vec![],
            current_line: false,
            fold: None,
            sign: None,
            git: None,
            indent_guides: vec![],
            virtual_text: None,
            selected_eol: false,
        },
    ];

    let lines = rows.len();
    let mut track = vec![TrackCell::default(); lines];
    track[0] = TrackCell { problem: None, git: Some(LineChangeKind::Added), thumb: true };
    track[1] = TrackCell { problem: Some(Severity::Error), git: Some(LineChangeKind::Modified), thumb: true };
    track[5] = TrackCell { problem: Some(Severity::Warning), git: None, thumb: false };

    EditorView {
        path: PathBuf::from("/proj/src/hooks/fetching.ts"),
        rows,
        number_width: 3,
        fold_column: true,
        cursor: Some((1, 12)),
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        tab_size: 4,
        wrap: true,
        hscroll: 0,
        track,
        notice: None,
        scroll_lines: lines,
        max_top: lines - 1,
    }
}

fn sample_markdown() -> MarkdownViewState {
    MarkdownViewState {
        path: PathBuf::from("/proj/README.md"),
        name: "README.md".into(),
        blocks: vec![
            MarkdownBlock::Heading {
                level: 1,
                spans: vec![MdSpan { text: "druk-rs Guide".into(), style: MdStyle::default(), url: None }],
            },
            MarkdownBlock::Blank,
            MarkdownBlock::Paragraph(vec![
                MdSpan { text: "A fast ".into(), style: MdStyle::default(), url: None },
                MdSpan { text: "terminal".into(), style: MdStyle { bold: true, ..MdStyle::default() }, url: None },
                MdSpan { text: " editor with ".into(), style: MdStyle::default(), url: None },
                MdSpan { text: "inline_code".into(), style: MdStyle { code: true, ..MdStyle::default() }, url: None },
                MdSpan { text: " and ".into(), style: MdStyle::default(), url: None },
                MdSpan {
                    text: "docs".into(),
                    style: MdStyle { link: true, ..MdStyle::default() },
                    url: Some("https://example.com".into()),
                },
                MdSpan { text: ".".into(), style: MdStyle::default(), url: None },
            ]),
            MarkdownBlock::ListItem {
                depth: 0,
                ordered: None,
                checked: Some(true),
                spans: vec![MdSpan { text: "Completed task".into(), style: MdStyle::default(), url: None }],
            },
            MarkdownBlock::ListItem {
                depth: 0,
                ordered: None,
                checked: Some(false),
                spans: vec![MdSpan { text: "Pending task".into(), style: MdStyle::default(), url: None }],
            },
            MarkdownBlock::ListItem {
                depth: 1,
                ordered: Some(1),
                checked: None,
                spans: vec![MdSpan { text: "Ordered nested item".into(), style: MdStyle::default(), url: None }],
            },
            MarkdownBlock::Quote(vec![MdSpan {
                text: "Quoted wisdom across lines".into(),
                style: MdStyle::default(),
                url: None,
            }]),
            MarkdownBlock::Code {
                lang: Some("rust".into()),
                lines: vec![StyledLine {
                    text: "fn main() { println!(\"hi\"); }".into(),
                    spans: vec![
                        HighlightSpan { start: 0, end: 2, group: Cow::Borrowed("keyword") },
                        HighlightSpan { start: 3, end: 7, group: Cow::Borrowed("function") },
                    ],
                }],
            },
            MarkdownBlock::Table {
                header: vec!["Key".into(), "Action".into()],
                rows: vec![
                    vec!["Ctrl+P".into(), "Open file".into()],
                    vec!["F1".into(), "Command palette".into()],
                ],
            },
            MarkdownBlock::Rule,
        ],
        scroll: 0,
    }
}

#[test]
fn smoke_welcome_both_sizes_both_themes() {
    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            let s = base_state(dark);
            let (buf, hits) = render(&s, w, h);
            assert_eq!(hits.viewports.screen.width, w);
            assert_eq!(hits.viewports.screen.height, h);
            assert!(has(&buf, "fetching.ts"));
            if w >= 120 {
                assert!(has(&buf, "kbd.tsx"));
            }
            assert!(has(&buf, "tamery"));
            assert!(has(&buf, "1.40.1"));
            assert!(has(&buf, "420 LoC"));
            assert!(!has(&buf, "Ln 22"));
            // Bottom-right status bar omits filetype/language label (`ts`).
            let status_row = row(&buf, h - 1);
            assert!(!status_row.contains(" ts "));
            assert!(status_row.contains("420 LoC"));
            assert!(status_row.contains("Search"));

            let mut big = s;
            big.status.line_count = Some(12_345);
            let (bbuf, _) = render(&big, w, h);
            assert!(has(&bbuf, "12,345 LoC"));
        }
    }
}

#[test]
fn editor_pane_gutter_spans_cards_tracks_and_hits() {
    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            let mut s = base_state(dark);
            s.focus = Focus::Editor;
            s.sidebar.focused = false;
            s.breadcrumbs = Some(BreadcrumbsState {
                server_label: None,
                folders: vec!["src".into(), "hooks".into()],
                symbols: vec!["prefetchCore".into()],
            });
            s.slot = EditorSlot::Editor(rich_editor_view());
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);

            // Breadcrumbs + text + gutter + cards + tracks.
            assert!(has(&buf, "prefetchCore"));
            assert!(has(&buf, "import"));
            assert!(has(&buf, "badName"));
            assert!(has(&buf, "● error"));
            assert!(has(&buf, "Cannot find nam"));
            if w >= 120 {
                assert!(has(&buf, "Cannot find name 'badName'"));
            }
            assert!(has(&buf, "╭"));
            assert!(has(&buf, "╰"));
            assert!(has(&buf, glyphs::REVIEW));
            assert!(has(&buf, glyphs::GIT_BAR));
            assert!(has(&buf, glyphs::GIT_DELETED));
            assert!(has(&buf, glyphs::INDENT_GUIDE));
            assert!(has(&buf, glyphs::SCROLL_THUMB));

            // Keyword syntax color on `import`.
            let (ix, iy) = find(&buf, "import").unwrap();
            let kw_fg = ui::theme::syntax_style(&s.theme, "keyword").fg.unwrap();
            assert_eq!(buf[(ix, iy)].fg, kw_fg);

            // Diagnostic underline + color on `badName` (index 13 is 'a', since caret block is at col 12 'b').
            let (bx, by) = find(&buf, "badName").unwrap();
            assert_eq!(buf[(bx, by)].bg, c.cursor); // block caret at col 12
            assert!(buf[(bx + 1, by)].modifier.contains(Modifier::UNDERLINED));
            assert_eq!(buf[(bx + 1, by)].underline_color, c.error);

            // Selection bg on `return`.
            let (rx, ry) = find(&buf, "return").unwrap();
            assert_eq!(buf[(rx, ry)].bg, c.tree_selected_bg);

            // Conflict marker bold dirty.
            let (cx, cy) = find(&buf, "<<<<<<<").unwrap();
            assert_eq!(buf[(cx, cy)].fg, c.dirty);
            assert!(buf[(cx, cy)].modifier.contains(Modifier::BOLD));

            // Hit targets & viewports.
            assert!(hits.viewports.editor_text.width > 0);
            assert_eq!(hits.hit(ix, iy).map(|r| &r.target), Some(&HitTarget::EditorText));
            let text_left = hits.viewports.editor_text.x;
            assert!(matches!(hits.hit(text_left - 2, iy).map(|r| &r.target), Some(HitTarget::EditorGutter(0))));
            assert_eq!(hits.hit(w - 1, iy).map(|r| &r.target), Some(&HitTarget::EditorScrollbar));
        }
    }
}

#[test]
fn editor_notice_vim_modes_hscroll_preview_and_image() {
    // Notice banner + Vim INSERT (line cursor, no block invert) + hscroll.
    let mut s = base_state(true);
    let mut ev = editor_view(&["0123456789abcdefghij"]);
    ev.notice = Some("File changed on disk — press r to reload".into());
    ev.wrap = false;
    ev.hscroll = 10;
    ev.cursor = Some((0, 12));
    ev.vim_mode = Some(VimMode::Insert);
    s.status.vim_mode = Some(VimMode::Insert);
    s.slot = EditorSlot::Editor(ev);
    let (buf, _) = render(&s, 120, 36);
    assert!(has(&buf, "File changed on disk"));
    assert!(has(&buf, "abcdefghij"));
    assert!(has(&buf, "INSERT"));

    // File preview.
    let mut s = base_state(true);
    s.slot = EditorSlot::Preview(PreviewState::File(editor_view(&["preview line one"])));
    let (buf, _) = render(&s, 120, 36);
    assert!(has(&buf, "fetching.ts"));
    assert!(has(&buf, "preview"));
    assert!(has(&buf, "preview line one"));

    // Dir preview.
    let mut s = base_state(false);
    s.slot = EditorSlot::Preview(PreviewState::Dir {
        path: PathBuf::from("/proj/src"),
        entries: vec![
            TreeNode { path: "/proj/src/ui".into(), name: "ui".into(), depth: 0, is_dir: true, symlink: false, size_bytes: None },
            TreeNode { path: "/proj/src/lib.rs".into(), name: "lib.rs".into(), depth: 0, is_dir: false, symlink: true, size_bytes: None },
        ],
        scroll: 0,
    });
    let (buf, hits) = render(&s, 120, 36);
    assert!(has(&buf, "ui/"));
    assert!(has(&buf, "lib.rs"));
    assert!(has(&buf, glyphs::SYMLINK));
    assert!(hits.viewports.page_list > 0);

    // Image placeholder.
    let mut s = base_state(true);
    s.slot = EditorSlot::Image {
        path: PathBuf::from("/proj/assets/screenshot.png"),
        note: "1920×1080 · 420 KB".into(),
    };
    let (buf, _) = render(&s, 120, 36);
    assert!(has(&buf, "screenshot.png"));
    assert!(has(&buf, "1920×1080"));
    assert!(has(&buf, "Image"));
}

#[test]
fn markdown_view_blocks_scroll_and_themes() {
    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            let mut s = base_state(dark);
            s.layout.sidebar_visible = false;
            s.tabs.markdown = Some(true);
            s.slot = EditorSlot::Markdown(sample_markdown());
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);

            assert!(has(&buf, "README.md"));
            assert!(has(&buf, "Tab source"));
            assert!(has(&buf, "druk-rs Guide"));
            assert!(has(&buf, "Completed task"));
            assert!(has(&buf, "[✓]"));
            assert!(has(&buf, "[ ]"));
            assert!(has(&buf, "1."));
            assert!(has(&buf, "Quoted wisdom"));
            assert!(has(&buf, "rust"));
            assert!(has(&buf, "fn main()"));
            assert!(hits.viewports.page_list > 0);

            if h >= 30 {
                assert!(has(&buf, "Command palette"));
                assert!(has(&buf, "─┼─"));
            }

            // Code block painted on panel_bg with syntax highlight on `fn`.
            let (fx, fy) = find(&buf, "fn main()").unwrap();
            assert_eq!(buf[(fx, fy)].bg, c.panel_bg);
            let kw_fg = ui::theme::syntax_style(&s.theme, "keyword").fg.unwrap();
            assert_eq!(buf[(fx, fy)].fg, kw_fg);
        }
    }
}

#[test]
fn overlays_prompt_confirm_choice_and_scrim() {
    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            // 1. Prompt with error + scrim check.
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Prompt(PromptOverlay {
                title: " New file ".into(),
                field: TextField { value: "foo.rs".into(), cursor: 6, placeholder: "path…".into() },
                error: Some("name taken".into()),
                footer: "Enter confirm · Esc cancel".into(),
            })];
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "New file"));
            assert!(has(&buf, "foo.rs"));
            assert!(has(&buf, "name taken"));
            // Bottom-left status cell (0, h - 1) outside modal is darkened by 45% black scrim.
            let expected_scrim = blend(c.bar_bg, Color::Rgb(0, 0, 0), 0.45);
            assert_eq!(buf[(0, h - 1)].bg, expected_scrim);
            assert_eq!(hits.hit(0, h - 1).map(|r| &r.target), Some(&HitTarget::OverlayBackdrop));

            // Transparent theme skips scrim.
            s.theme = theme(dark, true);
            let (tbuf, _) = render(&s, w, h);
            assert_eq!(tbuf[(0, h - 1)].bg, Color::Reset);

            // 2. Confirm (danger) + button hit targets.
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Confirm(ConfirmOverlay {
                title: "Remove file".into(),
                message: "Permanently delete src/old.rs?".into(),
                verb: "Delete".into(),
                danger: true,
                confirm_selected: true,
            })];
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "Remove file"));
            assert!(has(&buf, "Permanently delete"));
            let (dx, dy) = find(&buf, " Delete ").unwrap();
            assert_eq!(hits.hit(dx, dy).map(|r| &r.target), Some(&HitTarget::OverlayConfirm));
            let (cx, cy) = find(&buf, " Cancel ").unwrap();
            assert_eq!(hits.hit(cx, cy).map(|r| &r.target), Some(&HitTarget::OverlayCancel));

            // 3. Choice overlay.
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Choice(ChoiceOverlay {
                title: "Disk conflict".into(),
                message: "The file changed on disk.".into(),
                choices: vec![
                    ChoiceItem { id: "reload".into(), label: "Reload from disk".into(), note: "lose edits".into() },
                    ChoiceItem { id: "keep".into(), label: "Keep buffer".into(), note: "".into() },
                ],
                selected: 1,
            })];
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "Disk conflict"));
            assert!(has(&buf, "Reload from disk"));
            let (kx, ky) = find(&buf, "Keep buffer").unwrap();
            assert_eq!(hits.hit(kx, ky).map(|r| &r.target), Some(&HitTarget::OverlayItem(1)));
        }
    }
}

#[test]
fn overlays_list_search_problems_help_keypeek_completion_hover() {
    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            // 4. List (Command Palette with trail & fuzzy match highlights).
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::List(ListOverlay {
                kind: ListKind::Palette,
                title: "Commands".into(),
                query: TextField { value: "sv".into(), cursor: 2, placeholder: "Type to filter…".into() },
                trail: vec!["File".into()],
                items: vec![
                    ListItem {
                        label: "Save".into(),
                        detail: "write buffer".into(),
                        hint: "Ctrl+S".into(),
                        checked: true,
                        has_children: false,
                        matched: vec![0, 2],
                    },
                    ListItem {
                        label: "Git".into(),
                        detail: "".into(),
                        hint: "".into(),
                        checked: false,
                        has_children: true,
                        matched: vec![],
                    },
                ],
                selected: 0,
                scroll: 0,
                empty: "No matching commands".into(),
            })];
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "File"));
            assert!(has(&buf, "Save"));
            assert!(has(&buf, "Ctrl+S"));
            let (sx, sy) = find(&buf, "Save").unwrap();
            assert_eq!(buf[(sx, sy)].fg, c.accent); // fuzzy match highlighted
            assert_eq!(hits.hit(sx, sy).map(|r| &r.target), Some(&HitTarget::OverlayItem(0)));

            // 5a. In-file Search: top-right, NO scrim, NO backdrop hit!
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Search(SearchOverlay {
                scope: SearchScope::File,
                query: TextField { value: "fetch".into(), cursor: 5, placeholder: "Search…".into() },
                replace: Some(TextField { value: "load".into(), cursor: 4, placeholder: "Replace…".into() }),
                replace_focused: true,
                options: SearchOptions { case_sensitive: true, whole_word: false, regex: true },
                summary: "2 of 5".into(),
                error: false,
                groups: vec![],
                selected: 0,
                scroll: 0,
                scanning: false,
                preview: vec![],
                preview_hit: None,
            })];
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "Search in file"));
            assert!(has(&buf, "fetch"));
            assert!(has(&buf, "load"));
            assert!(has(&buf, "2 of 5"));
            assert!(has(&buf, "Aa"));
            assert!(has(&buf, ".*"));
            // No scrim at (0, h - 1) and backdrop does NOT swallow clicks!
            assert_eq!(buf[(0, h - 1)].bg, c.bar_bg);
            assert_ne!(hits.hit(0, h - 1).map(|r| &r.target), Some(&HitTarget::OverlayBackdrop));

            // 5b. Project Search: centered with scrim, grouped results & preview.
            let mut s = base_state(dark);
            let m = SearchMatch {
                path: Some(PathBuf::from("/proj/src/lib.rs")),
                line: 9,
                col: 4,
                end_col: 9,
                preview: "let fetch = run();".into(),
            };
            s.overlays = vec![OverlayState::Search(SearchOverlay {
                scope: SearchScope::Project,
                query: TextField { value: "fetch".into(), cursor: 5, placeholder: "Search…".into() },
                replace: None,
                replace_focused: false,
                options: SearchOptions::default(),
                summary: "1 of 1 in 1 file".into(),
                error: false,
                groups: vec![SearchFileGroup {
                    path: PathBuf::from("/proj/src/lib.rs"),
                    rel: "src/lib.rs".into(),
                    matches: vec![m.clone()],
                    folded: false,
                }],
                selected: 1,
                scroll: 0,
                scanning: false,
                preview: vec![
                    (8, StyledLine { text: "// setup".into(), spans: vec![] }),
                    (9, StyledLine {
                        text: "let fetch = run();".into(),
                        spans: vec![HighlightSpan { start: 0, end: 3, group: Cow::Borrowed("keyword") }],
                    }),
                ],
                preview_hit: Some(m),
            })];
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "Search in project"));
            assert!(has(&buf, "src/lib.rs"));
            assert!(has(&buf, "1 match"));
            assert!(has(&buf, "fetch"));
            assert!(hits.viewports.overlay_list > 0);
            if h >= 30 {
                assert!(has(&buf, "// setup"));
            }

            // 6. Problems overlay.
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Problems(ProblemsOverlay {
                title: "Problems".into(),
                rows: vec![
                    ProblemRow {
                        rel: "src/app.rs".into(),
                        diagnostic: Diagnostic {
                            path: "/proj/src/app.rs".into(),
                            line: 14,
                            col: 3,
                            end_line: 14,
                            end_col: 10,
                            severity: Severity::Error,
                            message: "mismatched types: expected u32".into(),
                            source: Some("rustc".into()),
                            code: Some("E0308".into()),
                        },
                    },
                    ProblemRow {
                        rel: "src/ui.rs".into(),
                        diagnostic: Diagnostic {
                            path: "/proj/src/ui.rs".into(),
                            line: 4,
                            col: 0,
                            end_line: 4,
                            end_col: 6,
                            severity: Severity::Warning,
                            message: "unused variable".into(),
                            source: Some("rustc".into()),
                            code: None,
                        },
                    },
                ],
                selected: 0,
                scroll: 0,
            })];
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "Problems"));
            assert!(has(&buf, "1 error · 1 warning"));
            assert!(has(&buf, "src/app.rs:15:4"));
            assert!(has(&buf, "mismatched types"));
            assert!(hits.viewports.overlay_list > 0);

            // 7. Help overlay.
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::Help(HelpOverlay {
                sections: vec![
                    HelpSection {
                        title: "Navigation".into(),
                        rows: vec![("Ctrl+P".into(), "Open file".into()), ("F1".into(), "Commands".into())],
                    },
                    HelpSection {
                        title: "Editing".into(),
                        rows: vec![("Ctrl+S".into(), "Save".into())],
                    },
                ],
                scroll: 0,
            })];
            let (buf, _) = render(&s, w, h);
            assert!(has(&buf, "Keyboard shortcuts"));
            assert!(has(&buf, "Navigation"));
            assert!(has(&buf, "Ctrl+P"));

            // 8. KeyPeek bottom strip (no scrim).
            let mut s = base_state(dark);
            s.overlays = vec![OverlayState::KeyPeek(KeyPeekOverlay {
                scope: KeyScope::Editor,
                sections: vec![
                    HelpSection {
                        title: "File".into(),
                        rows: vec![("Ctrl+S".into(), "Save".into()), ("Ctrl+W".into(), "Close".into())],
                    },
                    HelpSection {
                        title: "Search".into(),
                        rows: vec![("Ctrl+F".into(), "Find".into())],
                    },
                ],
            })];
            let c = s.theme.colors;
            let (buf, _) = render(&s, w, h);
            assert!(has(&buf, "Keys · editor"));
            assert!(has(&buf, "Ctrl+S"));
            assert_eq!(buf[(0, h - 1)].bg, c.bar_bg); // no scrim

            // 9. Completion popup anchored at editor caret.
            let mut s = base_state(dark);
            s.slot = EditorSlot::Editor(rich_editor_view());
            s.overlays = vec![OverlayState::Completion {
                items: vec![
                    CompletionItem {
                        label: "fetchData".into(),
                        detail: Some("fn fetchData(url: &str) -> Result<String>".into()),
                        insert_text: "fetchData".into(),
                        kind: Some("function".into()),
                    },
                    CompletionItem {
                        label: "FetchConfig".into(),
                        detail: None,
                        insert_text: "FetchConfig".into(),
                        kind: Some("struct".into()),
                    },
                ],
                selected: 0,
            }];
            let (buf, hits) = render(&s, w, h);
            assert!(has(&buf, "fetchData"));
            assert!(has(&buf, "FetchConfig"));
            let (cx, cy) = find(&buf, "fetchData").unwrap();
            assert_eq!(hits.hit(cx, cy).map(|r| &r.target), Some(&HitTarget::OverlayItem(0)));

            // 10. Hover documentation popup near caret.
            let mut s = base_state(dark);
            s.slot = EditorSlot::Editor(rich_editor_view());
            s.overlays = vec![OverlayState::Hover {
                title: "docs".into(),
                lines: vec![
                    "fn prefetch(id: usize) -> bool".into(),
                    "".into(),
                    "Loads resource metadata ahead of time.".into(),
                ],
            }];
            let (buf, _) = render(&s, w, h);
            assert!(has(&buf, "docs"));
            assert!(has(&buf, "prefetch"));
            assert!(has(&buf, "Loads resource"));
        }
    }
}

#[test]
fn sidebars_right_position_and_tiny_screens_never_panic() {
    // Exercise all 4 sidebar views + right-side layout + Unicode icons.
    let mut s = base_state(true);
    let mut t = ui::theme::github_dark();
    t.id = "dark".into();
    s.theme = Arc::new(ui::theme::resolve(&t, false, Some(ui::icons::unicode_icons())));
    s.layout.sidebar_position = SidebarPosition::Right;
    s.layout.resizing = true;

    let bodies = vec![
        (SidebarView::Files, SidebarBody::Files(file_tree())),
        (
            SidebarView::Git,
            SidebarBody::Git(GitPanelState {
                in_repo: true,
                headline: "main ↑1".into(),
                base: None,
                staging: true,
                busy: false,
                rows: vec![
                    ChangeRow::Section { area: ChangeArea::Unstaged, count: 1, collapsed: false },
                    ChangeRow::File {
                        change: FileChange {
                            path: "/proj/src/lib.rs".into(),
                            rel: "src/lib.rs".into(),
                            status: FileStatus::Modified,
                            area: ChangeArea::Unstaged,
                            old_rel: None,
                        },
                        label: "lib.rs".into(),
                        depth: 0,
                    },
                ],
                cursor: 1,
                scroll: 0,
                commit_message: "wip".into(),
                message_editing: true,
                message_cursor: 3,
                has_message_history: true,
                has_upstream: true,
                has_branch: true,
                ahead: 1,
                behind: 0,
                can_collapse: true,
            }),
        ),
        (
            SidebarView::Extensions,
            SidebarBody::Extensions(ExtensionsPanelState {
                query: "rust".into(),
                searching: true,
                rows: vec![
                    ExtensionRow::Section { label: "Installed".into(), count: 1, collapsed: false },
                    ExtensionRow::Item {
                        id: "rust".into(),
                        name: "Rust".into(),
                        description: "Rust syntax & LSP".into(),
                        version: "1.0.0".into(),
                        installed: true,
                        enabled: true,
                        builtin: true,
                        update_available: false,
                        categories: vec![ExtensionCategory::Language, ExtensionCategory::Lsp],
                    },
                ],
                cursor: 1,
                scroll: 0,
                note: None,
            }),
        ),
    ];

    for (view, body) in bodies {
        s.sidebar.view = view;
        s.sidebar.body = body;
        let (buf, hits) = render(&s, 120, 36);
        assert_eq!(hits.viewports.screen.width, 120);
        assert!(buf.area.width == 120);
        // Tiny terminals must never panic.
        for (w, h) in [(0, 0), (1, 1), (4, 3), (12, 6)] {
            let _ = render(&s, w, h);
        }
    }

    // Tiny terminals across editor, markdown, and every overlay.
    let slots = vec![
        EditorSlot::Editor(rich_editor_view()),
        EditorSlot::Markdown(sample_markdown()),
        EditorSlot::Preview(PreviewState::File(rich_editor_view())),
        EditorSlot::Image { path: "/proj/a.png".into(), note: "1x1".into() },
    ];
    for slot in slots {
        let mut st_case = base_state(true);
        st_case.slot = slot;
        st_case.overlays = vec![
            OverlayState::Completion { items: vec![], selected: 0 },
            OverlayState::Hover { title: "".into(), lines: vec!["x".into(); 30] },
            OverlayState::KeyPeek(KeyPeekOverlay { scope: KeyScope::Tree, sections: vec![] }),
        ];
        for (w, h) in [(0, 0), (1, 1), (3, 2), (10, 5)] {
            let _ = render(&st_case, w, h);
        }
    }
}

#[test]
fn servers_panel_file_tree_sizes_sort_and_remote_chrome() {
    let go_ct = ContainerEntry {
        id: 113,
        name: "go".into(),
        status: "running".into(),
        mountpoint: Some("/var/lib/lxc/113/rootfs".into()),
    };
    let stopped_ct = ContainerEntry {
        id: 403,
        name: "archive".into(),
        status: "stopped".into(),
        mountpoint: Some("/var/lib/lxc/403/rootfs".into()),
    };
    let items = vec![
        ServerPanelItem::Host(ServerRow {
            id: "local".into(),
            label: "This Mac".into(),
            host: None,
            root: "/Users/ada/work".into(),
            source: ServerSource::Local,
            status: ServerStatus::Local,
            disk_summary: Some("412/1000 GB · 41%".into()),
            dq_available: true,
            active: false,
            containers: Vec::new(),
            containers_expanded: false,
        }),
        ServerPanelItem::Host(ServerRow {
            id: "pv1".into(),
            label: "pv1".into(),
            host: Some("pv1".into()),
            root: "/srv/data".into(),
            source: ServerSource::Herdr,
            status: ServerStatus::Connected,
            disk_summary: Some("1.82/4.00 TB · 46%".into()),
            dq_available: true,
            active: true,
            containers: vec![go_ct.clone(), stopped_ct.clone()],
            containers_expanded: true,
        }),
        ServerPanelItem::Container {
            server_id: "pv1".into(),
            host: Some("pv1".into()),
            container: go_ct,
            active: true,
        },
        ServerPanelItem::Container {
            server_id: "pv1".into(),
            host: Some("pv1".into()),
            container: stopped_ct,
            active: false,
        },
        ServerPanelItem::Host(ServerRow {
            id: "spin".into(),
            label: "legion".into(),
            host: Some("legion".into()),
            root: "/".into(),
            source: ServerSource::Herdr,
            status: ServerStatus::Connecting,
            disk_summary: None,
            dq_available: false,
            active: false,
            containers: Vec::new(),
            containers_expanded: false,
        }),
        ServerPanelItem::Host(ServerRow {
            id: "down".into(),
            label: "bork".into(),
            host: Some("bork".into()),
            root: "/".into(),
            source: ServerSource::Herdr,
            status: ServerStatus::Error("connection refused".into()),
            disk_summary: None,
            dq_available: false,
            active: false,
            containers: Vec::new(),
            containers_expanded: false,
        }),
        ServerPanelItem::Section {
            label: "SSH CONFIG".into(),
            count: 18,
            collapsed: true,
        },
    ];

    for dark in [true, false] {
        for (w, h) in [(120, 36), (60, 20)] {
            // 1. Clean 4-tab sidebar (no Review tab) + FLEET panel + remote status & breadcrumbs.
            let mut s = base_state(dark);
            s.sidebar.view = SidebarView::Servers;
            s.sidebar.body = SidebarBody::Servers {
                items: items.clone(),
                selected: 1,
                scroll: 0,
                focused: true,
            };
            s.status.server_label = Some("pv1".into());
            s.breadcrumbs = Some(BreadcrumbsState {
                server_label: Some("pv1".into()),
                folders: vec!["srv".into(), "data".into()],
                symbols: vec!["run".into()],
            });
            let c = s.theme.colors;
            let (buf, hits) = render(&s, w, h);

            // 4-tab sidebar (`Files  Git  Servers  Ext`), no `Review`.
            assert!(!has(&buf, "Review"));
            assert!(has(&buf, "Files"));
            assert!(has(&buf, "Git"));
            assert!(has(&buf, "Servers"));
            assert!(has(&buf, "Ext"));

            // FLEET header, host cards with `▾ 2` chevron, nested containers, footer.
            assert!(has(&buf, "FLEET"));
            assert!(has(&buf, "This Mac"));
            assert!(has(&buf, "pv1"));
            assert!(has(&buf, "▾ 2"));
            assert!(has(&buf, "1.82/4.00 TB · 46%"));
            assert!(has(&buf, "│ • go"));
            assert!(has(&buf, "113"));
            assert!(has(&buf, "│ • archive"));
            assert!(has(&buf, "403"));
            assert!(has(&buf, "Enter open · →/← fold · r"));
            assert!(has(&buf, "◉ pv1"));
            assert!(has(&buf, "pv1 › srv"));

            // Active pv1 left bar uses pv1 identity gold (#d9a13b), dot at x=1, and card hits ServerRow(1).
            let (px, py) = find(&buf, "▎● pv1").unwrap();
            assert_eq!(px, 0);
            assert_eq!(buf[(px, py)].fg, Color::Rgb(0xd9, 0xa1, 0x3b));
            assert_eq!(hits.hit(px, py).map(|r| &r.target), Some(&HitTarget::ServerRow(1)));

            // Clicking `▾ 2` chevron hits ServerToggleExpand(1) (topmost over card).
            let (cx, cy) = find(&buf, "▾ 2").unwrap();
            assert_eq!(hits.hit(cx, cy).map(|r| &r.target), Some(&HitTarget::ServerToggleExpand(1)));

            // Nested running container row aligns at x=1, hits ServerRow(2), and has green `•`.
            let (gx, gy) = find(&buf, "│ • go").unwrap();
            assert_eq!(gx, 1);
            assert_eq!(hits.hit(gx, gy).map(|r| &r.target), Some(&HitTarget::ServerRow(2)));
            assert_eq!(buf[(gx + 2, gy)].fg, c.git_added);

            // Remote status bar pill is bold accent and clickable -> StatusServer.
            let (sx, sy) = find(&buf, "◉ pv1").unwrap();
            assert_eq!(buf[(sx, sy)].fg, c.accent);
            assert!(buf[(sx, sy)].modifier.contains(Modifier::BOLD));
            assert_eq!(hits.hit(sx, sy).map(|r| &r.target), Some(&HitTarget::StatusServer));

            // Breadcrumbs server prefix is bold accent.
            let (bx, by) = find(&buf, "pv1 ›").unwrap();
            assert_eq!(buf[(bx, by)].fg, c.accent);
            assert!(buf[(bx, by)].modifier.contains(Modifier::BOLD));

            if h >= 30 {
                assert!(has(&buf, "connecting…"));
                assert!(has(&buf, "connection refused"));
                assert!(has(&buf, "▸ SSH CONFIG (18)"));
                let (shx, shy) = find(&buf, "▸ SSH CONFIG (18)").unwrap();
                assert_eq!(hits.hit(shx, shy).map(|r| &r.target), Some(&HitTarget::ServerRow(6)));
            }

            // Bottom-right clickable `Search` button (universal ASCII when no patched font).
            let (srx, sry) = find(&buf, "/ Search").unwrap();
            assert_eq!(sry, h - 1);
            assert_eq!(hits.hit(srx, sry).map(|r| &r.target), Some(&HitTarget::StatusSearch));

            // 2. Local status bar pill (`◈ local`).
            s.status.server_label = Some("local".into());
            let (lbuf, lhits) = render(&s, w, h);
            let (lx, ly) = find(&lbuf, "◈ local").unwrap();
            assert_eq!(lhits.hit(lx, ly).map(|r| &r.target), Some(&HitTarget::StatusServer));

            // 3. File tree with VS Code Nerd icons:
            //    - Default `TreeSort::Name`: shows `Size` button + git marks (`M`), NO sizes.
            //    - Active `TreeSort::SizeDesc`: shows bold accent `↓Size` button + compact disk
            //      sizes (`3.6G`, `692K`, `—`) IN PLACE OF git marks (`M` suppressed).
            let mut ft = file_tree();
            ft.sort = TreeSort::Name;
            ft.show_sizes = false;
            ft.rows[0].node.size_bytes = Some(3_865_470_566); // 3.6G (src, has git Modified)
            ft.rows[1].node.size_bytes = Some(692 * 1024); // 692K
            ft.rows[2].node.size_bytes = Some(57_344); // 56.0K (fetching.ts, has git Modified)
            ft.rows[5].node.size_bytes = None; // .env (unknown -> `—` in Size mode)
            let mut fs_state = base_state(dark);
            let base_theme = if dark { ui::theme::github_dark() } else { ui::theme::github_light() };
            fs_state.theme = Arc::new(ui::theme::resolve(&base_theme, false, Some(ui::icons::nerd_icons())));
            fs_state.sidebar.body = SidebarBody::Files(ft.clone());
            let (fbuf, fhits) = render(&fs_state, w, h);

            // Sidebar viewport rect populated for full-sidebar wheel hit-testing.
            assert_eq!(fhits.viewports.sidebar_rect.x, 0);
            assert_eq!(fhits.viewports.sidebar_rect.y, 0);
            assert_eq!(fhits.viewports.sidebar_rect.width, 30);
            assert_eq!(fhits.viewports.sidebar_rect.height, h - 1);

            // Nerd Search button in bottom-right status bar.
            let (nsx, nsy) = find(&fbuf, "\u{f002} Search").unwrap();
            assert_eq!(nsy, h - 1);
            assert_eq!(fhits.hit(nsx, nsy).map(|r| &r.target), Some(&HitTarget::StatusSearch));

            // VS Code Nerd folder & file icons rendered with 1-cell icon + 1 space
            // (no accordion `▸`/`▾`), and unified left margin `x = 1` across tabs/header/root/tree.
            assert_eq!(find(&fbuf, "Files").unwrap().0, 1);
            assert_eq!(find(&fbuf, "EXPLORER").unwrap().0, 1);
            assert_eq!(find(&fbuf, "TAMERY").unwrap().0, 1);
            assert_eq!(find(&fbuf, "\u{f07c} src").unwrap().0, 1);
            assert_eq!(find(&fbuf, "\u{f462} .env").unwrap().0, 1);
            assert!(has(&fbuf, "\u{f07b} components"));
            assert!(has(&fbuf, "\u{e628} fetching.ts"));
            assert!(has(&fbuf, "\u{e73e} README.md"));
            assert!(!has(&fbuf, "▸ components"));
            assert!(!has(&fbuf, "▾ src"));

            // Name mode: `Size` button clickable -> TreeSortToggle; shows `M` at right margin (col 28), hides sizes.
            let (bx, by) = find(&fbuf, "Size").unwrap();
            assert_eq!(by, 1); // Explorer header row
            assert_eq!(fhits.hit(bx, by).map(|r| &r.target), Some(&HitTarget::TreeSortToggle));
            assert!(!has(&fbuf, "↓Size"));
            assert!(!has(&fbuf, "3.6G"));
            assert!(!has(&fbuf, "692K"));
            let (_, src_y) = find(&fbuf, "\u{f07c} src").unwrap();
            assert_eq!(fbuf[(28, src_y)].symbol(), "M");

            // Size mode (`TreeSort::SizeDesc`): `↓Size` bold accent + sizes REPLACE git marks (`M`),
            // right-aligned to the exact same right margin (col 28).
            ft.sort = TreeSort::SizeDesc;
            ft.show_sizes = true;
            fs_state.sidebar.body = SidebarBody::Files(ft);
            let (sbuf, shits) = render(&fs_state, w, h);
            let (dx, dy) = find(&sbuf, "↓Size").unwrap();
            assert_eq!(dy, 1);
            assert_eq!(sbuf[(dx, dy)].fg, c.accent);
            assert!(sbuf[(dx, dy)].modifier.contains(Modifier::BOLD));
            assert_eq!(shits.hit(dx, dy).map(|r| &r.target), Some(&HitTarget::TreeSortToggle));
            assert!(has(&sbuf, "3.6G"));
            assert!(has(&sbuf, "692K"));
            assert!(has(&sbuf, "56K"));
            assert!(has(&sbuf, "—"));
            // `M` git mark is replaced by `3.6G` ending at col 28 (`G`).
            let (_, src_y2) = find(&sbuf, "\u{f07c} src").unwrap();
            assert_eq!(sbuf[(28, src_y2)].symbol(), "G");
            assert_ne!(sbuf[(28, src_y2)].symbol(), "M");
        }
    }

    // Tiny screens with Servers panel never panic.
    let mut tiny = base_state(true);
    tiny.sidebar.view = SidebarView::Servers;
    tiny.sidebar.body = SidebarBody::Servers { items, selected: 0, scroll: 0, focused: true };
    tiny.status.server_label = Some("pv1".into());
    for (w, h) in [(0, 0), (1, 1), (4, 3), (12, 6)] {
        let _ = render(&tiny, w, h);
    }

    // Large 500-block Markdown renders cleanly at scroll 0 and mid-document.
    let mut big_md = sample_markdown();
    big_md.blocks = (0..500)
        .map(|i| MarkdownBlock::Paragraph(vec![MdSpan {
            text: format!("Paragraph block number {i} with sample text."),
            style: MdStyle::default(),
            url: None,
        }]))
        .collect();
    let mut md_state = base_state(true);
    md_state.layout.sidebar_visible = false;
    md_state.slot = EditorSlot::Markdown(big_md);
    let (mbuf, _) = render(&md_state, 120, 36);
    assert!(has(&mbuf, "Paragraph block number 0"));
}

#[test]
fn narrow_sidebar_keeps_gap_between_long_filename_and_git_mark() {
    let mut s = base_state(true);
    let base_theme = ui::theme::github_dark();
    s.theme = Arc::new(ui::theme::resolve(&base_theme, false, Some(ui::icons::nerd_icons())));
    s.layout.sidebar_width = 26;

    let mut row_item = tree_row("src/exact-effort.test.ts", 1, false, false);
    row_item.status = Some(FileStatus::Modified);
    let mut ft = file_tree();
    ft.rows = vec![tree_row("src", 0, true, true), row_item];
    ft.cursor = Some(1);
    ft.sort = TreeSort::Name;
    s.sidebar.body = SidebarBody::Files(ft);

    let (buf, _) = render(&s, 80, 24);
    let (_, fy) = find(&buf, "exact-effort").unwrap();
    let line = row(&buf, fy);
    let sidebar_slice: String = line.chars().take(26).collect();
    // Mark `M` sits at col 24 (`width - 2`), preceded by at least 1 space cell (col 23) and `…` (col 22).
    assert_eq!(buf[(24, fy)].symbol(), "M", "expected M at col 24 in: {sidebar_slice:?}");
    assert_eq!(buf[(23, fy)].symbol(), " ", "expected space gap before M in: {sidebar_slice:?}");
    assert_eq!(buf[(22, fy)].symbol(), "…", "expected truncation ellipsis before gap in: {sidebar_slice:?}");
    assert!(!sidebar_slice.contains("tsM"), "filename must never touch git mark: {sidebar_slice:?}");
}

#[test]
fn context_menu_overlay_renders_items_separators_hits_and_flips_at_edges() {
    let items = vec![
        ContextMenuItem {
            label: "New File".into(),
            shortcut: "a".into(),
            enabled: true,
            danger: false,
            separator_before: false,
        },
        ContextMenuItem {
            label: "Rename".into(),
            shortcut: "r".into(),
            enabled: true,
            danger: false,
            separator_before: false,
        },
        ContextMenuItem {
            label: "Paste".into(),
            shortcut: "p".into(),
            enabled: false,
            danger: false,
            separator_before: true,
        },
        ContextMenuItem {
            label: "Delete".into(),
            shortcut: "d".into(),
            enabled: true,
            danger: true,
            separator_before: true,
        },
    ];

    // 1. Normal anchor at (10, 8) on 80x24: no full-screen dim scrim, crisp items/shortcuts/separators.
    let base = base_state(true);
    let (plain_buf, _) = render(&base, 80, 24);
    let mut s = base_state(true);
    s.overlays.push(OverlayState::ContextMenu(ContextMenuOverlay {
        x: 10,
        y: 8,
        items: items.clone(),
        selected: 0,
    }));
    let c = s.theme.colors;
    let (buf, hits) = render(&s, 80, 24);

    // Background outside popup is NOT dimmed (matches plain_buf bg at (0, 0)).
    assert_eq!(buf[(0, 0)].bg, plain_buf[(0, 0)].bg);
    assert_eq!(hits.hit(0, 0).map(|r| &r.target), Some(&HitTarget::OverlayBackdrop));

    // Rounded border anchored at (10, 8).
    assert_eq!(buf[(10, 8)].symbol(), "╭");
    assert!(has(&buf, "New File"));
    assert!(has(&buf, "Rename"));
    assert!(has(&buf, "Paste"));
    assert!(has(&buf, "Delete"));

    // Item 0 (selected) -> OverlayItem(0) with tree_selected_bg and shortcut `a`.
    let (nx, ny) = find(&buf, "New File").unwrap();
    assert_eq!(ny, 9);
    assert_eq!(buf[(nx, ny)].bg, c.tree_selected_bg);
    assert_eq!(hits.hit(nx, ny).map(|r| &r.target), Some(&HitTarget::OverlayItem(0)));

    // Separator drawn above `Paste` (y = 11) and `Paste` disabled in faint fg (y = 12).
    assert_eq!(buf[(11, 11)].symbol(), "─");
    let (px, py) = find(&buf, "Paste").unwrap();
    assert_eq!(py, 12);
    assert_eq!(buf[(px, py)].fg, c.faint);
    assert_eq!(hits.hit(px, py).map(|r| &r.target), Some(&HitTarget::OverlayItem(2)));

    // Separator drawn above `Delete` (y = 13) and `Delete` danger in error fg (y = 14).
    assert_eq!(buf[(11, 13)].symbol(), "─");
    let (dx, dy) = find(&buf, "Delete").unwrap();
    assert_eq!(dy, 14);
    assert_eq!(buf[(dx, dy)].fg, c.error);
    assert_eq!(hits.hit(dx, dy).map(|r| &r.target), Some(&HitTarget::OverlayItem(3)));

    // 2. Bottom-right anchor (78, 22) on 80x24 flips left & up so the entire popup stays on screen.
    let mut edge = base_state(false);
    edge.overlays.push(OverlayState::ContextMenu(ContextMenuOverlay {
        x: 78,
        y: 22,
        items,
        selected: 1,
    }));
    let (ebuf, ehits) = render(&edge, 80, 24);
    let (rx, ry) = find(&ebuf, "Rename").unwrap();
    assert!(rx < 78 && ry < 22, "menu near bottom-right should flip left & up: ({rx}, {ry})");
    assert_eq!(ehits.hit(rx, ry).map(|r| &r.target), Some(&HitTarget::OverlayItem(1)));
    assert_eq!(ehits.hit(0, 0).map(|r| &r.target), Some(&HitTarget::OverlayBackdrop));
}
