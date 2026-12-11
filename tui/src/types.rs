//! Shared contract types for druk-rs.
//!
//! **Frozen interface.** Every builder (`core`, `editor`, `ui`, `app`) compiles against
//! this file; none of them edits it. If a builder needs a new shared type, it asks the
//! coordinator, who changes this file once for everyone.
//!
//! Conventions that hold everywhere:
//! - **Columns are char indices** (Unicode scalar values) within a line — cursor columns,
//!   highlight spans, search matches, word-diff spans, selections. Display cells are
//!   computed only in `ui` (via `unicode-width`, tabs expanded to `tab_size`).
//!   Ranges are half-open `[start, end)`.
//! - **Lines are 0-indexed** internally; only the CLI (`file:42:7`) and the status bar
//!   (`Ln 42, Col 7`) are 1-indexed.
//! - **Buffer text is LF-only and never BOM-prefixed**; the file's own spelling travels in
//!   [`TextEncoding`].
//! - Persisted structs use `#[serde(rename_all = "camelCase")]` and are byte-compatible
//!   with the original druk's JSON files.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Rect;
use ratatui::style::Color;
use serde::{Deserialize, Serialize};

/// Version printed by `druk -v` and the welcome screen.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// ═══════════════════════════════════════════════════════════════════════════
// CLI
// ═══════════════════════════════════════════════════════════════════════════

/// What `druk <args>` asked for. Produced by `core::cli::parse_args`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// `-h` / `--help`: print `core::cli::HELP` to stdout, exit 0.
    Help,
    /// `-v` / `--version`: print `"{VERSION}\n"` to stdout, exit 0.
    Version,
    /// `druk update`: print upgrade instructions, exit 0.
    Update,
    /// `druk [path]` or `druk diffs [path]`.
    Open { target: Target, mode: EntryMode },
}

/// Where to open. `rootDir` is always a real directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub root_dir: PathBuf,
    /// Set for `druk file.ts` / `druk file.ts:42:7`.
    pub open_file: Option<PathBuf>,
    /// 0-indexed (CLI `:42` → `41`).
    pub line: Option<usize>,
    /// 0-indexed (CLI `:7` → `6`).
    pub col: Option<usize>,
}

/// The entry state. Single-file and diffs modes never write `sessions.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryMode {
    /// Folder: restore the session (tabs, active file, expanded dirs, sidebar).
    Folder,
    /// One tab, sidebar hidden, session untouched.
    SingleFile,
    /// `druk diffs`: no tabs, sidebar hidden, the "Uncommitted changes" page open.
    Diffs,
}

/// `druk: no such file or directory: <arg>` on stderr, exit 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    NoSuchPath(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::NoSuchPath(arg) => write!(f, "dq-tui: no such file or directory: {arg}"),
        }
    }
}

impl std::error::Error for CliError {}

// ═══════════════════════════════════════════════════════════════════════════
// Config (~/.config/druk/config.json + <project>/.druk/settings.json)
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConfigScope {
    #[default]
    User,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyle {
    #[default]
    Block,
    Line,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SidebarPosition {
    #[default]
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiffViewMode {
    Inline,
    Split,
    /// Split when the editor slot is wide enough (≥ 120 cols), inline otherwise.
    #[default]
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GitPanelView {
    #[default]
    Tree,
    List,
}

/// `"auto"` (a quarter of the terminal, clamped 30..=60) or a pinned 15..=80 columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SidebarWidth {
    #[default]
    Auto,
    Fixed(u16),
}

pub const SIDEBAR_MIN: u16 = 15;
pub const SIDEBAR_MAX: u16 = 80;
pub const SIDEBAR_AUTO_SHARE: f32 = 0.25;
pub const SIDEBAR_AUTO_MIN: u16 = 30;
pub const SIDEBAR_AUTO_MAX: u16 = 60;

impl Serialize for SidebarWidth {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            SidebarWidth::Auto => s.serialize_str("auto"),
            SidebarWidth::Fixed(n) => s.serialize_u16(*n),
        }
    }
}

impl<'de> Deserialize<'de> for SidebarWidth {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::String(s) if s == "auto" => Ok(SidebarWidth::Auto),
            serde_json::Value::Number(n) => n
                .as_f64()
                .filter(|f| (SIDEBAR_MIN as f64..=SIDEBAR_MAX as f64).contains(f))
                .map(|f| SidebarWidth::Fixed(f.floor() as u16))
                .ok_or_else(|| serde::de::Error::custom("sidebarWidth out of range")),
            _ => Err(serde::de::Error::custom("sidebarWidth must be \"auto\" or a number")),
        }
    }
}

pub const DEFAULT_EXTENSION_REGISTRY: &str =
    "https://raw.githubusercontent.com/letstri/druk/main/extensions/";
pub const DEFAULT_GIT_SCAN_DEPTH: u8 = 3;

/// Where a server entry was discovered from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerSource {
    Local,
    Herdr,
    SshConfig,
    Config,
}

/// Live connection state of a server in the sidebar / status bar.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ServerStatus {
    #[default]
    Local,
    Idle,
    Connecting,
    Connected,
    Error(String),
}

/// Optional user override/extra server in `config.json` (`"servers": [...]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerConfigEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

/// A Proxmox LXC container hosted on a server (e.g. `pv1`, `legion`), browsable directly
/// through its host-side rootfs `mountpoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEntry {
    pub id: u32,
    pub name: String,
    pub status: String,
    pub mountpoint: Option<String>,
}

impl ContainerEntry {
    pub fn running(&self) -> bool {
        self.status == "running"
    }
}

/// A discovered server (local, `herdr-core machine ls`, `~/.ssh/config`, or `config.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEntry {
    pub id: String,
    pub label: String,
    /// SSH host/target (`None` for the local machine).
    pub host: Option<String>,
    /// Starting directory on this server (e.g. `"~"` or an absolute path).
    pub root: String,
    pub source: ServerSource,
    pub status: ServerStatus,
    /// Compact disk summary when known (e.g. `"1.82/4.00 TB · 46%"`).
    pub disk_summary: Option<String>,
    pub dq_available: bool,
    /// Discovered Proxmox LXC containers hosted on this server.
    pub containers: Vec<ContainerEntry>,
    /// Whether this server's nested container list is expanded in the FLEET sidebar.
    pub containers_expanded: bool,
}

/// Projected server row for the `Servers` (FLEET) sidebar panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRow {
    pub id: String,
    pub label: String,
    pub host: Option<String>,
    pub root: String,
    pub source: ServerSource,
    pub status: ServerStatus,
    pub disk_summary: Option<String>,
    pub dq_available: bool,
    pub active: bool,
    pub containers: Vec<ContainerEntry>,
    pub containers_expanded: bool,
}

/// Flattened row inside the `Servers` (FLEET) sidebar panel (`file-explorer` style):
/// primary fleet hosts, their nested LXC containers, and a collapsible `SSH CONFIG` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerPanelItem {
    Section {
        label: String,
        count: usize,
        collapsed: bool,
    },
    Host(ServerRow),
    Container {
        server_id: String,
        host: Option<String>,
        container: ContainerEntry,
        active: bool,
    },
}

/// File tree ordering: alphabetical (dirs first) or largest-first by `size_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TreeSort {
    #[default]
    Name,
    SizeDesc,
}

