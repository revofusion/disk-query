//! `App`: the one authoritative state of a running editor, plus the small value types
//! the controllers (`workspace`, `keyboard`, `actions`, `overlays`, …) share.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use crate::app::keymap::Keymap;
use crate::core;
use crate::core::extensions::LoadedExtensions;
use crate::editor::{Document, HighlightCache, Highlighted, LanguageRegistry, VimMachine};
use crate::types::*;

/// Where this instance reads and writes its files (overridable for tests).
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub sessions_file: PathBuf,
    pub review_file: PathBuf,
    pub user_extensions: PathBuf,
}

impl AppPaths {
    pub fn standard() -> Self {
        AppPaths {
            config_file: core::config::user_config_file(),
            sessions_file: core::config::sessions_file(),
            review_file: core::config::review_file(),
            user_extensions: core::config::user_extensions_dir(),
        }
    }

    /// Everything under one directory (tests).
    pub fn under(dir: &Path) -> Self {
        AppPaths {
            config_file: dir.join("config.json"),
            sessions_file: dir.join("sessions.json"),
            review_file: dir.join("review.json"),
            user_extensions: dir.join("extensions"),
        }
    }
}

pub(crate) type ConflictRange = (usize, usize, usize);
pub(crate) type SearchPreviewCache = (PathBuf, usize, Vec<(usize, StyledLine)>);

/// One open file.
pub(crate) struct Buffer {
    pub doc: Document,
    pub meta: FileMeta,
    pub scroll: EditorScroll,
    pub lang: LanguageInfo,
    pub hl: HighlightCache,
    pub git_marks: Vec<GitLineMark>,
    /// Version last sent to the language servers.
    pub lsp_version: u64,
    /// Rendered-markdown scroll.
    pub md_scroll: usize,
    /// Cached parsed markdown blocks keyed by `doc.version()`.
    pub md_cache: Option<(u64, Vec<MarkdownBlock>)>,
    /// Cached merge-conflict ranges keyed by `doc.version()`.
    pub conflicts_cache: Option<(u64, Vec<ConflictRange>)>,
    /// The file changed on disk under unsaved edits.
    pub disk_changed: bool,
    /// (doc version, dirty) — `dirty` compares whole texts, so it is cached per version.
    pub dirty_cache: std::cell::Cell<Option<(u64, bool)>>,
}

impl Buffer {
    pub fn new(doc: Document, meta: FileMeta, lang: LanguageInfo) -> Self {
        Buffer {
            doc,
            meta,
            scroll: EditorScroll::default(),
            lang,
            hl: HighlightCache::new(),
            git_marks: Vec::new(),
            lsp_version: 0,
            md_scroll: 0,
            md_cache: None,
            conflicts_cache: None,
            disk_changed: false,
            dirty_cache: std::cell::Cell::new(None),
        }
    }

    pub fn dirty(&self) -> bool {
        let v = self.doc.version();
        if let Some((at, dirty)) = self.dirty_cache.get()
            && at == v
        {
            return dirty;
        }
        let dirty = self.doc.text() != self.meta.saved;
        self.dirty_cache.set(Some((v, dirty)));
        dirty
    }

