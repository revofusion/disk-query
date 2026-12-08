//! Startup, tabs and buffers: open/close/pin/reopen, history, saving (trim, format,
//! clash detection), disk sync, path remapping, sessions, themes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use crate::app::keymap::Keymap;
use crate::app::state::*;
use crate::core;
use crate::editor::{Document, LanguageRegistry, VimMachine};
use crate::types::*;
use crate::ui;

pub(crate) const CLASH_CHANGED: &str = "Changed on disk with unsaved edits: ";
pub(crate) const CLASH_DELETED: &str = "Deleted on disk with unsaved edits: ";
/// Label prefix of the formatter's `BulkDone` (never shown).
pub(crate) const FORMAT_TAG: &str = "\u{1}format:";

/// `DQ_TUI_OS_APPEARANCE`, then the OS (macOS dark mode / GNOME colour scheme).
fn light_appearance() -> bool {
    if let Ok(v) = std::env::var("DQ_TUI_OS_APPEARANCE") {
        return v.trim().eq_ignore_ascii_case("light");
    }
    if cfg!(target_os = "macos") {
        return std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| !(o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "Dark"))
            .unwrap_or(false);
    }
    if cfg!(target_os = "linux")
        && let Ok(o) = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
        && o.status.success()
    {
        let v = String::from_utf8_lossy(&o.stdout);
        if v.contains("prefer-light") {
            return true;
        }
    }
    false
}

impl App {
    /// Start an editor on `target` with the standard config paths.
    pub fn new(target: Target, mode: EntryMode, tx: Sender<AppEvent>) -> App {
        App::with_paths(target, mode, tx, AppPaths::standard(), true)
    }

    /// Start an editor reading/writing its files under `paths`. With `persist` false,
    /// nothing is written to the config/session/review files and no watchers start.
    pub fn with_paths(target: Target, mode: EntryMode, tx: Sender<AppEvent>, paths: AppPaths, persist: bool) -> App {
        let root = target.root_dir.clone();
        let user_config = core::config::load_user_config(&paths.config_file);
        let project_layer = core::config::load_project_config(&root);
        let config = core::config::resolve(&user_config, &project_layer);
        let keymap = Keymap::resolve(&config.keybindings);
        let mut app = App {
            root: root.clone(),
            mode,
            paths,
            home_override: None,
            tx,
            persist,
            user_config,
            project_layer,
            config,
            keymap,
            registry: LanguageRegistry::default(),
            extensions: Default::default(),
            themes: Vec::new(),
            icon_themes: Vec::new(),
            theme: Arc::new(ui::theme::resolve(&ui::theme::github_dark(), false, None)),
            theme_preview: None,
            icon_preview: None,
            sidebar_visible: mode == EntryMode::Folder,
            sidebar_view: SidebarView::Files,
            focus: Focus::Tree,
            screen: crossterm::terminal::size().unwrap_or((120, 36)),
            hit: HitMap::default(),
            last_view: None,
            editor_slot_cache: None,
            deco_gen: 0,
            keymap_gen: 0,
            hints_cache: None,
            mouse: None,
            hover_target: None,
            drag: None,
            last_click: None,
            tree: TreeUi::default(),
            git: GitUi::default(),
            review: ReviewUi::default(),
            ext: ExtUi::default(),
            servers: ServersUi {
                entries: vec![ServerEntry {
                    id: "local".into(),
                    label: if cfg!(target_os = "macos") { "This Mac" } else { "local" }.into(),
                    host: None,
                    root: root.to_string_lossy().into_owned(),
                    source: ServerSource::Local,
                    status: ServerStatus::Local,
                    disk_summary: None,
                    dq_available: true,
                    containers: Vec::new(),
                    containers_expanded: false,
                }],
                cursor: 0,
                scroll: 0,
                active_id: "local".into(),
                local_root: root.clone(),
                connecting: false,
                ssh_section_collapsed: true,
                remote_dir_cache: HashMap::new(),
            },
            tabs: Vec::new(),
            tab_scroll_x: 0,
            active: None,
            preview_tab: None,
            rendered: HashSet::new(),
            buffers: HashMap::new(),
            closed: Vec::new(),
            back: Vec::new(),
            forward: Vec::new(),
            diff_pages: HashMap::new(),
            graph: GraphPage::default(),
            settings: SettingsPage::default(),
            lsp_page: LspPage::default(),
            preview: None,
            vim: VimMachine::new(),
            notice: None,
            overlays: Vec::new(),
            peek: false,
            search_memory: HashMap::new(),
            prompt_history: HashMap::new(),
            status: None,
            busy: None,
            req: Requests::default(),
            file_list: None,
            lsp: None,
            lsp_states: Default::default(),
            lsp_logs: Default::default(),
            lsp_change_due: None,
            diagnostics: HashMap::new(),
            problem_card: None,
            watchers: Vec::new(),
            osc52: None,
            git_compare_base: None,
            last_pr: None,
            quit: false,
        };
        app.load_extensions();
        app.apply_theme();
        let problems = app.keymap.problems();
        if let Some(first) = problems.first() {
            app.warn(first.clone());
        }

        // Session (folder mode only), then the CLI target.
        if mode == EntryMode::Folder {
            let session = core::session::load_session(&app.paths.sessions_file, &root);
            app.sidebar_visible = session.sidebar;
            app.tree.expanded = session.expanded.iter().map(PathBuf::from).collect();
            app.refresh_tree();
            for tab in &session.tabs {
                let path = PathBuf::from(tab);
                if path.exists() && !app.tabs.contains(&TabId::File(path.clone())) {
                    if core::fs::is_image(&path) {
                        app.tabs.push(TabId::File(path));
                    } else if let Ok(buf) = app.load_buffer(&path) {
                        app.buffers.insert(path.clone(), buf);
                        app.tabs.push(TabId::File(path));
                    }
                }
            }
            let active = session
                .active_path
                .map(|p| TabId::File(PathBuf::from(p)))
                .filter(|id| app.tabs.contains(id))
                .or_else(|| app.tabs.first().cloned());
            if let Some(TabId::File(p)) = &active {
                app.reveal(&p.clone());
                if app.config.markdown_preview && is_markdown(p) {
                    app.rendered.insert(p.clone());
                }
            }
            app.active = active;
            app.focus = if app.active.is_some() { Focus::Editor } else { Focus::Tree };
            if !app.sidebar_visible && app.active.is_none() {
                app.focus = Focus::Editor;
            }
        } else {
            app.refresh_tree();
        }
        if let Some(file) = target.open_file.clone() {
            if app.open_file(&file, false) {
                if let Some(line) = target.line {
                    app.goto_pos(line, target.col.unwrap_or(0));
                }
            }
            if mode == EntryMode::SingleFile {
                app.sidebar_visible = false;
                app.focus = Focus::Editor;
            }
        }
        if mode == EntryMode::Diffs {
            app.sidebar_visible = false;
            app.open_diff_page(PageKind::AllChanges, DiffSource::Working(None), None);
            app.focus = Focus::Editor;
        }

        // Review notes + background state.
        app.review.notes = core::review::load_notes(&app.paths.review_file, &root);
        app.review.seen = app.review.notes.iter().map(|n| n.id.clone()).collect();
        app.refresh_git();
        if app.persist {
            if let Some(w) = core::fs::watch_tree(&root, app.tx.clone()) {
                app.watchers.push(w);
            }
            if let Some(w) = core::review::watch_notes(&app.paths.review_file, app.tx.clone()) {
                app.watchers.push(w);
            }
            if app.config.lsp {
                app.start_lsp();
            }
            app.refresh_servers();
            app.request_dir_sizes(&root);
        }
        app
    }

