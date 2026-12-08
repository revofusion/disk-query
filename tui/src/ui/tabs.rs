//! Smoothly horizontally scrollable editor tab strip: `tab ×  tab ×  ¶ preview`.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::types::{HitTarget, Severity, TabEntry, TabStripState, UiColors, glyphs};

use super::draw::{Cx, fill, italic, put, st, width};
use super::sidebar::parse_hex;
use super::text::{char_width, cut};

const MAX_LABEL: usize = 18;
const CHROME: u16 = 4; // indicator(1) + space(1) + close(1) + right-pad(1)
const SLOT: u16 = 2; // icon/severity glyph + space
const PREVIEW_WIDTH: u16 = 11; // " ¶ preview " (1 + 9 + 1)

fn severity_color(sev: Severity, c: &UiColors) -> Color {
    match sev {
        Severity::Error => c.error,
        Severity::Warning => c.dirty,
        Severity::Info | Severity::Hint => c.dim,
    }
}

pub(crate) fn tab_width(tab: &TabEntry) -> u16 {
    let short = cut(&tab.title, MAX_LABEL);
    let slot = if tab.severity.is_some() || tab.icon.is_some() { SLOT } else { 0 };
    width(&short) + CHROME + slot
}

/// Return `(start_col, end_col, total_width)` for `tabs[idx]` in virtual tab-strip coordinates.
pub(crate) fn tab_span(tabs: &[TabEntry], idx: usize) -> (u16, u16, u16) {
    let mut vx: u16 = 0;
    let mut start = 0u16;
    let mut end = 0u16;
    for (i, t) in tabs.iter().enumerate() {
        let w = tab_width(t);
        if i == idx {
            start = vx;
            end = vx.saturating_add(w);
        }
        vx = vx.saturating_add(w);
    }
    (start, end, vx)
}

/// Paint `s` starting at virtual column `vx` into `[view_left, view_right)` scrolled left
/// by `scroll_x`, clipping cleanly cell-by-cell at both left and right edges.
/// Returns the virtual column after `s`.
#[allow(clippy::too_many_arguments)]
fn put_virtual(
    buf: &mut Buffer,
    mut vx: u16,
    scroll_x: u16,
    view_left: u16,
    view_right: u16,
    y: u16,
    s: &str,
    style: Style,
) -> u16 {
    if y < buf.area.top() || y >= buf.area.bottom() {
        return vx.saturating_add(width(s));
    }
    let left_i = i32::from(view_left);
    let right_i = i32::from(view_right.min(buf.area.right()));
    let scroll_i = i32::from(scroll_x);

    for ch in s.chars() {
        if ch.is_control() && ch != '\t' {
            continue;
        }
        let cw: u16 = if ch == '\t' { 1 } else { char_width(ch) as u16 };
        if cw == 0 {
            continue;
        }
        let sx = left_i + i32::from(vx) - scroll_i;
        if sx >= left_i && sx + i32::from(cw) <= right_i {
            let ux = sx as u16;
            if let Some(cell) = buf.cell_mut((ux, y)) {
                let mut tmp = [0u8; 4];
                let sym = if ch == '\t' { " " } else { ch.encode_utf8(&mut tmp) };
                cell.set_symbol(sym);
                cell.set_style(style);
            }
            // Clear trailing cells for wide (2-col) glyphs.
            for k in 1..cw {
                if let Some(cell) = buf.cell_mut((ux + k, y)) {
                    cell.set_symbol("");
                    cell.set_style(style);
                }
            }
        }
        vx = vx.saturating_add(cw);
    }
    vx
}