    /// Record `text` as what is on disk now.
    pub fn set_saved(&mut self, text: String, mtime: u64) {
        self.meta.saved = text;
        self.meta.mtime = mtime;
        self.disk_changed = false;
        self.dirty_cache.set(None);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiffSource {
    Working(Option<Vec<PathBuf>>),
    Commit(String),
    Compare(String),
    PullRequest(Box<PrInfo>),
}

pub(crate) struct DiffPage {
    pub source: DiffSource,
    pub doc: Option<DiffDoc>,
    pub rows: Vec<DiffRow>,
    pub layout: Option<DiffLayout>,
    pub scroll: usize,
    pub cursor: usize,
    pub request: u64,
    /// Where Esc goes back to.
    pub back: Option<TabId>,
}

#[derive(Default)]
pub(crate) struct GraphPage {
    pub rows: Vec<CommitRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub loading: bool,
    pub request: u64,
}

#[derive(Default)]
pub(crate) struct SettingsPage {
    pub scope: ConfigScope,
    pub cursor: usize,
    pub scroll: usize,
}

#[derive(Default)]
pub(crate) struct LspPage {
    pub cursor: usize,
    pub scroll: usize,
}

#[derive(Default)]
pub(crate) struct TreeUi {
    pub expanded: HashSet<PathBuf>,
    pub rows: Vec<TreeNode>,
    pub cursor: usize,
    pub scroll: usize,
    /// Range-mark anchor (Shift+↑/↓).
    pub anchor: Option<usize>,
    pub marked: Vec<PathBuf>,
    /// Picked up with x (cut) / c (copy).
    pub clip: Vec<PathBuf>,
    pub clip_cut: bool,
    /// Name vs SizeDesc sorting.
    pub sort: TreeSort,
    /// Cached `dq top` byte sizes keyed by absolute path.
    pub dir_sizes: HashMap<PathBuf, u64>,
    /// Cached directory listings for the active remote server.
    pub remote_children: HashMap<PathBuf, Vec<TreeNode>>,
}

#[derive(Default)]
pub(crate) struct ServersUi {
    pub entries: Vec<ServerEntry>,
    pub cursor: usize,
    pub scroll: usize,
    pub active_id: String,
    pub local_root: PathBuf,
    pub connecting: bool,
    pub ssh_section_collapsed: bool,
    /// Persistent remote directory cache keyed by `(server_id, dir_path)` for 0 ms expand.
    pub remote_dir_cache: HashMap<(String, PathBuf), Vec<TreeNode>>,
}

#[derive(Default)]
pub(crate) struct GitUi {
    pub repo: GitRepoState,
    /// Precomputed directory -> inherited highest-priority status (O(1) lookup per frame).
    pub dir_status: HashMap<PathBuf, FileStatus>,
    pub rows: Vec<ChangeRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub collapsed: HashSet<String>,
    pub message: TextField,
    pub editing: bool,
    pub history: Vec<String>,
    pub history_at: Option<usize>,
    pub busy: bool,
    pub loaded: bool,
    pub refreshing: bool,
    pub refresh_again: bool,
}

#[derive(Default)]
#[allow(dead_code)]
pub(crate) struct ReviewUi {
    pub notes: Vec<ReviewNote>,
    pub seen: HashSet<String>,
    pub cursor: usize,
    pub scroll: usize,
    pub collapsed: HashSet<PathBuf>,
    /// Note whose card is open under its line.
    pub card: Option<String>,
}

#[derive(Default)]
pub(crate) struct ExtUi {
    pub query: Option<TextField>,
    pub cursor: usize,
    pub scroll: usize,
    pub collapsed: HashSet<String>,
}

/// What a text prompt is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    GotoLine,
    Commit { amend: bool, then: CommitThen },
    NewBranch { from: Option<String> },
    RenameBranch(String),
    NewTag,
    NewWorktree,
    RemoteAddName,
    RemoteAddUrl(String),
    ReviewNote { kind: NoteKind, path: PathBuf, line: usize, end_line: usize },
    ReviewReply(String),
    WorkspaceOpen,
    WorkspaceSymbol,
    SettingText(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitThen {
    Nothing,
    Push,
    Sync,
}

pub(crate) struct Prompt {
    pub kind: PromptKind,
    pub title: String,
    pub field: TextField,
    pub error: Option<String>,
    pub history: Vec<String>,
    pub history_at: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfirmKind {
    Delete(Vec<PathBuf>),
    CloseDirty(Vec<TabId>),
    Quit,
    Discard(Vec<FileChange>),
    ReplaceProject { query: String, replacement: String, options: SearchOptions, paths: Vec<PathBuf> },
    UndoCommit,
    CommitAll { message: String, amend: bool, then: CommitThen },
    DropStash(String),
    RemoveRemote(String),
    RemoveWorktree(PathBuf),
    DeleteBranch { name: String, force: bool },
    MergeBranch(String),
    SwitchWorkspace(PathBuf),
}

pub(crate) struct Confirm {
    pub kind: ConfirmKind,
    pub view: ConfirmOverlay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChoiceKind {
    ReviewKind { path: PathBuf, line: usize, end_line: usize },
    DiskClash(PathBuf),
    Conflict(usize),
}

pub(crate) struct Choice {
    pub kind: ChoiceKind,
    pub view: ChoiceOverlay,
}

/// What a list row carries back when chosen.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Payload {
    Command(CommandItem),
    Path(PathBuf),
    Text(String),
    Tab(TabId),
    Hit(SearchMatch),
    Json(serde_json::Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListPurpose {
    Palette,
    OpenFile,
    SwitchTab,
    SwitchBranch,
    MergeBranch,
    DeleteBranch(bool),
    RenameBranch,
    NewBranchFrom,
    CompareBase,
    Workspace,
    WorktreeSwitch,
    WorktreeRemove,
    Locations,
    Stashes,
    FileHistory,
    DeleteTag,
    RemoveRemote,
    SettingPick(String),
    Servers,
}

pub(crate) struct ListEntry {
    pub item: ListItem,
    pub payload: Payload,
}

pub(crate) struct ListState {
    pub kind: ListKind,
    pub purpose: ListPurpose,
    pub title: String,
    pub query: TextField,
    pub entries: Vec<ListEntry>,
    /// (entry index, matched char indices) after filtering.
    pub filtered: Vec<(usize, Vec<usize>)>,
    pub selected: usize,
    pub scroll: usize,
    pub empty: String,
    /// Palette submenu stack: (trail label, children).
    pub stack: Vec<(String, Vec<CommandItem>)>,
    /// Waiting for a background list (files, branches).
    pub request: u64,
    pub loading: bool,
    /// True while `entries` holds dynamically-browsed external filesystem entries (`~` / `/...`).
    pub external_entries: bool,
}

pub(crate) struct SearchUi {
    pub scope: SearchScope,
    pub query: TextField,
    pub replace: Option<TextField>,
    pub replace_focused: bool,
    pub options: SearchOptions,
    /// In-file matches.
    pub matches: Vec<SearchMatch>,
    pub current: usize,
    pub groups: Vec<SearchFileGroup>,
    pub selected: usize,
    pub scroll: usize,
    pub scanning: bool,
    pub error: Option<String>,
    pub request: u64,
    pub cancel: Arc<AtomicBool>,
    pub debounce: Option<Instant>,
    pub path: Option<PathBuf>,
    /// Cached syntax-highlighted context lines for `(path, line)` in project search.
    pub preview_cache: Option<SearchPreviewCache>,
}

pub(crate) struct ProblemsUi {
    pub rows: Vec<ProblemRow>,
    pub selected: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum ContextMenuAction {
    NewFileIn(PathBuf),
    NewFolderIn(PathBuf),
    OpenWorkspaceRoot(PathBuf),
    OpenFile { path: PathBuf, preview: bool },
    CopyPath(PathBuf),
    CopyRelativePath(PathBuf),
    TreeCut(PathBuf),
    TreeCopy(PathBuf),
    TreePaste(PathBuf),
    RenamePath(PathBuf),
    DeletePath(PathBuf),
    TabClose(TabId),
    TabCloseOthers(TabId),
    EditorCopy,
    EditorCut,
    EditorPaste,
    EditorFindInFile,
}

pub(crate) enum Overlay {
    Prompt(Prompt),
    Confirm(Confirm),
    Choice(Choice),
    List(Box<ListState>),
    Search(Box<SearchUi>),
    Problems(ProblemsUi),
    Help { scroll: usize },
    Completion { items: Vec<CompletionItem>, selected: usize },
    Hover { title: String, lines: Vec<String> },
    ContextMenu {
        x: u16,
        y: u16,
        entries: Vec<(ContextMenuItem, ContextMenuAction)>,
        selected: usize,
    },
}

/// Loaded quick-look preview content (loaded once when `PreviewTarget.path` changes).
pub(crate) enum PreviewCache {
    File { doc: Box<Document>, hl: Highlighted },
    Dir(Vec<TreeNode>),
    Image(String),
}

/// Tree quick-look target (Space).
pub(crate) struct PreviewTarget {
    pub path: PathBuf,
    pub scroll: usize,
    pub cached: PreviewCache,
}

/// Cache key for the projected `EditorSlot::Editor` so sidebar scrolling skips
/// `build_view`, conflict scanning, and highlight lookup completely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditorSlotKey {
    pub path: PathBuf,
    pub doc_version: u64,
    pub cursor: CursorPos,
    pub selection: Option<Selection>,
    pub folds_collapsed: usize,
    pub scroll: EditorScroll,
    pub size: (u16, u16),
    pub focused: bool,
    pub wrap: bool,
    pub tab_size: u8,
    pub cursor_style: CursorStyle,
    pub vim_mode: Option<VimMode>,
    pub deco_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drag {
    Divider,
    /// `grab`: track rows between the thumb's top and the pointer when pressed.
    Scrollbar { grab: usize },
    Select,
}

/// In-flight request ids per kind (stale replies are dropped).
#[derive(Debug, Default)]
pub(crate) struct Requests {
    pub next: u64,
    pub files: u64,
    pub branches: u64,
    pub graph: u64,
    pub pr: u64,
    pub hover: u64,
    pub locations: u64,
    pub completion: u64,
    pub servers: u64,
    pub server_probe: u64,
    pub server_connect: u64,
    pub remote_dir: u64,
    pub remote_file: u64,
    pub dir_sizes: u64,
}

/// The whole editor.
pub struct App {
    pub(crate) root: PathBuf,
    pub(crate) mode: EntryMode,
    pub(crate) paths: AppPaths,
    /// Optional home directory override (used in tests for isolated `~` expansion).
    pub(crate) home_override: Option<PathBuf>,
    pub(crate) tx: Sender<AppEvent>,
    /// Write session/config/review files (false in some tests).
    pub(crate) persist: bool,

    // ── settings ──
    pub(crate) user_config: Config,
    pub(crate) project_layer: PartialConfig,
    pub(crate) config: Config,
    pub(crate) keymap: Keymap,
    pub(crate) registry: LanguageRegistry,
    pub(crate) extensions: LoadedExtensions,
    pub(crate) themes: Vec<Theme>,
    pub(crate) icon_themes: Vec<IconTheme>,
    pub(crate) theme: Arc<ResolvedTheme>,
    /// Palette hover preview of a theme / icon theme.
    pub(crate) theme_preview: Option<String>,
    pub(crate) icon_preview: Option<String>,

    // ── layout ──
    pub(crate) sidebar_visible: bool,
    pub(crate) sidebar_view: SidebarView,
    pub(crate) focus: Focus,
    pub(crate) screen: (u16, u16),
    pub(crate) hit: HitMap,
    pub(crate) last_view: Option<EditorView>,
    pub(crate) editor_slot_cache: Option<(EditorSlotKey, EditorView)>,
    pub(crate) deco_gen: u64,
    pub(crate) keymap_gen: u64,
    pub(crate) hints_cache: Option<(u64, KeyScope, bool, Vec<Hint>)>,
    pub(crate) mouse: Option<(u16, u16)>,
    pub(crate) hover_target: Option<HitTarget>,
    pub(crate) drag: Option<Drag>,
    pub(crate) last_click: Option<(Instant, HitTarget)>,

    // ── panes ──
    pub(crate) tree: TreeUi,
    pub(crate) git: GitUi,
    pub(crate) review: ReviewUi,
    pub(crate) ext: ExtUi,
    pub(crate) servers: ServersUi,

    // ── workspace ──
    pub(crate) tabs: Vec<TabId>,
    pub(crate) tab_scroll_x: u16,
    pub(crate) active: Option<TabId>,
    pub(crate) preview_tab: Option<PathBuf>,
    pub(crate) rendered: HashSet<PathBuf>,
    pub(crate) buffers: HashMap<PathBuf, Buffer>,
    pub(crate) closed: Vec<TabId>,
    pub(crate) back: Vec<TabId>,
    pub(crate) forward: Vec<TabId>,
    pub(crate) diff_pages: HashMap<PageKind, DiffPage>,
    pub(crate) graph: GraphPage,
    pub(crate) settings: SettingsPage,
    pub(crate) lsp_page: LspPage,
    pub(crate) preview: Option<PreviewTarget>,
    pub(crate) vim: VimMachine,
    pub(crate) notice: Option<String>,

    // ── overlays ──
    pub(crate) overlays: Vec<Overlay>,
    pub(crate) peek: bool,
    pub(crate) search_memory: HashMap<SearchScope, SearchMemory>,
    pub(crate) prompt_history: HashMap<String, Vec<String>>,

    // ── status / background ──
    pub(crate) status: Option<StatusMessage>,
    pub(crate) busy: Option<BusyState>,
    pub(crate) req: Requests,
    pub(crate) file_list: Option<Vec<String>>,
    pub(crate) lsp: Option<core::lsp::LspManager>,
    pub(crate) lsp_states: BTreeMap<String, String>,
    pub(crate) lsp_logs: BTreeMap<String, Vec<String>>,
    pub(crate) lsp_change_due: Option<Instant>,
    pub(crate) diagnostics: HashMap<PathBuf, BTreeMap<String, Vec<Diagnostic>>>,
    pub(crate) problem_card: Option<Diagnostic>,
    pub(crate) watchers: Vec<Box<dyn std::any::Any + Send>>,
    pub(crate) osc52: Option<String>,
    pub(crate) git_compare_base: Option<String>,
    pub(crate) last_pr: Option<PrInfo>,
    pub(crate) quit: bool,
}

impl App {
    // ── small shared helpers ──

    pub(crate) fn say(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage { text: text.into(), tone: Tone::Info });
    }

    pub(crate) fn warn(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage { text: text.into(), tone: Tone::Warn });
    }

    pub(crate) fn error(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage { text: text.into(), tone: Tone::Error });
    }

    pub(crate) fn next_request(&mut self) -> u64 {
        self.req.next += 1;
        self.req.next
    }

    pub(crate) fn bump_deco(&mut self) {
        self.deco_gen = self.deco_gen.wrapping_add(1);
    }

    pub(crate) fn active_server(&self) -> Option<&ServerEntry> {
        self.servers.entries.iter().find(|s| s.id == self.servers.active_id)
    }

    pub(crate) fn active_server_label(&self) -> String {
        self.active_server()
            .map(|s| s.label.clone())
            .unwrap_or_else(|| "local".to_string())
    }

    pub(crate) fn remote_host(&self) -> Option<&str> {
        self.active_server().and_then(|s| s.host.as_deref())
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.remote_host().is_some()
    }

    /// Run `work` on a worker thread; its result comes back as an `AppEvent::Bg`.
    pub(crate) fn spawn<F>(&self, work: F)
    where
        F: FnOnce() -> Option<BgMessage> + Send + 'static,
    {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Some(msg) = work() {
                let _ = tx.send(AppEvent::Bg(Box::new(msg)));
            }
        });
    }

    pub(crate) fn set_busy(&mut self, label: impl Into<String>) {
        self.busy = Some(BusyState { label: label.into(), done: None, total: None, frame: 0 });
    }

    /// `rel` of a path under the root (`/`-separated), or the path itself.
    pub(crate) fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().into_owned())
    }

