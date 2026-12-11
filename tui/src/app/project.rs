//! `App -> RenderState` projection: everything `ui::render` needs to paint a frame,
//! plus terminal-title and cursor-style helpers for the event loop.

use std::collections::HashSet;
use std::path::PathBuf;

use ratatui::layout::Rect;

use crate::app::actions::find_conflicts;
use crate::app::keys::{help_sections, hints_for, key_sections_for, welcome_keys, Overrides};
use crate::app::overlays::{search_row_at, SearchRowRef};
use crate::app::state::*;
use crate::core;
use crate::editor;
use crate::types::*;
use crate::ui;

fn empty_tree_row() -> TreeRow {
    TreeRow {
        node: TreeNode {
            path: PathBuf::new(),
            name: String::new(),
            depth: 0,
            is_dir: false,
            symlink: false,
            size_bytes: None,
        },
        expanded: false,
        selected: false,
        cut: false,
        status: None,
        ignored: false,
    }
}

fn empty_list_item() -> ListItem {
    ListItem {
        label: String::new(),
        detail: String::new(),
        hint: String::new(),
        checked: false,
        has_children: false,
        matched: Vec::new(),
    }
}

fn follow_window_start(total: usize, scroll: usize, height: usize, cursor: usize) -> usize {
    if total == 0 || height == 0 {
        return 0;
    }
    let cur = cursor.min(total - 1);
    let mut start = scroll.min(total.saturating_sub(height));
    if cur < start {
        start = cur;
    } else if cur >= start + height {
        start = cur + 1 - height;
    }
    start
}

impl App {
    pub(crate) fn key_scope(&self) -> KeyScope {
        if self.focus == Focus::Tree && self.sidebar_visible {
            match self.sidebar_view {
                SidebarView::Files => KeyScope::Tree,
                SidebarView::Git => KeyScope::Git,
                SidebarView::Extensions => KeyScope::Extensions,
                SidebarView::Servers => KeyScope::Tree,
            }
        } else {
            KeyScope::Editor
        }
    }

    pub(crate) fn current_view_options(&self, width: u16, height: u16) -> ViewOptions {
        ViewOptions {
            width: width.max(1),
            height: height.max(1),
            wrap: self.config.wrap,
            tab_size: self.config.tab_size,
            scroll_past_end: self.config.scroll_past_end,
            focused: self.editor_typing(),
            cursor_style: self.config.cursor_style,
            vim_mode: self.vim_on().then(|| self.vim.mode()),
            inline_problems: self.config.lsp_inline,
            inline_reviews: self.config.review_inline,
            indent_guides: true,
        }
    }

    pub(crate) fn terminal_title(&self) -> String {
        let root = self.root_name();
        match &self.active {
            Some(TabId::File(p)) => {
                let dirty = self.buffers.get(p).is_some_and(|b| b.dirty());
                let dot = if dirty { "● " } else { "" };
                format!("{dot}{} — {root} — dq-tui", basename(p))
            }
            Some(TabId::Page(k)) => format!("{} — {root} — dq-tui", k.title()),
            None => format!("{root} — dq-tui"),
        }
    }

    pub(crate) fn desired_cursor_style(&self) -> CursorStyle {
        if self.vim_on() && self.editor_typing() {
            match self.vim.mode() {
                VimMode::Normal | VimMode::Visual => CursorStyle::Block,
                VimMode::Insert => CursorStyle::Line,
            }
        } else {
            self.config.cursor_style
        }
    }

    /// Build the complete owned `RenderState` for `ui::render`.
    pub fn render_state(&mut self) -> RenderState {
        let layout = LayoutState {
            sidebar_visible: self.sidebar_visible,
            sidebar_position: self.config.sidebar_position,
            sidebar_width: self.sidebar_width_cols(),
            resizing: self.drag == Some(Drag::Divider),
        };
        let sidebar = self.project_sidebar();
        let tabs = self.project_tabs();
        let breadcrumbs = self.project_breadcrumbs();
        let slot = self.project_slot();
        let status = self.project_status();
        let overlays = self.project_overlays();
        RenderState {
            theme: self.theme.clone(),
            layout,
            focus: self.focus,
            sidebar,
            tabs,
            breadcrumbs,
            slot,
            status,
            overlays,
            mouse: self.mouse,
        }
    }

