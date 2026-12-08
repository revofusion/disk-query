//! File-icon themes: built-in `nerd` (VS Code-style Nerd Font glyphs with colours,
//! default) and `unicode` (BMP geometric glyphs, one cell wide); more arrive from extensions.

use std::collections::BTreeMap;

use crate::types::{IconEntry, IconTheme};

fn entry(glyph: &str) -> IconEntry {
    IconEntry { glyph: glyph.to_string(), color: None }
}

fn colored(glyph: &str, color: &str) -> IconEntry {
    IconEntry { glyph: glyph.to_string(), color: Some(color.to_string()) }
}

fn colored_map(pairs: &[(&str, &str, &str)]) -> BTreeMap<String, IconEntry> {
    pairs.iter().map(|(k, g, c)| ((*k).to_string(), colored(g, c))).collect()
}

/// Built-in VS Code-style Nerd Font icon theme (`nerd`, default).
pub fn nerd_icons() -> IconTheme {
    IconTheme {
        id: "nerd".into(),
        name: "VS Code (Nerd)".into(),
        patched_font: true,
        file: entry("\u{f15b}"),
        folder: colored("\u{f07b}", "#dcb67a"),
        folder_open: colored("\u{f07c}", "#e6c384"),
        names: colored_map(&[
            ("dockerfile", "\u{e7b0}", "#384d54"),
            ("makefile", "\u{e673}", "#427819"),
            ("cargo.toml", "\u{e7a8}", "#dea584"),
            ("cargo.lock", "\u{e7a8}", "#8b949e"),
            (".gitignore", "\u{e702}", "#f14c28"),
            (".gitmodules", "\u{e702}", "#f14c28"),
            (".gitattributes", "\u{e702}", "#f14c28"),
            ("license", "\u{e60a}", "#cbcb41"),
            (".env", "\u{f462}", "#ecd53f"),
            ("package.json", "\u{e60b}", "#cbcb41"),
            ("package-lock.json", "\u{f023}", "#8b949e"),
            ("bun.lock", "\u{f023}", "#8b949e"),
            ("readme.md", "\u{e73e}", "#519aba"),
        ]),
        extensions: colored_map(&[
            ("rs", "\u{e7a8}", "#dea584"),
            ("ts", "\u{e628}", "#3178c6"),
            ("tsx", "\u{e7ba}", "#61dafb"),
            ("jsx", "\u{e7ba}", "#61dafb"),
            ("js", "\u{e74e}", "#f1e05a"),
            ("mjs", "\u{e74e}", "#f1e05a"),
            ("cjs", "\u{e74e}", "#f1e05a"),
            ("py", "\u{e73c}", "#3572a5"),
            ("go", "\u{e627}", "#00add8"),
            ("json", "\u{e60b}", "#cbcb41"),
            ("jsonc", "\u{e60b}", "#cbcb41"),
            ("toml", "\u{e6b2}", "#9c4221"),
            ("yaml", "\u{e6a8}", "#cb171e"),
            ("yml", "\u{e6a8}", "#cb171e"),
            ("md", "\u{e73e}", "#519aba"),
            ("html", "\u{e736}", "#e34c26"),
            ("htm", "\u{e736}", "#e34c26"),
            ("css", "\u{e749}", "#563d7c"),
            ("scss", "\u{e749}", "#c6538c"),
            ("sh", "\u{e795}", "#89e051"),
            ("bash", "\u{e795}", "#89e051"),
            ("zsh", "\u{e795}", "#89e051"),
            ("c", "\u{e61e}", "#599eff"),
            ("h", "\u{e61e}", "#599eff"),
            ("cpp", "\u{e61d}", "#f34b7d"),
            ("cc", "\u{e61d}", "#f34b7d"),
            ("hpp", "\u{e61d}", "#f34b7d"),
            ("java", "\u{e738}", "#b07219"),
            ("rb", "\u{e791}", "#cc342d"),
            ("lua", "\u{e620}", "#51a0cf"),
            ("sql", "\u{e706}", "#e38c00"),
            ("nix", "\u{f313}", "#7e7eff"),
            ("sol", "\u{e656}", "#aa6746"),
            ("lean", "λ", "#79c0ff"),
            ("png", "\u{f1c5}", "#a074c4"),
            ("jpg", "\u{f1c5}", "#a074c4"),
            ("jpeg", "\u{f1c5}", "#a074c4"),
            ("gif", "\u{f1c5}", "#a074c4"),
            ("svg", "\u{f1c5}", "#a074c4"),
            ("webp", "\u{f1c5}", "#a074c4"),
            ("lock", "\u{f023}", "#8b949e"),
        ]),
        folders: colored_map(&[
            ("src", "\u{f07b}", "#58a6ff"),
            ("tests", "\u{f07b}", "#3fb950"),
            ("test", "\u{f07b}", "#3fb950"),
            ("docs", "\u{f07b}", "#519aba"),
            ("doc", "\u{f07b}", "#519aba"),
            ("git", "\u{e702}", "#f14c28"),
            ("github", "\u{f09b}", "#8b949e"),
            ("node_modules", "\u{e718}", "#8bc34a"),
            ("target", "\u{f07b}", "#8b949e"),
            ("dist", "\u{f07b}", "#8b949e"),
            ("build", "\u{f07b}", "#8b949e"),
            ("config", "\u{e5fc}", "#8b949e"),
            ("scripts", "\u{f07b}", "#89e051"),
        ]),
        folders_open: colored_map(&[
            ("src", "\u{f07c}", "#79c0ff"),
            ("tests", "\u{f07c}", "#56d364"),
            ("test", "\u{f07c}", "#56d364"),
            ("docs", "\u{f07c}", "#6cb6d9"),
            ("doc", "\u{f07c}", "#6cb6d9"),
            ("git", "\u{e702}", "#f14c28"),
            ("github", "\u{f09b}", "#8b949e"),
            ("node_modules", "\u{e718}", "#8bc34a"),
            ("target", "\u{f07c}", "#8b949e"),
            ("dist", "\u{f07c}", "#8b949e"),
            ("build", "\u{f07c}", "#8b949e"),
            ("config", "\u{e5fc}", "#8b949e"),
            ("scripts", "\u{f07c}", "#89e051"),
        ]),
    }
}