    pub(crate) fn root_name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.to_string_lossy().into_owned())
    }

    /// The path of the active file tab.
    pub fn active_path(&self) -> Option<&PathBuf> {
        match &self.active {
            Some(TabId::File(p)) => Some(p),
            _ => None,
        }
    }

    pub(crate) fn active_page(&self) -> Option<PageKind> {
        match &self.active {
            Some(TabId::Page(k)) => Some(*k),
            _ => None,
        }
    }

    pub(crate) fn active_buffer(&self) -> Option<&Buffer> {
        self.active_path().and_then(|p| self.buffers.get(p))
    }

    pub(crate) fn active_buffer_mut(&mut self) -> Option<&mut Buffer> {
        let p = self.active_path()?.clone();
        self.buffers.get_mut(&p)
    }

    pub(crate) fn vim_on(&self) -> bool {
        self.config.vim
    }

    /// Is the editor (a file, not a page or the rendered view) taking keys?
    pub(crate) fn editor_typing(&self) -> bool {
        self.focus == Focus::Editor
            && self.overlays.is_empty()
            && self.active_buffer().is_some()
            && !self.is_rendered_active()
    }

    pub(crate) fn is_rendered_active(&self) -> bool {
        self.active_path().is_some_and(|p| self.rendered.contains(p) && is_markdown(p))
    }

    /// Whether the app asked to exit.
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// The status-bar message (tests).
    pub fn status_text(&self) -> Option<&str> {
        self.status.as_ref().map(|s| s.text.as_str())
    }

    /// The text of an open buffer (tests).
    pub fn buffer_text(&self, path: &Path) -> Option<String> {
        self.buffers.get(path).map(|b| b.doc.text())
    }

    /// Open tab ids, in strip order (tests).
    pub fn tab_ids(&self) -> &[TabId] {
        &self.tabs
    }

    pub fn active_tab(&self) -> Option<&TabId> {
        self.active.as_ref()
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn sidebar_view(&self) -> SidebarView {
        self.sidebar_view
    }

    pub fn sidebar_visible(&self) -> bool {
        self.sidebar_visible
    }

    pub fn overlay_count(&self) -> usize {
        self.overlays.len()
    }

    pub fn peeking(&self) -> bool {
        self.peek
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn set_hitmap(&mut self, hit: HitMap) {
        self.hit = hit;
    }

    pub fn take_osc52(&mut self) -> Option<String> {
        self.osc52.take()
    }

    pub fn tree_sort(&self) -> TreeSort {
        self.tree.sort
    }

    pub fn active_server_id(&self) -> &str {
        &self.servers.active_id
    }

    #[doc(hidden)]
    pub fn set_home_override(&mut self, home: PathBuf) {
        self.home_override = Some(home);
    }
}

pub(crate) fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("md" | "markdown" | "mdx")
    )
}

pub(crate) fn basename(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(crate) fn field(value: &str) -> TextField {
    TextField { value: value.to_string(), cursor: value.chars().count(), placeholder: String::new() }
}

pub(crate) fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}