    fn project_sidebar(&self) -> SidebarState {
        let focused = self.focus == Focus::Tree && self.overlays.is_empty();
        let review_count = self.review.notes.iter().filter(|n| n.parent.is_none()).count();
        let body = match self.sidebar_view {
            SidebarView::Files => {
                let len = self.tree.rows.len();
                let cursor = (!self.tree.rows.is_empty()).then_some(self.tree.cursor.min(len.saturating_sub(1)));
                let vis_h = usize::from(self.hit.viewports.sidebar_list).max(usize::from(self.screen.1)).max(32);
                let (win_start, win_end) = if len <= 64 {
                    (0, len)
                } else {
                    let start = follow_window_start(len, self.tree.scroll, vis_h, cursor.unwrap_or(0));
                    (start.saturating_sub(2), (start + vis_h + 2).min(len))
                };
                let marked: HashSet<&PathBuf> = if self.tree.marked.is_empty() {
                    HashSet::new()
                } else {
                    self.tree.marked.iter().collect()
                };
                let cut_set: HashSet<&PathBuf> = if self.tree.clip_cut && !self.tree.clip.is_empty() {
                    self.tree.clip.iter().collect()
                } else {
                    HashSet::new()
                };
                let mut rows = vec![empty_tree_row(); len];
                for (i, slot) in rows.iter_mut().enumerate().take(win_end).skip(win_start) {
                    let node = &self.tree.rows[i];
                    let expanded = node.is_dir && self.tree.expanded.contains(&node.path);
                    let selected = i == self.tree.cursor || (!marked.is_empty() && marked.contains(&node.path));
                    let cut = !cut_set.is_empty() && cut_set.contains(&node.path);
                    let status = if node.is_dir {
                        self.inherited_status(&node.path)
                    } else {
                        self.git.repo.status.get(&node.path).copied()
                    };
                    let ignored = !self.git.repo.ignored.is_empty() && self.git.repo.ignored.contains(&node.path);
                    *slot = TreeRow { node: node.clone(), expanded, selected, cut, status, ignored };
                }
                SidebarBody::Files(FileTreeState {
                    root_name: self.root_name(),
                    rows,
                    cursor,
                    scroll: self.tree.scroll,
                    can_collapse: !self.tree.expanded.is_empty(),
                    sort: self.tree.sort,
                    show_sizes: self.tree.sort == TreeSort::SizeDesc,
                })
            }
            SidebarView::Git => {
                let repo = &self.git.repo;
                let headline = if !repo.in_repo {
                    "not a git repository".into()
                } else if let Some(branch) = &repo.branch {
                    let prefix = repo
                        .repo_name
                        .as_deref()
                        .map(|n| format!("{n}/"))
                        .unwrap_or_default();
                    let up = repo.upstream.as_ref();
                    let ahead = up.map(|u| u.ahead).unwrap_or(0);
                    let behind = up.map(|u| u.behind).unwrap_or(0);
                    match (ahead, behind) {
                        (0, 0) => format!("{prefix}{branch}"),
                        (a, 0) => format!("{prefix}{branch} {} {a}", glyphs::AHEAD),
                        (0, b) => format!("{prefix}{branch} {} {b}", glyphs::BEHIND),
                        (a, b) => format!("{prefix}{branch} {} {a} {} {b}", glyphs::AHEAD, glyphs::BEHIND),
                    }
                } else {
                    "no branch".into()
                };
                let upstream = repo.upstream.as_ref();
                let can_collapse = self
                    .git
                    .rows
                    .iter()
                    .any(|r| matches!(r, ChangeRow::Section { collapsed: false, .. } | ChangeRow::Dir { collapsed: false, .. }));
                SidebarBody::Git(GitPanelState {
                    in_repo: repo.in_repo,
                    headline,
                    base: self.git_compare_base.clone(),
                    staging: self.git_compare_base.is_none(),
                    busy: self.git.busy,
                    rows: self.git.rows.clone(),
                    cursor: self.git.cursor,
                    scroll: self.git.scroll,
                    commit_message: self.git.message.value.clone(),
                    message_editing: self.git.editing,
                    message_cursor: self.git.message.cursor,
                    has_message_history: !self.git.history.is_empty(),
                    has_upstream: upstream.and_then(|u| u.name.as_ref()).is_some(),
                    has_branch: repo.branch.is_some(),
                    ahead: upstream.map(|u| u.ahead).unwrap_or(0),
                    behind: upstream.map(|u| u.behind).unwrap_or(0),
                    can_collapse,
                })
            }
            SidebarView::Extensions => {
                let rows = self.ext_rows();
                let (query, searching) = match &self.ext.query {
                    Some(q) => (q.value.clone(), true),
                    None => (String::new(), false),
                };
                SidebarBody::Extensions(ExtensionsPanelState {
                    query,
                    searching,
                    rows,
                    cursor: self.ext.cursor,
                    scroll: self.ext.scroll,
                    note: None,
                })
            }
            SidebarView::Servers => {
                let items = self.server_panel_items();
                SidebarBody::Servers {
                    items,
                    selected: self.servers.cursor,
                    scroll: self.servers.scroll,
                    focused,
                }
            }
        };
        SidebarState { view: self.sidebar_view, focused, review_count, body }
    }

