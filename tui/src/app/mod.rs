//! State machine, event loop, keymap, commands, wiring. Depends on everything.
//!
//! **Owner: app builder** (also owns `src/main.rs`).

mod actions;
mod bg;
pub mod commands;
mod keyboard;
pub mod keymap;
mod keys;
mod mouse;
mod overlays;
mod panes;
mod project;
mod settings;
pub mod state;
mod workspace;

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags, MouseEvent,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};

pub use state::{App, AppPaths};

use crate::types::{AppEvent, CursorStyle, EntryMode, HitMap, Target};
use crate::ui;
use crate::ui::term_caps::{ColorCapability, detect_color_capability, quantize_color};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ENABLED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: Once = Once::new();

/// 120.0 FPS frame period (`8.333 ms`).
const FRAME_120HZ: Duration = Duration::from_micros(8_333);
/// Margin before `next_frame` to exit `recv_timeout` early so OS timer jitter (~0.5–1.5 ms
/// on macOS) does not overshoot the 120 Hz cadence.
const TIMER_WAKE_LEAD: Duration = Duration::from_micros(1_500);

fn should_enable_kitty_keyboard() -> bool {
    if std::env::var_os("DQ_TUI_NO_KITTY").is_some() {
        return false;
    }
    if std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some() {
        return false;
    }
    if let Ok(prog) = std::env::var("TERM_PROGRAM") {
        let p = prog.to_ascii_lowercase();
        if p == "apple_terminal" {
            return false;
        }
        if p.contains("herdr")
            || p.contains("ghostty")
            || p.contains("wezterm")
            || p.contains("kitty")
            || p.contains("rio")
            || p.contains("alacritty")
        {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let t = term.to_ascii_lowercase();
        if t == "dumb" || t == "linux" {
            return false;
        }
        if t.contains("kitty")
            || t.contains("ghostty")
            || t.contains("wezterm")
            || t.contains("foot")
            || t.contains("alacritty")
            || t.contains("rio")
        {
            return true;
        }
    }
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("HC_TERMINAL_ID").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var_os("WEZTERM_EXECUTABLE").is_some()
    {
        return true;
    }
    if let Ok(bundle) = std::env::var("__CFBundleIdentifier") {
        let b = bundle.to_ascii_lowercase();
        if b == "com.apple.terminal" {
            return false;
        }
        if b.contains("herdr") || b.contains("ghostty") || b.contains("wezterm") || b.contains("kitty") {
            return true;
        }
    }
    false
}

fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if KITTY_ENABLED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        SetCursorStyle::DefaultUserShape,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show,
    );
    let _ = out.flush();
    let _ = disable_raw_mode();
}

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
    });
}

/// RAII guard for raw mode, alternate screen, mouse capture, bracketed paste,
/// focus change, and optional Kitty keyboard enhancement.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

        let mut out = io::stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange,
        ) {
            restore_terminal();
            return Err(err);
        }

        if should_enable_kitty_keyboard() {
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            if execute!(out, PushKeyboardEnhancementFlags(flags)).is_ok() {
                KITTY_ENABLED.store(true, Ordering::SeqCst);
            }
        }
        let _ = out.flush();
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

// ── Zero-alloc compact ANSI emitter ──

#[inline]
fn push_u8(buf: &mut Vec<u8>, v: u8) {
    if v >= 100 {
        buf.push(b'0' + (v / 100));
        buf.push(b'0' + ((v / 10) % 10));
        buf.push(b'0' + (v % 10));
    } else if v >= 10 {
        buf.push(b'0' + (v / 10));
        buf.push(b'0' + (v % 10));
    } else {
        buf.push(b'0' + v);
    }
}

