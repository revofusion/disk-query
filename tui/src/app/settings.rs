//! The settings page as data (druk's `app/settings.ts` + `ui/SettingsView.tsx`): which
//! rows there are, how they read, and what ←/→, Enter and typed text do to a value.
//! Pure functions over [`Config`] — no I/O, no app state, no calls into core/editor/ui.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::keymap::BINDABLE;
use crate::types::{
    Config, ConfigScope, PartialConfig, SettingKind, SettingRow, SidebarWidth,
    AUTO_ICONS, DEFAULT_EXTENSION_REGISTRY, NO_ICONS, SIDEBAR_AUTO_MIN, SIDEBAR_MAX, SIDEBAR_MIN,
};

pub(crate) struct SettingsCtx<'a> {
    /// (id, display name), in druk's order.
    pub themes: &'a [(String, String)],
    /// (id, display name), includes `("none", "None")` and `("unicode", ...)`.
    pub icon_themes: &'a [(String, String)],
}

const TAB_SIZES: [u8; 3] = [2, 4, 8];
const SCAN_DEPTHS: [u8; 6] = [0, 1, 2, 3, 4, 5];
const CURSOR_STYLES: [&str; 3] = ["block", "line", "underline"];
const DIFF_VIEWS: [&str; 3] = ["inline", "split", "auto"];

const BOOL_KEYS: [&str; 25] = [
    "themeSync",
    "transparent",
    "iconThemeSync",
    "tabIcons",
    "breadcrumbs",
    "tooltips",
    "terminalTitle",
    "vim",
    "wrap",
    "scrollPastEnd",
    "markdownPreview",
    "trimOnSave",
    "formatOnSave",
    "autoSaveOnBlur",
    "showDotfiles",
    "respectGitignore",
    "showSizes",
    "diffWrap",
    "reviewInline",
    "lsp",
    "lspInline",
    "lspCompletion",
    "lspAutoInstall",
    "extensionUpdates",
    "checkUpdates",
];

fn alt_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Opt"
    } else {
        "Alt"
    }
}

fn on_off(value: bool) -> String {
    if value { "on" } else { "off" }.to_string()
}

fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

fn depth_label(depth: u8) -> String {
    if depth == 0 {
        "off".into()
    } else {
        plural(depth as usize, "level")
    }
}

fn diff_view_label(value: &str) -> &'static str {
    match value {
        "split" => "side-by-side",
        "auto" => "auto",
        _ => "inline",
    }
}

/// druk's `step`: an unknown current value counts as index -1.
fn step<T: PartialEq + Clone>(list: &[T], current: &T, dir: i32) -> Option<T> {
    if list.is_empty() {
        return None;
    }
    let at = list.iter().position(|x| x == current).map_or(-1, |i| i as i64);
    let next = (at + i64::from(dir.signum())).rem_euclid(list.len() as i64) as usize;
    Some(list[next].clone())
}

fn to_map(config: &Config) -> Map<String, Value> {
    match serde_json::to_value(config) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn get(config: &Config, key: &str) -> Value {
    to_map(config).remove(key).unwrap_or(Value::Null)
}

fn get_str(config: &Config, key: &str) -> String {
    get(config, key).as_str().unwrap_or_default().to_string()
}

/// The effective config: `user` with each valid `project` key applied over it.
fn resolve(user: &Config, project: &PartialConfig) -> Config {
    let mut config = user.clone();
    for (key, value) in project {
        apply_value(&mut config, key, value);
    }
    config
}

fn theme_list(ctx: &SettingsCtx) -> Vec<(String, String)> {
    ctx.themes.to_vec()
}

fn icon_list(ctx: &SettingsCtx) -> Vec<(String, String)> {
    let mut list = Vec::with_capacity(ctx.icon_themes.len() + 2);
    if !ctx.icon_themes.iter().any(|(id, _)| id == AUTO_ICONS) {
        list.push((AUTO_ICONS.to_string(), "Auto".to_string()));
    }
    if !ctx.icon_themes.iter().any(|(id, _)| id == NO_ICONS) {
        list.push((NO_ICONS.to_string(), "none".to_string()));
    }
    list.extend(ctx.icon_themes.iter().cloned());
    list
}

fn theme_label(id: &str, ctx: &SettingsCtx) -> String {
    ctx.themes
        .iter()
        .find(|(t, _)| t == id)
        .map_or_else(|| id.to_string(), |(_, n)| n.clone())
}

fn icon_label(id: &str, ctx: &SettingsCtx) -> String {
    ctx.icon_themes
        .iter()
        .find(|(t, _)| t == id)
        .map_or_else(
            || {
                if id == AUTO_ICONS {
                    "Auto".to_string()
                } else if id == NO_ICONS {
                    "none".to_string()
                } else {
                    id.to_string()
                }
            },
            |(_, n)| n.clone(),
        )
}

fn is_theme_key(key: &str) -> bool {
    matches!(key, "theme" | "themeLight" | "themeDark")
}

fn is_icon_key(key: &str) -> bool {
    matches!(key, "iconTheme" | "iconThemeLight" | "iconThemeDark")
}

// ─── Key chords (druk's core/keybindings, kept local so this stays pure) ─────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chord {
    ctrl: bool,
    alt: bool,
    key: String,
}

fn modifier(name: &str) -> Option<bool> {
    // Some(true) = ctrl, Some(false) = the alt/shift bucket.
    match name {
        "control" | "ctrl" => Some(true),
        "alt" | "cmd" | "command" | "meta" | "opt" | "option" | "shift" | "super" => Some(false),
        _ => None,
    }
}

fn alias(name: &str) -> &str {
    match name {
        "arrowdown" | "↓" => "down",
        "arrowleft" | "←" => "left",
        "arrowright" | "→" => "right",
        "arrowup" | "↑" => "up",
        "backsp" | "bksp" => "backspace",
        "del" => "delete",
        "enter" | "ret" => "return",
        "esc" => "escape",
        "ins" => "insert",
        "pgdn" | "pgdown" => "pagedown",
        "pgup" => "pageup",
        "spc" => "space",
        other => other,
    }
}

fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f')
        .and_then(|n| {
            n.parse::<u8>()
                .ok()
                .filter(|n| (1..=12).contains(n))
                .map(|_| !n.starts_with('0'))
        })
        .unwrap_or(false)
}

const NAMED: [&str; 15] = [
    "left",
    "right",
    "up",
    "down",
    "pageup",
    "pagedown",
    "home",
    "end",
    "tab",
    "space",
    "return",
    "escape",
    "backspace",
    "delete",
    "insert",
];

