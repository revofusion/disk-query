//! Top-level `App::handle(AppEvent)`, background message dispatch (`BgMessage` & `LspEvent`),
//! and 100 ms tick handling (spinner frames + LSP/search debounces).

use std::path::Path;
use std::time::Instant;

use crossterm::event::Event;

use crate::app::state::*;
use crate::app::workspace::FORMAT_TAG;
use crate::editor::Document;
use crate::types::*;

impl App {
    /// True while a spinner, debounce timer, or loading indicator needs periodic `AppEvent::Tick`.
    pub fn needs_tick(&self) -> bool {
        if self.busy.is_some() || self.lsp_change_due.is_some() || self.servers.connecting {
            return true;
        }
        if let Some(Overlay::Search(s)) = self.overlays.last()
            && (s.debounce.is_some() || s.scanning)
        {
            return true;
        }
        if let Some(Overlay::List(l)) = self.overlays.last()
            && l.loading
        {
            return true;
        }
        if self.graph.loading {
            return true;
        }
        false
    }

    /// Process one event; returns `true` when the screen should redraw.
    pub fn handle(&mut self, event: AppEvent) -> bool {
        match event {
            AppEvent::Term(ev) => self.handle_term_event(ev),
            AppEvent::Bg(msg) => {
                self.handle_bg(*msg);
                true
            }
            AppEvent::Tick => self.handle_tick(),
        }
    }