#[inline]
fn push_u16(buf: &mut Vec<u8>, mut v: u16) {
    if v < 10 {
        buf.push(b'0' + v as u8);
        return;
    }
    let mut digits = [0u8; 5];
    let mut n = 0usize;
    while v > 0 {
        digits[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        buf.push(digits[n]);
    }
}

#[inline]
fn push_param_sep(buf: &mut Vec<u8>, first: &mut bool) {
    if *first {
        *first = false;
    } else {
        buf.push(b';');
    }
}

#[inline]
fn push_fg_color(buf: &mut Vec<u8>, color: Color, first: &mut bool) {
    push_param_sep(buf, first);
    match color {
        Color::Reset => buf.extend_from_slice(b"39"),
        Color::Black => buf.extend_from_slice(b"30"),
        Color::Red => buf.extend_from_slice(b"31"),
        Color::Green => buf.extend_from_slice(b"32"),
        Color::Yellow => buf.extend_from_slice(b"33"),
        Color::Blue => buf.extend_from_slice(b"34"),
        Color::Magenta => buf.extend_from_slice(b"35"),
        Color::Cyan => buf.extend_from_slice(b"36"),
        Color::Gray => buf.extend_from_slice(b"37"),
        Color::DarkGray => buf.extend_from_slice(b"90"),
        Color::LightRed => buf.extend_from_slice(b"91"),
        Color::LightGreen => buf.extend_from_slice(b"92"),
        Color::LightYellow => buf.extend_from_slice(b"93"),
        Color::LightBlue => buf.extend_from_slice(b"94"),
        Color::LightMagenta => buf.extend_from_slice(b"95"),
        Color::LightCyan => buf.extend_from_slice(b"96"),
        Color::White => buf.extend_from_slice(b"97"),
        Color::Indexed(i) => {
            buf.extend_from_slice(b"38;5;");
            push_u8(buf, i);
        }
        Color::Rgb(r, g, b) => {
            buf.extend_from_slice(b"38;2;");
            push_u8(buf, r);
            buf.push(b';');
            push_u8(buf, g);
            buf.push(b';');
            push_u8(buf, b);
        }
    }
}

#[inline]
fn push_bg_color(buf: &mut Vec<u8>, color: Color, first: &mut bool) {
    push_param_sep(buf, first);
    match color {
        Color::Reset => buf.extend_from_slice(b"49"),
        Color::Black => buf.extend_from_slice(b"40"),
        Color::Red => buf.extend_from_slice(b"41"),
        Color::Green => buf.extend_from_slice(b"42"),
        Color::Yellow => buf.extend_from_slice(b"43"),
        Color::Blue => buf.extend_from_slice(b"44"),
        Color::Magenta => buf.extend_from_slice(b"45"),
        Color::Cyan => buf.extend_from_slice(b"46"),
        Color::Gray => buf.extend_from_slice(b"47"),
        Color::DarkGray => buf.extend_from_slice(b"100"),
        Color::LightRed => buf.extend_from_slice(b"101"),
        Color::LightGreen => buf.extend_from_slice(b"102"),
        Color::LightYellow => buf.extend_from_slice(b"103"),
        Color::LightBlue => buf.extend_from_slice(b"104"),
        Color::LightMagenta => buf.extend_from_slice(b"105"),
        Color::LightCyan => buf.extend_from_slice(b"106"),
        Color::White => buf.extend_from_slice(b"107"),
        Color::Indexed(i) => {
            buf.extend_from_slice(b"48;5;");
            push_u8(buf, i);
        }
        Color::Rgb(r, g, b) => {
            buf.extend_from_slice(b"48;2;");
            push_u8(buf, r);
            buf.push(b';');
            push_u8(buf, g);
            buf.push(b';');
            push_u8(buf, b);
        }
    }
}

#[inline]
fn push_ul_color(buf: &mut Vec<u8>, color: Color, first: &mut bool) {
    push_param_sep(buf, first);
    match color {
        Color::Reset => buf.extend_from_slice(b"59"),
        Color::Indexed(i) => {
            buf.extend_from_slice(b"58;5;");
            push_u8(buf, i);
        }
        Color::Rgb(r, g, b) => {
            buf.extend_from_slice(b"58;2;");
            push_u8(buf, r);
            buf.push(b';');
            push_u8(buf, g);
            buf.push(b';');
            push_u8(buf, b);
        }
        other => {
            let idx = match other {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                Color::White => 15,
                _ => 7,
            };
            buf.extend_from_slice(b"58;5;");
            push_u8(buf, idx);
        }
    }
}

/// Emit one combined `ESC [ ... m` sequence for all changed SGR attributes,
/// downgrading `Color::Rgb` to ANSI-256 / ANSI-16 when the terminal lacks TrueColor.
#[inline]
fn emit_sgr_diff(
    buf: &mut Vec<u8>,
    last_fg: &mut Color,
    last_bg: &mut Color,
    last_ul: &mut Color,
    last_mod: &mut Modifier,
    cell: &Cell,
    color_cap: ColorCapability,
) {
    let fg = quantize_color(cell.fg, color_cap);
    let bg = quantize_color(cell.bg, color_cap);
    // SGR 58/59 (colored underlines) are not supported on macOS Terminal.app and older
    // 256/16-color terminals, where `58;2;...` can corrupt SGR state.
    let ul = if color_cap == ColorCapability::TrueColor {
        cell.underline_color
    } else {
        Color::Reset
    };
    let fg_chg = fg != *last_fg;
    let bg_chg = bg != *last_bg;
    let ul_chg = ul != *last_ul;
    let mod_chg = cell.modifier != *last_mod;
    if !(fg_chg || bg_chg || ul_chg || mod_chg) {
        return;
    }

    buf.extend_from_slice(b"\x1b[");
    let mut first = true;

    if mod_chg {
        let removed = *last_mod - cell.modifier;
        let added = cell.modifier - *last_mod;
        let reset_intensity = removed.intersects(Modifier::BOLD | Modifier::DIM);
        if reset_intensity {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"22");
        }
        if removed.contains(Modifier::ITALIC) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"23");
        }
        if removed.contains(Modifier::UNDERLINED) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"24");
        }
        if removed.intersects(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"25");
        }
        if removed.contains(Modifier::REVERSED) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"27");
        }
        if removed.contains(Modifier::HIDDEN) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"28");
        }
        if removed.contains(Modifier::CROSSED_OUT) {
            push_param_sep(buf, &mut first);
            buf.extend_from_slice(b"29");
        }

        if added.contains(Modifier::BOLD) || (reset_intensity && cell.modifier.contains(Modifier::BOLD)) {
            push_param_sep(buf, &mut first);
            buf.push(b'1');
        }
        if added.contains(Modifier::DIM) || (reset_intensity && cell.modifier.contains(Modifier::DIM)) {
            push_param_sep(buf, &mut first);
            buf.push(b'2');
        }
        if added.contains(Modifier::ITALIC) {
            push_param_sep(buf, &mut first);
            buf.push(b'3');
        }
        if added.contains(Modifier::UNDERLINED) {
            push_param_sep(buf, &mut first);
            buf.push(b'4');
        }
        if added.contains(Modifier::SLOW_BLINK) {
            push_param_sep(buf, &mut first);
            buf.push(b'5');
        }
        if added.contains(Modifier::RAPID_BLINK) {
            push_param_sep(buf, &mut first);
            buf.push(b'6');
        }
        if added.contains(Modifier::REVERSED) {
            push_param_sep(buf, &mut first);
            buf.push(b'7');
        }
        if added.contains(Modifier::HIDDEN) {
            push_param_sep(buf, &mut first);
            buf.push(b'8');
        }
        if added.contains(Modifier::CROSSED_OUT) {
            push_param_sep(buf, &mut first);
            buf.push(b'9');
        }
        *last_mod = cell.modifier;
    }

    if fg_chg {
        push_fg_color(buf, fg, &mut first);
        *last_fg = fg;
    }
    if bg_chg {
        push_bg_color(buf, bg, &mut first);
        *last_bg = bg;
    }
    if ul_chg {
        push_ul_color(buf, ul, &mut first);
        *last_ul = ul;
    }

    buf.push(b'm');
}

