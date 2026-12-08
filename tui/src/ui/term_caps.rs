//! Terminal capability detection (color depth, Nerd Font support) and RGB -> ANSI quantization.
//!
//! Ensures `dq-tui` renders cleanly across macOS Terminal.app (`Apple_Terminal`, 256-color only,
//! no Nerd Font fallback), Ghostty, Kitty, WezTerm, iTerm2, Alacritty, VS Code, Windows Terminal,
//! Linux VTE/GNOME Terminal, tmux, and SSH sessions.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ratatui::style::Color;

use crate::types::{AUTO_ICONS, NO_ICONS};

/// Output color capability of the host terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorCapability {
    /// 24-bit TrueColor (`ESC[38;2;R;G;Bm` / `ESC[48;2;R;G;Bm`).
    TrueColor,
    /// xterm 256-color palette (`ESC[38;5;Nm` / `ESC[48;5;Nm`).
    Ansi256,
    /// Standard 16 ANSI colors (`30..37`, `90..97`, `40..47`, `100..107`).
    Ansi16,
}

static COLOR_CAP: OnceLock<ColorCapability> = OnceLock::new();
static NERD_FONT_OK: OnceLock<bool> = OnceLock::new();

#[derive(Default)]
pub(crate) struct TermEnv<'a> {
    pub color_override: Option<&'a str>,
    pub icons_override: Option<&'a str>,
    pub colorterm: Option<&'a str>,
    pub term: Option<&'a str>,
    pub term_program: Option<&'a str>,
    pub bundle_id: Option<&'a str>,
    pub vte_version: Option<&'a str>,
    pub wt_session: bool,
    pub kitty_window_id: bool,
    pub hc_terminal_id: bool,
    pub wezterm_executable: bool,
    pub ghostty_resources_dir: bool,
    pub is_ssh: bool,
    pub is_windows: bool,
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn parse_color_override(val: &str) -> Option<ColorCapability> {
    match val.trim().to_ascii_lowercase().as_str() {
        "truecolor" | "24bit" | "24-bit" | "rgb" | "full" => Some(ColorCapability::TrueColor),
        "256" | "256color" | "ansi256" | "indexed" => Some(ColorCapability::Ansi256),
        "16" | "ansi" | "ansi16" | "basic" => Some(ColorCapability::Ansi16),
        _ => None,
    }
}

pub(crate) fn detect_color_capability_from(env: &TermEnv<'_>) -> ColorCapability {
    if let Some(ov) = env.color_override.and_then(parse_color_override) {
        return ov;
    }

    let term = env.term.unwrap_or("").to_ascii_lowercase();
    let prog = env.term_program.unwrap_or("").to_ascii_lowercase();
    let ct = env.colorterm.unwrap_or("").to_ascii_lowercase();
    let bundle = env.bundle_id.unwrap_or("").to_ascii_lowercase();

    // Explicit 24-bit declaration always wins (e.g. tmux/SSH forwarding COLORTERM=truecolor).
    if ct == "truecolor" || ct == "24bit" {
        return ColorCapability::TrueColor;
    }

    // macOS Terminal.app only supports xterm-256color; sending 38;2;R;G;B / 48;2;R;G;B causes
    // Terminal.app to misparse RGB channel bytes (e.g. `4` in #010409) as SGR underline/bold!
    if prog == "apple_terminal" || bundle == "com.apple.terminal" {
        return ColorCapability::Ansi256;
    }

    if matches!(term.as_str(), "dumb" | "vt100" | "vt220" | "linux" | "ansi") {
        return ColorCapability::Ansi16;
    }

    if env.wt_session
        || env.kitty_window_id
        || env.hc_terminal_id
        || env.wezterm_executable
        || env.ghostty_resources_dir
    {
        return ColorCapability::TrueColor;
    }

    if let Some(vte) = env.vte_version.and_then(|v| v.parse::<u32>().ok()) {
        if vte >= 3600 {
            return ColorCapability::TrueColor;
        }
    }

    if [
        "ghostty",
        "iterm",
        "wezterm",
        "kitty",
        "alacritty",
        "vscode",
        "warp",
        "rio",
        "hyper",
        "tabby",
        "herdr",
        "contour",
        "mintty",
    ]
    .iter()
    .any(|p| prog.contains(p))
    {
        return ColorCapability::TrueColor;
    }

    if ["truecolor", "24bit", "direct", "ghostty", "kitty", "wezterm", "alacritty", "foot", "rio"]
        .iter()
        .any(|t| term.contains(t))
    {
        return ColorCapability::TrueColor;
    }

    if ["ghostty", "herdr", "iterm", "wezterm", "kitty", "alacritty", "warp"]
        .iter()
        .any(|b| bundle.contains(b))
    {
        return ColorCapability::TrueColor;
    }

    if term.contains("256color") || term.contains("xterm") || term.contains("tmux") || term.contains("screen") {
        return ColorCapability::Ansi256;
    }

    if env.is_windows {
        return ColorCapability::Ansi256;
    }

    ColorCapability::Ansi16
}