fn is_key_name(key: &str) -> bool {
    NAMED.contains(&key)
        || is_function_key(key)
        || (key.chars().count() == 1 && key.chars().all(|c| ('!'..='~').contains(&c)))
}

fn parse_chord(spelling: &str) -> Option<Chord> {
    let parts: Vec<&str> = spelling
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let mut chord = Chord {
        ctrl: false,
        alt: false,
        key: String::new(),
    };
    for (at, part) in parts.iter().enumerate() {
        let lower = part.to_lowercase();
        let last = at == parts.len() - 1;
        if !last {
            match modifier(&lower) {
                Some(true) => chord.ctrl = true,
                Some(false) => chord.alt = true,
                None => return None,
            }
            continue;
        }
        let key = alias(&lower);
        if !is_key_name(key) {
            return None;
        }
        chord.key = key.to_string();
    }
    (!chord.key.is_empty()).then_some(chord)
}

fn format_chord(chord: &Chord, alt: &str) -> String {
    let display = match chord.key.as_str() {
        "backspace" => Some("Bksp".to_string()),
        "delete" => Some("Del".into()),
        "down" => Some("↓".into()),
        "end" => Some("End".into()),
        "escape" => Some("Esc".into()),
        "home" => Some("Home".into()),
        "insert" => Some("Ins".into()),
        "left" => Some("←".into()),
        "pagedown" => Some("PgDn".into()),
        "pageup" => Some("PgUp".into()),
        "return" => Some("Enter".into()),
        "right" => Some("→".into()),
        "space" => Some("Space".into()),
        "tab" => Some("Tab".into()),
        "up" => Some("↑".into()),
        k if is_function_key(k) => Some(k.to_uppercase()),
        _ => None,
    };
    let mut parts: Vec<String> = Vec::new();
    if chord.ctrl {
        parts.push("Ctrl".into());
    }
    if chord.alt {
        parts.push(alt.to_string());
    }
    parts.push(display.unwrap_or_else(|| {
        if chord.key.chars().count() == 1 {
            chord.key.to_uppercase()
        } else {
            chord.key.clone()
        }
    }));
    parts.join("+")
}

fn chord_id(chord: &Chord) -> String {
    format!(
        "{}{}:{}",
        if chord.ctrl { "c" } else { "" },
        if chord.alt { "a" } else { "" },
        chord.key
    )
}

fn binding_problem(chord: &Chord) -> Option<String> {
    if !chord.ctrl {
        return (!is_function_key(&chord.key))
            .then(|| "A shortcut needs Ctrl or a function key".into());
    }
    if chord.alt {
        return None;
    }
    let reserved = match chord.key.as_str() {
        "[" => "Ctrl+[ is Escape",
        "c" => "Ctrl+C copies the selection, or quits when there is none",
        "h" => "Ctrl+H is Backspace",
        "i" => "Ctrl+I is the Tab byte",
        "j" => "Ctrl+J is a newline",
        "m" => "Ctrl+M is Enter",
        "space" => "Ctrl+Space triggers autocomplete",
        _ => return None,
    };
    Some(reserved.into())
}

fn is_unbound(value: &str) -> bool {
    let v = value.trim().to_lowercase();
    v.is_empty() || ["none", "off", "unbound", "-"].contains(&v.as_str())
}

fn chords_of(spellings: &[&str]) -> Vec<Chord> {
    spellings.iter().filter_map(|s| parse_chord(s)).collect()
}