    fn handle_term_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Key(key) => {
                self.handle_key(key);
                true
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Paste(text) => {
                self.handle_paste(text);
                true
            }
            Event::Resize(w, h) => {
                self.screen = (w, h);
                if self.config.diff_view == DiffViewMode::Auto {
                    let kinds: Vec<PageKind> = self.diff_pages.keys().copied().collect();
                    for k in kinds {
                        self.rebuild_diff_rows(k);
                    }
                }
                true
            }
            Event::FocusLost => {
                if self.config.auto_save_on_blur {
                    self.save_all(true) > 0
                } else {
                    false
                }
            }
            Event::FocusGained => {
                self.apply_theme();
                self.refresh_git();
                true
            }
        }
    }

    fn handle_tick(&mut self) -> bool {
        let mut redraw = false;
        let now = Instant::now();
        if let Some(busy) = &mut self.busy {
            busy.frame = (busy.frame + 1) % glyphs::SPINNER.len();
            redraw = true;
        }
        if self.lsp_change_due.is_some_and(|due| now >= due) {
            self.flush_lsp_changes();
        }
        let launch_search = matches!(
            self.overlays.last(),
            Some(Overlay::Search(s)) if s.debounce.is_some_and(|due| now >= due)
        );
        if launch_search {
            self.launch_project_search();
            redraw = true;
        }
        redraw
    }

    fn handle_bg(&mut self, msg: BgMessage) {
        match msg {
            BgMessage::GitState(repo) => {
                let ignored_changed = self.git.repo.ignored != repo.ignored;
                self.git.repo = repo;
                self.git.loaded = true;
                self.git.refreshing = false;
                self.rebuild_git_dir_status();
                self.rebuild_git_rows();
                if ignored_changed && self.config.respect_gitignore {
                    self.refresh_tree();
                }
                self.request_line_marks();
                if self.git.refresh_again {
                    self.git.refresh_again = false;
                    self.refresh_git();
                }
            }
            BgMessage::GitLineMarks { path, marks } => {
                if let Some(buf) = self.buffers.get_mut(&path) {
                    buf.git_marks = marks;
                    self.bump_deco();
                }
            }
            BgMessage::GitDone { label, result } => {
                self.git.busy = false;
                self.busy = None;
                match result {
                    Ok(msg) => self.say(if msg.is_empty() { label } else { msg }),
                    Err(e) => self.error(format!("{label}: {e}")),
                }
                self.refresh_git();
                self.sync_from_disk();
            }
            BgMessage::Diff { request, doc } => {
                let kind = doc.kind;
                if let Some(page) = self.diff_pages.get_mut(&kind)
                    && page.request == request
                {
                    page.doc = Some(doc);
                    self.rebuild_diff_rows(kind);
                }
            }
            BgMessage::CommitGraph { request, rows } => {
                if request == self.req.graph {
                    self.graph.rows = rows;
                    self.graph.loading = false;
                    if self.graph.cursor >= self.graph.rows.len() {
                        self.graph.cursor = self.graph.rows.len().saturating_sub(1);
                    }
                }
            }
            BgMessage::Branches { request, branches } => {
                if request != self.req.branches {
                    return;
                }
                let entries: Vec<ListEntry> = branches
                    .into_iter()
                    .map(|b| {
                        let detail = if b.remote {
                            "remote".to_string()
                        } else {
                            b.upstream.unwrap_or_default()
                        };
                        ListEntry {
                            item: ListItem {
                                label: b.name.clone(),
                                detail,
                                hint: String::new(),
                                checked: b.current,
                                has_children: false,
                                matched: Vec::new(),
                            },
                            payload: Payload::Text(b.name),
                        }
                    })
                    .collect();
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && l.request == request
                {
                    l.entries = entries;
                    l.loading = false;
                    l.empty = "No branches".into();
                    Self::filter_list_entries(l);
                }
            }
            BgMessage::PullRequest { request, result } => {
                self.busy = None;
                if request != self.req.pr {
                    return;
                }
                match result {
                    Ok(pr) => {
                        self.last_pr = Some(pr.clone());
                        self.open_diff_page(
                            PageKind::PullRequest,
                            DiffSource::PullRequest(Box::new(pr)),
                            None,
                        );
                    }
                    Err(e) => self.error(e),
                }
            }
            BgMessage::FileList { request, files } => {
                self.file_list = Some(files.clone());
                if request != self.req.files {
                    return;
                }
                let entries = self.file_list_entries(&files);
                let mut refilter = false;
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && l.request == request
                {
                    l.entries = entries;
                    l.loading = false;
                    l.external_entries = false;
                    l.empty = "No matching files".into();
                    refilter = true;
                }
                if refilter {
                    self.refilter_top_list();
                }
            }
            BgMessage::SearchResults { request, groups, done } => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut()
                    && s.request == request
                {
                    let was_empty = s.groups.is_empty();
                    s.groups.extend(groups);
                    if was_empty
                        && let Some(first) = s.groups.first()
                        && !first.folded
                        && !first.matches.is_empty()
                    {
                        // Land on the first hit (index 1) so the preview pane shows immediately.
                        s.selected = 1;
                    }
                    if done {
                        s.scanning = false;
                    }
                }
            }
            BgMessage::FsChanged { git_history } => {
                self.file_list = None;
                self.sync_from_disk();
                self.refresh_git();
                if git_history && self.diff_pages.contains_key(&PageKind::AllChanges) {
                    if let Some(p) = self.diff_pages.get(&PageKind::AllChanges) {
                        let src = p.source.clone();
                        let back = p.back.clone();
                        self.open_diff_page(PageKind::AllChanges, src, back);
                    }
                }
            }
            BgMessage::ReviewChanged => {
                self.reload_review_notes();
                self.bump_deco();
            }
            BgMessage::Progress { label, done, total } => {
                let frame = self.busy.as_ref().map(|b| b.frame).unwrap_or(0);
                self.busy = Some(BusyState { label, done: Some(done), total: Some(total), frame });
            }
            BgMessage::BulkDone { label, result } => {
                self.busy = None;
                if let Some(file) = label.strip_prefix(FORMAT_TAG) {
                    self.formatted(Path::new(file), result);
                    return;
                }
                match result {
                    Ok(msg) => self.say(msg),
                    Err(e) => self.error(format!("{label}: {e}")),
                }
                self.sync_from_disk();
                self.refresh_git();
            }
            BgMessage::Lsp(ev) => self.handle_lsp_event(ev),
            BgMessage::ServersDiscovered { req, mut servers } => {
                if req != self.req.servers {
                    return;
                }
                // Preserve live status/metadata/containers of existing entries across refresh.
                for s in &mut servers {
                    if let Some(prev) = self.servers.entries.iter().find(|e| e.id == s.id) {
                        if matches!(
                            prev.status,
                            ServerStatus::Connected | ServerStatus::Connecting | ServerStatus::Local
                        ) {
                            s.status = prev.status.clone();
                        }
                        if prev.disk_summary.is_some() && s.disk_summary.is_none() {
                            s.disk_summary = prev.disk_summary.clone();
                        }
                        if prev.dq_available {
                            s.dq_available = true;
                        }
                        if !prev.containers.is_empty() && s.containers.is_empty() {
                            s.containers = prev.containers.clone();
                        }
                        s.containers_expanded = prev.containers_expanded;
                        if s.id == "local" {
                            s.root = self.servers.local_root.to_string_lossy().into_owned();
                        }
                    }
                }
                if !servers.is_empty() {
                    self.servers.entries = servers;
                    let panel_len = self.server_panel_items().len();
                    if self.servers.cursor >= panel_len {
                        self.servers.cursor = panel_len.saturating_sub(1);
                    }
                    if self.persist {
                        self.probe_primary_fleet();
                    }
                }
            }
            BgMessage::ServerConnected {
                req,
                server_id,
                root,
                nodes,
                dq_available,
                disk_summary,
                error,
            } => {
                if req != self.req.server_connect {
                    return;
                }
                self.servers.connecting = false;
                self.busy = None;
                if let Some(err) = error {
                    if let Some(s) = self.servers.entries.iter_mut().find(|e| e.id == server_id) {
                        s.status = ServerStatus::Error(err.clone());
                    }
                    self.error(format!("Connect failed ({server_id}): {err}"));
                    return;
                }
                let mut host_opt = None;
                if let Some(s) = self.servers.entries.iter_mut().find(|e| e.id == server_id) {
                    s.status = ServerStatus::Connected;
                    s.dq_available = dq_available;
                    if disk_summary.is_some() {
                        s.disk_summary = disk_summary;
                    }
                    s.root = root.to_string_lossy().into_owned();
                    host_opt = s.host.clone();
                }
                self.servers.active_id = server_id.clone();
                self.root = root.clone();
                self.reset_server_workspace();
                self.servers
                    .remote_dir_cache
                    .insert((server_id.clone(), root.clone()), nodes.clone());
                self.tree.remote_children.insert(root.clone(), nodes.clone());
                self.refresh_tree();
                if let Some(host) = host_opt {
                    self.prefetch_remote_children(&server_id, &host, &nodes);
                }
                self.request_dir_sizes(&root);
                self.refresh_git();
                self.sidebar_view = SidebarView::Files;
                self.focus = Focus::Tree;
                let label = self.active_server_label();
                self.say(format!("Connected to {label}"));
            }
            BgMessage::RemoteDirLoaded { req, server_id, dir, nodes, error } => {
                if let Some(err) = error {
                    if req != 0 && server_id == self.servers.active_id {
                        self.error(format!("List dir failed: {err}"));
                    }
                    return;
                }
                self.servers
                    .remote_dir_cache
                    .insert((server_id.clone(), dir.clone()), nodes.clone());
                if server_id != self.servers.active_id {
                    return;
                }
                self.tree.remote_children.insert(dir.clone(), nodes.clone());
                if dir == self.root || self.tree.expanded.contains(&dir) {
                    self.refresh_tree();
                }
                if req != 0
                    && let Some(host) = self.remote_host().map(str::to_string)
                {
                    self.prefetch_remote_children(&server_id, &host, &nodes);
                }
            }
            BgMessage::RemoteFileLoaded { req, server_id, path, result } => {
                self.busy = None;
                if server_id != self.servers.active_id || (self.req.remote_file != 0 && req != self.req.remote_file) {
                    return;
                }
                match result {
                    Ok(loaded) => {
                        let doc = Document::new(&loaded.text);
                        let meta = FileMeta {
                            path: path.clone(),
                            saved: loaded.text,
                            encoding: loaded.encoding,
                            mtime: loaded.mtime,
                        };
                        let buf = Buffer::new(doc, meta, self.registry.detect(&path));
                        self.buffers.insert(path.clone(), buf);
                        self.activate_loaded_file(path, false);
                    }
                    Err(e) => {
                        self.error(format!("{}: {e}", basename(&path)));
                    }
                }
            }
            BgMessage::RemoteFileSaved { req: _, server_id, path, error } => {
                self.busy = None;
                if server_id != self.servers.active_id {
                    return;
                }
                if let Some(err) = error {
                    self.error(format!("Save failed: {err}"));
                } else {
                    self.say(format!("Saved {}", basename(&path)));
                    self.refresh_git();
                    if let Some(parent) = path.parent() {
                        self.notify_dq_and_refresh_sizes(parent);
                    }
                }
            }
            BgMessage::DirSizesLoaded { req: _, server_id, dir: _, sizes } => {
                if server_id != self.servers.active_id {
                    return;
                }
                self.tree.dir_sizes.extend(sizes);
                self.refresh_tree();
            }
            BgMessage::ServerProbed { req, server_id, dq_available, disk_summary, error } => {
                if req != self.req.server_probe {
                    return;
                }
                if let Some(s) = self.servers.entries.iter_mut().find(|e| e.id == server_id) {
                    s.dq_available = dq_available;
                    if disk_summary.is_some() {
                        s.disk_summary = disk_summary;
                    }
                    if s.source != ServerSource::Local {
                        if let Some(err) = error {
                            s.status = ServerStatus::Error(err);
                        } else if !matches!(s.status, ServerStatus::Connecting) {
                            s.status = ServerStatus::Connected;
                        }
                    }
                }
            }
            BgMessage::ServerContainersLoaded { req, server_id, containers } => {
                if req != self.req.server_probe {
                    return;
                }
                if let Some(s) = self.servers.entries.iter_mut().find(|e| e.id == server_id) {
                    s.containers = containers;
                }
                let panel_len = self.server_panel_items().len();
                if self.servers.cursor >= panel_len {
                    self.servers.cursor = panel_len.saturating_sub(1);
                }
            }
        }
    }

    fn handle_lsp_event(&mut self, ev: LspEvent) {
        match ev {
            LspEvent::Diagnostics { path, server, items } => {
                let entry = self.diagnostics.entry(path.clone()).or_default();
                if items.is_empty() {
                    entry.remove(&server);
                    if entry.is_empty() {
                        self.diagnostics.remove(&path);
                    }
                } else {
                    entry.insert(server, items);
                }
                self.bump_deco();
            }
            LspEvent::ServerState { server, state } => {
                self.lsp_states.insert(server, state);
            }
            LspEvent::Hover { request, lines } => {
                if request != self.req.hover {
                    return;
                }
                if lines.is_empty() {
                    self.say("No documentation at cursor");
                } else {
                    self.open_hover("Documentation".into(), lines);
                }
            }
            LspEvent::Locations { request, title, hits } => {
                if request != self.req.locations {
                    return;
                }
                if hits.is_empty() {
                    self.say(format!("No {title} found"));
                } else if hits.len() == 1 {
                    let h = &hits[0];
                    if let Some(path) = &h.path {
                        self.open_at(path, h.line, h.col);
                    } else {
                        self.goto_pos(h.line, h.col);
                    }
                } else {
                    let entries: Vec<ListEntry> = hits
                        .into_iter()
                        .map(|m| {
                            let rel = m.path.as_deref().map(|p| self.rel(p)).unwrap_or_default();
                            ListEntry {
                                item: ListItem {
                                    label: format!("{}:{}", rel, m.line + 1),
                                    detail: m.preview.trim().to_string(),
                                    hint: String::new(),
                                    checked: false,
                                    has_children: false,
                                    matched: Vec::new(),
                                },
                                payload: Payload::Hit(m),
                            }
                        })
                        .collect();
                    self.open_list(ListKind::Locations, ListPurpose::Locations, &title, entries, "No locations");
                }
            }
            LspEvent::Completion { request, items } => {
                if request != self.req.completion || items.is_empty() || !self.editor_typing() {
                    return;
                }
                self.overlays.push(Overlay::Completion { items, selected: 0 });
            }
            LspEvent::Log { server, line } => {
                let logs = self.lsp_logs.entry(server).or_default();
                logs.push(line);
                if logs.len() > 200 {
                    logs.drain(..logs.len() - 200);
                }
            }
        }
    }
}