/// Every setting, fully resolved. Field names serialize to the original camelCase keys.
///
/// Loading is **lenient per key** (`core::config::parse_partial`): an unknown key is
/// ignored and a malformed value falls back to the default, so a hand-edited file can
/// never break startup. Do not `serde_json::from_str::<Config>` user files directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub theme: String,
    pub theme_sync: bool,
    pub theme_light: String,
    pub theme_dark: String,
    pub transparent: bool,
    pub icon_theme: String,
    pub icon_theme_sync: bool,
    pub icon_theme_light: String,
    pub icon_theme_dark: String,
    pub tab_icons: bool,
    pub breadcrumbs: bool,
    pub tooltips: bool,
    pub terminal_title: bool,
    pub vim: bool,
    pub cursor_style: CursorStyle,
    pub wrap: bool,
    pub scroll_past_end: bool,
    pub markdown_preview: bool,
    /// 1..=16
    pub tab_size: u8,
    pub sidebar_width: SidebarWidth,
    pub sidebar_position: SidebarPosition,
    pub check_updates: bool,
    pub skip_update: String,
    pub trim_on_save: bool,
    pub format_on_save: bool,
    /// extension (".ts") or language id → argv; `{}` in argv is the file path.
    pub formatters: BTreeMap<String, Vec<String>>,
    pub auto_save_on_blur: bool,
    pub diff_view: DiffViewMode,
    pub diff_wrap: bool,
    pub git_panel_view: GitPanelView,
    /// 0..=5
    pub git_scan_depth: u8,
    pub show_dotfiles: bool,
    pub respect_gitignore: bool,
    pub review_inline: bool,
    pub lsp: bool,
    pub lsp_inline: bool,
    pub lsp_completion: bool,
    pub lsp_auto_install: bool,
    pub typescript_tsdk: String,
    pub lsp_servers: BTreeMap<String, Vec<String>>,
    /// command id (see [`Action::id`]) → chord ("Ctrl+Alt+K"); "", "none", "off",
    /// "unbound" or "-" unbinds.
    pub keybindings: BTreeMap<String, String>,
    pub disabled_extensions: Vec<String>,
    pub extension_updates: bool,
    /// Must start with `https://`.
    pub extension_registry: String,
    /// Optional explicit server entries / overrides (`config.json`).
    #[serde(default)]
    pub servers: Vec<ServerConfigEntry>,
    /// Show `dq` directory/file sizes right-aligned in the file tree.
    #[serde(default)]
    pub show_sizes: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            theme: "dark".into(),
            theme_sync: true,
            theme_light: "light".into(),
            theme_dark: "dark".into(),
            transparent: false,
            icon_theme: AUTO_ICONS.into(),
            icon_theme_sync: false,
            icon_theme_light: "none".into(),
            icon_theme_dark: "none".into(),
            tab_icons: false,
            breadcrumbs: true,
            tooltips: true,
            terminal_title: true,
            vim: false,
            cursor_style: CursorStyle::Line,
            wrap: true,
            scroll_past_end: true,
            markdown_preview: false,
            tab_size: 2,
            sidebar_width: SidebarWidth::Auto,
            sidebar_position: SidebarPosition::Left,
            check_updates: true,
            skip_update: String::new(),
            trim_on_save: false,
            format_on_save: false,
            formatters: BTreeMap::new(),
            auto_save_on_blur: true,
            diff_view: DiffViewMode::Auto,
            diff_wrap: false,
            git_panel_view: GitPanelView::Tree,
            git_scan_depth: DEFAULT_GIT_SCAN_DEPTH,
            show_dotfiles: false,
            respect_gitignore: false,
            review_inline: true,
            lsp: true,
            lsp_inline: true,
            lsp_completion: true,
            lsp_auto_install: true,
            typescript_tsdk: String::new(),
            lsp_servers: BTreeMap::new(),
            keybindings: BTreeMap::new(),
            disabled_extensions: Vec::new(),
            extension_updates: true,
            extension_registry: DEFAULT_EXTENSION_REGISTRY.into(),
            servers: Vec::new(),
            show_sizes: false,
        }
    }
}

/// A validated config layer: only keys that passed their validator, as JSON values,
/// keyed by the camelCase name. The project layer (`.druk/settings.json`) is one of
/// these; `core::config::resolve` applies it over the user [`Config`] key by key
/// (object-valued keys such as `formatters` replace whole).
pub type PartialConfig = serde_json::Map<String, serde_json::Value>;

// ═══════════════════════════════════════════════════════════════════════════
// Sessions (~/.config/druk/sessions.json)
// ═══════════════════════════════════════════════════════════════════════════

pub const MAX_SESSION_PROJECTS: usize = 50;

/// Per-project layout. Paths are absolute, in the form the user opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Session {
    pub tabs: Vec<String>,
    pub active_path: Option<String>,
    pub expanded: Vec<String>,
    pub sidebar: bool,
}

impl Default for Session {
    fn default() -> Self {
        Session { tabs: Vec::new(), active_path: None, expanded: Vec::new(), sidebar: true }
    }
}

/// One entry of `sessions.json`: the session plus when it was last written (ms epoch).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    #[serde(flatten)]
    pub session: Session,
    #[serde(default)]
    pub touched_at: u64,
}

/// The whole file: rootDir → entry, trimmed to the [`MAX_SESSION_PROJECTS`] most recent.
pub type SessionFile = BTreeMap<String, SessionEntry>;

/// A folder the workspace switcher (`Ctrl+Alt+W`) can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    pub path: PathBuf,
    /// `~`-shortened for display.
    pub label: String,
    /// "worktree" / "recent" / branch name.
    pub note: String,
    pub current: bool,
}

// ═══════════════════════════════════════════════════════════════════════════
// Review notes (~/.config/druk/review.json)
// ═══════════════════════════════════════════════════════════════════════════

pub const MAX_REVIEW_PROJECTS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteKind {
    Issue,
    Suggestion,
    Question,
    Note,
}

impl NoteKind {
    pub const ALL: [NoteKind; 4] =
        [NoteKind::Issue, NoteKind::Suggestion, NoteKind::Question, NoteKind::Note];

    /// `ISSUE`, `SUGGESTION`, `QUESTION`, `NOTE`.
    pub fn label(self) -> &'static str {
        match self {
            NoteKind::Issue => "ISSUE",
            NoteKind::Suggestion => "SUGGESTION",
            NoteKind::Question => "QUESTION",
            NoteKind::Note => "NOTE",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            NoteKind::Issue => "issue",
            NoteKind::Suggestion => "suggestion",
            NoteKind::Question => "question",
            NoteKind::Note => "note",
        }
    }
}

/// One remark (or, with `parent`, a reply in its thread). Never edited after creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewNote {
    pub id: String,
    /// Absolute path.
    pub path: String,
    /// 0-indexed.
    pub line: usize,
    /// 0-indexed, inclusive, `>= line`.
    pub end_line: usize,
    pub kind: NoteKind,
    pub body: String,
    /// ms epoch.
    #[serde(default)]
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

// ═══════════════════════════════════════════════════════════════════════════
// Themes, icons, extensions
// ═══════════════════════════════════════════════════════════════════════════

/// The 24 chrome colours a theme defines (JSON keys are camelCase: `panelBg`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeUi {
    pub bg: Color,
    pub panel_bg: Color,
    pub bar_bg: Color,
    pub status_bg: Color,
    pub status_fg: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub active_tab_fg: Color,
    pub inactive_tab_fg: Color,
    pub tree_selected_bg: Color,
    pub tree_focus_bg: Color,
    pub dirty: Color,
    pub error: Color,
    pub folder: Color,
    pub cursor: Color,
    pub scrollbar: Color,
    pub gutter: Color,
    pub current_line: Color,
    pub indent_guide: Color,
    pub git_added: Color,
    pub git_modified: Color,
    pub git_deleted: Color,
}

/// [`ThemeUi`] after `transparent` is applied, plus derived colours.
/// `sidebar_bg` is `panel_bg`. With `transparent`, `bg`, `bar_bg` and `sidebar_bg` are `Color::Reset`;
/// `solid_bg` / `solid_bar_bg` keep the real colours for pages and modals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiColors {
    pub bg: Color,
    pub panel_bg: Color,
    pub bar_bg: Color,
    pub status_bg: Color,
    pub status_fg: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub active_tab_fg: Color,
    pub inactive_tab_fg: Color,
    pub tree_selected_bg: Color,
    pub tree_focus_bg: Color,
    pub dirty: Color,
    pub error: Color,
    pub folder: Color,
    pub cursor: Color,
    pub scrollbar: Color,
    pub gutter: Color,
    pub current_line: Color,
    pub indent_guide: Color,
    pub git_added: Color,
    pub git_modified: Color,
    pub git_deleted: Color,
    pub sidebar_bg: Color,
    pub solid_bg: Color,
    pub solid_bar_bg: Color,
    /// Hairline colour: `blend(bar_bg, dim, 0.35)`.
    pub border: Color,
    /// Mouse-hover background: `blend(panel_bg, text, 0.07)`.
    pub hover_bg: Color,
}

/// Style for one syntax capture group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyntaxStyle {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Registry id (`"dark"`, `"light"`, `"nord"`, …).
    pub id: String,
    /// Display name (`"GitHub Dark"`).
    pub name: String,
    pub ui: ThemeUi,
    /// Capture group → style. Lookup falls back on the parent scope:
    /// `type.builtin` → `type`; `markup.link.url` → `markup.link` → `markup`.
    pub syntax: BTreeMap<String, SyntaxStyle>,
}

/// One file-tree glyph. Must be one cell wide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconEntry {
    pub glyph: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTheme {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub patched_font: bool,
    pub file: IconEntry,
    pub folder: IconEntry,
    pub folder_open: IconEntry,
    /// Whole basename (`package.json`).
    #[serde(default)]
    pub names: BTreeMap<String, IconEntry>,
    /// Extension without the dot, lowercase.
    #[serde(default)]
    pub extensions: BTreeMap<String, IconEntry>,
    #[serde(default)]
    pub folders: BTreeMap<String, IconEntry>,
    #[serde(default)]
    pub folders_open: BTreeMap<String, IconEntry>,
}

pub const AUTO_ICONS: &str = "auto";
pub const NO_ICONS: &str = "none";

/// A theme as resolved for drawing: colours with transparency applied, the syntax map,
/// and the active icon theme (None = `"none"`). Shared by `Arc` so a frame clones nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub id: String,
    pub colors: UiColors,
    pub syntax: BTreeMap<String, SyntaxStyle>,
    pub icons: Option<IconTheme>,
    /// True when `bg` is light (`0.299r + 0.587g + 0.114b >= 128`).
    pub light: bool,
}