    pub(crate) fn project_tabs(&self) -> TabStripState {
        let icons = self.config.tab_icons.then(|| self.theme.icons.as_ref()).flatten();
        let tabs: Vec<TabEntry> = self
            .tabs
            .iter()
            .map(|id| match id {
                TabId::File(p) => {
                    let name = basename(p);
                    let rendered = self.rendered.contains(p) && is_markdown(p);
                    let title = if rendered { format!("{} {name}", glyphs::MARKDOWN) } else { name.clone() };
                    let dirty = self.buffers.get(p).is_some_and(|b| b.dirty());
                    let preview = self.preview_tab.as_ref() == Some(p);
                    let severity = self.worst_severity(p);
                    let icon = icons.map(|ic| ui::icons::icon_for(ic, &name, false, false));
                    TabEntry { id: id.clone(), title, dirty, preview, severity, icon }
                }
                TabId::Page(k) => TabEntry {
                    id: id.clone(),
                    title: k.title().to_string(),
                    dirty: false,
                    preview: false,
                    severity: None,
                    icon: None,
                },
            })
            .collect();
        let active = self.active.as_ref().and_then(|a| self.tabs.iter().position(|t| t == a));
        let markdown = self
            .active_path()
            .filter(|p| is_markdown(p))
            .map(|p| self.rendered.contains(p));
        TabStripState {
            tabs,
            active,
            scroll_x: self.tab_scroll_x,
            can_back: !self.back.is_empty(),
            can_forward: !self.forward.is_empty(),
            markdown,
        }
    }