/// The built-in `unicode` set: colored 1-cell BMP Unicode glyphs that render cleanly
/// on every OS and default terminal font (macOS Terminal.app, Windows Console, Linux VTE)
/// without needing a patched Nerd Font.
pub fn unicode_icons() -> IconTheme {
    IconTheme {
        id: "unicode".into(),
        name: "Unicode shapes".into(),
        patched_font: false,
        file: entry("·"),
        folder: colored("▸", "#dcb67a"),
        folder_open: colored("▾", "#e6c384"),
        names: colored_map(&[
            ("bun.lock", "▪", "#8b949e"),
            ("cargo.lock", "▪", "#8b949e"),
            ("cargo.toml", "▤", "#dea584"),
            ("dockerfile", "▦", "#384d54"),
            (".env", "◆", "#ecd53f"),
            (".gitignore", "◇", "#f14c28"),
            (".gitmodules", "◇", "#f14c28"),
            (".gitattributes", "◇", "#f14c28"),
            ("license", "¶", "#cbcb41"),
            ("makefile", "▦", "#427819"),
            ("package-lock.json", "▪", "#8b949e"),
            ("package.json", "▤", "#cbcb41"),
            ("readme.md", "¶", "#519aba"),
        ]),
        extensions: colored_map(&[
            ("bash", "▷", "#89e051"),
            ("c", "◇", "#599eff"),
            ("cc", "◇", "#f34b7d"),
            ("cjs", "◇", "#f1e05a"),
            ("cpp", "◇", "#f34b7d"),
            ("css", "◈", "#563d7c"),
            ("gif", "▣", "#a074c4"),
            ("go", "◆", "#00add8"),
            ("gz", "▦", "#8b949e"),
            ("h", "◇", "#599eff"),
            ("hpp", "◇", "#f34b7d"),
            ("htm", "◈", "#e34c26"),
            ("html", "◈", "#e34c26"),
            ("java", "◆", "#b07219"),
            ("jpeg", "▣", "#a074c4"),
            ("jpg", "▣", "#a074c4"),
            ("js", "◇", "#f1e05a"),
            ("json", "▤", "#cbcb41"),
            ("jsonc", "▤", "#cbcb41"),
            ("jsx", "◇", "#61dafb"),
            ("lean", "λ", "#79c0ff"),
            ("lock", "▪", "#8b949e"),
            ("lua", "◆", "#51a0cf"),
            ("md", "¶", "#519aba"),
            ("mjs", "◇", "#f1e05a"),
            ("nix", "◆", "#7e7eff"),
            ("php", "◆", "#777bb4"),
            ("png", "▣", "#a074c4"),
            ("py", "◆", "#3572a5"),
            ("rb", "◆", "#cc342d"),
            ("rs", "◆", "#dea584"),
            ("scss", "◈", "#c6538c"),
            ("sh", "▷", "#89e051"),
            ("sol", "◆", "#aa6746"),
            ("sql", "▤", "#e38c00"),
            ("svg", "▣", "#a074c4"),
            ("swift", "◆", "#f05138"),
            ("tar", "▦", "#8b949e"),
            ("toml", "▤", "#9c4221"),
            ("ts", "◆", "#3178c6"),
            ("tsx", "◆", "#61dafb"),
            ("txt", "¶", "#8b949e"),
            ("webp", "▣", "#a074c4"),
            ("yaml", "▤", "#cb171e"),
            ("yml", "▤", "#cb171e"),
            ("zig", "◆", "#f7a41d"),
            ("zip", "▦", "#8b949e"),
            ("zsh", "▷", "#89e051"),
        ]),
        folders: colored_map(&[
            ("src", "▸", "#58a6ff"),
            ("tests", "▸", "#3fb950"),
            ("test", "▸", "#3fb950"),
            ("docs", "▸", "#519aba"),
            ("doc", "▸", "#519aba"),
            ("git", "▸", "#f14c28"),
            ("github", "▸", "#8b949e"),
            ("node_modules", "▸", "#8bc34a"),
            ("target", "▸", "#8b949e"),
            ("dist", "▸", "#8b949e"),
            ("build", "▸", "#8b949e"),
            ("config", "▸", "#8b949e"),
            ("scripts", "▸", "#89e051"),
        ]),
        folders_open: colored_map(&[
            ("src", "▾", "#79c0ff"),
            ("tests", "▾", "#56d364"),
            ("test", "▾", "#56d364"),
            ("docs", "▾", "#6cb6d9"),
            ("doc", "▾", "#6cb6d9"),
            ("git", "▾", "#f14c28"),
            ("github", "▾", "#8b949e"),
            ("node_modules", "▾", "#8bc34a"),
            ("target", "▾", "#8b949e"),
            ("dist", "▾", "#8b949e"),
            ("build", "▾", "#8b949e"),
            ("config", "▾", "#8b949e"),
            ("scripts", "▾", "#89e051"),
        ]),
    }
}