/// One regex highlight rule from an extension (`{"group","re","flags"}`), painted in
/// order, later rules winning the characters they overlap. Flags: `g` (all matches;
/// always implied), `i` (case-insensitive), `m` (multi-line `^`/`$`), `s` (dot-all).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternRule {
    pub group: String,
    pub re: String,
    #[serde(default)]
    pub flags: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LanguageContribution {
    pub id: String,
    /// Status-bar label when the id is not what a person calls it (`typescriptreact` → `tsx`).
    pub label: Option<String>,
    pub line_comment: Option<String>,
    pub block_comment: Option<Vec<String>>,
    /// With the dot: `".nim"`.
    pub extensions: Vec<String>,
    pub filenames: Vec<String>,
    pub filename_pattern: Option<String>,
    /// `{"vendored": "tsx"}` / `{"bundled": true}` / `{"wasm","query"}` — druk-rs maps
    /// `vendored`/`bundled` names onto its built-in lexers and ignores wasm grammars.
    pub grammar: Option<serde_json::Value>,
    pub patterns: Vec<PatternRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LanguageServerContribution {
    pub id: String,
    pub command: Vec<String>,
    pub filetypes: Vec<String>,
    pub settings: Option<serde_json::Value>,
    pub install: Option<serde_json::Value>,
}

/// A theme as written in a manifest: hex strings, parsed by `core::extensions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ThemeContribution {
    pub id: String,
    pub name: String,
    /// camelCase ThemeUi key → "#rrggbb".
    pub ui: BTreeMap<String, String>,
    /// group → `{"fg","bg","bold","italic","underline"}`.
    pub syntax: BTreeMap<String, serde_json::Value>,
}

/// `extension.json` (or `<name>.json`). One kind per extension: a language (languages +
/// languageServers) or an appearance (themes + icons). Installing one runs nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub languages: Vec<LanguageContribution>,
    pub language_servers: Vec<LanguageServerContribution>,
    pub themes: Vec<ThemeContribution>,
    pub icons: Vec<IconTheme>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionCategory {
    Language,
    Lsp,
    Theme,
    Icons,
}

/// A loaded extension (from the binary, the user dir, or the project dir).
#[derive(Debug, Clone, PartialEq)]
pub struct Extension {
    pub manifest: ExtensionManifest,
    /// `"built in"`, or the manifest path.
    pub source: String,
    pub builtin: bool,
    pub disabled: bool,
    pub categories: Vec<ExtensionCategory>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionProblem {
    pub source: String,
    pub reason: String,
}

/// What a language resolves to for highlighting, comments and the status bar.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanguageInfo {
    /// `"typescript"`, `"rust"`, `"plain"`.
    pub id: String,
    /// Status bar text: `"ts"`, `"rust"`, `"plain"`.
    pub label: String,
    pub line_comment: Option<String>,
    pub block_comment: Option<(String, String)>,
}

// ═══════════════════════════════════════════════════════════════════════════
// Files & tree
// ═══════════════════════════════════════════════════════════════════════════

/// One visible row of the file tree (already flattened by expansion + filter).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeNode {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub symlink: bool,
    /// Optional allocated/apparent byte size (populated from `dq top --json` or `stat`).
    pub size_bytes: Option<u64>,
}

/// Tree-row filter (settings `showDotfiles` / `respectGitignore`); applies to tree rows
/// only — the picker, project search and watcher always see every file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeFilter {
    pub show_dotfiles: bool,
    /// Paths git reports ignored (`git status --ignored --directory`), pruned at their top row.
    pub ignored: HashSet<PathBuf>,
    pub respect_gitignore: bool,
}

/// How a file's text was spelled on disk, restored on save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TextEncoding {
    pub crlf: bool,
    pub bom: bool,
    /// Compact JSON shown pretty-printed (`core::json`): compacted again on save.
    pub json: Option<JsonStyle>,
}

/// Separators of a compact JSON file, so saving re-spells it byte for byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JsonStyle {
    /// `", "` rather than `","`.
    pub comma_space: bool,
    /// `": "` rather than `":"`.
    pub colon_space: bool,
    /// The file ends with a newline.
    pub final_newline: bool,
}

/// Why `core::fs::read_text_file` refused a file. Refused files never get a buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// NUL byte in the first 8 KiB, or invalid UTF-8.
    Binary,
    /// Larger than 16 MiB.
    TooLarge(u64),
    NotFound,
    Io(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Binary => write!(f, "binary file — not opened"),
            ReadError::TooLarge(n) => write!(f, "file too large ({n} bytes) — not opened"),
            ReadError::NotFound => write!(f, "file not found"),
            ReadError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Text as read: LF-only, BOM stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedText {
    pub text: String,
    pub encoding: TextEncoding,
    /// ms epoch of the file's mtime when read.
    pub mtime: u64,
}

/// An open file's buffer bookkeeping kept by `app` (the editable text itself lives in
/// `editor::Document`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub path: PathBuf,
    /// Text last saved/loaded, for dirty checks and disk-conflict detection.
    pub saved: String,
    pub encoding: TextEncoding,
    pub mtime: u64,
}

// ═══════════════════════════════════════════════════════════════════════════
// Git
// ═══════════════════════════════════════════════════════════════════════════

/// Tree mark: `M` `A` `U` `D`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Untracked,
}

impl FileStatus {
    pub fn mark(self) -> &'static str {
        match self {
            FileStatus::Added => "A",
            FileStatus::Modified => "M",
            FileStatus::Deleted => "D",
            FileStatus::Untracked => "U",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeArea {
    Staged,
    Unstaged,
    Untracked,
    Conflicted,
}

impl ChangeArea {
    /// Section titles in the source-control panel.
    pub fn title(self) -> &'static str {
        match self {
            ChangeArea::Staged => "Staged",
            ChangeArea::Unstaged => "Changes",
            ChangeArea::Untracked => "Untracked",
            ChangeArea::Conflicted => "Conflicts",
        }
    }
}

/// One changed file in one area (a file staged and edited again appears twice).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileChange {
    /// Absolute, rebased onto the folder the user opened (not git's realpath).
    pub path: PathBuf,
    /// Repo-relative, `/`-separated.
    pub rel: String,
    pub status: FileStatus,
    pub area: ChangeArea,
    pub old_rel: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Upstream {
    /// `origin/main`; None when the branch has no upstream (→ "⇡ publish").
    pub name: Option<String>,
    pub ahead: usize,
    pub behind: usize,
}

/// Everything the status bar, tree marks and git panel read. Produced by
/// `core::git::repo_state` on a background thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitRepoState {
    pub in_repo: bool,
    pub toplevel: Option<PathBuf>,
    /// Shown as `repo/branch` only when the opened folder holds several repositories.
    pub repo_name: Option<String>,
    /// None when detached / not a repo.
    pub branch: Option<String>,
    pub upstream: Option<Upstream>,
    /// Absolute path → mark (merged over areas: untracked > added > deleted > modified).
    pub status: HashMap<PathBuf, FileStatus>,
    pub ignored: HashSet<PathBuf>,
    pub changes: Vec<FileChange>,
    /// A merge/rebase is in progress.
    pub merging: bool,
}

/// Gutter / change-track mark for one line of the working file vs HEAD/index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineChangeKind {
    Added,
    Modified,
    /// Lines were deleted just above this line.
    DeletedAbove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GitLineMark {
    pub line: usize,
    pub kind: LineChangeKind,
}

/// One row of the source-control panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeRow {
    Section { area: ChangeArea, count: usize, collapsed: bool },
    Dir { area: ChangeArea, path: String, label: String, depth: usize, collapsed: bool },
    File { change: FileChange, label: String, depth: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    pub current: bool,
    pub remote: bool,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// `stash@{0}`
    pub reference: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
}

/// One row of the commit graph page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub oid: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    /// Relative ("3 days ago").
    pub date: String,
    /// Decorations: `HEAD -> main`, `origin/main`, `tag: v1`.
    pub refs: Vec<String>,
    /// Lane glyphs drawn left of the subject (`● │ ├─╮ │ ●`), one cell per char.
    pub graph: String,
    /// Lane index of this commit's dot (colour = lane % palette).
    pub lane: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFile {
    pub rel: String,
    pub viewed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// OPEN / MERGED / CLOSED / DRAFT
    pub state: String,
    pub base: String,
    pub head: String,
    pub author: String,
    pub files: Vec<PrFile>,
}

// ═══════════════════════════════════════════════════════════════════════════
// Diffs
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLayout {
    Inline,
    Split,
}

/// Char range inside a diff line that changed (word diff).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WordSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    /// 1-indexed old/new line numbers as drawn in the diff gutter.
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    pub text: String,
    pub words: Vec<WordSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    /// The enclosing scope (`fn foo()`), when known — shown on the hunk header row.
    pub scope: Option<String>,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: PathBuf,
    pub rel: String,
    pub old_rel: Option<String>,
    pub status: FileStatus,
    pub area: Option<ChangeArea>,
    pub binary: bool,
    pub hunks: Vec<DiffHunk>,
    pub added: usize,
    pub removed: usize,
    /// Folded files show only their header row.
    pub folded: bool,
    /// Pull-request pages: GitHub's "viewed" checkbox.
    pub viewed: Option<bool>,
}

/// Everything a diff page holds (changes, a commit, a comparison, a pull request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffDoc {
    pub kind: PageKind,
    /// Heading row: `Uncommitted changes`, `Changes against main`, `#42 Fix the thing`.
    pub title: String,
    pub subtitle: Option<String>,
    pub files: Vec<DiffFile>,
    /// Shown when `files` is empty: `No file changes.`
    pub empty: String,
}

