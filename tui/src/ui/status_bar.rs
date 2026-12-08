//! Bottom status bar (druk's `StatusBar.tsx`) with clickable active server pill.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::types::{HitTarget, StatusBarState, Tone, UiColors, glyphs};

use super::draw::{Cx, bold, fill, put, st, width};
use super::text::cut_cow;

fn tone_color(tone: Tone, c: &UiColors) -> Color {
    match tone {
        Tone::Info => c.dim,
        Tone::Warn => c.dirty,
        Tone::Error => c.error,
    }
}

fn format_busy(state: &StatusBarState) -> Option<String> {
    let busy = state.busy.as_ref()?;
    let spin = glyphs::SPINNER[busy.frame % glyphs::SPINNER.len()];
    let count = match (busy.done, busy.total) {
        (done, Some(total)) if total > 0 => format!(" {}/{total}", done.unwrap_or(0)),
        (Some(done), _) => format!(" {done}"),
        _ => String::new(),
    };
    Some(format!("{spin} {}{count}", busy.label))
}

fn format_problems(problems: Option<(usize, usize)>) -> Option<(String, bool)> {
    let (errs, warns) = problems?;
    let mut parts = Vec::new();
    if errs > 0 {
        parts.push(format!("{} {errs}", glyphs::ERROR));
    }
    if warns > 0 {
        parts.push(format!("{} {warns}", glyphs::WARNING));
    }
    if parts.is_empty() {
        None
    } else {
        Some((parts.join(" "), errs > 0))
    }
}

fn format_loc(n: usize) -> String {
    let raw = n.to_string();
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3 + 4);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out.push_str(" LoC");
    out
}