    // ── extensions / themes ──

    pub(crate) fn load_extensions(&mut self) {
        let disabled = self.config.disabled_extensions.clone();
        self.extensions = core::extensions::load_extensions(
            &self.paths.user_extensions,
            &core::config::project_extensions_dir(&self.root),
            &disabled,
        );
        let mut registry = LanguageRegistry::builtin();
        for ext in self.extensions.extensions.iter().filter(|e| !e.disabled && !e.builtin) {
            for lang in &ext.manifest.languages {
                registry.register(lang);
            }
        }
        self.registry = registry;
        let mut themes = ui::theme::builtin_themes();
        let fallback = themes.first().cloned().unwrap_or_else(ui::theme::github_dark);
        for t in core::extensions::themes(&self.extensions, &fallback) {
            if !themes.iter().any(|x| x.id == t.id) {
                themes.push(t);
            }
        }
        self.themes = themes;
        let mut icons = ui::icons::builtin_icon_themes();
        for t in core::extensions::icon_themes(&self.extensions) {
            if !icons.iter().any(|x| x.id == t.id) {
                icons.push(t);
            }
        }
        self.icon_themes = icons;
        // Re-detect languages of open buffers.
        let registry = self.registry.clone();
        for (path, buf) in self.buffers.iter_mut() {
            buf.lang = registry.detect(path);
            buf.hl.invalidate();
            buf.md_cache = None;
        }
        self.bump_deco();
        if let Some(first) = self.extensions.problems.first() {
            let msg = format!("Extension problem in {}: {}", first.source, first.reason);
            self.warn(msg);
        }
    }

    /// The theme id the config asks for right now.
    pub(crate) fn wanted_theme(&self) -> String {
        if let Some(p) = &self.theme_preview {
            return p.clone();
        }
        if self.config.theme_sync && !self.project_layer.contains_key("theme") {
            return if light_appearance() { self.config.theme_light.clone() } else { self.config.theme_dark.clone() };
        }
        self.config.theme.clone()
    }

    pub(crate) fn wanted_icons(&self) -> String {
        if let Some(p) = &self.icon_preview {
            return p.clone();
        }
        if self.config.icon_theme_sync && !self.project_layer.contains_key("iconTheme") {
            return if light_appearance() {
                self.config.icon_theme_light.clone()
            } else {
                self.config.icon_theme_dark.clone()
            };
        }
        self.config.icon_theme.clone()
    }