/// A diff flattened into drawable rows (`core::diff::diff_rows`); the page scrolls rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffRow {
    FileHeader {
        file: usize,
        rel: String,
        old_rel: Option<String>,
        status: FileStatus,
        added: usize,
        removed: usize,
        folded: bool,
        viewed: Option<bool>,
    },
    HunkHeader { file: usize, text: String },
    /// Inline layout.
    Line { file: usize, line: DiffLine },
    /// Split layout: removed on the left, added on the right, context on both.
    Split { file: usize, left: Option<DiffLine>, right: Option<DiffLine> },
    /// Collapsed unchanged lines between hunks: `⋯ 24 unchanged lines`.
    Gap { file: usize, hidden: usize },
    Binary { file: usize },
    Blank,
}

// ═══════════════════════════════════════════════════════════════════════════
// Editing, highlighting, diagnostics, search
// ═══════════════════════════════════════════════════════════════════════════

/// Cursor position: 0-indexed line, char-index column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct CursorPos {
    pub line: usize,
    pub col: usize,
}

impl CursorPos {
    pub const fn new(line: usize, col: usize) -> Self {
        CursorPos { line, col }
    }
}

/// `anchor` is where the selection started, `head` is the cursor end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Selection {
    pub anchor: CursorPos,
    pub head: CursorPos,
}

impl Selection {
    /// `(start, end)` in document order.
    pub fn ordered(&self) -> (CursorPos, CursorPos) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VimMode {
    #[default]
    Normal,
    Insert,
    Visual,
}

impl VimMode {
    /// Status-bar badge: `NORMAL`, `INSERT`, `VISUAL`.
    pub fn label(self) -> &'static str {
        match self {
            VimMode::Normal => "NORMAL",
            VimMode::Insert => "INSERT",
            VimMode::Visual => "VISUAL",
        }
    }
}

/// What a vim keystroke did, so `app` can update the status bar / clipboard.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VimOutcome {
    /// The key was eaten by vim; `app` must not treat it as typing or a pane key.
    pub consumed: bool,
    /// Text yanked/deleted (also copied to the system clipboard by `app`).
    pub yanked: Option<String>,
    /// The document text changed.
    pub edited: bool,
    /// `zz`: centre the cursor line.
    pub center: bool,
}

/// Cursor motions for [`EditCommand::Move`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    /// Smart home: first non-blank, then column 0.
    LineStart,
    LineEnd,
    DocStart,
    DocEnd,
    PageUp(usize),
    PageDown(usize),
}

/// Every edit `app` asks of an `editor::Document`. Commands that change text record
/// undo history (bursts of typing coalesce).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditCommand {
    InsertChar(char),
    /// Paste / IME text; may contain newlines.
    InsertText(String),
    /// Enter: newline + auto-indent (and splits `{|}` into three lines).
    Newline,
    Backspace,
    Delete,
    DeleteWordLeft,
    DeleteWordRight,
    /// `Ctrl+U`: delete from cursor to line start.
    DeleteToLineStart,
    Move { motion: Motion, extend: bool },
    SetCursor { pos: CursorPos, extend: bool },
    SelectAll,
    SelectWord,
    SelectLine,
    ClearSelection,
    Indent,
    Outdent,
    ToggleComment { line_comment: String },
    MoveLines { up: bool },
    DuplicateLines { up: bool },
    DeleteLines,
    Undo,
    Redo,
    /// Replace the whole text (reload from disk / project replace); undoable.
    ReplaceAll(String),
    /// Replace char range `[start, end)` with text (search replace); undoable.
    ReplaceRange { start: CursorPos, end: CursorPos, text: String },
}

/// Result of applying an [`EditCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EditOutcome {
    pub text_changed: bool,
    pub cursor_moved: bool,
}

/// A syntax capture group (`keyword`, `string`, `type.builtin`, `markup.heading`, …).
pub type SyntaxGroup = Cow<'static, str>;

/// One highlighted char range within a line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub group: SyntaxGroup,
}

/// A line with its own highlight spans (code blocks, previews, search context).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StyledLine {
    pub text: String,
    pub spans: Vec<HighlightSpan>,
}

/// An indentation-based foldable block. `start` is the anchor line (stays visible);
/// lines `start+1..=end` hide when collapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FoldRange {
    pub start: usize,
    pub end: usize,
    pub collapsed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

impl Severity {
    /// `●` error, `▲` warning, `○` info/hint.
    pub fn glyph(self) -> &'static str {
        match self {
            Severity::Error => glyphs::ERROR,
            Severity::Warning => glyphs::WARNING,
            Severity::Info | Severity::Hint => glyphs::INFO,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub path: PathBuf,
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub severity: Severity,
    pub message: String,
    /// Server name (`typescript`, `eslint`).
    pub source: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
}

impl SearchOptions {
    /// ` (case, word, regex)` or `""` — appended to status messages.
    pub fn flags_suffix(&self) -> String {
        let parts: Vec<&str> = [
            self.case_sensitive.then_some("case"),
            self.whole_word.then_some("word"),
            self.regex.then_some("regex"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) }
    }
}

/// One hit. `col`/`end_col` are char indices on `line` (single-line matches only).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchMatch {
    /// None for in-file search.
    pub path: Option<PathBuf>,
    pub line: usize,
    pub col: usize,
    pub end_col: usize,
    /// The whole line's text, for previews.
    pub preview: String,
}

/// Project search results for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFileGroup {
    pub path: PathBuf,
    pub rel: String,
    pub matches: Vec<SearchMatch>,
    pub folded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchScope {
    File,
    Project,
}

/// What a search panel reopens with (per scope).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchMemory {
    pub query: String,
    pub options: SearchOptions,
    pub index: usize,
    pub folded: Vec<PathBuf>,
}

// ═══════════════════════════════════════════════════════════════════════════
// Editor view inputs (app → editor::view::build_view)
// ═══════════════════════════════════════════════════════════════════════════

/// Per-tab scroll position, owned by `app`, adjusted by `build_view` to keep the caret
/// visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct EditorScroll {
    /// First visible logical line (buffer-visible line, i.e. after folds).
    pub top_line: usize,
    /// Wrap segment of `top_line` shown first.
    pub top_segment: usize,
    /// Horizontal scroll in cells when wrap is off.
    pub hscroll: usize,
    /// Ask `build_view` to centre the caret once (vim `zz`, goto line, search jump).
    pub center_pending: bool,
    /// When `true`, `build_view` does not snap `scroll` back to the caret (mouse-wheel / scrollbar scrolling).
    pub free_scroll: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewOptions {
    pub width: u16,
    pub height: u16,
    pub wrap: bool,
    pub tab_size: u8,
    pub scroll_past_end: bool,
    /// Draw the caret (editor focused, no modal over it).
    pub focused: bool,
    pub cursor_style: CursorStyle,
    pub vim_mode: Option<VimMode>,
    /// `lspInline`: diagnostic ghost text after lines.
    pub inline_problems: bool,
    /// `reviewInline`: `◆ NOTE body` ghost text after lines.
    pub inline_reviews: bool,
    pub indent_guides: bool,
}

/// Everything layered over the text that `editor` does not own.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decorations {
    pub diagnostics: Vec<Diagnostic>,
    pub git: Vec<GitLineMark>,
    pub search: Vec<SearchMatch>,
    pub search_current: Option<usize>,
    pub reviews: Vec<ReviewNote>,
    /// The review card open under its line (review panel):
    /// (anchor line, kind, heading, body lines incl. replies).
    pub review_card: Option<(usize, NoteKind, String, Vec<String>)>,
    /// A diagnostic card opened under its line (`problems.detail`).
    pub problem_card: Option<Diagnostic>,
    /// Merge-conflict line ranges: (ours_start, separator, theirs_end) as line numbers.
    pub conflicts: Vec<(usize, usize, usize)>,
    pub notice: Option<String>,
}

// ═══════════════════════════════════════════════════════════════════════════
// Markdown (rendered view, `Ctrl+Alt+M`)
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MdStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdSpan {
    pub text: String,
    pub style: MdStyle,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading { level: u8, spans: Vec<MdSpan> },
    Paragraph(Vec<MdSpan>),
    /// `ordered` = Some(n) for `n.`; `checked` for `- [ ]` / `- [x]`.
    ListItem { depth: usize, ordered: Option<u64>, checked: Option<bool>, spans: Vec<MdSpan> },
    Quote(Vec<MdSpan>),
    /// Fenced code, highlighted with the fence's language when known.
    Code { lang: Option<String>, lines: Vec<StyledLine> },
    Table { header: Vec<String>, rows: Vec<Vec<String>> },
    Rule,
    Blank,
}

// ═══════════════════════════════════════════════════════════════════════════
// Keys & commands
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChordKey {
    Char(char),
    F(u8),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Space,
}

/// A parsed key chord (`Ctrl+Alt+K`, `F12`, `Alt+F8`). `Opt` and `Alt` are the same
/// modifier; Shift and Alt share one "secondary" bucket when matching, because most
/// terminals cannot deliver `Ctrl+Shift+<letter>` (kitty protocol terminals can).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: ChordKey,
}