/// All built-in icon themes: `[nerd, unicode]`.
pub fn builtin_icon_themes() -> Vec<IconTheme> {
    vec![nerd_icons(), unicode_icons()]
}

/// `.github`, `_test`, `__tests__` → `github`, `test`, `tests`.
fn folder_key(name: &str) -> &str {
    let n = name.strip_prefix("__").and_then(|s| s.strip_suffix("__")).filter(|s| !s.is_empty()).unwrap_or(name);
    n.trim_start_matches(['.', '_', '-'])
}

fn lookup_lower<'a>(theme: &'a IconTheme, lower: &str, is_dir: bool, expanded: bool) -> &'a IconEntry {
    if is_dir {
        let key = folder_key(lower);
        let named = if expanded {
            theme
                .folders_open
                .get(lower)
                .or_else(|| theme.folders_open.get(key))
                .or_else(|| theme.folders.get(lower))
                .or_else(|| theme.folders.get(key))
        } else {
            theme.folders.get(lower).or_else(|| theme.folders.get(key))
        };
        return named.unwrap_or(if expanded { &theme.folder_open } else { &theme.folder });
    }
    if let Some(e) = theme.names.get(lower) {
        return e;
    }
    if lower.starts_with(".env.") {
        if let Some(e) = theme.names.get(".env") {
            return e;
        }
    }
    if lower.starts_with("license.") || lower.starts_with("license-") {
        if let Some(e) = theme.names.get("license") {
            return e;
        }
    }
    for (at, _) in lower.match_indices('.') {
        if let Some(e) = theme.extensions.get(&lower[at + 1..]) {
            return e;
        }
    }
    &theme.file
}