    pub(crate) fn apply_theme(&mut self) {
        let id = self.wanted_theme();
        let theme = self
            .themes
            .iter()
            .find(|t| t.id == id)
            .or_else(|| self.themes.first())
            .cloned()
            .unwrap_or_else(ui::theme::github_dark);
        let raw_icon_id = self.wanted_icons();
        let icon_id = if self.icon_preview.is_some() {
            if raw_icon_id == crate::types::AUTO_ICONS {
                ui::term_caps::resolve_icon_theme_id(&raw_icon_id)
            } else {
                raw_icon_id
            }
        } else {
            ui::term_caps::resolve_icon_theme_id(&raw_icon_id)
        };
        let icons = if icon_id == NO_ICONS {
            None
        } else {
            self.icon_themes.iter().find(|t| t.id == icon_id).cloned()
        };
        self.theme = Arc::new(ui::theme::resolve(&theme, self.config.transparent, icons));
    }

    pub(crate) fn theme_label(&self, id: &str) -> String {
        self.themes.iter().find(|t| t.id == id).map(|t| t.name.clone()).unwrap_or_else(|| id.to_string())
    }

    pub(crate) fn icon_label(&self, id: &str) -> String {
        if id == crate::types::AUTO_ICONS {
            return "Auto".into();
        }
        if id == NO_ICONS {
            return "None".into();
        }
        self.icon_themes.iter().find(|t| t.id == id).map(|t| t.name.clone()).unwrap_or_else(|| id.to_string())
    }

    /// Recompute the effective config after a layer changed, re-applying live state.
    pub(crate) fn reconfigure(&mut self) {
        let before = self.config.clone();
        self.config = core::config::resolve(&self.user_config, &self.project_layer);
        if before.keybindings != self.config.keybindings {
            self.keymap = Keymap::resolve(&self.config.keybindings);
            self.keymap_gen = self.keymap_gen.wrapping_add(1);
            if let Some(p) = self.keymap.problems().first() {
                let p = p.clone();
                self.warn(p);
            }
        }
        if before.tooltips != self.config.tooltips {
            self.keymap_gen = self.keymap_gen.wrapping_add(1);
        }
        if before.servers != self.config.servers {
            self.refresh_servers();
        }
        if before.show_sizes != self.config.show_sizes && self.config.show_sizes {
            let root = self.root.clone();
            self.request_dir_sizes(&root);
        }
        self.bump_deco();
        if before.disabled_extensions != self.config.disabled_extensions {
            self.load_extensions();
        }
        if before.show_dotfiles != self.config.show_dotfiles || before.respect_gitignore != self.config.respect_gitignore {
            self.servers.remote_dir_cache.clear();
            self.refresh_tree();
        }
        if before.git_panel_view != self.config.git_panel_view {
            self.rebuild_git_rows();
        }
        if before.vim != self.config.vim {
            if let Some(path) = self.active_path().cloned()
                && let Some(buf) = self.buffers.get_mut(&path)
            {
                self.vim.reset(&mut buf.doc);
            }
            self.vim = VimMachine::new();
        }
        if before.diff_view != self.config.diff_view {
            let kinds: Vec<PageKind> = self.diff_pages.keys().copied().collect();
            for k in kinds {
                self.rebuild_diff_rows(k);
            }
        }
        if before.lsp != self.config.lsp {
            if self.config.lsp {
                self.start_lsp();
            } else if let Some(mut lsp) = self.lsp.take() {
                lsp.shutdown();
                self.diagnostics.clear();
            }
        }
        self.apply_theme();
    }

    /// Save the user layer (config.json) or the project layer (.druk/settings.json).
    pub(crate) fn save_layer(&mut self, scope: ConfigScope) {
        if !self.persist {
            return;
        }
        let result = match scope {
            ConfigScope::User => core::config::save_user_config(&self.paths.config_file, &self.user_config),
            ConfigScope::Project => core::config::save_project_config(&self.root, &self.project_layer),
        };
        if let Err(e) = result {
            self.error(format!("Could not save settings: {e}"));
        }
    }

    /// Patch the user layer (`theme`, `vim`, …) and save it.
    pub(crate) fn patch_user(&mut self, key: &str, value: serde_json::Value) {
        let mut json = serde_json::to_value(&self.user_config).unwrap_or_default();
        if let Some(obj) = json.as_object_mut() {
            obj.insert(key.to_string(), value);
            if key == "theme" {
                obj.insert("themeSync".to_string(), serde_json::Value::Bool(false));
            } else if key == "iconTheme" {
                obj.insert("iconThemeSync".to_string(), serde_json::Value::Bool(false));
            }
        }
        let layer = core::config::parse_partial(&json);
        self.user_config = core::config::from_partial(&layer);
        self.reconfigure();
        self.save_layer(ConfigScope::User);
    }

    // ── language servers ──

    pub(crate) fn start_lsp(&mut self) {
        let mut servers: Vec<LanguageServerContribution> = Vec::new();
        for ext in self.extensions.extensions.iter().filter(|e| !e.disabled) {
            servers.extend(ext.manifest.language_servers.iter().cloned());
        }
        for (id, argv) in &self.config.lsp_servers {
            if argv.is_empty() {
                continue;
            }
            if let Some(s) = servers.iter_mut().find(|s| &s.id == id) {
                s.command = argv.clone();
            } else {
                servers.push(LanguageServerContribution {
                    id: id.clone(),
                    command: argv.clone(),
                    filetypes: vec![id.clone()],
                    ..Default::default()
                });
            }
        }
        let mut lsp = core::lsp::LspManager::new(&self.root, servers, self.tx.clone());
        for (path, buf) in self.buffers.iter_mut() {
            lsp.open(path, &buf.lang.id, &buf.doc.text());
            buf.lsp_version = buf.doc.version();
        }
        self.lsp = Some(lsp);
    }

