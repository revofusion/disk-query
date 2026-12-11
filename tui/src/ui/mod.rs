//! Pure Ratatui rendering. Depends on `crate::types` only.
//!
//! **Owner: ui builder.** `render` draws a [`RenderState`] and returns the [`HitMap`];
//! it performs no I/O and mutates nothing but the frame. Widget files (`tabs.rs`,
//! `file_tree.rs`, `status_bar.rs`, `modals.rs`, …) are the ui builder's to create.
//! The `pub` signatures below are the frozen contract `app` codes against.
//!
//! Internal convention: every widget is
//! `fn render(buf: &mut Buffer, area: Rect, state: &X, cx: &mut draw::Cx)`.

pub mod icons;
pub mod term_caps;
pub mod text;
pub mod theme;

mod breadcrumbs;
mod commit_graph;
mod diff_page;
pub(crate) mod draw;
mod editor_pane;
pub(crate) use editor_pane::text_rect as editor_text_rect;
mod extensions_panel;
mod file_tree;
mod git_panel;
mod lsp_status;
mod markdown_view;
mod overlays;
mod servers_panel;
mod settings_view;
mod sidebar;
mod status_bar;
pub(crate) mod tabs;
mod welcome;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::types::{EditorSlot, HitMap, HitTarget, PageState, RenderState, SidebarPosition};

use draw::{Cx, fill, put, st};

/// Draw the whole screen:
/// row 0 = sidebar tabs | tab strip; then sidebar body | 1-col divider | breadcrumbs +
/// editor slot; last row = status bar; overlays on top (rounded borders, `PAD = 2`,
/// scrim unless transparent or the inline file search). Sidebar on the right when
/// `layout.sidebar_position == Right`; absent when `!layout.sidebar_visible`.
pub fn render(frame: &mut Frame, state: &RenderState) -> HitMap {
    let screen = frame.area();
    let mut cx = Cx::new(&state.theme, state.mouse, screen);
    {
        let buf = frame.buffer_mut();
        draw_screen(buf, screen, state, &mut cx);
    }
    if let Some(p) = cx.cursor {
        frame.set_cursor_position(p);
    }
    cx.hits
}

fn draw_screen(buf: &mut Buffer, screen: Rect, state: &RenderState, cx: &mut Cx) {
    if screen.width == 0 || screen.height == 0 {
        return;
    }
    let main = Rect::new(screen.x, screen.y, screen.width, screen.height.saturating_sub(1));
    let status_row = Rect::new(screen.x, screen.bottom() - 1, screen.width, 1);

    // Horizontal split: sidebar | divider | slot (mirrored when on the right).
    let layout = state.layout;
    let side_w = if layout.sidebar_visible && main.width > 2 {
        layout.sidebar_width.min(main.width - 2).max(1)
    } else {
        0
    };
    let (side, divider, slot) = if side_w == 0 {
        (None, None, main)
    } else {
        let slot_w = main.width - side_w - 1;
        match layout.sidebar_position {
            SidebarPosition::Left => (
                Some(Rect::new(main.x, main.y, side_w, main.height)),
                Some(Rect::new(main.x + side_w, main.y, 1, main.height)),
                Rect::new(main.x + side_w + 1, main.y, slot_w, main.height),
            ),
            SidebarPosition::Right => (
                Some(Rect::new(main.x + slot_w + 1, main.y, side_w, main.height)),
                Some(Rect::new(main.x + slot_w, main.y, 1, main.height)),
                Rect::new(main.x, main.y, slot_w, main.height),
            ),
        }
    };

    if main.height > 0 {
        if let Some(side) = side {
            sidebar::render(buf, side, &state.sidebar, cx);
        }
        if let Some(div) = divider {
            draw_divider(buf, div, screen.height, layout.resizing, cx);
        }
        draw_slot(buf, slot, state, cx);
    }
    status_bar::render(buf, status_row, &state.status, cx);
    for ov in &state.overlays {
        overlays::render(buf, screen, ov, cx);
    }
}

/// The 1-col divider: `bg` column with a `│` grip centred vertically
/// (`clamp(round((rows-2)/5), 3, 9)` tall) in `border`, `dim` on hover, `accent` while
/// dragging.
fn draw_divider(buf: &mut Buffer, area: Rect, rows: u16, resizing: bool, cx: &mut Cx) {
    let c = cx.c;
    fill(buf, area, c.bg);
    let grip = ((f32::from(rows.saturating_sub(2)) / 5.0).round() as u16).clamp(3, 9).min(area.height);
    let top = area.y + (area.height - grip) / 2;
    let color = if resizing {
        c.accent
    } else if cx.hovered(area) {
        c.dim
    } else {
        c.border
    };
    for y in top..top + grip {
        put(buf, area.x, y, "│", st(color, c.bg), area.right());
    }
    cx.hit(area, HitTarget::Divider);
}

fn draw_slot(buf: &mut Buffer, slot: Rect, state: &RenderState, cx: &mut Cx) {
    if slot.width == 0 || slot.height == 0 {
        return;
    }
    let tabs_row = Rect::new(slot.x, slot.y, slot.width, 1);
    tabs::render(buf, tabs_row, &state.tabs, cx);
    let mut body = Rect::new(slot.x, slot.y + 1, slot.width, slot.height - 1);
    if let Some(crumbs) = &state.breadcrumbs {
        if body.height > 0 {
            breadcrumbs::render(buf, Rect::new(body.x, body.y, body.width, 1), crumbs, cx);
            body = Rect::new(body.x, body.y + 1, body.width, body.height - 1);
        }
    }
    cx.hits.viewports.editor_body = body;
    // Until an editor is drawn, report the text area a default editor would get.
    cx.hits.viewports.editor_text = editor_pane::text_rect(body, 3, true);
    if body.height == 0 {
        return;
    }
    match &state.slot {
        EditorSlot::Welcome(w) => welcome::render(buf, body, w, cx),
        EditorSlot::Editor(v) => editor_pane::render(buf, body, v, cx),
        EditorSlot::Markdown(m) => markdown_view::render(buf, body, m, cx),
        EditorSlot::Preview(p) => editor_pane::render_preview(buf, body, p, cx),
        EditorSlot::Image { path, note } => editor_pane::render_image(buf, body, path, note, cx),
        EditorSlot::Page(page) => match page {
            PageState::Diff(d) => diff_page::render(buf, body, d, cx),
            PageState::Graph(g) => commit_graph::render(buf, body, g, cx),
            PageState::Settings(s) => settings_view::render(buf, body, s, cx),
            PageState::LspStatus(l) => lsp_status::render(buf, body, l, cx),
        },
    }
}