/// Zero-allocation icon lookup using a stack lowercase buffer for short ASCII names.
pub(crate) fn icon_ref<'a>(theme: &'a IconTheme, name: &str, is_dir: bool, expanded: bool) -> &'a IconEntry {
    if name.is_ascii() && name.len() <= 64 {
        let mut stack = [0u8; 64];
        for (dst, &src) in stack.iter_mut().zip(name.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        // SAFETY: lowercasing valid ASCII bytes preserves valid UTF-8.
        let lower = std::str::from_utf8(&stack[..name.len()]).unwrap_or(name);
        return lookup_lower(theme, lower, is_dir, expanded);
    }
    let lower = name.to_lowercase();
    lookup_lower(theme, &lower, is_dir, expanded)
}

/// Icon for a tree/tab entry: names → extensions → folder/file defaults.
pub fn icon_for(theme: &IconTheme, name: &str, is_dir: bool, expanded: bool) -> IconEntry {
    icon_ref(theme, name, is_dir, expanded).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookups() {
        let t = unicode_icons();
        assert_eq!(icon_for(&t, "main.rs", false, false).glyph, "◆");
        assert_eq!(icon_ref(&t, "MAIN.RS", false, false).glyph, "◆");
        assert_eq!(icon_for(&t, "README.md", false, false).glyph, "¶");
        assert_eq!(icon_for(&t, "a.d.ts", false, false).glyph, "◆");
        assert_eq!(icon_for(&t, "x", false, false).glyph, "·");
        assert_eq!(icon_for(&t, "src", true, true).glyph, "▾");
        assert_eq!(icon_for(&t, "src", true, false).glyph, "▸");
        assert_eq!(folder_key("__tests__"), "tests");
        assert_eq!(folder_key(".github"), "github");
    }

    #[test]
    fn nerd_lookups_and_widths() {
        let n = nerd_icons();
        assert_eq!(n.id, "nerd");
        assert_eq!(icon_ref(&n, "main.rs", false, false).glyph, "\u{e7a8}");
        assert_eq!(icon_ref(&n, "Cargo.toml", false, false).glyph, "\u{e7a8}");
        assert_eq!(icon_ref(&n, ".env.local", false, false).glyph, "\u{f462}");
        assert_eq!(icon_ref(&n, "LICENSE.md", false, false).glyph, "\u{e60a}");
        assert_eq!(icon_ref(&n, "proof.lean", false, false).glyph, "λ");
        assert_eq!(icon_ref(&n, "unknown", true, false).glyph, "\u{f07b}");
        assert_eq!(icon_ref(&n, "unknown", true, true).glyph, "\u{f07c}");
        assert_eq!(icon_ref(&n, ".github", true, false).glyph, "\u{f09b}");
        assert_eq!(icon_ref(&n, ".config", true, false).glyph, "\u{e5fc}");
        assert_eq!(builtin_icon_themes().len(), 2);
        // Every Nerd glyph must occupy 1 display cell.
        for g in ["\u{f07b}", "\u{f07c}", "\u{e7a8}", "\u{f15b}", "\u{f462}", "\u{f1c5}", "\u{f023}"] {
            assert_eq!(crate::ui::text::display_width(g, 1), 1, "glyph {g:?} width");
        }
    }
}