/// Emit compact ANSI diff for `content` into `buf` (zero heap allocations once `buf` is sized).
pub(crate) fn write_compact_cells_with_cap<'a, I>(buf: &mut Vec<u8>, content: I, color_cap: ColorCapability)
where
    I: Iterator<Item = (u16, u16, &'a Cell)>,
{
    let mut cur_pos: Option<(u16, u16)> = None;
    let mut last_fg = Color::Reset;
    let mut last_bg = Color::Reset;
    let mut last_ul = Color::Reset;
    let mut last_mod = Modifier::empty();
    let mut emitted_any = false;

    for (x, y, cell) in content {
        if !emitted_any {
            buf.extend_from_slice(b"\x1b[0m");
            emitted_any = true;
        }
        if cur_pos != Some((x, y)) {
            buf.extend_from_slice(b"\x1b[");
            push_u16(buf, y.saturating_add(1));
            buf.push(b';');
            push_u16(buf, x.saturating_add(1));
            buf.push(b'H');
        }

        emit_sgr_diff(buf, &mut last_fg, &mut last_bg, &mut last_ul, &mut last_mod, cell, color_cap);

        let sym = cell.symbol();
        buf.extend_from_slice(sym.as_bytes());
        let w = if sym.is_ascii() {
            sym.len().max(1) as u16
        } else {
            ui::text::display_width(sym, 1).max(1) as u16
        };
        cur_pos = Some((x.saturating_add(w), y));
    }

    if emitted_any
        && (last_fg != Color::Reset
            || last_bg != Color::Reset
            || last_ul != Color::Reset
            || !last_mod.is_empty())
    {
        buf.extend_from_slice(b"\x1b[0m");
    }
}

#[cfg(test)]
pub(crate) fn write_compact_cells<'a, I>(buf: &mut Vec<u8>, content: I)
where
    I: Iterator<Item = (u16, u16, &'a Cell)>,
{
    write_compact_cells_with_cap(buf, content, ColorCapability::TrueColor);
}

/// Zero-alloc compact ANSI backend writing into a reusable 128 KiB buffer,
/// wrapped in Synchronized Output (`CSI ? 2026 h/l`) and flushed in ONE `write_all` per frame.
struct FullscreenBackend {
    out: io::Stdout,
    buf: Vec<u8>,
    in_sync: bool,
    color_cap: ColorCapability,
}

impl FullscreenBackend {
    fn new() -> Self {
        Self {
            out: io::stdout(),
            buf: Vec::with_capacity(128 * 1024),
            in_sync: false,
            color_cap: detect_color_capability(),
        }
    }

    fn begin_sync(&mut self) {
        self.buf.clear();
        self.in_sync = true;
        self.buf.extend_from_slice(b"\x1b[?2026h");
    }

    fn push_cursor_style(&mut self, style: CursorStyle) {
        // VS Code-style blinking/pulsing vertical bar (`CSI 5 q`), blinking block (`CSI 1 q`),
        // blinking underline (`CSI 3 q`).
        let seq: &[u8] = match style {
            CursorStyle::Block => b"\x1b[1 q",
            CursorStyle::Line => b"\x1b[5 q",
            CursorStyle::Underline => b"\x1b[3 q",
        };
        self.buf.extend_from_slice(seq);
    }

    fn push_title(&mut self, title: &str) {
        self.buf.extend_from_slice(b"\x1b]0;");
        for b in title.bytes() {
            if !matches!(b, b'\x1b' | b'\x07' | b'\r' | b'\n') {
                self.buf.push(b);
            }
        }
        self.buf.push(b'\x07');
    }

    fn write_raw_now(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.out.flush()
    }

    fn end_sync(&mut self) -> io::Result<()> {
        self.in_sync = false;
        self.buf.extend_from_slice(b"\x1b[?2026l");
        let res = self.out.write_all(&self.buf).and_then(|()| self.out.flush());
        self.buf.clear();
        res
    }
}

impl Backend for FullscreenBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        write_compact_cells_with_cap(&mut self.buf, content, self.color_cap);
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.buf.extend_from_slice(b"\x1b[?25l");
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.buf.extend_from_slice(b"\x1b[?25h");
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(Position::ORIGIN)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let p = position.into();
        self.buf.extend_from_slice(b"\x1b[");
        push_u16(&mut self.buf, p.y.saturating_add(1));
        self.buf.push(b';');
        push_u16(&mut self.buf, p.x.saturating_add(1));
        self.buf.push(b'H');
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.buf.extend_from_slice(b"\x1b[2J");
        Ok(())
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        let seq: &[u8] = match clear_type {
            ClearType::All => b"\x1b[2J",
            ClearType::AfterCursor => b"\x1b[J",
            ClearType::BeforeCursor => b"\x1b[1J",
            ClearType::CurrentLine => b"\x1b[2K",
            ClearType::UntilNewLine => b"\x1b[K",
        };
        self.buf.extend_from_slice(seq);
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        let (w, h) = crossterm::terminal::size()?;
        Ok(Size::new(w, h))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let ws = crossterm::terminal::window_size()?;
        Ok(WindowSize {
            columns_rows: Size::new(ws.columns, ws.rows),
            pixels: Size::new(ws.width, ws.height),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.in_sync || self.buf.is_empty() {
            return Ok(());
        }
        let res = self.out.write_all(&self.buf).and_then(|()| self.out.flush());
        self.buf.clear();
        res
    }
}

/// Process a batch of live events, coalescing consecutive mouse moves, drags (keep latest),
/// and 1:1 SGR wheel events (matching Herdr Desktop's native pixel-to-line accumulation
/// without secondary inertia lag).
fn process_batch(app: &mut App, batch: Vec<AppEvent>) -> bool {
    let mut dirty = false;
    let mut pending_move: Option<MouseEvent> = None;
    let mut pending_drag: Option<MouseEvent> = None;
    let mut pending_wheel: Option<(u16, u16, isize)> = None;
    let mut pending_hwheel: Option<(u16, u16, isize)> = None;
    let flush_coalesced =
        |app: &mut App,
         dirty: &mut bool,
         pm: &mut Option<MouseEvent>,
         pd: &mut Option<MouseEvent>,
         pw: &mut Option<(u16, u16, isize)>,
         phw: &mut Option<(u16, u16, isize)>| {
            if let Some(m) = pm.take() {
                *dirty |= app.handle(AppEvent::Term(Event::Mouse(m)));
            }
            if let Some(d) = pd.take() {
                *dirty |= app.handle(AppEvent::Term(Event::Mouse(d)));
            }
            if let Some((col, row, delta)) = pw.take()
                && delta != 0
            {
                app.handle_wheel(col, row, delta);
                *dirty = true;
            }
            if let Some((col, row, delta)) = phw.take()
                && delta != 0
            {
                *dirty |= app.handle_hwheel(col, row, delta);
            }
        };

    for ev in batch {
        if app.should_quit() {
            break;
        }
        match ev {
            AppEvent::Term(Event::Mouse(m)) if matches!(m.kind, MouseEventKind::Moved) => {
                if let Some(d) = pending_drag.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(d)));
                }
                if let Some((col, row, delta)) = pending_wheel.take()
                    && delta != 0
                {
                    app.handle_wheel(col, row, delta);
                    dirty = true;
                }
                if let Some((col, row, delta)) = pending_hwheel.take()
                    && delta != 0
                {
                    dirty |= app.handle_hwheel(col, row, delta);
                }
                pending_move = Some(m);
            }
            AppEvent::Term(Event::Mouse(m)) if matches!(m.kind, MouseEventKind::Drag(_)) => {
                if let Some(mv) = pending_move.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(mv)));
                }
                if let Some((col, row, delta)) = pending_wheel.take()
                    && delta != 0
                {
                    app.handle_wheel(col, row, delta);
                    dirty = true;
                }
                if let Some((col, row, delta)) = pending_hwheel.take()
                    && delta != 0
                {
                    dirty |= app.handle_hwheel(col, row, delta);
                }
                pending_drag = Some(m);
            }
            AppEvent::Term(Event::Mouse(m))
                if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =>
            {
                if let Some(mv) = pending_move.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(mv)));
                }
                if let Some(d) = pending_drag.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(d)));
                }
                let step = if matches!(m.kind, MouseEventKind::ScrollUp) { -1 } else { 1 };
                match &mut pending_wheel {
                    Some((col, row, delta)) => {
                        *col = m.column;
                        *row = m.row;
                        *delta += step;
                    }
                    None => pending_wheel = Some((m.column, m.row, step)),
                }
            }
            AppEvent::Term(Event::Mouse(m))
                if matches!(m.kind, MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight) =>
            {
                if let Some(mv) = pending_move.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(mv)));
                }
                if let Some(d) = pending_drag.take() {
                    dirty |= app.handle(AppEvent::Term(Event::Mouse(d)));
                }
                let step = if matches!(m.kind, MouseEventKind::ScrollLeft) { -2 } else { 2 };
                match &mut pending_hwheel {
                    Some((col, row, delta)) => {
                        *col = m.column;
                        *row = m.row;
                        *delta += step;
                    }
                    None => pending_hwheel = Some((m.column, m.row, step)),
                }
            }
            other => {
                flush_coalesced(
                    app,
                    &mut dirty,
                    &mut pending_move,
                    &mut pending_drag,
                    &mut pending_wheel,
                    &mut pending_hwheel,
                );
                dirty |= app.handle(other);
            }
        }
    }
    if !app.should_quit() {
        flush_coalesced(
            app,
            &mut dirty,
            &mut pending_move,
            &mut pending_drag,
            &mut pending_wheel,
            &mut pending_hwheel,
        );
    }
    dirty
}