    fn project_breadcrumbs(&self) -> Option<BreadcrumbsState> {
        if !self.config.breadcrumbs {
            return None;
        }
        let path = self.active_path()?;
        let server_label = self.is_remote().then(|| self.active_server_label());
        let folders: Vec<String> = path
            .strip_prefix(&self.root)
            .ok()
            .and_then(|rel| rel.parent())
            .map(|parent| {
                parent
                    .components()
                    .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if folders.is_empty() && server_label.is_none() {
            return None;
        }
        Some(BreadcrumbsState { server_label, folders, symbols: Vec::new() })
    }

    fn project_slot(&mut self) -> EditorSlot {
        // 1. Tree quick-look preview takes over the editor slot while open.
        if self.preview.is_some() {
            self.last_view = None;
            return self.project_preview();
        }

        // 2. Page tabs (Diff, Graph, Settings, LspStatus).
        if let Some(kind) = self.active_page() {
            self.last_view = None;
            return EditorSlot::Page(self.project_page(kind));
        }

        // 3. Active file tab.
        if let Some(path) = self.active_path().cloned() {
            if core::fs::is_image(&path) {
                self.last_view = None;
                return EditorSlot::Image {
                    path,
                    note: "Image preview is not supported in this terminal".into(),
                };
            }
            if self.is_rendered_active() {
                self.last_view = None;
                let registry = &self.registry;
                if let Some(buf) = self.buffers.get_mut(&path) {
                    let v = buf.doc.version();
                    let blocks = match &buf.md_cache {
                        Some((cv, cached)) if *cv == v => cached.clone(),
                        _ => {
                            let parsed = editor::markdown::parse_markdown(&buf.doc.text(), registry);
                            buf.md_cache = Some((v, parsed.clone()));
                            parsed
                        }
                    };
                    return EditorSlot::Markdown(MarkdownViewState {
                        path: path.clone(),
                        name: basename(&path),
                        blocks,
                        scroll: buf.md_scroll,
                    });
                }
            }
            if self.buffers.contains_key(&path) {
                let view = self.project_editor_view(&path);
                self.last_view = Some(view.clone());
                return EditorSlot::Editor(view);
            }
        }

        // 4. Welcome screen.
        self.last_view = None;
        let ov = Overrides::new(&self.keymap, &self.config.keybindings);
        EditorSlot::Welcome(WelcomeState {
            version: VERSION.to_string(),
            root_name: self.root_name(),
            branch: self.git.repo.branch.clone(),
            keys: welcome_keys(&ov),
        })
    }

    fn project_preview(&self) -> EditorSlot {
        let Some(preview) = self.preview.as_ref() else {
            return EditorSlot::Image { path: PathBuf::new(), note: String::new() };
        };
        match &preview.cached {
            PreviewCache::Dir(entries) => EditorSlot::Preview(PreviewState::Dir {
                path: preview.path.clone(),
                entries: entries.clone(),
                scroll: preview.scroll,
            }),
            PreviewCache::Image(note) => EditorSlot::Image {
                path: preview.path.clone(),
                note: note.clone(),
            },
            PreviewCache::File { doc, hl } => {
                // Below the preview's title bar.
                let area = self.editor_text_size_for(doc, 1);
                let opts = ViewOptions {
                    width: area.0,
                    height: area.1,
                    wrap: self.config.wrap,
                    tab_size: self.config.tab_size,
                    scroll_past_end: false,
                    focused: false,
                    cursor_style: self.config.cursor_style,
                    vim_mode: None,
                    inline_problems: false,
                    inline_reviews: false,
                    indent_guides: true,
                };
                let mut scroll = EditorScroll {
                    top_line: preview.scroll,
                    top_segment: 0,
                    hscroll: 0,
                    center_pending: false,
                    free_scroll: true,
                };
                let view = editor::view::build_view(
                    &preview.path,
                    doc,
                    Some(hl),
                    &Decorations::default(),
                    &opts,
                    &mut scroll,
                );
                EditorSlot::Preview(PreviewState::File(view))
            }
        }
    }

    /// Editor slot body (gutter + text + tracks) as last drawn; before the first draw,
    /// the layout's estimate: screen minus sidebar + divider and the tab, breadcrumb and
    /// status rows.
    fn editor_body(&self) -> Rect {
        let body = self.hit.viewports.editor_body;
        if body.width > 0 && body.height > 0 {
            return body;
        }
        let side = if self.sidebar_visible { self.sidebar_width_cols() + 1 } else { 0 };
        Rect::new(side, 0, self.screen.0.saturating_sub(side).max(29), self.screen.1.saturating_sub(4).max(5))
    }

    /// Text area for an editor showing `doc` below `top_rows` rows (notice, preview bar):
    /// the slot body minus `doc`'s own gutter. The last drawn text rect fits the previous
    /// file's gutter (line digits, fold column), so a newly opened file wrapped at the
    /// wrong width until something else redrew the screen.
    fn editor_text_size_for(&self, doc: &editor::Document, top_rows: u16) -> (u16, u16) {
        let body = self.editor_body();
        let top_rows = top_rows.min(body.height - 1);
        let body = Rect::new(body.x, body.y + top_rows, body.width, body.height - top_rows);
        let (number_width, fold_column) = editor::view::gutter(doc, self.config.tab_size);
        let text = ui::editor_text_rect(body, number_width, fold_column);
        (text.width, text.height)
    }

    fn project_editor_view(&mut self, path: &PathBuf) -> EditorView {
        let notice = self.notice.clone().or_else(|| {
            self.buffers[path]
                .disk_changed
                .then(|| "File changed on disk with unsaved edits — press Ctrl+S to resolve".into())
        });
        let notice_row = notice.as_deref().is_some_and(|n| !n.is_empty());
        let (w, h) = self.editor_text_size_for(&self.buffers[path].doc, u16::from(notice_row));
        let opts = self.current_view_options(w, h);
        let key = {
            let buf = &self.buffers[path];
            EditorSlotKey {
                path: path.clone(),
                doc_version: buf.doc.version(),
                cursor: buf.doc.cursor(),
                selection: buf.doc.selection(),
                folds_collapsed: buf.doc.folds().iter().filter(|f| f.collapsed).count(),
                scroll: buf.scroll,
                size: (w, h),
                focused: opts.focused,
                wrap: opts.wrap,
                tab_size: opts.tab_size,
                cursor_style: opts.cursor_style,
                vim_mode: opts.vim_mode,
                deco_gen: self.deco_gen,
            }
        };
        // Fast path: when only sidebar/mouse/status changed, reuse cached EditorView directly!
        if let Some((cached_key, cached_view)) = &self.editor_slot_cache
            && *cached_key == key
        {
            return cached_view.clone();
        }

        // Gather decorations.
        let diagnostics = self.file_diagnostics(path);
        let path_str = path.to_string_lossy().into_owned();
        let reviews: Vec<ReviewNote> = if self.review.notes.is_empty() {
            Vec::new()
        } else {
            self.review
                .notes
                .iter()
                .filter(|n| n.parent.is_none() && n.path == path_str)
                .cloned()
                .collect()
        };
        let review_card = self.review.card.as_deref().and_then(|cid| {
            let root = self.review.notes.iter().find(|n| n.id == cid && n.path == path_str)?;
            let mut body_lines: Vec<String> = root.body.lines().map(str::to_string).collect();
            for rep in self.review.notes.iter().filter(|n| n.parent.as_deref() == Some(cid)) {
                let who = rep.author.as_deref().unwrap_or("reply");
                body_lines.push(format!("{who}: {}", rep.body));
            }
            Some((root.line, root.kind, root.kind.label().to_string(), body_lines))
        });
        let problem_card = self.problem_card.clone().filter(|d| &d.path == path);

        let (search, search_current) = match self.overlays.last() {
            Some(Overlay::Search(s)) if s.scope == SearchScope::File && s.path.as_ref() == Some(path) => {
                (s.matches.clone(), (!s.matches.is_empty()).then_some(s.current))
            }
            _ => (Vec::new(), None),
        };

        let registry = &self.registry;
        let buf = self.buffers.get_mut(path).expect("buffer exists");
        let v = buf.doc.version();
        let conflicts = match &buf.conflicts_cache {
            Some((cv, cached)) if *cv == v => cached.clone(),
            _ => {
                let lines: Vec<&str> = buf.doc.lines().iter().map(String::as_str).collect();
                let found = find_conflicts(&lines);
                buf.conflicts_cache = Some((v, found.clone()));
                found
            }
        };
        let decorations = Decorations {
            diagnostics,
            git: buf.git_marks.clone(),
            search,
            search_current,
            reviews,
            review_card,
            problem_card,
            conflicts,
            notice,
        };
        let hl = buf.hl.highlight(registry, &buf.lang, v, buf.doc.lines());
        let view = editor::view::build_view(path, &buf.doc, Some(hl), &decorations, &opts, &mut buf.scroll);
        let mut final_key = key;
        final_key.scroll = buf.scroll;
        self.editor_slot_cache = Some((final_key, view.clone()));
        view
    }

    fn project_page(&self, kind: PageKind) -> PageState {
        match kind {
            PageKind::AllChanges | PageKind::Commit | PageKind::Compare | PageKind::PullRequest => {
                let default_layout = self.resolved_diff_layout();
                let page = self.diff_pages.get(&kind);
                let layout = page.and_then(|p| p.layout).unwrap_or(default_layout);
                let loading = page.is_none_or(|p| p.doc.is_none());
                let (title, subtitle, empty) = match page.and_then(|p| p.doc.as_ref()) {
                    Some(doc) => (doc.title.clone(), doc.subtitle.clone(), doc.empty.clone()),
                    None => (kind.title().to_string(), None, "Loading diff…".to_string()),
                };
                let mut keys = vec![("r".into(), "refresh".into())];
                if kind == PageKind::PullRequest {
                    keys.insert(0, ("Space".into(), "viewed".into()));
                    keys.push(("o".into(), "web".into()));
                } else if kind == PageKind::Commit {
                    keys.push(("o".into(), "web".into()));
                } else {
                    keys.push(("o".into(), "open".into()));
                }
                let esc_label = if page.and_then(|p| p.back.as_ref()).is_some() {
                    "back"
                } else if self.sidebar_visible {
                    "sidebar"
                } else {
                    "close"
                };
                PageState::Diff(DiffPageState {
                    kind,
                    title,
                    subtitle,
                    layout,
                    rows: page.map(|p| p.rows.clone()).unwrap_or_default(),
                    scroll: page.map(|p| p.scroll).unwrap_or(0),
                    cursor: page.map(|p| p.cursor).unwrap_or(0),
                    empty,
                    loading,
                    keys,
                    esc_label: esc_label.into(),
                    wrap: self.config.diff_wrap,
                })
            }
            PageKind::Graph => PageState::Graph(CommitGraphState {
                rows: self.graph.rows.clone(),
                cursor: self.graph.cursor,
                scroll: self.graph.scroll,
                loading: self.graph.loading,
                esc_label: if self.sidebar_visible { "sidebar".into() } else { "close".into() },
            }),
            PageKind::Settings => {
                let config_file = match self.settings.scope {
                    ConfigScope::User => core::fs::shorten_home(&self.paths.config_file),
                    ConfigScope::Project => core::fs::shorten_home(&core::config::project_config_file(&self.root)),
                };
                PageState::Settings(SettingsPageState {
                    scope: self.settings.scope,
                    config_file,
                    rows: self.settings_rows(),
                    cursor: self.settings.cursor,
                    scroll: self.settings.scroll,
                })
            }
            PageKind::LspStatus => {
                let servers = self.lsp.as_ref().map(|l| l.status()).unwrap_or_default();
                PageState::LspStatus(LspStatusState {
                    servers,
                    cursor: self.lsp_page.cursor,
                    scroll: self.lsp_page.scroll,
                })
            }
        }
    }

    fn project_status(&mut self) -> StatusBarState {
        let scope = self.key_scope();
        let tooltips = self.config.tooltips;
        let hints = match &self.hints_cache {
            Some((g, sc, tt, cached)) if *g == self.keymap_gen && *sc == scope && *tt == tooltips => {
                cached.clone()
            }
            _ => {
                let computed = if tooltips {
                    let ov = Overrides::new(&self.keymap, &self.config.keybindings);
                    hints_for(scope, &ov, Vec::new())
                } else {
                    Vec::new()
                };
                self.hints_cache = Some((self.keymap_gen, scope, tooltips, computed.clone()));
                computed
            }
        };
        let upstream = self.git.repo.upstream.as_ref();
        let active_buf = self.active_buffer();
        let problems = self.active_path().and_then(|p| {
            let diags = self.file_diagnostics(p);
            if diags.is_empty() {
                None
            } else {
                let errs = diags.iter().filter(|d| d.severity == Severity::Error).count();
                let warns = diags.iter().filter(|d| d.severity == Severity::Warning).count();
                Some((errs, warns))
            }
        });
        let filetype = self.active_path().map(|p| {
            if core::fs::is_image(p) {
                "image".to_string()
            } else if let Some(b) = self.buffers.get(p) {
                b.lang.label.clone()
            } else {
                self.registry.detect(p).label
            }
        });
        StatusBarState {
            server_label: Some(self.active_server_label()),
            message: self.status.clone(),
            busy: self.busy.clone(),
            vim_mode: (self.vim_on() && self.editor_typing()).then(|| self.vim.mode()),
            repo: self.git.repo.repo_name.clone(),
            branch: self.git.repo.branch.clone(),
            ahead: upstream.map(|u| u.ahead).unwrap_or(0),
            behind: upstream.map(|u| u.behind).unwrap_or(0),
            changed: self.git.repo.changes.len(),
            problems,
            dirty: active_buf.is_some_and(|b| b.dirty()),
            cursor: active_buf.map(|b| b.doc.cursor()),
            line_count: active_buf.map(|b| b.doc.line_count()),
            filetype,
            hints,
        }
    }

    fn project_overlays(&mut self) -> Vec<OverlayState> {
        let vis_h = usize::from(self.hit.viewports.overlay_list).max(24);
        let mut out = Vec::new();
        for idx in 0..self.overlays.len() {
            match &self.overlays[idx] {
                Overlay::Prompt(p) => {
                    let footer = if p.history.is_empty() {
                        "Enter confirm · Esc cancel".into()
                    } else {
                        "Enter confirm · ↑ history · Esc cancel".into()
                    };
                    out.push(OverlayState::Prompt(PromptOverlay {
                        title: format!(" {} ", p.title),
                        field: p.field.clone(),
                        error: p.error.clone(),
                        footer,
                    }));
                }
                Overlay::Confirm(c) => out.push(OverlayState::Confirm(c.view.clone())),
                Overlay::Choice(c) => out.push(OverlayState::Choice(c.view.clone())),
                Overlay::List(l) => {
                    let len = l.filtered.len();
                    let (win_start, win_end) = if len <= 64 {
                        (0, len)
                    } else {
                        let start = follow_window_start(len, l.scroll, vis_h, l.selected);
                        (start.saturating_sub(2), (start + vis_h + 2).min(len))
                    };
                    let mut items = vec![empty_list_item(); len];
                    for (i, slot) in items.iter_mut().enumerate().take(win_end).skip(win_start) {
                        let (eidx, matched) = &l.filtered[i];
                        if let Some(entry) = l.entries.get(*eidx) {
                            let mut item = entry.item.clone();
                            item.matched = matched.clone();
                            *slot = item;
                        }
                    }
                    let trail: Vec<String> = l.stack.iter().map(|(label, _)| label.clone()).collect();
                    out.push(OverlayState::List(ListOverlay {
                        kind: l.kind,
                        title: format!(" {} ", l.title),
                        query: l.query.clone(),
                        trail,
                        items,
                        selected: l.selected,
                        scroll: l.scroll,
                        empty: l.empty.clone(),
                    }));
                }
                Overlay::Search(_) => {
                    let (preview, preview_hit) = self.project_search_preview_cached(idx);
                    let Overlay::Search(s) = &self.overlays[idx] else { continue };
                    let summary = if let Some(err) = &s.error {
                        err.clone()
                    } else if s.scope == SearchScope::File {
                        if s.query.value.is_empty() {
                            String::new()
                        } else if s.matches.is_empty() {
                            "no results".into()
                        } else {
                            format!("{} of {}", s.current + 1, s.matches.len())
                        }
                    } else if s.scanning {
                        let hits: usize = s.groups.iter().map(|g| g.matches.len()).sum();
                        format!("searching… ({hits})")
                    } else if s.query.value.chars().count() < core::search::MIN_QUERY {
                        String::new()
                    } else if s.groups.is_empty() {
                        "no results".into()
                    } else {
                        let hits: usize = s.groups.iter().map(|g| g.matches.len()).sum();
                        format!("{} in {}", plural(hits, "result"), plural(s.groups.len(), "file"))
                    };
                    out.push(OverlayState::Search(SearchOverlay {
                        scope: s.scope,
                        query: s.query.clone(),
                        replace: s.replace.clone(),
                        replace_focused: s.replace_focused,
                        options: s.options,
                        summary,
                        error: s.error.is_some(),
                        groups: s.groups.clone(),
                        selected: s.selected,
                        scroll: s.scroll,
                        scanning: s.scanning,
                        preview,
                        preview_hit,
                    }));
                }
                Overlay::Problems(p) => {
                    out.push(OverlayState::Problems(ProblemsOverlay {
                        title: format!(" Problems ({}) ", p.rows.len()),
                        rows: p.rows.clone(),
                        selected: p.selected,
                        scroll: p.scroll,
                    }));
                }
                Overlay::Help { scroll } => {
                    let ov = Overrides::new(&self.keymap, &self.config.keybindings);
                    out.push(OverlayState::Help(HelpOverlay {
                        sections: help_sections(&ov),
                        scroll: *scroll,
                    }));
                }
                Overlay::Completion { items, selected, .. } => {
                    out.push(OverlayState::Completion { items: items.clone(), selected: *selected });
                }
                Overlay::Hover { title, lines } => {
                    out.push(OverlayState::Hover { title: title.clone(), lines: lines.clone() });
                }
                Overlay::ContextMenu { x, y, entries, selected } => {
                    let items: Vec<ContextMenuItem> = entries.iter().map(|(item, _)| item.clone()).collect();
                    out.push(OverlayState::ContextMenu(ContextMenuOverlay {
                        x: *x,
                        y: *y,
                        items,
                        selected: *selected,
                    }));
                }
            }
        }
        if self.peek {
            let ov = Overrides::new(&self.keymap, &self.config.keybindings);
            let scope = self.key_scope();
            out.push(OverlayState::KeyPeek(KeyPeekOverlay {
                scope,
                sections: key_sections_for(scope, &ov),
            }));
        }
        out
    }

    fn project_search_preview_cached(&mut self, ov_idx: usize) -> (Vec<(usize, StyledLine)>, Option<SearchMatch>) {
        let hit = match &self.overlays[ov_idx] {
            Overlay::Search(s) if s.scope == SearchScope::Project => match search_row_at(&s.groups, s.selected) {
                Some(SearchRowRef::Hit(m)) => m.clone(),
                _ => return (Vec::new(), None),
            },
            _ => return (Vec::new(), None),
        };
        let Some(path) = hit.path.clone() else {
            return (Vec::new(), None);
        };
        if let Overlay::Search(s) = &self.overlays[ov_idx]
            && let Some((cp, cl, cached)) = &s.preview_cache
            && *cp == path
            && *cl == hit.line
        {
            return (cached.clone(), Some(hit));
        }
        let text = if let Some(buf) = self.buffers.get(&path) {
            buf.doc.text()
        } else if !self.is_remote()
            && let Ok(loaded) = core::fs::read_text_file(&path)
        {
            loaded.text
        } else {
            return (Vec::new(), Some(hit));
        };
        let all: Vec<&str> = text.split('\n').collect();
        let lo = hit.line.saturating_sub(3);
        let hi = (hit.line + 4).min(all.len());
        let slice = &all[lo..hi];
        let lang = self.registry.detect(&path);
        let styled = editor::highlight::highlight_lines(&self.registry, &lang, slice);
        let rows: Vec<(usize, StyledLine)> = (lo..hi).zip(styled).collect();
        if let Overlay::Search(s) = &mut self.overlays[ov_idx] {
            s.preview_cache = Some((path, hit.line, rows.clone()));
        }
        (rows, Some(hit))
    }
}