pub(crate) fn render(buf: &mut Buffer, area: Rect, state: &TabStripState, cx: &mut Cx) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let c = cx.c;
    fill(buf, area, c.bar_bg);

    let y = area.y;
    let tabs_left = area.x;

    // Markdown toggle button anchored on the right edge.
    let tabs_right = if let Some(rendered) = state.markdown {
        if area.width >= PREVIEW_WIDTH {
            let mx = area.right() - PREVIEW_WIDTH;
            let md_rect = Rect::new(mx, y, PREVIEW_WIDTH, 1);
            let bg = if cx.hovered(md_rect) { c.hover_bg } else { c.bar_bg };
            let fg = if rendered { c.accent } else { c.dim };
            let label = if rendered { glyphs::MD_SOURCE } else { glyphs::MD_PREVIEW };
            fill(buf, md_rect, bg);
            put(buf, mx + 1, y, label, st(fg, bg), md_rect.right());
            cx.hit(md_rect, HitTarget::MarkdownToggle);
            mx
        } else {
            area.right()
        }
    } else {
        area.right()
    };

    let viewport_w = tabs_right.saturating_sub(tabs_left);
    let tabs_viewport = Rect::new(tabs_left, y, viewport_w, 1);
    cx.hits.viewports.tabs_rect = tabs_viewport;

    if state.tabs.is_empty() {
        cx.hits.viewports.tabs_content_width = 0;
        put(buf, tabs_left, y, glyphs::NO_FILES, st(c.faint, c.bar_bg), tabs_right);
        return;
    }

    let total_w: u16 = state
        .tabs
        .iter()
        .fold(0u16, |acc, t| acc.saturating_add(tab_width(t)));
    cx.hits.viewports.tabs_content_width = total_w;

    if viewport_w == 0 {
        return;
    }

    let max_scroll = total_w.saturating_sub(viewport_w);
    let scroll_x = state.scroll_x.min(max_scroll);
    let view_end_v = scroll_x.saturating_add(viewport_w);

    let mut vx: u16 = 0;
    for (tab_idx, tab) in state.tabs.iter().enumerate() {
        let short = cut(&tab.title, MAX_LABEL);
        let slot: u16 = if tab.severity.is_some() || tab.icon.is_some() { SLOT } else { 0 };
        let w = width(&short) + CHROME + slot;
        let vx0 = vx;
        let vx1 = vx.saturating_add(w);
        vx = vx1;

        if vx1 <= scroll_x {
            continue;
        }
        if vx0 >= view_end_v {
            break;
        }

        let vis_x0 = tabs_left + vx0.saturating_sub(scroll_x);
        let vis_x1 = (tabs_left + vx1.saturating_sub(scroll_x)).min(tabs_right);
        let vis_w = vis_x1.saturating_sub(vis_x0);
        if vis_w == 0 {
            continue;
        }

        let tab_rect = Rect::new(vis_x0, y, vis_w, 1);
        let active = state.active == Some(tab_idx);
        let row_hovered = cx.hovered(tab_rect);
        let bg = if active {
            c.bg
        } else if row_hovered {
            c.hover_bg
        } else {
            c.bar_bg
        };
        fill(buf, tab_rect, bg);
        cx.hit(tab_rect, HitTarget::Tab(tab_idx));

        let mut cur_vx = vx0;
        // Active indicator `▎` or space.
        let ind = if active { glyphs::ACTIVE_TAB } else { " " };
        cur_vx = put_virtual(
            buf,
            cur_vx,
            scroll_x,
            tabs_left,
            tabs_right,
            y,
            ind,
            st(c.accent, bg),
        );

        // Diagnostic glyph replaces file icon.
        if let Some(sev) = tab.severity {
            cur_vx = put_virtual(
                buf,
                cur_vx,
                scroll_x,
                tabs_left,
                tabs_right,
                y,
                &format!("{} ", sev.glyph()),
                st(severity_color(sev, &c), bg),
            );
        } else if let Some(icon) = &tab.icon {
            let ic = icon
                .color
                .as_deref()
                .and_then(parse_hex)
                .unwrap_or(if active { c.dim } else { c.faint });
            cur_vx = put_virtual(
                buf,
                cur_vx,
                scroll_x,
                tabs_left,
                tabs_right,
                y,
                &format!("{} ", icon.glyph),
                st(ic, bg),
            );
        }

        // Title (italic when preview tab).
        let title_fg = match tab.severity {
            Some(sev) => severity_color(sev, &c),
            None if active => c.active_tab_fg,
            None => c.inactive_tab_fg,
        };
        let mut title_style = st(title_fg, bg);
        if tab.preview {
            title_style = italic(title_style);
        }
        let after_title_vx = put_virtual(
            buf,
            cur_vx,
            scroll_x,
            tabs_left,
            tabs_right,
            y,
            &short,
            title_style,
        );

        // Dirty dot `●` or close button `×` at exact virtual position `after_title_vx + 1`.
        let close_vx = after_title_vx.saturating_add(1);
        if close_vx >= scroll_x && close_vx < view_end_v {
            let cx_pos = tabs_left + (close_vx - scroll_x);
            let close_rect = Rect::new(cx_pos, y, 1, 1);
            let close_hovered = cx.hovered(close_rect);
            if tab.dirty {
                put(buf, cx_pos, y, glyphs::DIRTY, st(c.dirty, bg), tabs_right);
            } else if active || row_hovered || close_hovered {
                let close_fg = if close_hovered { c.text } else { c.dim };
                put(buf, cx_pos, y, glyphs::CLOSE, st(close_fg, bg), tabs_right);
            }
            cx.hit(close_rect, HitTarget::TabClose(tab_idx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TabId;
    use std::path::PathBuf;

    fn mk_tab(name: &str) -> TabEntry {
        TabEntry {
            id: TabId::File(PathBuf::from(name)),
            title: name.to_string(),
            dirty: false,
            preview: false,
            severity: None,
            icon: None,
        }
    }

    #[test]
    fn tabs_scroll_smoothly_without_arrows_or_overflow_badges() {
        let theme = crate::ui::theme::resolve(&crate::ui::theme::github_dark(), false, None);
        let area = Rect::new(0, 0, 24, 1);
        let tabs = vec![mk_tab("alpha.rs"), mk_tab("beta.rs"), mk_tab("gamma.rs"), mk_tab("delta.rs")];

        let state0 = TabStripState {
            tabs: tabs.clone(),
            active: Some(0),
            scroll_x: 0,
            can_back: true,
            can_forward: true,
            markdown: None,
        };
        let mut buf0 = Buffer::empty(area);
        let mut cx0 = Cx::new(&theme, None, area);
        render(&mut buf0, area, &state0, &mut cx0);
        let row0: String = (0..area.width).map(|x| buf0[(x, 0)].symbol()).collect();
        assert!(!row0.contains('←'), "no back arrow in tab bar: {row0:?}");
        assert!(!row0.contains('→'), "no forward arrow in tab bar: {row0:?}");
        assert!(!row0.contains('‹'), "no left overflow badge: {row0:?}");
        assert!(!row0.contains('›'), "no right overflow badge: {row0:?}");
        assert!(row0.contains("alpha.rs"), "first tab visible at scroll 0: {row0:?}");
        assert_eq!(cx0.hits.viewports.tabs_rect, area);
        assert!(cx0.hits.viewports.tabs_content_width > area.width);

        // Scroll right by 5 columns: smooth single-column clip of first tab, revealing more right tabs.
        let state5 = TabStripState { scroll_x: 5, ..state0 };
        let mut buf5 = Buffer::empty(area);
        let mut cx5 = Cx::new(&theme, None, area);
        render(&mut buf5, area, &state5, &mut cx5);
        let row5: String = (0..area.width).map(|x| buf5[(x, 0)].symbol()).collect();
        assert_ne!(row0, row5);
        assert!(row5.contains("beta.rs"), "second tab scrolled into view: {row5:?}");
        assert!(!row5.contains("alpha"), "clipped prefix of alpha.rs scrolled off left: {row5:?}");
    }
}