/// Detect the active terminal's color depth once and cache the result.
pub fn detect_color_capability() -> ColorCapability {
    *COLOR_CAP.get_or_init(|| {
        let color_override = env_opt("DQ_COLOR_MODE").or_else(|| env_opt("DQ_TUI_COLOR"));
        let colorterm = env_opt("COLORTERM");
        let term = env_opt("TERM");
        let term_program = env_opt("TERM_PROGRAM");
        let bundle_id = env_opt("__CFBundleIdentifier");
        let vte_version = env_opt("VTE_VERSION");
        let env = TermEnv {
            color_override: color_override.as_deref(),
            icons_override: None,
            colorterm: colorterm.as_deref(),
            term: term.as_deref(),
            term_program: term_program.as_deref(),
            bundle_id: bundle_id.as_deref(),
            vte_version: vte_version.as_deref(),
            wt_session: std::env::var_os("WT_SESSION").is_some(),
            kitty_window_id: std::env::var_os("KITTY_WINDOW_ID").is_some(),
            hc_terminal_id: std::env::var_os("HC_TERMINAL_ID").is_some(),
            wezterm_executable: std::env::var_os("WEZTERM_EXECUTABLE").is_some(),
            ghostty_resources_dir: std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some(),
            is_ssh: std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some(),
            is_windows: cfg!(windows),
        };
        detect_color_capability_from(&env)
    })
}

/// Convert 24-bit RGB to the closest xterm-256 palette index (`16..=255`).
///
/// Compares perceptual weighted squared distance against both the 6x6x6 color cube
/// (`16..=231`) and the 24-step grayscale ramp (`232..=255`).
#[inline]
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

    #[inline]
    fn nearest_cube(v: u8) -> usize {
        if v < 48 {
            0
        } else if v < 115 {
            1
        } else {
            ((usize::from(v) - 35) / 40).min(5)
        }
    }

    #[inline]
    fn dist_sq(r1: u8, g1: u8, b1: u8, r2: u8, g2: u8, b2: u8) -> u32 {
        let dr = i32::from(r1) - i32::from(r2);
        let dg = i32::from(g1) - i32::from(g2);
        let db = i32::from(b1) - i32::from(b2);
        (2 * dr * dr + 4 * dg * dg + 3 * db * db) as u32
    }

    let ri = nearest_cube(r);
    let gi = nearest_cube(g);
    let bi = nearest_cube(b);
    let cube_idx = (16 + 36 * ri + 6 * gi + bi) as u8;
    let cube_dist = dist_sq(r, g, b, CUBE[ri], CUBE[gi], CUBE[bi]);

    // 24-step grayscale ramp: index 232..=255 -> value 8 + 10 * step.
    let luma = (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000;
    let gray_step = if luma <= 8 {
        0u8
    } else if luma >= 238 {
        23u8
    } else {
        ((luma - 8 + 5) / 10).min(23) as u8
    };
    let gray_val = 8 + 10 * gray_step;
    let gray_idx = 232 + gray_step;
    let gray_dist = dist_sq(r, g, b, gray_val, gray_val, gray_val);

    if gray_dist < cube_dist { gray_idx } else { cube_idx }
}