/// Which pane's keys apply (help/peek/footer hints).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyScope {
    Tree,
    Editor,
    Git,
    Review,
    Extensions,
}

/// One status-bar footer hint: `F1 commands`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub key: String,
    pub label: String,
    /// Clicking the hint runs this.
    pub action: Option<Action>,
    /// Lower ranks are shown first and survive narrow terminals.
    pub rank: u8,
}

/// A titled block of `(keys, description)` rows (help overlay, key peek).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpSection {
    pub title: String,
    pub rows: Vec<(String, String)>,
}

macro_rules! actions {
    ($($variant:ident => $id:literal),* $(,)?) => {
        /// Every command druk can run. The id strings are the original druk command ids,
        /// which `config.keybindings` keys on. **Order is precedence** between two custom
        /// bindings claiming one chord (earlier wins), matching druk's `BINDABLE`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Action { $($variant),* }

        impl Action {
            pub const ALL: &'static [Action] = &[$(Action::$variant),*];

            pub fn id(self) -> &'static str {
                match self { $(Action::$variant => $id),* }
            }

            pub fn from_id(id: &str) -> Option<Action> {
                match id { $($id => Some(Action::$variant),)* _ => None }
            }
        }
    };
}

actions! {
    // ── bindable (druk BINDABLE order) ──
    Palette => "palette",
    Peek => "peek",
    Open => "open",
    Save => "save",
    SaveAll => "file.saveAll",
    SaveWithoutFormatting => "file.saveWithoutFormatting",
    Goto => "goto",
    GotoDefinition => "goto.definition",
    GotoReferences => "goto.references",
    GotoImplementation => "goto.implementation",
    GotoTypeDefinition => "goto.typeDefinition",
    GotoSymbol => "goto.symbol",
    GotoCalls => "goto.calls",
    GotoHover => "goto.hover",
    GotoWorkspaceSymbol => "goto.workspaceSymbol",
    GotoFile => "goto.file",
    FindFile => "find.file",
    FindProject => "find.project",
    FindReplace => "find.replace",
    FindReplaceProject => "find.replaceProject",
    FileNew => "file.new",
    FileNewDir => "file.newDir",
    FileCopyPath => "file.copyPath",
    FileCopyRelativePath => "file.copyRelativePath",
    TabsClose => "tabs.close",
    TabsReopen => "tabs.reopen",
    TabsSwitch => "tabs.switch",
    TabsPrev => "tabs.prev",
    TabsNext => "tabs.next",
    NavBack => "nav.back",
    NavForward => "nav.forward",
    TabsCloseOthers => "tabs.closeOthers",
    TabsCloseAll => "tabs.closeAll",
    EditorLineStart => "editor.lineStart",
    EditorDeleteLine => "editor.deleteLine",
    EditorFormat => "editor.format",
    EditorFormatOpen => "editor.formatOpen",
    EditorFold => "editor.fold",
    EditorUnfold => "editor.unfold",
    EditorFoldAll => "editor.foldAll",
    EditorUnfoldAll => "editor.unfoldAll",
    ViewSidebar => "view.sidebar",
    ViewGit => "view.git",
    ViewReview => "view.review",
    ViewExtensions => "view.extensions",
    ViewCollapse => "view.collapse",
    TreeOpenBelow => "tree.openBelow",
    TreeCloseBelow => "tree.closeBelow",
    ViewMarkdown => "view.markdown",
    ViewWrap => "view.wrap",
    ViewSidebarPosition => "view.sidebarPosition",
    ViewPreview => "view.preview",
    ViewFocus => "view.focus",
    GitDiffFile => "git.diffFile",
    GitDiffAll => "git.diffAll",
    GitDiffLayout => "git.diffLayout",
    GitCommit => "git.commit",
    GitStage => "git.stage",
    GitDiscard => "git.discard",
    GitPush => "git.push",
    GitCompare => "git.compare",
    GitGraph => "git.graph",
    GitOpenCommitWeb => "git.openCommitWeb",
    GitPullRequest => "git.pullRequest",
    GitConflictResolve => "git.conflictResolve",
    GitConflictNext => "git.conflictNext",
    GitConflictPrev => "git.conflictPrev",
    GitAcceptOurs => "git.acceptOurs",
    GitAcceptTheirs => "git.acceptTheirs",
    GitAcceptBoth => "git.acceptBoth",
    ReviewNote => "review.note",
    ProblemsList => "problems.list",
    ProblemsDetail => "problems.detail",
    ProblemsNext => "problems.next",
    ProblemsPrev => "problems.prev",
    ProblemsRestart => "problems.restart",
    WorkspaceSwitch => "workspace.switch",
    WorkspaceOpen => "workspace.open",
    Settings => "settings",
    Help => "help",
    Quit => "quit",
    // ── palette-only (not rebindable) ──
    Undo => "edit.undo",
    Redo => "edit.redo",
    FileRename => "file.rename",
    FileCut => "file.cut",
    FileCopy => "file.copy",
    FilePaste => "file.paste",
    FileDelete => "file.delete",
    GitCompareHead => "git.compareHead",
    GitCompareBranch => "git.compareBranch",
    GitUndoCommit => "git.undoCommit",
    GitFetch => "git.fetch",
    GitPull => "git.pull",
    GitSync => "git.sync",
    GitCommitPush => "git.commitPush",
    GitCommitSync => "git.commitSync",
    GitCommitAmend => "git.commitAmend",
    GitOpenPullRequestWeb => "git.openPullRequestWeb",
    GitStash => "git.stash",
    GitStashPop => "git.stashPop",
    GitStashes => "git.stashes",
    GitFileHistory => "git.fileHistory",
    GitTagCreate => "git.tagCreate",
    GitTagDelete => "git.tagDelete",
    GitRemoteAdd => "git.remoteAdd",
    GitRemoteRemove => "git.remoteRemove",
    GitBranchSwitch => "git.branchSwitch",
    GitBranchNew => "git.branchNew",
    GitBranchNewFrom => "git.branchNewFrom",
    GitBranchMerge => "git.branchMerge",
    GitBranchRename => "git.branchRename",
    GitBranchDelete => "git.branchDelete",
    GitBranchDeleteForce => "git.branchDeleteForce",
    ReviewReply => "review.reply",
    ReviewClear => "review.clear",
    LspStatus => "lsp.status",
    EditorToggleComment => "editor.toggleComment",
    EditorMoveLineUp => "editor.moveLineUp",
    EditorMoveLineDown => "editor.moveLineDown",
    EditorDuplicateLine => "editor.duplicateLine",
    EditorComplete => "editor.complete",
    ExtensionsCheck => "extensions.check",
    ExtensionsUpdate => "extensions.update",
    ExtensionsReload => "extensions.reload",
    WorktreeSwitch => "worktree.switch",
    WorktreeNew => "worktree.new",
    WorktreeRemove => "worktree.remove",
    SettingsProject => "settings.project",
    // ── multi-server & tree sizes ──
    ViewServers => "view.servers",
    SwitchServer => "server.switch",
    TreeToggleSort => "tree.toggleSort",
}

/// What a palette entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    Run(Action),
    SetTheme(String),
    SetIconTheme(String),
    /// A submenu (an entry either runs or opens children, never both).
    Children(Vec<CommandItem>),
}

/// One command-palette entry (`F1`). Typing searches every leaf across all levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandItem {
    pub label: String,
    /// Chord shown at the right (`Ctrl+S`), from the effective keymap.
    pub hint: Option<String>,
    /// `✓` marker for submenus reflecting state (current theme, vim on).
    pub checked: bool,
    pub action: CommandAction,
}

// ═══════════════════════════════════════════════════════════════════════════
// Background work → main loop
// ═══════════════════════════════════════════════════════════════════════════