    // ── buffers ──

    pub(crate) fn load_buffer(&self, path: &Path) -> Result<Buffer, ReadError> {
        let loaded = core::fs::read_text_file(path)?;
        let doc = Document::new(&loaded.text);
        let meta = FileMeta { path: path.to_path_buf(), saved: loaded.text, encoding: loaded.encoding, mtime: loaded.mtime };
        Ok(Buffer::new(doc, meta, self.registry.detect(path)))
    }

    /// Open `path` in a tab (a preview tab replaces the last preview tab). False when it
    /// could not be read (the reason goes to the status bar).
    pub fn open_file(&mut self, path: &Path, preview: bool) -> bool {
        self.notice = None;
        let path = path.to_path_buf();
        let image = core::fs::is_image(&path);
        if !self.buffers.contains_key(&path) && !image {
            if let Some(host) = self.remote_host().map(str::to_string) {
                let req = self.next_request();
                self.req.remote_file = req;
                let server_id = self.servers.active_id.clone();
                let p = path.clone();
                self.set_busy(format!("Opening {}", basename(&path)));
                self.spawn(move || {
                    let result = core::remote::read_text_file(&host, &p);
                    Some(BgMessage::RemoteFileLoaded { req, server_id, path: p, result })
                });
                return true;
            }
            match self.load_buffer(&path) {
                Ok(buf) => {
                    if let Some(lsp) = self.lsp.as_mut() {
                        lsp.open(&path, &buf.lang.id, &buf.meta.saved);
                    }
                    self.buffers.insert(path.clone(), buf);
                }
                Err(e) => {
                    self.error(format!("{}: {e}", basename(&path)));
                    return false;
                }
            }
        }
        self.activate_loaded_file(path, preview);
        true
    }

    pub(crate) fn activate_loaded_file(&mut self, path: PathBuf, preview: bool) {
        let id = TabId::File(path.clone());
        let fresh = !self.tabs.contains(&id);
        if fresh {
            let slot = self
                .preview_tab
                .as_ref()
                .and_then(|p| self.tabs.iter().position(|t| *t == TabId::File(p.clone())));
            match (preview, slot) {
                (true, Some(i)) => self.tabs[i] = id.clone(),
                _ => self.tabs.push(id.clone()),
            }
        }
        if preview {
            if let Some(prev) = self.preview_tab.clone()
                && prev != path
                && fresh
            {
                self.discard_buffer(&prev);
                self.rendered.remove(&prev);
            }
            if fresh || self.preview_tab.as_ref() == Some(&path) {
                self.preview_tab = Some(path.clone());
            }
        } else if self.preview_tab.as_ref() == Some(&path) {
            self.preview_tab = None;
        }
        if fresh && self.config.markdown_preview && is_markdown(&path) {
            self.rendered.insert(path.clone());
        }
        self.reveal(&path);
        self.activate(id);
        self.focus = Focus::Editor;
        self.bump_deco();
    }

    fn discard_buffer(&mut self, path: &Path) {
        if self.buffers.remove(path).is_some()
            && let Some(lsp) = self.lsp.as_mut()
        {
            lsp.close(path);
        }
        self.diagnostics.remove(path);
    }

    pub(crate) fn pin_tab(&mut self, path: &Path) {
        if self.preview_tab.as_deref() == Some(path) {
            self.preview_tab = None;
        }
    }

    /// Make `id` the active tab, recording history and auto-saving the file left.
    pub(crate) fn activate(&mut self, id: TabId) {
        if self.active.as_ref() == Some(&id) {
            return;
        }
        if let Some(prev) = self.active.take() {
            self.back.push(prev.clone());
            if self.back.len() > 100 {
                self.back.remove(0);
            }
            self.forward.clear();
            if let TabId::File(p) = &prev {
                self.auto_save_left(p);
            }
        }
        self.switch_to(id);
    }

    /// Activate without touching history (nav back/forward).
    fn switch_to(&mut self, id: TabId) {
        if let Some(TabId::File(p)) = &self.active.clone()
            && let Some(buf) = self.buffers.get_mut(p)
        {
            self.vim.reset(&mut buf.doc);
        }
        self.problem_card = None;
        self.active = Some(id);
        self.keep_active_tab_visible();
        self.request_line_marks();
    }

    /// Smoothly adjust `tab_scroll_x` so the active tab is fully inside the tab bar viewport.
    pub(crate) fn keep_active_tab_visible(&mut self) {
        let vw = self.hit.viewports.tabs_rect.width;
        let state = self.project_tabs();
        let Some(act) = state.active else {
            self.tab_scroll_x = 0;
            return;
        };
        let (x0, x1, total_w) = crate::ui::tabs::tab_span(&state.tabs, act);
        if vw == 0 {
            self.tab_scroll_x = self.tab_scroll_x.min(x0);
            return;
        }
        let max_scroll = total_w.saturating_sub(vw);
        if x0 < self.tab_scroll_x {
            self.tab_scroll_x = x0;
        } else if x1 > self.tab_scroll_x.saturating_add(vw) {
            self.tab_scroll_x = x1.saturating_sub(vw);
        }
        self.tab_scroll_x = self.tab_scroll_x.min(max_scroll);
    }