fn default_display(defaults: &[&str]) -> String {
    let alt = alt_label();
    chords_of(defaults)
        .iter()
        .map(|c| format_chord(c, alt))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// druk's `resolveKeymap(...).display`: command id → advertised chords ("" when unbound),
/// plus the ids whose binding is custom.
fn keymap_display(
    custom: &BTreeMap<String, String>,
) -> (HashMap<&'static str, String>, HashSet<&'static str>) {
    let alt = alt_label();
    let mut chords: HashMap<&'static str, Vec<Chord>> = HashMap::new();
    let mut custom_ids: HashSet<&'static str> = HashSet::new();
    for spec in BINDABLE {
        let id = spec.action.id();
        let Some(raw) = custom.get(id) else { continue };
        if is_unbound(raw) {
            chords.insert(id, Vec::new());
            custom_ids.insert(id);
            continue;
        }
        if let Some(chord) = parse_chord(raw.trim()).filter(|c| binding_problem(c).is_none()) {
            chords.insert(id, vec![chord]);
            custom_ids.insert(id);
        }
    }
    for spec in BINDABLE {
        chords.entry(spec.action.id()).or_insert_with(|| {
            let mut all = chords_of(spec.defaults);
            all.extend(chords_of(spec.also));
            all
        });
    }
    let mut owner: HashSet<String> = HashSet::new();
    for pass in [true, false] {
        for spec in BINDABLE {
            let id = spec.action.id();
            if custom_ids.contains(id) != pass {
                continue;
            }
            let list = chords.remove(id).unwrap_or_default();
            let kept = list.into_iter().filter(|c| owner.insert(chord_id(c))).collect();
            chords.insert(id, kept);
        }
    }
    let mut display = HashMap::new();
    for spec in BINDABLE {
        let id = spec.action.id();
        let advertised: HashSet<String> = chords_of(spec.defaults).iter().map(chord_id).collect();
        let shown: Vec<String> = chords
            .get(id)
            .map(|list| {
                list.iter()
                    .filter(|c| custom_ids.contains(id) || advertised.contains(&chord_id(c)))
                    .map(|c| format_chord(c, alt))
                    .collect()
            })
            .unwrap_or_default();
        display.insert(id, shown.join(" · "));
    }
    (display, custom_ids)
}

// ─── Formatters / servers ───────────────────────────────────────────────────────

fn extension_label(key: &str) -> String {
    if key == "*" {
        return "Any file".into();
    }
    key.strip_prefix('.')
        .unwrap_or(key)
        .split(',')
        .map(|p| format!(".{p}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn formatter_option(key: &str, command: &[String]) -> String {
    format!("{} → {}", extension_label(key), command.join(" "))
}

fn servers_summary(overrides: &BTreeMap<String, Vec<String>>) -> String {
    let custom = overrides.values().filter(|c| !c.is_empty()).count();
    let disabled = overrides.values().filter(|c| c.is_empty()).count();
    match (custom, disabled) {
        (0, 0) => "default".into(),
        (c, 0) => format!("{c} custom"),
        (0, d) => format!("{d} disabled"),
        (c, d) => format!("{c} custom, {d} disabled"),
    }
}

// ─── Rows ───────────────────────────────────────────────────────────────────────

struct Spec {
    section: &'static str,
    key: String,
    label: String,
    value: String,
    kind: SettingKind,
    description: String,
}

fn spec(section: &'static str, key: &str, label: &str, value: String, kind: SettingKind) -> Spec {
    Spec {
        section,
        key: key.into(),
        label: label.into(),
        value,
        kind,
        description: String::new(),
    }
}

fn bool_spec(section: &'static str, view: &Config, key: &str, label: &str) -> Spec {
    let on = get(view, key).as_bool().unwrap_or(false);
    spec(section, key, label, on_off(on), SettingKind::Toggle)
}

fn specs(view: &Config, effective: &Config, ctx: &SettingsCtx) -> Vec<Spec> {
    use SettingKind::*;
    const AP: &str = "Appearance";
    const ED: &str = "Editor";
    const FI: &str = "Files";
    const GI: &str = "Git";
    const LS: &str = "Language servers";
    const EX: &str = "Extensions";
    let alt = alt_label();
    let sidebar = match view.sidebar_width {
        SidebarWidth::Auto => "auto".to_string(),
        SidebarWidth::Fixed(n) => n.to_string(),
    };
    let cursor = get_str(view, "cursorStyle");
    let formatters = view.formatters.len();

    let mut out = vec![
        spec(AP, "theme", "Theme", theme_label(&view.theme, ctx), Cycle),
        bool_spec(AP, view, "themeSync", "Follow OS appearance"),
        spec(AP, "themeLight", "Light theme", theme_label(&view.theme_light, ctx), Cycle),
        spec(AP, "themeDark", "Dark theme", theme_label(&view.theme_dark, ctx), Cycle),
        bool_spec(AP, view, "transparent", "Transparent background"),
        spec(AP, "iconTheme", "File icons", icon_label(&view.icon_theme, ctx), Cycle),
        bool_spec(AP, view, "iconThemeSync", "File icons follow OS appearance"),
        spec(AP, "iconThemeLight", "Light file icons", icon_label(&view.icon_theme_light, ctx), Cycle),
        spec(AP, "iconThemeDark", "Dark file icons", icon_label(&view.icon_theme_dark, ctx), Cycle),
        bool_spec(AP, view, "tabIcons", "File icons in tabs"),
        bool_spec(AP, view, "breadcrumbs", "Breadcrumbs under tabs"),
        bool_spec(AP, view, "tooltips", "Hotkey tooltips (hold Ctrl for all)"),
        bool_spec(AP, view, "terminalTitle", "Terminal title"),
        bool_spec(ED, view, "vim", "Vim mode"),
        // `effective.vim`: the note is about the caret on screen.
        spec(
            ED,
            "cursorStyle",
            "Cursor",
            if effective.vim {
                format!("{cursor} (vim overrides)")
            } else {
                cursor
            },
            Cycle,
        ),
        bool_spec(ED, view, "wrap", "Word wrap"),
        bool_spec(ED, view, "scrollPastEnd", "Scroll past end"),
        bool_spec(ED, view, "markdownPreview", "Open markdown rendered"),
        Spec {
            description: "Columns per tab, 1–16".into(),
            ..spec(ED, "tabSize", "Tab size", view.tab_size.to_string(), Number)
        },
        bool_spec(ED, view, "trimOnSave", "Trim trailing whitespace on save"),
        bool_spec(ED, view, "formatOnSave", "Format on save"),
        spec(
            ED,
            "formatters",
            "Formatters",
            if formatters == 0 {
                "none".into()
            } else {
                format!("{formatters} configured")
            },
            Pick,
        ),
        bool_spec(ED, view, "autoSaveOnBlur", "Auto-save on focus change and terminal blur"),
        bool_spec(FI, view, "showDotfiles", "Show dotfiles"),
        bool_spec(FI, view, "respectGitignore", "Hide git-ignored files"),
        bool_spec(FI, view, "showSizes", "Show file and folder sizes"),
        Spec {
            description: format!(
                "A column count, {SIDEBAR_MIN}–{SIDEBAR_MAX} · \"auto\" takes a share of the terminal"
            ),
            ..spec(FI, "sidebarWidth", "Sidebar width", sidebar, Number)
        },
        spec(FI, "sidebarPosition", "Sidebar position", get_str(view, "sidebarPosition"), Toggle),
        spec(GI, "diffView", "Diff layout", diff_view_label(&get_str(view, "diffView")).into(), Cycle),
        bool_spec(GI, view, "diffWrap", "Wrap long lines in diffs"),
        spec(
            GI,
            "gitPanelView",
            "Changed files",
            if get_str(view, "gitPanelView") == "tree" {
                "tree"
            } else {
                "flat list"
            }
            .into(),
            Toggle,
        ),
        spec(
            GI,
            "gitScanDepth",
            "Scan for repositories below the folder",
            depth_label(view.git_scan_depth),
            Cycle,
        ),
        bool_spec("Review", view, "reviewInline", "Inline review notes"),
        bool_spec(LS, view, "lsp", "LSP diagnostics"),
        bool_spec(LS, view, "lspInline", "Inline problem text"),
        bool_spec(LS, view, "lspCompletion", "Autocomplete"),
        bool_spec(LS, view, "lspAutoInstall", "Offer to install servers"),
        Spec {
            description: "A tsserver.js, a lib folder, or a typescript package · Empty: the project's own copy, else the one dq-tui installed".into(),
            ..spec(
                LS,
                "typescriptTsdk",
                "TypeScript",
                if view.typescript_tsdk.is_empty() {
                    "from the project".into()
                } else {
                    view.typescript_tsdk.clone()
                },
                Text,
            )
        },
        spec(LS, "lspServers", "Servers", servers_summary(&view.lsp_servers), Pick),
    ];

    let (display, custom) = keymap_display(&view.keybindings);
    for b in BINDABLE {
        let id = b.action.id();
        let shown = display
            .get(id)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "unbound".into());
        let description = if custom.contains(id) {
            let default = default_display(b.defaults);
            format!(
                "custom · default {}",
                if default.is_empty() { "unbound" } else { &default }
            )
        } else {
            format!("One chord, e.g. Ctrl+G or Ctrl+{alt}+K or F5")
        };
        out.push(Spec {
            description,
            ..spec("Keyboard", &format!("keybindings.{id}"), b.label, shown, Text)
        });
    }

    out.push(bool_spec(EX, view, "extensionUpdates", "Check the market at startup"));
    out.push(Spec {
        description:
            "An https folder holding index.json and <id>/extension.json · Empty: druk’s own".into(),
        ..spec(
            EX,
            "extensionRegistry",
            "Registry",
            if view.extension_registry == DEFAULT_EXTENSION_REGISTRY {
                "druk".into()
            } else {
                view.extension_registry.clone()
            },
            Text,
        )
    });
    out.push(bool_spec("Updates", view, "checkUpdates", "Check for a new dq-tui at startup"));
    out
}

fn is_overridden(key: &str, project: &PartialConfig) -> bool {
    if let Some(id) = key.strip_prefix("keybindings.") {
        return project
            .get("keybindings")
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(id));
    }
    project.contains_key(key)
}

/// Every row in druk's order with section heading rows (`section: true`, key `""`),
/// values from the scope's effective config (User: `user`; Project: `user` with
/// `project` applied key-by-key), `overridden` = key present in `project`.
pub(crate) fn rows(
    user: &Config,
    project: &PartialConfig,
    scope: ConfigScope,
    ctx: &SettingsCtx,
) -> Vec<SettingRow> {
    let effective = resolve(user, project);
    let view = match scope {
        ConfigScope::User => user,
        ConfigScope::Project => &effective,
    };
    let mut out = Vec::new();
    let mut section = "";
    for s in specs(view, &effective, ctx) {
        if s.section != section {
            section = s.section;
            out.push(SettingRow {
                key: String::new(),
                label: section.to_string(),
                value: String::new(),
                description: String::new(),
                kind: SettingKind::Text,
                overridden: false,
                section: true,
            });
        }
        out.push(SettingRow {
            overridden: is_overridden(&s.key, project),
            key: s.key,
            label: s.label,
            value: s.value,
            description: s.description,
            kind: s.kind,
            section: false,
        });
    }
    out
}

/// ←/→ (`dir` = -1/+1) on a Toggle/Cycle/Number row: the new JSON value for `key`
/// given the effective `current` config, or None when the key is not steppable.
pub(crate) fn step_value(key: &str, current: &Config, dir: i32, ctx: &SettingsCtx) -> Option<Value> {
    if BOOL_KEYS.contains(&key) {
        return Some(Value::Bool(!get(current, key).as_bool()?));
    }
    if is_theme_key(key) || is_icon_key(key) {
        let list = if is_theme_key(key) {
            theme_list(ctx)
        } else {
            icon_list(ctx)
        };
        let ids: Vec<String> = list.into_iter().map(|(id, _)| id).collect();
        return step(&ids, &get_str(current, key), dir).map(Value::String);
    }
    match key {
        "cursorStyle" => step(&CURSOR_STYLES, &get_str(current, key).as_str(), dir).map(|s| json!(s)),
        "tabSize" => step(&TAB_SIZES, &current.tab_size, dir).map(|n| json!(n)),
        "diffView" => step(&DIFF_VIEWS, &get_str(current, key).as_str(), dir).map(|s| json!(s)),
        "gitScanDepth" => step(&SCAN_DEPTHS, &current.git_scan_depth, dir).map(|n| json!(n)),
        "sidebarPosition" => {
            Some(json!(if get_str(current, key) == "left" { "right" } else { "left" }))
        }
        "gitPanelView" => {
            Some(json!(if get_str(current, key) == "tree" { "list" } else { "tree" }))
        }
        "sidebarWidth" => {
            let base = match current.sidebar_width {
                SidebarWidth::Auto => SIDEBAR_AUTO_MIN,
                SidebarWidth::Fixed(n) => n,
            };
            let next = (i32::from(base) + dir).clamp(i32::from(SIDEBAR_MIN), i32::from(SIDEBAR_MAX));
            Some(json!(next))
        }
        _ => None,
    }
}

/// Enter on a Pick/Cycle row: choices as `(json value, label, note)`, in druk's order.
pub(crate) fn pick_options(
    key: &str,
    current: &Config,
    ctx: &SettingsCtx,
) -> Vec<(Value, String, String)> {
    let opt = |v: Value, label: String| (v, label, String::new());
    if is_theme_key(key) || is_icon_key(key) {
        let list = if is_theme_key(key) {
            theme_list(ctx)
        } else {
            icon_list(ctx)
        };
        return list.into_iter().map(|(id, name)| opt(Value::String(id), name)).collect();
    }
    match key {
        "cursorStyle" => CURSOR_STYLES.iter().map(|s| opt(json!(s), (*s).into())).collect(),
        "tabSize" => TAB_SIZES.iter().map(|n| opt(json!(n), n.to_string())).collect(),
        "diffView" => DIFF_VIEWS.iter().map(|s| opt(json!(s), diff_view_label(s).into())).collect(),
        "gitScanDepth" => SCAN_DEPTHS.iter().map(|n| opt(json!(n), depth_label(*n))).collect(),
        "sidebarPosition" => vec![opt(json!("left"), "left".into()), opt(json!("right"), "right".into())],
        "gitPanelView" => vec![opt(json!("tree"), "tree".into()), opt(json!("list"), "flat list".into())],
        "formatters" => current
            .formatters
            .iter()
            .map(|(k, cmd)| {
                let mut next = current.formatters.clone();
                next.remove(k);
                (json!(next), formatter_option(k, cmd), "remove".into())
            })
            .collect(),
        "lspServers" => current
            .lsp_servers
            .iter()
            .map(|(id, cmd)| {
                let mut next = current.lsp_servers.clone();
                let disabled = cmd.is_empty();
                let label = if disabled {
                    next.remove(id);
                    format!("✗ {id} — disabled")
                } else {
                    next.insert(id.clone(), Vec::new());
                    format!("✓ {id} — {}", cmd.join(" "))
                };
                let note = if disabled { "enable" } else { "disable" };
                (json!(next), label, note.into())
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Enter on a Text/Number row: the field's initial text.
pub(crate) fn text_initial(key: &str, current: &Config) -> String {
    if let Some(id) = key.strip_prefix("keybindings.") {
        return keymap_display(&current.keybindings).0.remove(id).unwrap_or_default();
    }
    match key {
        "sidebarWidth" => match current.sidebar_width {
            SidebarWidth::Auto => "auto".into(),
            SidebarWidth::Fixed(n) => n.to_string(),
        },
        _ => match get(current, key) {
            Value::String(s) => s,
            Value::Bool(b) => on_off(b),
            Value::Null => String::new(),
            other => other.to_string(),
        },
    }
}

fn parse_int(input: &str, lo: u8, hi: u8, message: &str) -> Result<Value, String> {
    input
        .trim()
        .parse::<u8>()
        .ok()
        .filter(|n| (lo..=hi).contains(n))
        .map(|n| json!(n))
        .ok_or_else(|| message.to_string())
}

/// Parse what the user typed back into a JSON value for `key` (Err(message) as druk words it).
pub(crate) fn parse_text(key: &str, input: &str) -> Result<Value, String> {
    let trimmed = input.trim();
    if let Some(id) = key.strip_prefix("keybindings.") {
        if !BINDABLE.iter().any(|b| b.action.id() == id) {
            return Err(format!("No command \"{id}\" takes a shortcut"));
        }
        if is_unbound(trimmed) {
            return Ok(json!(""));
        }
        let alt = alt_label();
        let chord = parse_chord(trimmed)
            .ok_or_else(|| format!("\"{trimmed}\" is not a key chord — try Ctrl+{alt}+K"))?;
        if let Some(problem) = binding_problem(&chord) {
            return Err(problem);
        }
        return Ok(json!(format_chord(&chord, alt)));
    }
    match key {
        "sidebarWidth" => {
            let lower = trimmed.to_lowercase();
            if lower.is_empty() || lower == "auto" {
                return Ok(json!("auto"));
            }
            let width = lower
                .parse::<u16>()
                .ok()
                .filter(|w| (SIDEBAR_MIN..=SIDEBAR_MAX).contains(w))
                .ok_or_else(|| {
                    format!(
                        "Sidebar width is a number of columns ({SIDEBAR_MIN}–{SIDEBAR_MAX}), or \"auto\""
                    )
                })?;
            Ok(json!(width))
        }
        "tabSize" => parse_int(trimmed, 1, 16, "Tab size is a number from 1 to 16"),
        "gitScanDepth" => parse_int(trimmed, 0, 5, "Scan depth is a number from 0 to 5"),
        "typescriptTsdk" => Ok(json!(trimmed)),
        "extensionRegistry" => {
            let url = if trimmed.is_empty() {
                DEFAULT_EXTENSION_REGISTRY
            } else {
                trimmed
            };
            if !url.starts_with("https://") {
                return Err("A registry must be an https URL".into());
            }
            Ok(json!(url))
        }
        _ => Err(format!("{key} is not editable as text")),
    }
}

fn set_top(config: &mut Config, key: &str, value: &Value) -> bool {
    let valid = match key {
        "tabSize" => value.as_u64().is_some_and(|n| (1..=16).contains(&n)),
        "gitScanDepth" => value.as_u64().is_some_and(|n| n <= 5),
        "extensionRegistry" => value.as_str().is_some_and(|s| s.starts_with("https://")),
        k if is_theme_key(k) || is_icon_key(k) => value.as_str().is_some_and(|s| !s.is_empty()),
        _ => true,
    };
    let mut map = to_map(config);
    if !valid || !map.contains_key(key) {
        return false;
    }
    map.insert(key.to_string(), value.clone());
    match serde_json::from_value::<Config>(Value::Object(map)) {
        Ok(next) => {
            *config = next;
            true
        }
        Err(_) => false,
    }
}

/// Nudge the sidebar width by `delta` columns, clamped to `SIDEBAR_MIN..=SIDEBAR_MAX`.
pub(crate) fn sidebar_nudge(current: u16, delta: i32) -> Value {
    let next = (i32::from(current) + delta).clamp(i32::from(SIDEBAR_MIN), i32::from(SIDEBAR_MAX));
    json!(next)
}

/// Apply one key's JSON value to a Config (for live preview); unknown key or invalid value → false.
pub(crate) fn apply_value(config: &mut Config, key: &str, value: &Value) -> bool {
    if let Some(id) = key.strip_prefix("keybindings.") {
        if !BINDABLE.iter().any(|b| b.action.id() == id) {
            return false;
        }
        return match value {
            Value::Null => {
                config.keybindings.remove(id);
                true
            }
            Value::String(s) => {
                config.keybindings.insert(id.to_string(), s.clone());
                true
            }
            _ => false,
        };
    }
    set_top(config, key, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CursorStyle, DiffViewMode};

    fn themes() -> Vec<(String, String)> {
        vec![
            ("dark".into(), "Dark".into()),
            ("light".into(), "Light".into()),
            ("nord".into(), "Nord".into()),
        ]
    }
    fn icons() -> Vec<(String, String)> {
        vec![
            ("none".into(), "None".into()),
            ("unicode".into(), "Unicode".into()),
            ("nerd".into(), "Nerd Font".into()),
        ]
    }
    macro_rules! ctx {
        ($t:ident, $i:ident) => {
            SettingsCtx {
                themes: &$t,
                icon_themes: &$i,
            }
        };
    }

    fn row<'a>(rows: &'a [SettingRow], key: &str) -> &'a SettingRow {
        rows.iter()
            .find(|r| r.key == key)
            .unwrap_or_else(|| panic!("no row {key}"))
    }

    #[test]
    fn rows_order_sections_and_defaults() {
        let (t, i) = (themes(), icons());
        let rs = rows(
            &Config::default(),
            &PartialConfig::new(),
            ConfigScope::User,
            &ctx!(t, i),
        );
        let sections: Vec<&str> = rs
            .iter()
            .filter(|r| r.section)
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(
            sections,
            [
                "Appearance",
                "Editor",
                "Files",
                "Git",
                "Review",
                "Language servers",
                "Keyboard",
                "Extensions",
                "Updates",
            ]
        );
        assert!(rs[0].section && rs[0].key.is_empty());
        assert_eq!(rs[1].key, "theme");
        assert_eq!(rs.last().map(|r| r.key.as_str()), Some("checkUpdates"));
        assert_eq!(row(&rs, "theme").value, "Dark");
        assert_eq!(row(&rs, "themeSync").value, "on");
        assert_eq!(row(&rs, "transparent").value, "off");
        assert_eq!(row(&rs, "iconTheme").value, "Auto");
        assert_eq!(row(&rs, "cursorStyle").value, "line");
        assert_eq!(row(&rs, "tabSize").value, "2");
        assert_eq!(row(&rs, "formatters").value, "none");
        assert_eq!(row(&rs, "sidebarWidth").value, "auto");
        assert_eq!(row(&rs, "sidebarPosition").value, "left");
        assert_eq!(row(&rs, "diffView").value, "auto");
        assert_eq!(row(&rs, "gitPanelView").value, "tree");
        assert_eq!(row(&rs, "gitScanDepth").value, "3 levels");
        assert_eq!(row(&rs, "typescriptTsdk").value, "from the project");
        assert_eq!(row(&rs, "lspServers").value, "default");
        assert_eq!(row(&rs, "extensionRegistry").value, "druk");
        assert_eq!(row(&rs, "keybindings.save").value, "Ctrl+S");
        assert_eq!(row(&rs, "keybindings.save").kind, SettingKind::Text);
        assert_eq!(row(&rs, "theme").kind, SettingKind::Cycle);
        assert_eq!(row(&rs, "wrap").kind, SettingKind::Toggle);
        assert_eq!(row(&rs, "tabSize").kind, SettingKind::Number);
        assert_eq!(row(&rs, "sidebarWidth").kind, SettingKind::Number);
        assert_eq!(row(&rs, "formatters").kind, SettingKind::Pick);
        assert!(rs.iter().all(|r| !r.overridden));
        assert_eq!(
            rs.iter().filter(|r| r.key.starts_with("keybindings.")).count(),
            BINDABLE.len()
        );
    }

    #[test]
    fn rows_display_values() {
        let (t, i) = (themes(), icons());
        let mut c = Config {
            theme: "nord".into(),
            icon_theme: "nerd".into(),
            icon_theme_light: "mystery".into(),
            vim: true,
            cursor_style: CursorStyle::Line,
            tab_size: 4,
            sidebar_width: SidebarWidth::Fixed(42),
            diff_view: DiffViewMode::Split,
            git_scan_depth: 0,
            typescript_tsdk: "node_modules/typescript/lib".into(),
            extension_registry: "https://example.com/x/".into(),
            ..Config::default()
        };
        c.formatters
            .insert("ts,tsx".into(), vec!["prettier".into(), "--write".into()]);
        c.lsp_servers.insert("typescript".into(), vec![]);
        c.lsp_servers
            .insert("rust-analyzer".into(), vec!["ra".into()]);
        let rs = rows(&c, &PartialConfig::new(), ConfigScope::User, &ctx!(t, i));
        assert_eq!(row(&rs, "theme").value, "Nord");
        assert_eq!(row(&rs, "iconTheme").value, "Nerd Font");
        assert_eq!(row(&rs, "iconThemeLight").value, "mystery");
        assert_eq!(row(&rs, "cursorStyle").value, "line (vim overrides)");
        assert_eq!(row(&rs, "tabSize").value, "4");
        assert_eq!(row(&rs, "sidebarWidth").value, "42");
        assert_eq!(row(&rs, "diffView").value, "side-by-side");
        assert_eq!(row(&rs, "gitScanDepth").value, "off");
        assert_eq!(row(&rs, "formatters").value, "1 configured");
        assert_eq!(row(&rs, "typescriptTsdk").value, "node_modules/typescript/lib");
        assert_eq!(row(&rs, "extensionRegistry").value, "https://example.com/x/");
        assert_eq!(row(&rs, "lspServers").value, "1 custom, 1 disabled");
        c.git_scan_depth = 1;
        let rs = rows(&c, &PartialConfig::new(), ConfigScope::User, &ctx!(t, i));
        assert_eq!(row(&rs, "gitScanDepth").value, "1 level");
    }

    #[test]
    fn scope_views_and_overrides() {
        let (t, i) = (themes(), icons());
        let mut project = PartialConfig::new();
        project.insert("tabSize".into(), json!(8));
        project.insert("vim".into(), json!(true));
        project.insert("keybindings".into(), json!({"save": "Ctrl+Alt+S"}));
        let user = Config::default();
        let us = rows(&user, &project, ConfigScope::User, &ctx!(t, i));
        assert_eq!(row(&us, "tabSize").value, "2");
        assert!(row(&us, "tabSize").overridden);
        assert!(!row(&us, "wrap").overridden);
        assert!(row(&us, "keybindings.save").overridden);
        assert!(!row(&us, "keybindings.quit").overridden);
        // The caret note follows the effective config even in user scope.
        assert_eq!(row(&us, "cursorStyle").value, "line (vim overrides)");
        let ps = rows(&user, &project, ConfigScope::Project, &ctx!(t, i));
        assert_eq!(row(&ps, "tabSize").value, "8");
        assert_eq!(row(&ps, "vim").value, "on");
        let alt = alt_label();
        assert_eq!(row(&ps, "keybindings.save").value, format!("Ctrl+{alt}+S"));
        assert!(row(&ps, "keybindings.save")
            .description
            .starts_with("custom · default Ctrl+S"));
    }

    #[test]
    fn keybinding_conflicts_and_unbound() {
        let (t, i) = (themes(), icons());
        let mut c = Config::default();
        // Goto takes Ctrl+S from Save; Quit is unbound; Open's value is garbage (defaults stay).
        c.keybindings.insert("goto".into(), "ctrl+s".into());
        c.keybindings.insert("quit".into(), "none".into());
        c.keybindings.insert("open".into(), "Ctrl+Shift".into());
        let rs = rows(&c, &PartialConfig::new(), ConfigScope::User, &ctx!(t, i));
        assert_eq!(row(&rs, "keybindings.goto").value, "Ctrl+S");
        assert_eq!(row(&rs, "keybindings.save").value, "unbound");
        assert_eq!(row(&rs, "keybindings.quit").value, "unbound");
        assert_eq!(row(&rs, "keybindings.open").value, "Ctrl+P · Ctrl+O");
        assert_eq!(row(&rs, "keybindings.file.saveAll").value, "unbound");
    }

    #[test]
    fn stepping() {
        let (t, i) = (themes(), icons());
        let cx = ctx!(t, i);
        let c = Config::default();
        assert_eq!(step_value("wrap", &c, 1, &cx), Some(json!(false)));
        assert_eq!(step_value("wrap", &c, -1, &cx), Some(json!(false)));
        assert_eq!(step_value("theme", &c, 1, &cx), Some(json!("light")));
        assert_eq!(step_value("theme", &c, -1, &cx), Some(json!("nord")));
        assert_eq!(step_value("iconTheme", &c, -1, &cx), Some(json!("nerd")));
        assert_eq!(step_value("cursorStyle", &c, -1, &cx), Some(json!("block")));
        assert_eq!(step_value("tabSize", &c, 1, &cx), Some(json!(4)));
        assert_eq!(step_value("tabSize", &c, -1, &cx), Some(json!(8)));
        // An off-list size steps like druk's indexOf -1.
        let odd = Config {
            tab_size: 3,
            ..Config::default()
        };
        assert_eq!(step_value("tabSize", &odd, 1, &cx), Some(json!(2)));
        assert_eq!(step_value("tabSize", &odd, -1, &cx), Some(json!(4)));
        assert_eq!(step_value("diffView", &c, 1, &cx), Some(json!("inline")));
        assert_eq!(step_value("gitScanDepth", &c, 1, &cx), Some(json!(4)));
        let deep = Config {
            git_scan_depth: 5,
            ..Config::default()
        };
        assert_eq!(step_value("gitScanDepth", &deep, 1, &cx), Some(json!(0)));
        assert_eq!(step_value("sidebarPosition", &c, 1, &cx), Some(json!("right")));
        assert_eq!(step_value("gitPanelView", &c, -1, &cx), Some(json!("list")));
        assert_eq!(step_value("sidebarWidth", &c, 1, &cx), Some(json!(31)));
        assert_eq!(step_value("sidebarWidth", &c, -1, &cx), Some(json!(29)));
        let pinned = Config {
            sidebar_width: SidebarWidth::Fixed(80),
            ..Config::default()
        };
        assert_eq!(step_value("sidebarWidth", &pinned, 1, &cx), Some(json!(80)));
        assert_eq!(step_value("sidebarWidth", &pinned, -1, &cx), Some(json!(79)));
        assert_eq!(step_value("formatters", &c, 1, &cx), None);
        assert_eq!(step_value("keybindings.save", &c, 1, &cx), None);
        assert_eq!(step_value("bogus", &c, 1, &cx), None);
    }

    #[test]
    fn picker_options_and_apply_invariant() {
        let (t, i) = (themes(), icons());
        let cx = ctx!(t, i);
        let mut c = Config::default();
        let th = pick_options("themeDark", &c, &cx);
        assert_eq!(
            th.iter().map(|o| o.1.as_str()).collect::<Vec<_>>(),
            ["Dark", "Light", "Nord"]
        );
        assert_eq!(th[2].0, json!("nord"));
        let ic = pick_options("iconTheme", &c, &cx);
        assert_eq!(ic[0], (json!("auto"), "Auto".to_string(), String::new()));
        assert_eq!(ic[1], (json!("none"), "None".to_string(), String::new()));
        assert_eq!(
            pick_options("tabSize", &c, &cx)
                .iter()
                .map(|o| o.0.clone())
                .collect::<Vec<_>>(),
            [json!(2), json!(4), json!(8)]
        );
        assert_eq!(pick_options("diffView", &c, &cx)[1].1, "side-by-side");
        assert_eq!(pick_options("gitScanDepth", &c, &cx)[0].1, "off");
        assert_eq!(pick_options("gitScanDepth", &c, &cx)[2].1, "2 levels");
        assert!(pick_options("wrap", &c, &cx).is_empty());

        c.formatters
            .insert(".TS,tsx".into(), vec!["prettier".into(), "--write".into()]);
        let f = pick_options("formatters", &c, &cx);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].1, ".TS .tsx → prettier --write");
        assert_eq!(f[0].2, "remove");
        assert_eq!(f[0].0, json!({}));

        c.lsp_servers.insert("typescript".into(), vec![]);
        c.lsp_servers
            .insert("rust-analyzer".into(), vec!["rust-analyzer".into()]);
        let sv = pick_options("lspServers", &c, &cx);
        assert_eq!(sv[0].1, "✓ rust-analyzer — rust-analyzer");
        assert_eq!(sv[1].1, "✗ typescript — disabled");
        assert_eq!(sv[0].0, json!({"rust-analyzer": [], "typescript": []}));
        assert_eq!(sv[1].0, json!({"rust-analyzer": ["rust-analyzer"]}));

        // Every returned pick option must apply cleanly via apply_value.
        for key in [
            "theme",
            "iconTheme",
            "cursorStyle",
            "tabSize",
            "diffView",
            "gitScanDepth",
            "formatters",
            "lspServers",
        ] {
            for (val, _, _) in pick_options(key, &c, &cx) {
                let mut copy = c.clone();
                assert!(apply_value(&mut copy, key, &val), "failed for {key}={val}");
            }
        }
    }

    #[test]
    fn text_fields() {
        let mut c = Config::default();
        assert_eq!(text_initial("sidebarWidth", &c), "auto");
        c.sidebar_width = SidebarWidth::Fixed(33);
        assert_eq!(text_initial("sidebarWidth", &c), "33");
        assert_eq!(text_initial("extensionRegistry", &c), DEFAULT_EXTENSION_REGISTRY);
        assert_eq!(text_initial("typescriptTsdk", &c), "");
        assert_eq!(text_initial("tabSize", &c), "2");
        assert_eq!(text_initial("keybindings.save", &c), "Ctrl+S");
        assert_eq!(
            text_initial("keybindings.palette", &c),
            format!("F1 · Ctrl+{}+P", alt_label())
        );
        c.keybindings.insert("save".into(), "".into());
        assert_eq!(text_initial("keybindings.save", &c), "");
    }

    #[test]
    fn parsing() {
        assert_eq!(parse_text("tabSize", " 4 "), Ok(json!(4)));
        assert!(parse_text("tabSize", "0").is_err());
        assert!(parse_text("tabSize", "17").is_err());
        assert!(parse_text("tabSize", "x").is_err());
        assert_eq!(parse_text("sidebarWidth", ""), Ok(json!("auto")));
        assert_eq!(parse_text("sidebarWidth", " AUTO "), Ok(json!("auto")));
        assert_eq!(parse_text("sidebarWidth", "40"), Ok(json!(40)));
        assert!(parse_text("sidebarWidth", "10").is_err());
        assert!(parse_text("sidebarWidth", "200").is_err());
        assert!(parse_text("sidebarWidth", "wide").is_err());
        assert_eq!(
            parse_text("extensionRegistry", "  "),
            Ok(json!(DEFAULT_EXTENSION_REGISTRY))
        );
        assert_eq!(
            parse_text("extensionRegistry", "http://x/"),
            Err("A registry must be an https URL".into())
        );
        assert_eq!(
            parse_text("extensionRegistry", "https://x/"),
            Ok(json!("https://x/"))
        );
        assert_eq!(parse_text("typescriptTsdk", " lib "), Ok(json!("lib")));
        assert_eq!(parse_text("gitScanDepth", "5"), Ok(json!(5)));
        assert!(parse_text("gitScanDepth", "6").is_err());
        assert!(parse_text("wrap", "on").is_err());
    }

    #[test]
    fn parsing_keybindings() {
        let alt = alt_label();
        assert_eq!(parse_text("keybindings.save", ""), Ok(json!("")));
        assert_eq!(parse_text("keybindings.save", "None"), Ok(json!("")));
        assert_eq!(parse_text("keybindings.save", "-"), Ok(json!("")));
        assert_eq!(
            parse_text("keybindings.save", "ctrl+alt+k"),
            Ok(json!(format!("Ctrl+{alt}+K")))
        );
        assert_eq!(
            parse_text("keybindings.save", "control + shift + pgup"),
            Ok(json!(format!("Ctrl+{alt}+PgUp")))
        );
        assert_eq!(parse_text("keybindings.save", "f5"), Ok(json!("F5")));
        assert_eq!(parse_text("keybindings.save", "Ctrl+←"), Ok(json!("Ctrl+←")));
        assert_eq!(
            parse_text("keybindings.save", "k"),
            Err("A shortcut needs Ctrl or a function key".into())
        );
        assert_eq!(
            parse_text("keybindings.save", "Ctrl+I"),
            Err("Ctrl+I is the Tab byte".into())
        );
        assert_eq!(
            parse_text("keybindings.save", "Ctrl+Alt+I"),
            Ok(json!(format!("Ctrl+{alt}+I")))
        );
        assert_eq!(
            parse_text("keybindings.save", "Ctrl+Shift"),
            Err(format!("\"Ctrl+Shift\" is not a key chord — try Ctrl+{alt}+K"))
        );
        assert!(parse_text("keybindings.save", "F13").is_err());
        assert!(parse_text("keybindings.save", "Hyper+K").is_err());
        assert!(parse_text("keybindings.nope", "Ctrl+K").is_err());
    }

    #[test]
    fn applying() {
        let mut c = Config::default();
        assert!(apply_value(&mut c, "tabSize", &json!(4)));
        assert_eq!(c.tab_size, 4);
        assert!(!apply_value(&mut c, "tabSize", &json!(0)));
        assert!(!apply_value(&mut c, "tabSize", &json!("4")));
        assert_eq!(c.tab_size, 4);
        assert!(apply_value(&mut c, "sidebarWidth", &json!(40)));
        assert_eq!(c.sidebar_width, SidebarWidth::Fixed(40));
        assert!(apply_value(&mut c, "sidebarWidth", &json!("auto")));
        assert_eq!(c.sidebar_width, SidebarWidth::Auto);
        assert!(!apply_value(&mut c, "sidebarWidth", &json!(5)));
        assert!(apply_value(&mut c, "cursorStyle", &json!("underline")));
        assert_eq!(c.cursor_style, CursorStyle::Underline);
        assert!(!apply_value(&mut c, "cursorStyle", &json!("bar")));
        assert!(apply_value(&mut c, "wrap", &json!(false)));
        assert!(!c.wrap);
        assert!(apply_value(&mut c, "theme", &json!("nord")));
        assert!(!apply_value(&mut c, "theme", &json!("")));
        assert!(!apply_value(&mut c, "extensionRegistry", &json!("ftp://x")));
        assert!(!apply_value(&mut c, "nonsense", &json!(1)));

        assert!(apply_value(&mut c, "keybindings.save", &json!("Ctrl+Alt+S")));
        assert_eq!(
            c.keybindings.get("save").map(String::as_str),
            Some("Ctrl+Alt+S")
        );
        assert!(apply_value(&mut c, "keybindings.save", &json!("")));
        assert_eq!(c.keybindings.get("save").map(String::as_str), Some(""));
        assert!(apply_value(&mut c, "keybindings.save", &Value::Null));
        assert!(c.keybindings.is_empty());
        assert!(!apply_value(&mut c, "keybindings.nope", &json!("")));

        assert!(apply_value(&mut c, "formatters", &json!({"rs": ["rustfmt"]})));
        assert_eq!(c.formatters.keys().collect::<Vec<_>>(), ["rs"]);
        assert!(apply_value(&mut c, "lspServers", &json!({"rust-analyzer": []})));
        assert_eq!(c.lsp_servers.get("rust-analyzer"), Some(&vec![]));
    }

    #[test]
    fn resolve_and_round_trips() {
        let mut project = PartialConfig::new();
        project.insert("tabSize".into(), json!(8));
        project.insert("formatters".into(), json!({"go": ["gofmt"]}));
        project.insert("bogus".into(), json!(1));
        let mut user = Config::default();
        user.formatters.insert("rs".into(), vec!["rustfmt".into()]);
        let eff = resolve(&user, &project);
        assert_eq!(eff.tab_size, 8);
        assert_eq!(eff.formatters.keys().collect::<Vec<_>>(), ["go"]);

        // What text_initial shows parses back to the same value.
        let c = Config {
            sidebar_width: SidebarWidth::Fixed(50),
            ..Config::default()
        };
        for key in ["sidebarWidth", "tabSize", "extensionRegistry", "keybindings.save"] {
            let v = parse_text(key, &text_initial(key, &c)).expect(key);
            let mut d = c.clone();
            assert!(apply_value(&mut d, key, &v), "{key}");
            if key != "keybindings.save" {
                assert_eq!(d, c, "{key}");
            }
        }
    }

    #[test]
    fn icon_list_prepends_none_when_missing() {
        let t = themes();
        let i = vec![("unicode".into(), "Unicode".into())];
        let cx = ctx!(t, i);
        let cfg = Config { icon_theme: "none".into(), ..Config::default() };
        let rs = rows(&cfg, &PartialConfig::new(), ConfigScope::User, &cx);
        assert_eq!(row(&rs, "iconTheme").value, "none");
        let opts = pick_options("iconTheme", &cfg, &cx);
        assert_eq!(opts[0], (json!("auto"), "Auto".into(), String::new()));
        assert_eq!(opts[1], (json!("none"), "none".into(), String::new()));
        assert_eq!(opts[2], (json!("unicode"), "Unicode".into(), String::new()));
    }

    #[test]
    fn chord_helpers() {
        assert!(is_function_key("f12") && is_function_key("f1"));
        assert!(!is_function_key("f0") && !is_function_key("f13") && !is_function_key("f01"));
        assert_eq!(chord_id(&parse_chord("Ctrl+Shift+P").expect("chord")), "ca:p");
        assert_eq!(parse_chord("Ctrl+Esc").map(|c| c.key), Some("escape".into()));
        assert!(parse_chord("").is_none());
        assert!(parse_chord("Ctrl+Hyper+K").is_none());
    }
}