/// Results posted by worker threads over an `std::sync::mpsc::Sender<AppEvent>`.
/// Requests carry a `request` id; stale replies (id ≠ latest) are dropped by `app`.
#[derive(Debug, Clone, PartialEq)]
pub enum BgMessage {
    GitState(GitRepoState),
    GitLineMarks { path: PathBuf, marks: Vec<GitLineMark> },
    /// A mutation (commit/push/pull/stage/…) finished. Ok(status message) / Err(stderr).
    GitDone { label: String, result: Result<String, String> },
    Diff { request: u64, doc: DiffDoc },
    CommitGraph { request: u64, rows: Vec<CommitRow> },
    Branches { request: u64, branches: Vec<BranchInfo> },
    PullRequest { request: u64, result: Result<PrInfo, String> },
    /// Every file under the root (for `Ctrl+P`), relative, `/`-separated.
    FileList { request: u64, files: Vec<String> },
    /// Incremental project-search batch; `done` on the last one.
    SearchResults { request: u64, groups: Vec<SearchFileGroup>, done: bool },
    /// Watcher burst under the root. `git_history`: `.git/HEAD` or `.git/refs` moved
    /// (ahead/behind may change).
    FsChanged { git_history: bool },
    /// `review.json` changed on disk (another writer — e.g. an agent).
    ReviewChanged,
    /// Bulk copy/move/delete progress.
    Progress { label: String, done: usize, total: usize },
    BulkDone { label: String, result: Result<String, String> },
    Lsp(LspEvent),
    /// Auto-discovered servers (local + herdr + ~/.ssh/config + config.json).
    ServersDiscovered { req: u64, servers: Vec<ServerEntry> },
    /// Initial connection + root listing for a selected server.
    ServerConnected {
        req: u64,
        server_id: String,
        root: PathBuf,
        nodes: Vec<TreeNode>,
        dq_available: bool,
        disk_summary: Option<String>,
        error: Option<String>,
    },
    /// Lazy child directory listing on a remote server.
    RemoteDirLoaded {
        req: u64,
        server_id: String,
        dir: PathBuf,
        nodes: Vec<TreeNode>,
        error: Option<String>,
    },
    /// Remote file content loaded over SSH.
    RemoteFileLoaded {
        req: u64,
        server_id: String,
        path: PathBuf,
        result: Result<LoadedText, ReadError>,
    },
    /// Remote file write finished over SSH.
    RemoteFileSaved {
        req: u64,
        server_id: String,
        path: PathBuf,
        error: Option<String>,
    },
    /// Directory/file sizes queried from `dq top --json` (local or remote).
    DirSizesLoaded {
        req: u64,
        server_id: String,
        dir: PathBuf,
        sizes: HashMap<PathBuf, u64>,
    },
    /// Background health + disk-capacity probe for a fleet server.
    ServerProbed {
        req: u64,
        server_id: String,
        dq_available: bool,
        disk_summary: Option<String>,
        error: Option<String>,
    },
    /// Proxmox LXC containers discovered on a remote host (e.g. `pv1`, `legion`).
    ServerContainersLoaded {
        req: u64,
        server_id: String,
        containers: Vec<ContainerEntry>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum LspEvent {
    Diagnostics { path: PathBuf, server: String, items: Vec<Diagnostic> },
    ServerState { server: String, state: String },
    Hover { request: u64, lines: Vec<String> },
    Locations { request: u64, title: String, hits: Vec<SearchMatch> },
    Completion { request: u64, items: Vec<CompletionItem> },
    Log { server: String, line: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub detail: Option<String>,
    pub insert_text: String,
    pub kind: Option<String>,
}

/// Everything the main loop reacts to.
#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    Term(crossterm::event::Event),
    /// Boxed: background results are large and rare relative to key events.
    Bg(Box<BgMessage>),
    /// 100 ms tick while a spinner/debounce/double-click timer is live.
    Tick,
}

// ═══════════════════════════════════════════════════════════════════════════
// App state shared with the renderer
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Focus {
    #[default]
    Tree,
    Editor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SidebarView {
    #[default]
    Files,
    Git,
    Servers,
    Extensions,
}

impl SidebarView {
    pub const ALL: [SidebarView; 4] = [
        SidebarView::Files,
        SidebarView::Git,
        SidebarView::Servers,
        SidebarView::Extensions,
    ];

    /// Strip labels: `Files`, `Git`, `Servers`, `Ext` (initials `F G S E` when narrow).
    pub fn label(self) -> &'static str {
        match self {
            SidebarView::Files => "Files",
            SidebarView::Git => "Git",
            SidebarView::Servers => "Servers",
            SidebarView::Extensions => "Ext",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            SidebarView::Files => "F",
            SidebarView::Git => "G",
            SidebarView::Servers => "S",
            SidebarView::Extensions => "E",
        }
    }
}

/// Editor-slot pages that live in the tab strip like files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageKind {
    AllChanges,
    Commit,
    Compare,
    Graph,
    LspStatus,
    PullRequest,
    Settings,
}

impl PageKind {
    /// Tab titles.
    pub fn title(self) -> &'static str {
        match self {
            PageKind::AllChanges => "Changes",
            PageKind::Commit => "Commit",
            PageKind::Compare => "Comparison",
            PageKind::Graph => "Commit graph",
            PageKind::LspStatus => "Language servers",
            PageKind::PullRequest => "Pull request",
            PageKind::Settings => "Settings",
        }
    }
}

/// What a tab shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabId {
    File(PathBuf),
    Page(PageKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// `dim`
    Info,
    /// `dirty`
    Warn,
    /// `error`
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub text: String,
    pub tone: Tone,
}

/// The one busy slot (spinner `⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏` + label + `done/total`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyState {
    pub label: String,
    pub done: Option<usize>,
    pub total: Option<usize>,
    /// Spinner frame index (advanced every 100 ms tick).
    pub frame: usize,
}