    /// Clamp `tab_scroll_x` after closing tabs so no blank trailing gap remains.
    pub(crate) fn clamp_tab_scroll(&mut self) {
        let vw = self.hit.viewports.tabs_rect.width;
        if vw == 0 {
            return;
        }
        let state = self.project_tabs();
        let (_, _, total_w) = crate::ui::tabs::tab_span(&state.tabs, 0);
        self.tab_scroll_x = self.tab_scroll_x.min(total_w.saturating_sub(vw));
    }

    pub(crate) fn nav(&mut self, back: bool) {
        loop {
            let target = if back { self.back.pop() } else { self.forward.pop() };
            let Some(target) = target else {
                self.warn(if back { "Nothing to go back to" } else { "Nothing to go forward to" });
                return;
            };
            if !self.tabs.contains(&target) {
                // Closed since: reopen files that still exist.
                if let TabId::File(p) = &target
                    && p.exists()
                {
                    let prev_back_len = self.back.len();
                    let prev_forward = self.forward.clone();
                    let cur = self.active.clone();
                    if self.open_file(&p.clone(), false) {
                        self.back.truncate(prev_back_len);
                        self.forward = prev_forward;
                        if let Some(c) = cur {
                            if back {
                                self.forward.push(c);
                            } else {
                                self.back.push(c);
                            }
                        }
                    }
                    return;
                }
                continue;
            }
            if let Some(cur) = self.active.take() {
                if back { self.forward.push(cur) } else { self.back.push(cur) }
            }
            self.switch_to(target.clone());
            if let TabId::File(p) = &target {
                self.reveal(&p.clone());
            }
            self.focus = Focus::Editor;
            return;
        }
    }