/// Run the editor until quit. Errors are terminal-setup failures only.
pub fn run(target: Target, mode: EntryMode) -> anyhow::Result<()> {
    let _guard = TerminalGuard::enter()?;
    let backend = FullscreenBackend::new();
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(target, mode, tx.clone());
    if let Ok(sz) = terminal.size() {
        app.screen = (sz.width, sz.height);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = stop.clone();
    let reader_tx = tx.clone();
    let reader = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            match crossterm::event::poll(Duration::from_millis(50)) {
                Ok(true) => match crossterm::event::read() {
                    Ok(ev) => {
                        if reader_tx.send(AppEvent::Term(ev)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    let mut last_cursor: Option<CursorStyle> = None;
    let mut last_title: Option<String> = None;

    // Initial draw.
    draw_frame(&mut terminal, &mut app, &mut last_cursor, &mut last_title)?;
    let mut next_frame: Option<Instant> = None;
    let mut pending_dirty = false;

    'main: while !app.should_quit() {
        let mut batch = Vec::with_capacity(32);

        if pending_dirty {
            // Phase-locked 120 Hz wait: coalesce events until `target` with sub-ms wake
            // precision so sustained scrolling and divider drags lock cleanly at ~118–120 FPS.
            let target = next_frame.unwrap_or_else(|| Instant::now() + FRAME_120HZ);
            loop {
                let now = Instant::now();
                if now >= target {
                    break;
                }
                let rem = target - now;
                if rem > TIMER_WAKE_LEAD {
                    match rx.recv_timeout(rem - TIMER_WAKE_LEAD) {
                        Ok(ev) => batch.push(ev),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break 'main,
                    }
                } else {
                    while let Ok(ev) = rx.try_recv() {
                        batch.push(ev);
                    }
                    if Instant::now() >= target {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
            for _ in 0..128 {
                match rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => break,
                }
            }
            if !batch.is_empty() {
                pending_dirty |= process_batch(&mut app, batch);
            }

            if let Some(seq) = app.take_osc52() {
                let _ = terminal.backend_mut().write_raw_now(seq.as_bytes());
            }
            if app.should_quit() {
                break;
            }
            if pending_dirty {
                draw_frame(&mut terminal, &mut app, &mut last_cursor, &mut last_title)?;
                pending_dirty = false;
                let now = Instant::now();
                let next = (target + FRAME_120HZ).max(now + Duration::from_micros(4_000));
                next_frame = Some(next);
            } else {
                next_frame = None;
            }
        } else {
            // Completely idle: block with 0% CPU until next event or 100 ms spinner/debounce tick.
            let first = if app.needs_tick() {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ev) => Some(ev),
                    Err(RecvTimeoutError::Timeout) => Some(AppEvent::Tick),
                    Err(RecvTimeoutError::Disconnected) => break 'main,
                }
            } else {
                match rx.recv() {
                    Ok(ev) => Some(ev),
                    Err(_) => break 'main,
                }
            };
            let Some(ev) = first else { break };
            batch.push(ev);
            for _ in 0..128 {
                match rx.try_recv() {
                    Ok(more) => batch.push(more),
                    Err(_) => break,
                }
            }

            let dirty = process_batch(&mut app, batch);

            if let Some(seq) = app.take_osc52() {
                let _ = terminal.backend_mut().write_raw_now(seq.as_bytes());
            }
            if app.should_quit() {
                break;
            }

            if dirty {
                let now = Instant::now();
                if next_frame.is_some_and(|nf| now < nf) {
                    // Still inside the current 8.33 ms frame slot — wait for phase boundary.
                    pending_dirty = true;
                } else {
                    // Coming from idle: draw immediately (0 ms latency) and anchor 120 Hz phase!
                    draw_frame(&mut terminal, &mut app, &mut last_cursor, &mut last_title)?;
                    next_frame = Some(Instant::now() + FRAME_120HZ);
                }
            } else if next_frame.is_some_and(|nf| Instant::now() >= nf) {
                // Drop expired phase anchor once idle.
                next_frame = None;
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    app.shutdown();
    drop(terminal);
    drop(_guard);
    let _ = reader.join();
    Ok(())
}

fn draw_frame(
    terminal: &mut Terminal<FullscreenBackend>,
    app: &mut App,
    last_cursor: &mut Option<CursorStyle>,
    last_title: &mut Option<String>,
) -> io::Result<()> {
    let state = app.render_state();
    let mut hit = HitMap::default();
    terminal.backend_mut().begin_sync();
    let draw_res = terminal.draw(|f| {
        hit = ui::render(f, &state);
    });
    if let Err(err) = draw_res {
        let _ = terminal.backend_mut().end_sync();
        return Err(err);
    }
    app.set_hitmap(hit);

    let want_cursor = app.desired_cursor_style();
    if *last_cursor != Some(want_cursor) {
        terminal.backend_mut().push_cursor_style(want_cursor);
        *last_cursor = Some(want_cursor);
    }

    if app.config().terminal_title {
        let title = app.terminal_title();
        if last_title.as_deref() != Some(title.as_str()) {
            terminal.backend_mut().push_title(&title);
            *last_title = Some(title);
        }
    }
    terminal.backend_mut().end_sync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    #[test]
    fn compact_ansi_combines_sgr_and_skips_adjacent_cursor_moves() {
        let mut c0 = Cell::new("a");
        c0.set_style(Style::default().fg(Color::Rgb(10, 20, 30)).bg(Color::Rgb(1, 2, 3)).add_modifier(Modifier::BOLD));
        let mut c1 = Cell::new("b");
        c1.set_style(Style::default().fg(Color::Rgb(10, 20, 30)).bg(Color::Rgb(1, 2, 3)).add_modifier(Modifier::BOLD));
        let mut c2 = Cell::new("c");
        c2.set_style(Style::default().fg(Color::Rgb(10, 20, 30)).bg(Color::Rgb(1, 2, 3)));

        let mut buf = Vec::new();
        write_compact_cells(&mut buf, [(0u16, 0u16, &c0), (1, 0, &c1), (2, 0, &c2)].into_iter());
        let s = String::from_utf8(buf).unwrap();

        // Single cursor move for the whole contiguous run (no \x1b[1;2H or \x1b[1;3H).
        assert!(s.contains("\x1b[1;1H"), "missing start cursor move: {s:?}");
        assert!(!s.contains("\x1b[1;2H"), "redundant cursor move emitted: {s:?}");
        assert!(!s.contains("\x1b[1;3H"), "redundant cursor move emitted: {s:?}");
        // Single combined SGR for BOLD + fg + bg.
        assert!(s.contains("\x1b[1;38;2;10;20;30;48;2;1;2;3ma"), "expected combined SGR: {s:?}");
        // Adjacent identical cell 'b' emits zero SGR; 'c' only turns off bold (\x1b[22m).
        assert!(s.contains("ab\x1b[22mc"), "expected minimal SGR diff: {s:?}");
    }

    #[test]
    fn ansi256_downgrades_rgb_and_omits_truecolor_and_underline_color() {
        let mut c0 = Cell::new("x");
        c0.set_style(
            Style::default()
                .fg(Color::Rgb(0xe6, 0xed, 0xf3))
                .bg(Color::Rgb(0x01, 0x04, 0x09))
                .underline_color(Color::Rgb(0x58, 0xa6, 0xff)),
        );
        let mut buf = Vec::new();
        write_compact_cells_with_cap(&mut buf, [(0u16, 0u16, &c0)].into_iter(), ColorCapability::Ansi256);
        let s = String::from_utf8(buf).unwrap();

        assert!(!s.contains(";2;"), "must never emit 24-bit TrueColor in Ansi256 mode: {s:?}");
        assert!(!s.contains("58;"), "must never emit underline color in Ansi256 mode: {s:?}");
        assert!(s.contains("38;5;255;48;5;232mx"), "expected xterm-256 quantized colors: {s:?}");
    }
}