/// Convert 24-bit RGB to the nearest standard 16-color ANSI palette entry.
#[inline]
pub fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> Color {
    const PALETTE: [(Color, u8, u8, u8); 16] = [
        (Color::Black, 0, 0, 0),
        (Color::Red, 180, 0, 0),
        (Color::Green, 0, 180, 0),
        (Color::Yellow, 180, 140, 0),
        (Color::Blue, 0, 80, 180),
        (Color::Magenta, 160, 0, 160),
        (Color::Cyan, 0, 160, 160),
        (Color::Gray, 192, 192, 192),
        (Color::DarkGray, 96, 96, 96),
        (Color::LightRed, 255, 85, 85),
        (Color::LightGreen, 85, 255, 85),
        (Color::LightYellow, 255, 255, 85),
        (Color::LightBlue, 85, 150, 255),
        (Color::LightMagenta, 255, 85, 255),
        (Color::LightCyan, 85, 255, 255),
        (Color::White, 255, 255, 255),
    ];

    let mut best = Color::White;
    let mut best_d = u32::MAX;
    for (col, pr, pg, pb) in PALETTE {
        let dr = i32::from(r) - i32::from(pr);
        let dg = i32::from(g) - i32::from(pg);
        let db = i32::from(b) - i32::from(pb);
        let d = (2 * dr * dr + 4 * dg * dg + 3 * db * db) as u32;
        if d < best_d {
            best_d = d;
            best = col;
        }
    }
    best
}

/// Downgrade a `Color` to match `cap` (no-op for `TrueColor`).
#[inline]
pub fn quantize_color(color: Color, cap: ColorCapability) -> Color {
    match (color, cap) {
        (c, ColorCapability::TrueColor) => c,
        (Color::Rgb(r, g, b), ColorCapability::Ansi256) => Color::Indexed(rgb_to_ansi256(r, g, b)),
        (Color::Rgb(r, g, b), ColorCapability::Ansi16) => rgb_to_ansi16(r, g, b),
        (Color::Indexed(i), ColorCapability::Ansi16) => {
            if i < 16 {
                match i {
                    0 => Color::Black,
                    1 => Color::Red,
                    2 => Color::Green,
                    3 => Color::Yellow,
                    4 => Color::Blue,
                    5 => Color::Magenta,
                    6 => Color::Cyan,
                    7 => Color::Gray,
                    8 => Color::DarkGray,
                    9 => Color::LightRed,
                    10 => Color::LightGreen,
                    11 => Color::LightYellow,
                    12 => Color::LightBlue,
                    13 => Color::LightMagenta,
                    14 => Color::LightCyan,
                    _ => Color::White,
                }
            } else if i >= 232 {
                let v = 8 + 10 * (i - 232);
                rgb_to_ansi16(v, v, v)
            } else {
                const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let idx = usize::from(i - 16);
                rgb_to_ansi16(CUBE[idx / 36], CUBE[(idx / 6) % 6], CUBE[idx % 6])
            }
        }
        (c, _) => c,
    }
}

fn dir_contains_nerd_font(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten().take(400) {
        let name = entry.file_name();
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if lower.contains("nerd")
            || lower.contains("nfm")
            || lower.contains("nfmono")
            || lower.contains("nf-regular")
            || lower.contains("nf_regular")
            || lower.ends_with("nf.ttf")
            || lower.ends_with("nf.otf")
        {
            return true;
        }
        if depth > 0 && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            if dir_contains_nerd_font(&entry.path(), depth - 1) {
                return true;
            }
        }
    }
    false
}