    pub(crate) fn dirty_paths(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                TabId::File(p) if self.buffers.get(p).is_some_and(|b| b.dirty()) => Some(p.clone()),
                _ => None,
            })
            .collect();
        out.dedup();
        out
    }

    /// Close a tab; a dirty file asks first unless `discard`.
    pub(crate) fn close_tab(&mut self, id: &TabId, discard: bool) {
        if !discard
            && let TabId::File(p) = id
            && self.buffers.get(p).is_some_and(|b| b.dirty())
        {
            self.confirm_close_dirty(vec![id.clone()]);
            return;
        }
        let Some(idx) = self.tabs.iter().position(|t| t == id) else { return };
        self.tabs.remove(idx);
        if self.active.as_ref() == Some(id) {
            let fallback = self.tabs.get(idx).or_else(|| idx.checked_sub(1).and_then(|i| self.tabs.get(i))).cloned();
            self.active = None;
            match fallback {
                Some(f) => self.switch_to(f),
                None => {
                    self.tab_scroll_x = 0;
                    if self.sidebar_visible {
                        self.focus = Focus::Tree;
                    }
                }
            }
        } else {
            self.clamp_tab_scroll();
        }
        match id {
            TabId::Page(kind) => {
                self.diff_pages.remove(kind);
                if *kind == PageKind::Graph {
                    self.graph = GraphPage::default();
                }
            }
            TabId::File(p) => {
                if self.preview_tab.as_ref() == Some(p) {
                    self.preview_tab = None;
                }
                self.rendered.remove(p);
                self.discard_buffer(&p.clone());
                self.closed.retain(|t| t != id);
                self.closed.push(id.clone());
            }
        }
    }

    pub(crate) fn close_tabs(&mut self, ids: Vec<TabId>, done: &str) {
        let dirty: Vec<TabId> = ids
            .iter()
            .filter(|t| matches!(t, TabId::File(p) if self.buffers.get(p).is_some_and(|b| b.dirty())))
            .cloned()
            .collect();
        if !dirty.is_empty() {
            self.confirm_close_dirty(ids);
            return;
        }
        for id in &ids {
            self.close_tab(id, true);
        }
        self.say(done);
    }

    pub(crate) fn reopen_tab(&mut self) {
        while let Some(id) = self.closed.pop() {
            if let TabId::File(p) = &id
                && p.exists()
            {
                self.open_file(&p.clone(), false);
                return;
            }
        }
        self.warn("No closed tab to reopen");
    }

    pub(crate) fn switch_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let n = self.tabs.len() as isize;
        let at = self.active.as_ref().and_then(|a| self.tabs.iter().position(|t| t == a)).unwrap_or(0) as isize;
        let next = ((at + delta) % n + n) % n;
        let id = self.tabs[next as usize].clone();
        if let TabId::File(p) = &id {
            self.reveal(&p.clone());
        }
        self.activate(id);
        self.focus = Focus::Editor;
    }

    pub(crate) fn open_page(&mut self, kind: PageKind) {
        let id = TabId::Page(kind);
        if !self.tabs.contains(&id) {
            self.tabs.push(id.clone());
        }
        self.activate(id);
        self.focus = Focus::Editor;
    }

    pub(crate) fn close_page(&mut self, kind: PageKind) {
        let id = TabId::Page(kind);
        if self.tabs.contains(&id) {
            self.close_tab(&id, true);
        }
    }

    pub(crate) fn toggle_rendered(&mut self) {
        let Some(path) = self.active_path().cloned().filter(|p| is_markdown(p)) else {
            self.warn("Not a markdown file — the rendered view is for .md");
            return;
        };
        let rendered = !self.rendered.contains(&path);
        if rendered {
            self.rendered.insert(path.clone());
        } else {
            self.rendered.remove(&path);
        }
        self.focus = Focus::Editor;
        self.say(if rendered { format!("Rendering {}", basename(&path)) } else { format!("Source of {}", basename(&path)) });
    }

    /// Put the caret at (line, col) of the active buffer, centred.
    pub(crate) fn goto_pos(&mut self, line: usize, col: usize) {
        if let Some(buf) = self.active_buffer_mut() {
            let line = line.min(buf.doc.line_count().saturating_sub(1));
            let col = col.min(buf.doc.line(line).chars().count());
            buf.doc.apply(EditCommand::SetCursor { pos: CursorPos::new(line, col), extend: false });
            buf.scroll.free_scroll = false;
            buf.scroll.center_pending = true;
        }
    }

    /// Open `path` (pinned) at a position.
    pub(crate) fn open_at(&mut self, path: &Path, line: usize, col: usize) {
        if self.open_file(path, false) {
            self.goto_pos(line, col);
        }
    }

    // ── saving ──

    /// Check the disk before writing: false (and a choice modal) on a clash.
    fn prepare_save(&mut self, path: &Path) -> bool {
        if self.is_remote() {
            return self.buffers.contains_key(path);
        }
        let Some(buf) = self.buffers.get(path) else { return false };
        if core::fs::mtime_ms(path) == Some(buf.meta.mtime) {
            return true;
        }
        if !path.exists() {
            self.choose_disk_clash(path, true);
            return false;
        }
        let disk = core::fs::read_text_file(path).map(|l| l.text).unwrap_or_default();
        if disk == buf.doc.text() || disk == buf.meta.saved {
            return true;
        }
        self.choose_disk_clash(path, false);
        false
    }

    /// Write a buffer (trim on save, encoding kept, formatter after). Returns success.
    pub(crate) fn write_buffer(&mut self, path: &Path, format: bool, quiet: bool) -> bool {
        let trim = self.config.trim_on_save;
        let host = self.remote_host().map(str::to_string);
        let Some(buf) = self.buffers.get_mut(path) else { return false };
        if trim {
            buf.doc.trim_for_save();
        }
        let text = buf.doc.text();
        let encoding = buf.meta.encoding;
        if let Some(host) = host {
            buf.set_saved(text.clone(), core::now_ms());
            let req = self.next_request();
            let server_id = self.servers.active_id.clone();
            let p = path.to_path_buf();
            if !quiet {
                self.set_busy(format!("Saving {}", basename(path)));
            }
            self.spawn(move || {
                let err = core::remote::write_text_file(&host, &p, &text, encoding).err().map(|e| e.to_string());
                Some(BgMessage::RemoteFileSaved { req, server_id, path: p, error: err })
            });
            return true;
        }
        match core::fs::write_text_file(path, &text, encoding) {
            Err(e) => {
                self.error(format!("Save failed: {e}"));
                false
            }
            Ok(mtime) => {
                buf.set_saved(text, mtime);
                if let Some(lsp) = self.lsp.as_mut() {
                    lsp.save(path);
                }
                if format && self.config.format_on_save {
                    self.run_formatter(path, false);
                }
                if !quiet {
                    self.say(format!("Saved {}", basename(path)));
                }
                self.refresh_git();
                if let Some(parent) = path.parent() {
                    self.notify_dq_and_refresh_sizes(parent);
                }
                true
            }
        }
    }

    pub(crate) fn save_active(&mut self, format: bool) {
        let Some(path) = self.active_path().cloned() else { return };
        if !self.buffers.contains_key(&path) {
            return;
        }
        if self.prepare_save(&path) {
            self.write_buffer(&path, format, false);
        }
    }

    /// Save every dirty buffer that has not changed on disk.
    pub(crate) fn save_all(&mut self, quiet_when_none: bool) -> usize {
        let dirty = self.dirty_paths();
        if dirty.is_empty() {
            if !quiet_when_none {
                self.say("Nothing to save");
            }
            return 0;
        }
        let (mut saved, mut skipped) = (0usize, Vec::new());
        for path in dirty {
            if self.clashes(&path) {
                skipped.push(basename(&path));
                continue;
            }
            if self.write_buffer(&path, true, true) {
                saved += 1;
            }
        }
        if !skipped.is_empty() {
            self.warn(format!("{CLASH_CHANGED}{}", skipped.join(", ")));
        } else if saved > 0 {
            self.say(if saved == 1 { "Saved 1 file".to_string() } else { format!("Saved {saved} files") });
        }
        saved
    }

    fn clashes(&self, path: &Path) -> bool {
        let Some(buf) = self.buffers.get(path) else { return false };
        if core::fs::mtime_ms(path) == Some(buf.meta.mtime) {
            return false;
        }
        match core::fs::read_text_file(path) {
            Ok(l) => l.text != buf.meta.saved && l.text != buf.doc.text(),
            Err(_) => true,
        }
    }

    /// `autoSaveOnBlur`: leaving a dirty file tab writes it.
    pub(crate) fn auto_save_left(&mut self, path: &Path) {
        if !self.config.auto_save_on_blur || !self.buffers.get(path).is_some_and(|b| b.dirty()) {
            return;
        }
        if self.clashes(path) {
            self.warn(format!("{CLASH_CHANGED}{}", basename(path)));
            return;
        }
        self.write_buffer(path, true, true);
    }

    pub(crate) fn resolve_disk_clash(&mut self, path: &Path, choice: &str) {
        match choice {
            "overwrite" => {
                self.write_buffer(path, true, false);
            }
            "reload" => {
                if let Ok(l) = core::fs::read_text_file(path)
                    && let Some(buf) = self.buffers.get_mut(path)
                {
                    buf.doc.apply(EditCommand::ReplaceAll(l.text.clone()));
                    buf.meta.encoding = l.encoding;
                    buf.set_saved(l.text, l.mtime);
                    self.say(format!("Reloaded {} from disk", basename(path)));
                }
            }
            _ => {}
        }
    }

    /// The formatter configured for a path: by extension (`.ts`) then language id.
    pub(crate) fn formatter_for(&self, path: &Path) -> Option<Vec<String>> {
        let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase()));
        if let Some(ext) = ext
            && let Some(cmd) = self.config.formatters.get(&ext)
        {
            return Some(cmd.clone()).filter(|c| !c.is_empty());
        }
        let lang = self.buffers.get(path).map(|b| b.lang.id.clone()).unwrap_or_else(|| self.registry.detect(path).id);
        self.config.formatters.get(&lang).cloned().filter(|c| !c.is_empty())
    }

    /// Run the formatter on the saved file in the background; `BulkDone` reloads it.
    pub(crate) fn run_formatter(&mut self, path: &Path, report_missing: bool) -> bool {
        let Some(cmd) = self.formatter_for(path) else {
            if report_missing {
                self.warn(format!("No formatter for {} — set one in formatters", basename(path)));
            }
            return false;
        };
        let p = path.to_path_buf();
        let root = self.root.clone();
        self.spawn(move || {
            let file = p.to_string_lossy().into_owned();
            let argv: Vec<String> = cmd.iter().map(|a| a.replace("{}", &file)).collect();
            let mut command = std::process::Command::new(&argv[0]);
            command.args(&argv[1..]).current_dir(&root);
            if !cmd.iter().any(|a| a.contains("{}")) {
                command.arg(&file);
            }
            let result = match command.output() {
                Ok(o) if o.status.success() => Ok(file.clone()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().lines().next().unwrap_or("failed").to_string()),
                Err(e) => Err(e.to_string()),
            };
            Some(BgMessage::BulkDone { label: format!("{FORMAT_TAG}{file}"), result })
        });
        true
    }

    /// The formatter finished: pull the file back in if the buffer did not move on.
    pub(crate) fn formatted(&mut self, path: &Path, result: Result<String, String>) {
        match result {
            Err(e) => self.error(format!("Format failed: {e}")),
            Ok(_) => {
                if let Some(buf) = self.buffers.get_mut(path)
                    && let Ok(l) = core::fs::read_text_file(path)
                {
                    let clean = buf.doc.text() == buf.meta.saved;
                    if clean && l.text != buf.meta.saved {
                        buf.doc.apply(EditCommand::ReplaceAll(l.text.clone()));
                    }
                    if clean {
                        buf.set_saved(l.text, l.mtime);
                    }
                }
                self.say(format!("Formatted {}", basename(path)));
            }
        }
    }

    // ── disk sync ──

    /// A watcher burst: reload clean buffers, flag dirty ones, close vanished tabs.
    pub(crate) fn sync_from_disk(&mut self) {
        let mut changed = Vec::new();
        let mut deleted = Vec::new();
        let mut vanished = Vec::new();
        let paths: Vec<PathBuf> = self.buffers.keys().cloned().collect();
        for path in paths {
            if !path.exists() {
                if self.buffers[&path].dirty() {
                    deleted.push(basename(&path));
                } else {
                    vanished.push(path);
                }
                continue;
            }
            let Some(mtime) = core::fs::mtime_ms(&path) else { continue };
            let buf = &self.buffers[&path];
            if mtime == buf.meta.mtime {
                continue;
            }
            let Ok(fresh) = core::fs::read_text_file(&path) else { continue };
            let buf = self.buffers.get_mut(&path).expect("present");
            if fresh.text == buf.meta.saved {
                buf.meta.mtime = fresh.mtime;
                buf.meta.encoding = fresh.encoding;
                continue;
            }
            if buf.dirty() {
                if fresh.text != buf.doc.text() {
                    buf.disk_changed = true;
                    changed.push(basename(&path));
                } else {
                    buf.set_saved(fresh.text, fresh.mtime);
                }
            } else {
                buf.doc.apply(EditCommand::ReplaceAll(fresh.text.clone()));
                buf.meta.encoding = fresh.encoding;
                buf.set_saved(fresh.text, fresh.mtime);
            }
        }
        let image_tabs: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                TabId::File(p) if !self.buffers.contains_key(p) && !p.exists() => Some(p.clone()),
                _ => None,
            })
            .collect();
        vanished.extend(image_tabs);
        for p in vanished {
            self.close_tab(&TabId::File(p), true);
        }
        self.refresh_tree();
        let mut parts = Vec::new();
        if !changed.is_empty() {
            parts.push(format!("{CLASH_CHANGED}{}", changed.join(", ")));
        }
        if !deleted.is_empty() {
            parts.push(format!("{CLASH_DELETED}{}", deleted.join(", ")));
        }
        if !parts.is_empty() {
            self.warn(parts.join(" · "));
        }
    }

    /// Paths moved (rename / cut-paste): follow them in tabs, buffers and history.
    pub(crate) fn remap_paths(&mut self, from: &Path, to: &Path) {
        let remap = |p: &Path| -> PathBuf {
            if p == from {
                to.to_path_buf()
            } else if let Ok(rest) = p.strip_prefix(from) {
                to.join(rest)
            } else {
                p.to_path_buf()
            }
        };
        let remap_id = |t: &TabId| match t {
            TabId::File(p) => TabId::File(remap(p)),
            other => other.clone(),
        };
        self.tabs = self.tabs.iter().map(remap_id).collect();
        self.active = self.active.as_ref().map(remap_id);
        self.back = self.back.iter().map(remap_id).collect();
        self.forward = self.forward.iter().map(remap_id).collect();
        self.closed = self.closed.iter().map(remap_id).collect();
        self.preview_tab = self.preview_tab.as_deref().map(remap);
        self.rendered = self.rendered.iter().map(|p| remap(p)).collect();
        self.tree.expanded = self.tree.expanded.iter().map(|p| remap(p)).collect();
        let old: Vec<PathBuf> = self.buffers.keys().filter(|p| remap(p) != **p).cloned().collect();
        for p in old {
            if let Some(mut buf) = self.buffers.remove(&p) {
                let np = remap(&p);
                if let Some(lsp) = self.lsp.as_mut() {
                    lsp.close(&p);
                    lsp.open(&np, &buf.lang.id, &buf.doc.text());
                }
                buf.meta.path = np.clone();
                buf.meta.mtime = core::fs::mtime_ms(&np).unwrap_or(buf.meta.mtime);
                buf.lang = self.registry.detect(&np);
                buf.hl.invalidate();
                buf.md_cache = None;
                buf.conflicts_cache = None;
                self.buffers.insert(np, buf);
            }
        }
    }

    // ── sessions ──

    pub(crate) fn session(&self) -> Session {
        let tabs: Vec<String> = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                TabId::File(p) => Some(p.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        let mut expanded: Vec<String> = self.tree.expanded.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        expanded.sort();
        Session {
            tabs,
            active_path: self.active_path().map(|p| p.to_string_lossy().into_owned()),
            expanded,
            sidebar: self.sidebar_visible,
        }
    }

    /// Persist the session (never in single-file / diffs mode).
    pub fn save_session(&mut self) {
        if !self.persist || self.mode != EntryMode::Folder || self.is_remote() {
            return;
        }
        let session = self.session();
        let _ = core::session::save_session(&self.paths.sessions_file, &self.root, &session, core::now_ms());
    }

    /// Everything that must happen before the process exits.
    pub fn shutdown(&mut self) {
        self.save_session();
        if let Some(mut lsp) = self.lsp.take() {
            lsp.shutdown();
        }
        self.watchers.clear();
    }

    /// The graceful quit: prompts when buffers are dirty.
    pub(crate) fn request_quit(&mut self) {
        let dirty = self.dirty_paths();
        if dirty.is_empty() {
            self.quit = true;
            return;
        }
        let names: Vec<String> = dirty.iter().map(|p| basename(p)).collect();
        self.push_confirm(
            ConfirmKind::Quit,
            "Unsaved changes",
            &format!("Unsaved edits in {} will be lost. Quit anyway?", names.join(", ")),
            "quit without saving",
            true,
        );
    }

    /// Switch the whole editor to another folder (workspace switcher).
    pub(crate) fn switch_workspace(&mut self, dir: &Path, force: bool) {
        if dir == self.root {
            self.say("Already here");
            return;
        }
        let dirty = self.dirty_paths();
        if !force && !dirty.is_empty() {
            let names: Vec<String> = dirty.iter().map(|p| basename(p)).collect();
            self.push_confirm(
                ConfirmKind::SwitchWorkspace(dir.to_path_buf()),
                "Unsaved changes",
                &format!(
                    "Unsaved edits in {} will be lost. Open {} anyway?",
                    names.join(", "),
                    basename(dir)
                ),
                "switch without saving",
                true,
            );
            return;
        }
        self.shutdown();
        let target = Target { root_dir: dir.to_path_buf(), open_file: None, line: None, col: None };
        let paths = self.paths.clone();
        let screen = self.screen;
        let mut next = App::with_paths(target, EntryMode::Folder, self.tx.clone(), paths, self.persist);
        next.screen = screen;
        next.home_override = self.home_override.clone();
        next.say(format!("Opened {}", core::fs::shorten_home(dir)));
        *self = next;
    }
}