pub(crate) fn render(buf: &mut Buffer, area: Rect, state: &StatusBarState, cx: &mut Cx) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let c = cx.c;
    let y = area.y;
    fill(buf, area, c.bar_bg);

    // ── Pre-compute right-side groups so left/center never crowd them out ──
    let problems = format_problems(state.problems);
    let loc_text = state.line_count.map(format_loc);
    let search_text = if cx.t.icons.as_ref().is_some_and(|i| i.patched_font) {
        " \u{f002} Search "
    } else {
        " / Search "
    };
    let search_w = width(search_text);

    let group_w = |s: &str| if s.is_empty() { 0 } else { width(s) + 2 };

    let right_w: u16 = problems.as_ref().map(|(s, _)| group_w(s)).unwrap_or(0)
        + if state.dirty { group_w(glyphs::UNSAVED) } else { 0 }
        + loc_text.as_deref().map(group_w).unwrap_or(0)
        + search_w
        + 1;

    let right_start = area.right().saturating_sub(right_w);

    // ── Left groups ──
    let mut x = area.x;

    // 1. Vim mode badge: ` NORMAL ` / ` INSERT ` / ` VISUAL `.
    if let Some(mode) = state.vim_mode {
        let label = mode.label();
        let w = (width(label) + 2).min(right_start.saturating_sub(x));
        if w > 0 {
            let r = Rect::new(x, y, w, 1);
            fill(buf, r, c.status_bg);
            put(buf, x + 1, y, label, bold(st(c.status_fg, c.status_bg)), r.right());
            x = r.right();
        }
    }

    // 1b. Active server pill: `◈ local` or bold accent `◉ pv1` (clickable -> SwitchServer).
    if let Some(server) = state.server_label.as_deref().filter(|s| !s.is_empty()) {
        let is_local = server.eq_ignore_ascii_case("local");
        let icon = if is_local { "◈ " } else { "◉ " };
        let shown = cut_cow(server, 16);
        let sw = 1 + width(icon) + width(&shown) + 1;
        if x + sw <= right_start {
            let r = Rect::new(x, y, sw, 1);
            let hovered = cx.hovered(r);
            let bg = if hovered { c.hover_bg } else { c.bar_bg };
            fill(buf, r, bg);
            let style = if is_local {
                st(if hovered { c.text } else { c.dim }, bg)
            } else {
                bold(st(c.accent, bg))
            };
            let nx = put(buf, x + 1, y, icon, style, r.right());
            put(buf, nx, y, &shown, style, r.right());
            cx.hit(r, HitTarget::StatusServer);
            x = r.right();
        }
    }

    // 2. Branch + sync (↑↓) + changed (~N).
    if let Some(branch) = &state.branch {
        let raw = match &state.repo {
            Some(repo) => format!("{repo}/{branch}"),
            None => branch.clone(),
        };
        let branch_cap = ((f32::from(area.width) * 0.25).round() as usize).max(12);
        let branch_s = format!("{} {}", glyphs::BRANCH, cut_cow(&raw, branch_cap));
        let bw = width(&branch_s) + 2;
        if x + bw <= right_start {
            let r = Rect::new(x, y, bw, 1);
            let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
            fill(buf, r, bg);
            put(buf, x + 2, y, &branch_s, st(c.dim, bg), r.right());
            cx.hit(r, HitTarget::StatusBranch);
            x = r.right();
        }

        let mut sync_parts = Vec::new();
        if state.ahead > 0 {
            sync_parts.push(format!("{}{}", glyphs::AHEAD, state.ahead));
        }
        if state.behind > 0 {
            sync_parts.push(format!("{}{}", glyphs::BEHIND, state.behind));
        }
        if !sync_parts.is_empty() {
            let sync_s = sync_parts.join(" ");
            let sw = width(&sync_s) + 1;
            if x + sw <= right_start {
                let r = Rect::new(x, y, sw, 1);
                let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
                fill(buf, r, bg);
                put(buf, x + 1, y, &sync_s, st(c.dim, bg), r.right());
                cx.hit(r, HitTarget::StatusSync);
                x = r.right();
            }
        }

        if state.changed > 0 {
            let ch_s = format!("{}{}", glyphs::CHANGED, state.changed);
            let cw = width(&ch_s) + 1;
            if x + cw <= right_start {
                let r = Rect::new(x, y, cw, 1);
                let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
                fill(buf, r, bg);
                put(buf, x + 1, y, &ch_s, st(c.dim, bg), r.right());
                cx.hit(r, HitTarget::StatusChanges);
                x = r.right();
            }
        }
    }

    // 3. Busy spinner or status message.
    let (msg_raw, msg_fg) = if let Some(b) = format_busy(state) {
        (Some(b), c.accent)
    } else if let Some(m) = &state.message {
        let flat: String = m.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.is_empty() {
            (None, c.dim)
        } else {
            (Some(flat), tone_color(m.tone, &c))
        }
    } else {
        (None, c.dim)
    };

    if let Some(msg) = msg_raw {
        let room = usize::from(right_start.saturating_sub(x + 2));
        if room >= 2 {
            let short = cut_cow(&msg, room);
            let mw = width(&short);
            x += 2;
            put(buf, x, y, &short, st(msg_fg, c.bar_bg), right_start);
            x = x.saturating_add(mw);
        }
    }

    // 4. Ranked hints (lower rank first, as many as fit before right groups).
    if !state.hints.is_empty() && x + 2 < right_start {
        let mut sorted: Vec<&crate::types::Hint> = state.hints.iter().collect();
        sorted.sort_by_key(|h| h.rank);
        let mut hx = x + 2;
        for hint in sorted {
            let hw = width(&hint.key) + 1 + width(&hint.label);
            if hx + hw + 2 > right_start {
                break;
            }
            let hrect = Rect::new(hx, y, hw, 1);
            let bg = if hint.action.is_some() && cx.hovered(hrect) {
                c.hover_bg
            } else {
                c.bar_bg
            };
            fill(buf, hrect, bg);
            let after_k = put(buf, hx, y, &hint.key, st(c.dim, bg), hrect.right());
            let after_sp = put(buf, after_k, y, " ", st(c.faint, bg), hrect.right());
            put(buf, after_sp, y, &hint.label, st(c.faint, bg), hrect.right());
            if let Some(act) = hint.action {
                cx.hit(hrect, HitTarget::StatusHint(act));
            }
            hx = hrect.right() + 2;
        }
    }

    // ── Right groups ──
    let mut rx = right_start;

    if let Some((text, has_err)) = &problems {
        let w = width(text) + 2;
        if rx + w <= area.right() {
            let r = Rect::new(rx, y, w, 1);
            let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
            let fg = if *has_err { c.error } else { c.dirty };
            fill(buf, r, bg);
            put(buf, rx, y, text, st(fg, bg), r.right());
            cx.hit(r, HitTarget::StatusProblems);
            rx = r.right();
        }
    }

    if state.dirty {
        let w = width(glyphs::UNSAVED) + 2;
        if rx + w <= area.right() {
            let r = Rect::new(rx, y, w, 1);
            let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
            fill(buf, r, bg);
            put(buf, rx, y, glyphs::UNSAVED, st(c.dirty, bg), r.right());
            cx.hit(r, HitTarget::StatusDirty);
            rx = r.right();
        }
    }

    if let Some(lt) = &loc_text {
        let w = width(lt) + 2;
        if rx + w <= area.right() {
            let r = Rect::new(rx, y, w, 1);
            let bg = if cx.hovered(r) { c.hover_bg } else { c.bar_bg };
            fill(buf, r, bg);
            put(buf, rx, y, lt, st(c.dim, bg), r.right());
            cx.hit(r, HitTarget::StatusCursor);
            rx = r.right();
        }
    }

    // Bottom-right clickable `Search` button (always visible when room permits).
    if search_w > 0 && area.width >= search_w {
        let sx = rx.min(area.right().saturating_sub(search_w + 1));
        let r = Rect::new(sx, y, search_w, 1);
        let hovered = cx.hovered(r);
        let bg = if hovered { c.tree_selected_bg } else { c.panel_bg };
        let fg = if hovered { c.text } else { c.accent };
        fill(buf, r, bg);
        put(buf, sx, y, search_text, bold(st(fg, bg)), r.right());
        cx.hit(r, HitTarget::StatusSearch);
    }
}