fn has_local_nerd_font() -> bool {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = env_opt("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
        dirs.push(PathBuf::from("/Library/Fonts"));
    } else if cfg!(windows) {
        if let Some(local) = env_opt("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
        dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
    } else {
        if let Some(home) = env_opt("HOME") {
            let h = PathBuf::from(home);
            dirs.push(h.join(".local/share/fonts"));
            dirs.push(h.join(".fonts"));
        }
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        dirs.push(PathBuf::from("/usr/share/fonts"));
    }
    dirs.iter().any(|d| dir_contains_nerd_font(d, 2))
}

pub(crate) fn detect_nerd_font_support_from(env: &TermEnv<'_>, local_nerd_font: bool) -> bool {
    if let Some(ov) = env.icons_override {
        match ov.trim().to_ascii_lowercase().as_str() {
            "nerd" => return true,
            "unicode" | "ascii" | "none" => return false,
            _ => {}
        }
    }

    let term = env.term.unwrap_or("").to_ascii_lowercase();
    let prog = env.term_program.unwrap_or("").to_ascii_lowercase();
    let bundle = env.bundle_id.unwrap_or("").to_ascii_lowercase();

    // macOS default Terminal.app ships SF Mono / Menlo with no Nerd Font fallback.
    if prog == "apple_terminal" || bundle == "com.apple.terminal" {
        return false;
    }

    // Terminals that bundle built-in Nerd Font symbol fallback out of the box (even over SSH).
    if env.ghostty_resources_dir
        || env.wezterm_executable
        || env.kitty_window_id
        || env.hc_terminal_id
        || term.contains("ghostty")
        || term.contains("wezterm")
        || term.contains("kitty")
        || prog.contains("ghostty")
        || prog.contains("wezterm")
        || prog.contains("kitty")
        || prog.contains("herdr")
        || bundle.contains("ghostty")
        || bundle.contains("wezterm")
        || bundle.contains("kitty")
        || bundle.contains("herdr")
    {
        return true;
    }

    // For other local terminals (iTerm2, Alacritty, VS Code, Warp, Windows Terminal, VTE),
    // use Nerd Fonts only if a Nerd Font is actually installed locally.
    if !env.is_ssh && local_nerd_font {
        if env.wt_session
            || env.vte_version.is_some()
            || ["iterm", "alacritty", "vscode", "warp", "rio", "hyper", "tabby"]
                .iter()
                .any(|p| prog.contains(p))
            || term.contains("alacritty")
            || term.contains("foot")
            || term.contains("rio")
        {
            return true;
        }
    }

    false
}

/// Detect whether the active terminal can render Nerd Font PUA icons without `?` tofu boxes.
pub fn detect_nerd_font_support() -> bool {
    *NERD_FONT_OK.get_or_init(|| {
        let icons_override = env_opt("DQ_ICONS").or_else(|| env_opt("DQ_TUI_ICONS"));
        let term = env_opt("TERM");
        let term_program = env_opt("TERM_PROGRAM");
        let bundle_id = env_opt("__CFBundleIdentifier");
        let vte_version = env_opt("VTE_VERSION");
        let is_ssh = std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
        let env = TermEnv {
            color_override: None,
            icons_override: icons_override.as_deref(),
            colorterm: None,
            term: term.as_deref(),
            term_program: term_program.as_deref(),
            bundle_id: bundle_id.as_deref(),
            vte_version: vte_version.as_deref(),
            wt_session: std::env::var_os("WT_SESSION").is_some(),
            kitty_window_id: std::env::var_os("KITTY_WINDOW_ID").is_some(),
            hc_terminal_id: std::env::var_os("HC_TERMINAL_ID").is_some(),
            wezterm_executable: std::env::var_os("WEZTERM_EXECUTABLE").is_some(),
            ghostty_resources_dir: std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some(),
            is_ssh,
            is_windows: cfg!(windows),
        };
        let local_nf = if is_ssh { false } else { has_local_nerd_font() };
        detect_nerd_font_support_from(&env, local_nf)
    })
}

/// Resolve an icon theme id (`"auto"` or explicit) with `DQ_ICONS` / `DQ_TUI_ICONS` override.
pub fn resolve_icon_theme_id(configured: &str) -> String {
    if let Some(ov) = env_opt("DQ_ICONS").or_else(|| env_opt("DQ_TUI_ICONS")) {
        let low = ov.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "nerd" | "unicode" | "none") {
            return low;
        }
    }
    if configured == AUTO_ICONS {
        return if detect_nerd_font_support() {
            "nerd".to_string()
        } else {
            "unicode".to_string()
        };
    }
    if configured == NO_ICONS {
        return NO_ICONS.to_string();
    }
    configured.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_terminal_uses_ansi256_and_unicode_icons() {
        let env = TermEnv {
            term: Some("xterm-256color"),
            term_program: Some("Apple_Terminal"),
            bundle_id: Some("com.apple.Terminal"),
            ..TermEnv::default()
        };
        assert_eq!(detect_color_capability_from(&env), ColorCapability::Ansi256);
        assert!(!detect_nerd_font_support_from(&env, true));
    }

    #[test]
    fn ghostty_wezterm_kitty_use_truecolor_and_nerd_icons() {
        for (term, prog) in [
            ("xterm-ghostty", "ghostty"),
            ("xterm-256color", "WezTerm"),
            ("xterm-kitty", ""),
        ] {
            let env = TermEnv {
                term: Some(term),
                term_program: if prog.is_empty() { None } else { Some(prog) },
                is_ssh: true,
                ..TermEnv::default()
            };
            assert_eq!(detect_color_capability_from(&env), ColorCapability::TrueColor);
            assert!(detect_nerd_font_support_from(&env, false));
        }
    }

    #[test]
    fn windows_terminal_and_vscode_depend_on_local_nerd_font() {
        let wt = TermEnv { wt_session: true, is_windows: true, ..TermEnv::default() };
        assert_eq!(detect_color_capability_from(&wt), ColorCapability::TrueColor);
        assert!(!detect_nerd_font_support_from(&wt, false));
        assert!(detect_nerd_font_support_from(&wt, true));

        let vscode = TermEnv { term: Some("xterm-256color"), term_program: Some("vscode"), ..TermEnv::default() };
        assert_eq!(detect_color_capability_from(&vscode), ColorCapability::TrueColor);
        assert!(!detect_nerd_font_support_from(&vscode, false));
        assert!(detect_nerd_font_support_from(&vscode, true));
    }

    #[test]
    fn overrides_take_precedence() {
        let env = TermEnv {
            color_override: Some("256"),
            icons_override: Some("unicode"),
            colorterm: Some("truecolor"),
            term: Some("xterm-ghostty"),
            ..TermEnv::default()
        };
        assert_eq!(detect_color_capability_from(&env), ColorCapability::Ansi256);
        assert!(!detect_nerd_font_support_from(&env, true));
    }

    #[test]
    fn github_dark_quantizes_cleanly_to_ansi256() {
        // #010409 (bar_bg) -> deep gray 232 (previously triggered SGR 4 underline on Terminal.app!)
        assert_eq!(rgb_to_ansi256(0x01, 0x04, 0x09), 232);
        // #0d1117 (bg) -> gray 233
        assert_eq!(rgb_to_ansi256(0x0d, 0x11, 0x17), 233);
        // #161b22 (panel_bg) -> gray 234 (distinct from bg!)
        assert_eq!(rgb_to_ansi256(0x16, 0x1b, 0x22), 234);
        // #58a6ff (accent) -> bright blue in 6x6x6 cube
        assert_eq!(rgb_to_ansi256(0x58, 0xa6, 0xff), 75);
        // #e6edf3 (text) -> bright off-white gray
        assert_eq!(rgb_to_ansi256(0xe6, 0xed, 0xf3), 255);
    }
}