// ═══════════════════════════════════════════════════════════════════════════
// RenderState — the complete, owned projection `app` hands to `ui::render`.
// `ui` reads only this (plus `Frame`); it never touches app state or does I/O.
// Long lists carry the *whole* list plus a scroll offset; `ui` draws the window
// `[scroll .. scroll + height]` and reports the heights it used in `HitMap::viewports`
// so `app` can keep the selection visible on the next keypress.
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
pub struct RenderState {
    pub theme: Arc<ResolvedTheme>,
    pub layout: LayoutState,
    pub focus: Focus,
    pub sidebar: SidebarState,
    pub tabs: TabStripState,
    /// None when `breadcrumbs` is off or no file is active.
    pub breadcrumbs: Option<BreadcrumbsState>,
    pub slot: EditorSlot,
    pub status: StatusBarState,
    /// Modal stack, bottom → top. Only the top one receives keys.
    pub overlays: Vec<OverlayState>,
    /// Last mouse position (column, row) for hover tints.
    pub mouse: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutState {
    pub sidebar_visible: bool,
    pub sidebar_position: SidebarPosition,
    /// Resolved columns (see `core::config::sidebar_columns`).
    pub sidebar_width: u16,
    /// The divider is being dragged (painted `accent`).
    pub resizing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SidebarState {
    pub view: SidebarView,
    /// Keyboard focus is in the sidebar.
    pub focused: bool,
    /// Shown as `Review N` on the strip when > 0.
    pub review_count: usize,
    pub body: SidebarBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SidebarBody {
    Files(FileTreeState),
    Git(GitPanelState),
    Extensions(ExtensionsPanelState),
    Servers {
        items: Vec<ServerPanelItem>,
        selected: usize,
        scroll: usize,
        focused: bool,
    },
}

/// One tree row with everything needed to paint it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub node: TreeNode,
    pub expanded: bool,
    /// Selected or range-marked.
    pub selected: bool,
    /// Picked up with `x` (painted `faint`).
    pub cut: bool,
    /// Own mark, or inherited from a changed descendant (dirs).
    pub status: Option<FileStatus>,
    pub ignored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeState {
    /// Uppercased by `ui` (`TAMERY`).
    pub root_name: String,
    pub rows: Vec<TreeRow>,
    /// Index of the cursor row.
    pub cursor: Option<usize>,
    pub scroll: usize,
    /// Show the `▴` collapse-all button.
    pub can_collapse: bool,
    /// Current tree sort mode (`Name` or `SizeDesc`).
    pub sort: TreeSort,
    /// Whether to display right-aligned `dq` byte sizes on tree rows.
    pub show_sizes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPanelState {
    pub in_repo: bool,
    /// `repo/branch ↑2 ↓1`, `branch`, `no branch`, `not a git repository`.
    pub headline: String,
    /// `vs <base>` replaces the headline (accent) while comparing.
    pub base: Option<String>,
    /// Commit box + buttons are shown (working-tree view, not a comparison).
    pub staging: bool,
    pub busy: bool,
    pub rows: Vec<ChangeRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub commit_message: String,
    pub message_editing: bool,
    /// Char index of the caret inside the message while editing.
    pub message_cursor: usize,
    pub has_message_history: bool,
    /// `⇅ sync ↑a ↓b` vs `⇡ publish`.
    pub has_upstream: bool,
    pub has_branch: bool,
    pub ahead: usize,
    pub behind: usize,
    pub can_collapse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewRow {
    File { path: PathBuf, rel: String, count: usize, collapsed: bool },
    /// `depth` 0 = remark, 1 = reply.
    Note { note: ReviewNote, depth: usize, replies: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPanelState {
    pub rows: Vec<ReviewRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub can_collapse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionRow {
    /// `Installed`, `Market`, … with a fold arrow.
    Section { label: String, count: usize, collapsed: bool },
    Item {
        id: String,
        name: String,
        description: String,
        version: String,
        installed: bool,
        enabled: bool,
        builtin: bool,
        update_available: bool,
        categories: Vec<ExtensionCategory>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionsPanelState {
    pub query: String,
    /// `/` is active (the query line has the caret).
    pub searching: bool,
    pub rows: Vec<ExtensionRow>,
    pub cursor: usize,
    pub scroll: usize,
    /// `market offline`, `checking…`.
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntry {
    pub id: TabId,
    /// Basename, page title, or `¶ README.md` for a rendered markdown tab.
    pub title: String,
    pub dirty: bool,
    /// Preview tab: drawn italic, replaced by the next tree open.
    pub preview: bool,
    /// Worst diagnostic: replaces the icon and tints the name.
    pub severity: Option<Severity>,
    pub icon: Option<IconEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabStripState {
    pub tabs: Vec<TabEntry>,
    pub active: Option<usize>,
    /// Horizontal scroll offset in terminal columns for smooth tab-bar scrolling.
    pub scroll_x: u16,
    pub can_back: bool,
    pub can_forward: bool,
    /// Some(rendered) when the active tab is markdown: draws `¶ preview` / `¶ source`.
    pub markdown: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreadcrumbsState {
    /// Active server label when connected to a remote host (e.g. `basement`).
    pub server_label: Option<String>,
    /// Folders of the active file relative to the root (the tab carries the name).
    pub folders: Vec<String>,
    /// Enclosing symbols at the cursor (from LSP document symbols), outermost first.
    pub symbols: Vec<String>,
}

/// What fills the editor slot (below the tab strip / breadcrumbs).
#[derive(Debug, Clone, PartialEq)]
pub enum EditorSlot {
    Welcome(WelcomeState),
    Editor(EditorView),
    Markdown(MarkdownViewState),
    Page(PageState),
    /// Tree quick-look (Space): a file preview (no caret) or a directory listing.
    Preview(PreviewState),
    /// `image` files: path + note (drawing is out of scope; shows a placeholder card).
    Image { path: PathBuf, note: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeState {
    pub version: String,
    pub root_name: String,
    pub branch: Option<String>,
    /// `(key, label)` in rank order: Enter/Ctrl+P/F1/Ctrl+Alt+F/Ctrl+Alt+G/Ctrl+K.
    pub keys: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpanStyle {
    Syntax,
    Selection,
    SearchMatch,
    SearchCurrent,
    /// Other occurrences of the word under the cursor.
    WordHighlight,
    /// Diagnostic range: undercurled/underlined in the severity colour.
    Diagnostic(Severity),
    ConflictOurs,
    ConflictTheirs,
    ConflictMarker,
}

/// A decoration over a char range of one [`EditorRow`]. For `SpanStyle::Syntax`
/// the `group` names the capture; it is None for every other style.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StyledSpan {
    pub start: usize,
    pub end: usize,
    pub style: SpanStyle,
    pub group: Option<SyntaxGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GutterSign {
    Diagnostic(Severity),
    Review,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardTone {
    Diagnostic(Severity),
    Review(NoteKind),
    Info,
}

/// One drawn row of an inline card (bordered box between code lines, as in
/// the screenshot's `╭ ● error ──╮ … ╰──╯`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardPart {
    Top { title: String },
    Body(String),
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorRowKind {
    /// A visual row of code (a whole line, or one wrap segment of it).
    Text,
    Card { tone: CardTone, part: CardPart },
    /// Past the last line (`scrollPastEnd`): empty.
    Filler,
}

/// One visual row of the editor viewport, top → bottom, already windowed, wrapped
/// and folded by `editor::view::build_view`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorRow {
    pub kind: EditorRowKind,
    /// Logical line on the row that starts a line; None on wrap continuations/cards.
    pub line: Option<usize>,
    /// Char index of `text[0]` within the logical line (wrap offset).
    pub col_offset: usize,
    /// This visual row's slice of the line (raw: tabs are expanded by `ui`).
    pub text: String,
    /// Sorted by layer: syntax first, then selection/search/diagnostics on top.
    pub spans: Vec<StyledSpan>,
    pub current_line: bool,
    /// Some(collapsed) on a fold anchor: `▸` / `▾` after the number.
    pub fold: Option<bool>,
    pub sign: Option<GutterSign>,
    pub git: Option<LineChangeKind>,
    /// Indent-guide char columns (`│` in `indent_guide`).
    pub indent_guides: Vec<usize>,
    /// Ghost text after the line end: first line of a diagnostic, or `◆ NOTE body`.
    pub virtual_text: Option<(String, CardTone)>,
    /// Selection covers the line break (paint one cell past the text).
    pub selected_eol: bool,
}

/// One cell of the 1-column tracks beside the scrollbar, top → bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TrackCell {
    pub problem: Option<Severity>,
    pub git: Option<LineChangeKind>,
    /// Within the scrollbar thumb.
    pub thumb: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorView {
    pub path: PathBuf,
    pub rows: Vec<EditorRow>,
    /// Width of the line-number column in digits (≥ 3).
    pub number_width: u16,
    /// Reserve the fold column (the file has anything foldable).
    pub fold_column: bool,
    /// Caret as (visual row index into `rows`, char col within that row's `text`);
    /// None when the editor is not focused or the caret is off-screen.
    pub cursor: Option<(usize, usize)>,
    pub cursor_style: CursorStyle,
    /// Vim normal/visual draws a block regardless of `cursor_style`.
    pub vim_mode: Option<VimMode>,
    pub tab_size: u8,
    pub wrap: bool,
    /// Horizontal scroll in cells when `wrap` is off.
    pub hscroll: usize,
    /// One cell per text row: problems track, git track, scrollbar thumb.
    pub track: Vec<TrackCell>,
    /// `file changed on disk` banner etc.
    pub notice: Option<String>,
    /// Visible (unfolded) lines and the largest `top_line` scrolling reaches: the thumb
    /// geometry, so a scrollbar drag maps a track row back to exactly what was drawn.
    pub scroll_lines: usize,
    pub max_top: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownViewState {
    pub path: PathBuf,
    pub name: String,
    pub blocks: Vec<MarkdownBlock>,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewState {
    File(EditorView),
    Dir { path: PathBuf, entries: Vec<TreeNode>, scroll: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageState {
    Diff(DiffPageState),
    Graph(CommitGraphState),
    Settings(SettingsPageState),
    LspStatus(LspStatusState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffPageState {
    pub kind: PageKind,
    pub title: String,
    pub subtitle: Option<String>,
    pub layout: DiffLayout,
    /// Flattened rows (`core::diff::diff_rows`).
    pub rows: Vec<DiffRow>,
    pub scroll: usize,
    /// Row index of the focused file header.
    pub cursor: usize,
    pub empty: String,
    pub loading: bool,
    /// Page-specific keys for the heading (`Space viewed`, `o web`, `r refresh`).
    pub keys: Vec<(String, String)>,
    /// `Esc back` / `Esc sidebar` / `Esc close`.
    pub esc_label: String,
    pub wrap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitGraphState {
    pub rows: Vec<CommitRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub loading: bool,
    pub esc_label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingKind {
    Toggle,
    Cycle,
    Number,
    Pick,
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRow {
    /// Config key (`tabSize`); section rows use "".
    pub key: String,
    pub label: String,
    /// Display value: `on`/`off`, `2`, `dark`, `auto`.
    pub value: String,
    pub description: String,
    pub kind: SettingKind,
    /// Set in the project layer (shown with a marker; `Backspace` resets it).
    pub overridden: bool,
    /// A non-selectable section heading.
    pub section: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsPageState {
    pub scope: ConfigScope,
    /// Path shown in the heading.
    pub config_file: String,
    pub rows: Vec<SettingRow>,
    pub cursor: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServerStatus {
    pub id: String,
    pub name: String,
    /// `running`, `starting`, `stopped`, `not installed`, `crashed`.
    pub state: String,
    pub filetypes: Vec<String>,
    pub command: String,
    pub log: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspStatusState {
    pub servers: Vec<LspServerStatus>,
    pub cursor: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBarState {
    /// Active server badge (e.g. `local` or remote label like `basement`).
    pub server_label: Option<String>,
    pub message: Option<StatusMessage>,
    pub busy: Option<BusyState>,
    pub vim_mode: Option<VimMode>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    /// `~N` changed files.
    pub changed: usize,
    /// (errors, warnings) for the active file; None hides the group.
    pub problems: Option<(usize, usize)>,
    /// `● unsaved`.
    pub dirty: bool,
    /// `Ln 36, Col 54` (rendered 1-indexed).
    pub cursor: Option<CursorPos>,
    /// Total lines of code in the active buffer (rendered as e.g. `1,234 LoC` in the bottom right).
    pub line_count: Option<usize>,
    /// Language label (`ts`), `image`, or None.
    pub filetype: Option<String>,
    /// Ranked hints; `ui` shows as many as fit, in rank order.
    pub hints: Vec<Hint>,
}

// ── overlays ──

/// A one-line text field (prompt modal, search box, palette query).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextField {
    pub value: String,
    /// Char index of the caret.
    pub cursor: usize,
    pub placeholder: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOverlay {
    /// Border title, carrying its own spaces: `" New file "`.
    pub title: String,
    pub field: TextField,
    /// Shown under the field in `error` colour (e.g. `name taken`).
    pub error: Option<String>,
    /// Footer: `Enter confirm · Esc cancel` (+ `↑ history`).
    pub footer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmOverlay {
    pub title: String,
    pub message: String,
    /// The confirm button's verb (`Delete`, `Discard`, `Quit`).
    pub verb: String,
    /// Paint the verb in `error`.
    pub danger: bool,
    /// Focus is on the confirm button (vs `Cancel`).
    pub confirm_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceItem {
    pub id: String,
    pub label: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOverlay {
    pub title: String,
    pub message: String,
    pub choices: Vec<ChoiceItem>,
    pub selected: usize,
}

/// A row of any filterable list (palette, file picker, tabs, branches, workspaces…).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub label: String,
    /// Dim text after the label (a path, `remote`, an upstream).
    pub detail: String,
    /// Right-aligned chord (palette).
    pub hint: String,
    /// `✓` / current-item marker.
    pub checked: bool,
    /// Opens a submenu (`›`).
    pub has_children: bool,
    /// Char indices of `label` matched by the fuzzy query (painted `accent`).
    pub matched: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListKind {
    Palette,
    Files,
    Tabs,
    Branches,
    Workspaces,
    Servers,
    Locations,
    Symbols,
    Stashes,
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOverlay {
    pub kind: ListKind,
    pub title: String,
    pub query: TextField,
    /// Palette submenu trail: `Git › Branch`.
    pub trail: Vec<String>,
    pub items: Vec<ListItem>,
    pub selected: usize,
    pub scroll: usize,
    /// Shown when `items` is empty.
    pub empty: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOverlay {
    pub scope: SearchScope,
    pub query: TextField,
    /// Some when the replace row is open (`Tab`).
    pub replace: Option<TextField>,
    pub replace_focused: bool,
    pub options: SearchOptions,
    /// In-file: `3 of 17`; project: `17 results in 4 files`; or an error/`no results`.
    pub summary: String,
    pub error: bool,
    /// Project scope: grouped results (file headers + hits); empty for in-file.
    pub groups: Vec<SearchFileGroup>,
    /// Flat index over visible (header + hit) rows.
    pub selected: usize,
    pub scroll: usize,
    pub scanning: bool,
    /// Context lines around the selected hit (project scope), the hit line marked.
    pub preview: Vec<(usize, StyledLine)>,
    pub preview_hit: Option<SearchMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemRow {
    pub rel: String,
    pub diagnostic: Diagnostic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemsOverlay {
    pub title: String,
    pub rows: Vec<ProblemRow>,
    pub selected: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpOverlay {
    pub sections: Vec<HelpSection>,
    pub scroll: usize,
}

/// `Ctrl+K`: a bottom strip of every key for the current pane, multi-column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPeekOverlay {
    pub scope: KeyScope,
    pub sections: Vec<HelpSection>,
}

/// One row of a right-click floating context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub label: String,
    /// Optional dim shortcut hint on the right (e.g. `"a"`, `"r"`, `"d"`, `"⌘C"`).
    pub shortcut: String,
    pub enabled: bool,
    pub danger: bool,
    /// Draw a subtle 1-row separator rule above this item.
    pub separator_before: bool,
}

/// Floating right-click context menu anchored at `(x, y)` (no full-screen dim scrim).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuOverlay {
    /// Anchor screen cell (pointer column, row).
    pub x: u16,
    pub y: u16,
    pub items: Vec<ContextMenuItem>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OverlayState {
    Prompt(PromptOverlay),
    Confirm(ConfirmOverlay),
    Choice(ChoiceOverlay),
    List(ListOverlay),
    Search(SearchOverlay),
    Problems(ProblemsOverlay),
    Help(HelpOverlay),
    KeyPeek(KeyPeekOverlay),
    /// Completion popup anchored at the caret (screen cell of the caret given by `ui`).
    Completion { items: Vec<CompletionItem>, selected: usize },
    /// Hover documentation / problem detail card near the caret.
    Hover { title: String, lines: Vec<String> },
    /// Right-click floating context menu anchored at pointer cell.
    ContextMenu(ContextMenuOverlay),
}

// ═══════════════════════════════════════════════════════════════════════════
// HitMap — what `ui::render` returns: clickable regions + viewport sizes.
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HitTarget {
    SidebarTab(SidebarView),
    /// Index into the active sidebar body's `rows`.
    SidebarRow(usize),
    /// Index into `SidebarBody::Servers { items, .. }`.
    ServerRow(usize),
    /// Clicking `▾ N` / `▸ N` on a host card toggles its nested LXC containers.
    ServerToggleExpand(usize),
    /// Clickable sort toggle (`Name` / `Size`) in the Explorer header.
    TreeSortToggle,
    CollapseAll,
    /// The project name row (opens the workspace switcher).
    ProjectName,
    CommitMessage,
    CommitButton,
    SyncButton,
    ExtensionsQuery,
    /// The 1-column sidebar divider (drag to resize).
    Divider,
    NavBack,
    NavForward,
    /// Index into `TabStripState::tabs`.
    Tab(usize),
    TabClose(usize),
    MarkdownToggle,
    /// The editor's text area; the region's `area` is the text origin.
    /// Row `r` of the area is `EditorView::rows[r]`.
    EditorText,
    /// Gutter of visual row `r` (fold marker click toggles the fold).
    EditorGutter(usize),
    /// Scrollbar column (drag scrolls).
    EditorScrollbar,
    /// Index into the page's rows (diff rows, graph rows, settings rows, servers).
    PageRow(usize),
    SettingsScope,
    StatusServer,
    StatusSearch,
    StatusBranch,
    StatusSync,
    StatusChanges,
    StatusProblems,
    StatusDirty,
    StatusCursor,
    StatusHint(Action),
    /// Index into the top overlay's list/choices.
    OverlayItem(usize),
    /// Confirm modal buttons.
    OverlayConfirm,
    OverlayCancel,
    /// Inside the top overlay's panel (swallows clicks).
    OverlayPanel,
    /// The scrim around the top overlay (click dismisses).
    OverlayBackdrop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitRegion {
    pub area: Rect,
    pub target: HitTarget,
}

/// Sizes `ui` actually used this frame, so `app` can window lists and keep the
/// cursor visible before the next frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Viewports {
    /// Rows available to the sidebar body's list.
    pub sidebar_list: u16,
    /// Full sidebar panel rect (including empty area below rows, for wheel scroll hit-testing).
    pub sidebar_rect: Rect,
    /// Scrollable viewport rect of the editor tab bar (between nav arrows and markdown toggle).
    pub tabs_rect: Rect,
    /// Total virtual column width of all tabs in the tab bar.
    pub tabs_content_width: u16,
    /// Editor text area (excludes gutter, tracks, scrollbar) as last drawn: its gutter
    /// was sized for the file then shown.
    pub editor_text: Rect,
    /// Editor slot body below tabs and breadcrumbs (gutter + text + tracks): the next
    /// file's text area is this minus that file's own gutter.
    pub editor_body: Rect,
    /// Rows available to an editor-slot page's list (diff/graph/settings/markdown).
    pub page_list: u16,
    /// Rows available to the top overlay's list.
    pub overlay_list: u16,
    /// Whole terminal.
    pub screen: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HitMap {
    /// In paint order; later regions are on top.
    pub regions: Vec<HitRegion>,
    pub viewports: Viewports,
}

impl HitMap {
    pub fn push(&mut self, area: Rect, target: HitTarget) {
        if area.width > 0 && area.height > 0 {
            self.regions.push(HitRegion { area, target });
        }
    }

    /// Topmost region containing (column, row).
    pub fn hit(&self, column: u16, row: u16) -> Option<&HitRegion> {
        self.regions.iter().rev().find(|r| {
            column >= r.area.x
                && column < r.area.x.saturating_add(r.area.width)
                && row >= r.area.y
                && row < r.area.y.saturating_add(r.area.height)
        })
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Glyphs — the exact characters druk draws.
// ═══════════════════════════════════════════════════════════════════════════

pub mod glyphs {
    pub const ACTIVE_TAB: &str = "▎";
    pub const DIRTY: &str = "●";
    pub const CLOSE: &str = "×";
    pub const ERROR: &str = "●";
    pub const WARNING: &str = "▲";
    pub const INFO: &str = "○";
    pub const NAV_BACK: &str = "←";
    pub const NAV_FORWARD: &str = "→";
    pub const OVERFLOW_BEFORE: &str = "‹";
    pub const OVERFLOW_AFTER: &str = "›";
    pub const DIR_CLOSED: &str = "▸";
    pub const DIR_OPEN: &str = "▾";
    pub const COLLAPSE_ALL: &str = "▴";
    pub const SYMLINK: &str = "↗";
    pub const CRUMB: &str = " › ";
    pub const CRUMB_GAP: &str = "   ·   ";
    pub const BRANCH: &str = "⎇";
    pub const AHEAD: &str = "↑";
    pub const BEHIND: &str = "↓";
    pub const CHANGED: &str = "~";
    pub const UNSAVED: &str = "● unsaved";
    pub const MESSAGE: &str = "✎ ";
    pub const COMMIT: &str = "✓ Commit";
    pub const COMMIT_BUSY: &str = "⋯ Commit";
    pub const SYNC: &str = "⇅ sync";
    pub const PUBLISH: &str = "⇡ publish";
    pub const STAGE: &str = "+";
    pub const UNSTAGE: &str = "−";
    pub const REVIEW: &str = "◆";
    pub const MARKDOWN: &str = "¶";
    pub const MD_PREVIEW: &str = "¶ preview";
    pub const MD_SOURCE: &str = "¶ source";
    pub const NO_FILES: &str = "  no open files";
    pub const INDENT_GUIDE: &str = "│";
    pub const GIT_BAR: &str = "▎";
    pub const GIT_DELETED: &str = "▁";
    pub const SCROLL_THUMB: &str = "┃";
    pub const SUBMENU: &str = "›";
    pub const CHECK: &str = "✓";
    pub const ELLIPSIS: &str = "…";
    pub const GAP: &str = "⋯";
    pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
}
