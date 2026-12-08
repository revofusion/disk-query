//! Keyboard and bracketed-paste dispatcher across key-peek, overlays, global keymap,
//! sidebar panes, editor pages, rendered markdown, and text editing (normal & vim).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::app::overlays::{field_handle_key, field_insert_str};
use crate::app::panes::follow_scroll;
use crate::app::state::*;
use crate::core;
use crate::types::*;

impl App {
    pub(crate) fn handle_paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(top) = self.overlays.last_mut() {
            match top {
                Overlay::Prompt(p) => {
                    field_insert_str(&mut p.field, &text);
                    p.error = None;
                }
                Overlay::List(l) => {
                    field_insert_str(&mut l.query, &text);
                    self.refilter_top_list();
                }
                Overlay::Search(s) => {
                    let scope = s.scope;
                    if s.replace_focused {
                        if let Some(rep) = &mut s.replace {
                            field_insert_str(rep, &text);
                        }
                    } else {
                        field_insert_str(&mut s.query, &text);
                        self.trigger_search_update(scope == SearchScope::File);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.focus == Focus::Tree && self.sidebar_view == SidebarView::Git && self.git.editing {
            field_insert_str(&mut self.git.message, &text);
            return;
        }
        if self.focus == Focus::Tree
            && self.sidebar_view == SidebarView::Extensions
            && let Some(q) = &mut self.ext.query
        {
            field_insert_str(q, &text);
            return;
        }
        if self.editor_typing() {
            let norm = text.replace("\r\n", "\n").replace('\r', "\n");
            self.apply_editor_cmd(EditCommand::InsertText(norm));
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) {
        // Ignore key-release events (Kitty keyboard protocol).
        if key.kind == KeyEventKind::Release {
            return;
        }

        // Clear transient info status on keypress (keep warnings/errors until replaced? druk clears on next key).
        if self.status.as_ref().is_some_and(|s| s.tone == Tone::Info) {
            self.status = None;
        }

        // 1. Key peek (`Ctrl+K`).
        if self.peek {
            self.peek = false;
            if key.code == KeyCode::Esc || self.keymap.match_key(&key) == Some(Action::Peek) {
                return;
            }
        }

        // 2. Active overlay (top of stack).
        if !self.overlays.is_empty() {
            // Always allow Ctrl+Q to quit cleanly even from non-confirm overlays?
            // No: inside modals Esc closes the modal; only Ctrl+Q quits if no confirm is open.
            if self.handle_overlay_key(&key) {
                return;
            }
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        let primary = ctrl || super_key;

        // 3a. macOS Cmd+C: copy selection only (NEVER quits the app!).
        if super_key && !ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('c' | 'C')) {
            if self.editor_typing()
                && let Some(sel) = self.active_buffer().and_then(|b| b.doc.selected_text())
                && !sel.is_empty()
            {
                self.copy_text(&sel);
                self.say("Copied");
            }
            return;
        }

        // 3b. Ctrl+C: copy selection if any, else exit Vim visual/insert, else quit.
        if ctrl && !alt && matches!(key.code, KeyCode::Char('c' | 'C')) {
            if self.editor_typing() {
                if let Some(sel) = self.active_buffer().and_then(|b| b.doc.selected_text())
                    && !sel.is_empty()
                {
                    self.copy_text(&sel);
                    self.say("Copied");
                    return;
                }
                if self.vim_on() && self.vim.mode() != VimMode::Normal {
                    if let Some(path) = self.active_path().cloned()
                        && let Some(buf) = self.buffers.get_mut(&path)
                    {
                        self.vim.reset(&mut buf.doc);
                    }
                    return;
                }
            }
            self.request_quit();
            return;
        }

        // 4. Guards for editor-local chords that would otherwise collide with the shared
        //    `Alt|Shift` secondary bucket in `keymap.match_key` (e.g. `Cmd+Shift+Z` vs `Ctrl+Alt+Z`,
        //    `Cmd+Up` vs `Ctrl+Up`, `Cmd+Shift+Left/Right` vs `Ctrl+Alt+Left/Right`).
        let vim_ctrl_r = self.editor_typing()
            && self.vim_on()
            && self.vim.mode() == VimMode::Normal
            && ctrl
            && !alt
            && matches!(key.code, KeyCode::Char('r' | 'R'));
        let editor_redo = self.editor_typing()
            && primary
            && shift
            && !alt
            && matches!(key.code, KeyCode::Char('z' | 'Z'));
        let cmd_editor_nav = self.editor_typing()
            && super_key
            && !ctrl
            && !alt
            && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down);

        // 5. Global keymap chords (handles Ctrl+... AND macOS Cmd/SUPER+... via core::keybindings::matches).
        if !vim_ctrl_r
            && !editor_redo
            && !cmd_editor_nav
            && let Some(action) = self.keymap.match_key(&key)
        {
            self.dispatch(action);
            return;
        }

        // Standard non-Kitty terminals deliver Ctrl+Alt+M as Alt+Enter (ESC + CR).
        if alt && !ctrl && !super_key && key.code == KeyCode::Enter {
            self.dispatch(Action::ViewMarkdown);
            return;
        }

        // 6. Focus-specific dispatch.
        if self.focus == Focus::Tree && self.sidebar_visible {
            self.handle_sidebar_key(&key);
        } else {
            self.handle_editor_slot_key(&key, ctrl, alt, shift, super_key);
        }
    }

    fn handle_sidebar_key(&mut self, key: &KeyEvent) {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // If typing in git commit box or extension query, don't hijack Tab/BackTab/letters.
        if self.sidebar_view == SidebarView::Git && self.git.editing {
            self.handle_git_message_key(key);
            return;
        }
        if self.sidebar_view == SidebarView::Extensions && self.ext.query.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.ext.query = None;
                    return;
                }
                KeyCode::Enter => {
                    // Leave filter active or finish typing; keep query if non-empty.
                    if self.ext.query.as_ref().is_some_and(|q| q.value.is_empty()) {
                        self.ext.query = None;
                    } else {
                        self.ext_activate();
                    }
                    return;
                }
                KeyCode::Up => {
                    self.ext_move(-1);
                    return;
                }
                KeyCode::Down => {
                    self.ext_move(1);
                    return;
                }
                _ => {
                    if let Some(q) = &mut self.ext.query {
                        field_handle_key(q, key);
                    }
                    self.ext.cursor = 0;
                    self.ext.scroll = 0;
                    return;
                }
            }
        }

        // Sidebar-wide focus/view switching.
        match key.code {
            KeyCode::BackTab => {
                let idx = SidebarView::ALL.iter().position(|&v| v == self.sidebar_view).unwrap_or(0);
                let next = SidebarView::ALL[(idx + 1) % SidebarView::ALL.len()];
                self.show_sidebar_view(next);
                return;
            }
            KeyCode::Tab => {
                if self.active.is_some() || self.preview.is_some() {
                    self.focus = Focus::Editor;
                }
                return;
            }
            _ => {}
        }

        match self.sidebar_view {
            SidebarView::Files => self.handle_tree_key(key, alt, shift),
            SidebarView::Git => self.handle_git_panel_key(key),
            SidebarView::Extensions => self.handle_ext_panel_key(key),
            SidebarView::Servers => self.handle_servers_panel_key(key),
        }
    }

    fn handle_servers_panel_key(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.servers_move(-1),
            KeyCode::Down | KeyCode::Char('j') => self.servers_move(1),
            KeyCode::Enter => self.servers_activate(self.servers.cursor),
            KeyCode::Char(' ') => self.servers_toggle_expand(self.servers.cursor, None),
            KeyCode::Right | KeyCode::Char('l') => self.servers_toggle_expand(self.servers.cursor, Some(true)),
            KeyCode::Left | KeyCode::Char('h') => self.servers_toggle_expand(self.servers.cursor, Some(false)),
            KeyCode::Char('r') => {
                self.servers.remote_dir_cache.clear();
                self.refresh_servers();
                self.say("Refreshing fleet…");
            }
            KeyCode::Char('F') | KeyCode::Char('/') => self.dispatch(Action::Open),
            KeyCode::Esc if self.active.is_some() => {
                self.focus = Focus::Editor;
            }
            _ => {}
        }
    }

    fn handle_tree_key(&mut self, key: &KeyEvent, alt: bool, shift: bool) {
        let vim = self.vim_on();
        let page = self.hit.viewports.sidebar_list.max(10) as isize;
        match key.code {
            KeyCode::Up if shift => self.tree_extend(-1),
            KeyCode::Down if shift => self.tree_extend(1),
            KeyCode::Up => self.tree_move(-1),
            KeyCode::Down => self.tree_move(1),
            KeyCode::Char('k') if vim => self.tree_move(-1),
            KeyCode::Char('j') if vim => self.tree_move(1),
            KeyCode::PageUp => {
                if self.preview.is_some() {
                    self.preview_scroll(-1);
                } else {
                    self.tree_move(-page);
                }
            }
            KeyCode::PageDown => {
                if self.preview.is_some() {
                    self.preview_scroll(1);
                } else {
                    self.tree_move(page);
                }
            }
            KeyCode::Home => self.tree_move(-(self.tree.rows.len() as isize)),
            KeyCode::End => self.tree_move(self.tree.rows.len() as isize),
            KeyCode::Right if alt => self.tree_open_below(),
            KeyCode::Left if alt => self.tree_close_below(),
            KeyCode::Right | KeyCode::Char('l') if key.code == KeyCode::Right || vim => {
                if let Some(node) = self.selected_node().cloned() {
                    if node.is_dir {
                        if !self.tree.expanded.contains(&node.path) {
                            self.tree_toggle_expand(&node.path);
                        } else {
                            self.tree_move(1);
                        }
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('h') if key.code == KeyCode::Left || vim => {
                if let Some(node) = self.selected_node().cloned() {
                    if node.is_dir && self.tree.expanded.contains(&node.path) {
                        self.tree.expanded.remove(&node.path);
                        self.refresh_tree();
                    } else if let Some(parent) = node.path.parent()
                        && let Some(idx) = self.tree.rows.iter().position(|n| n.path == parent)
                    {
                        self.tree.cursor = idx;
                        self.keep_tree_visible();
                    }
                }
            }
            KeyCode::Enter => self.tree_activate_cursor(),
            KeyCode::Char(' ') => self.preview_toggle(),
            KeyCode::Char('a') => self.dispatch(Action::FileNew),
            KeyCode::Char('A') => self.dispatch(Action::FileNewDir),
            KeyCode::Char('r') => self.dispatch(Action::FileRename),
            KeyCode::Char('d') => self.dispatch(Action::FileDelete),
            KeyCode::Char('x') => self.dispatch(Action::FileCut),
            KeyCode::Char('c') => self.dispatch(Action::FileCopy),
            KeyCode::Char('p') => self.dispatch(Action::FilePaste),
            KeyCode::Char('[') => self.nudge_sidebar(-2),
            KeyCode::Char(']') => self.nudge_sidebar(2),
            KeyCode::Char('S') => self.dispatch(Action::TreeToggleSort),
            KeyCode::Char('F') | KeyCode::Char('/') => self.dispatch(Action::Open),
            KeyCode::Esc => {
                if self.preview.is_some() {
                    self.preview_close();
                } else if !self.tree.marked.is_empty() {
                    self.tree_clear_marks();
                } else if !self.tree.clip.is_empty() {
                    self.tree_cancel_take();
                } else if self.active.is_some() {
                    self.focus = Focus::Editor;
                }
            }
            _ => {}
        }
    }

    fn handle_git_message_key(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.git.editing = false;
            }
            KeyCode::Enter => {
                let msg = self.git.message.value.clone();
                self.git_commit_with_message(msg, false, CommitThen::Nothing);
            }
            KeyCode::Up => self.git_walk_message_history(1),
            KeyCode::Down => self.git_walk_message_history(-1),
            _ => {
                field_handle_key(&mut self.git.message, key);
            }
        }
    }

    fn handle_git_panel_key(&mut self, key: &KeyEvent) {
        let vim = self.vim_on();
        let page = self.hit.viewports.sidebar_list.max(10) as isize;
        match key.code {
            KeyCode::Up => self.git_move(-1),
            KeyCode::Down => self.git_move(1),
            KeyCode::Char('k') if vim => self.git_move(-1),
            KeyCode::Char('j') if vim => self.git_move(1),
            KeyCode::PageUp => self.git_move(-page),
            KeyCode::PageDown => self.git_move(page),
            KeyCode::Right => self.git_fold(false),
            KeyCode::Left => self.git_fold(true),
            KeyCode::Enter => self.git_open_row(self.git.cursor),
            KeyCode::Char(' ') => self.git_toggle_stage(),
            KeyCode::Char('a') => self.dispatch(Action::GitDiffAll),
            KeyCode::Char('c') => {
                self.git.editing = true;
            }
            KeyCode::Char('d') => self.dispatch(Action::GitDiscard),
            KeyCode::Char('p') => self.dispatch(Action::GitPush),
            KeyCode::Char('s') => self.dispatch(Action::GitSync),
            KeyCode::Char('b') => self.dispatch(Action::GitBranchSwitch),
            KeyCode::Char('B') => self.dispatch(Action::GitCompare),
            KeyCode::Char('g') => self.dispatch(Action::GitGraph),
            KeyCode::Char('P') => self.dispatch(Action::GitPullRequest),
            KeyCode::Char('S') => self.dispatch(Action::GitDiffLayout),
            KeyCode::Char('w') => self.dispatch(Action::WorktreeSwitch),
            KeyCode::Char('r') => self.refresh_git(),
            KeyCode::Esc if self.active.is_some() => {
                self.focus = Focus::Editor;
            }
            _ => {}
        }
    }

    fn handle_ext_panel_key(&mut self, key: &KeyEvent) {
        let vim = self.vim_on();
        match key.code {
            KeyCode::Up => self.ext_move(-1),
            KeyCode::Down => self.ext_move(1),
            KeyCode::Char('k') if vim => self.ext_move(-1),
            KeyCode::Char('j') if vim => self.ext_move(1),
            KeyCode::Right => self.ext_fold(false),
            KeyCode::Left => self.ext_fold(true),
            KeyCode::Enter => self.ext_activate(),
            KeyCode::Char('/') => {
                self.ext.query = Some(TextField {
                    value: String::new(),
                    cursor: 0,
                    placeholder: "Filter extensions…".into(),
                });
            }
            KeyCode::Char('u') => self.dispatch(Action::ExtensionsUpdate),
            KeyCode::Esc if self.active.is_some() => {
                self.focus = Focus::Editor;
            }
            _ => {}
        }
    }

    fn handle_editor_slot_key(
        &mut self,
        key: &KeyEvent,
        ctrl: bool,
        alt: bool,
        shift: bool,
        super_key: bool,
    ) {
        // Preview quick-look.
        if self.preview.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char(' ') => {
                    self.preview_close();
                    if self.sidebar_visible {
                        self.focus = Focus::Tree;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(p) = &mut self.preview {
                        p.scroll = p.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(p) = &mut self.preview {
                        p.scroll += 1;
                    }
                }
                KeyCode::PageUp => self.preview_scroll(-1),
                KeyCode::PageDown => self.preview_scroll(1),
                _ => {}
            }
            return;
        }

        // Pages (Diff, Graph, Settings, LspStatus).
        if let Some(kind) = self.active_page() {
            self.handle_page_key(kind, key);
            return;
        }

        // Rendered markdown view.
        if self.is_rendered_active() {
            let page = self.hit.viewports.page_list.max(10) as usize;
            match key.code {
                KeyCode::Tab | KeyCode::Char('e' | 'q') => self.toggle_rendered(),
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.md_scroll = buf.md_scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.md_scroll += 1;
                    }
                }
                KeyCode::PageUp => {
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.md_scroll = buf.md_scroll.saturating_sub(page);
                    }
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.md_scroll += page;
                    }
                }
                KeyCode::Home => {
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.md_scroll = 0;
                    }
                }
                KeyCode::Esc if self.sidebar_visible => {
                    self.focus = Focus::Tree;
                }
                _ => {}
            }
            return;
        }

        // Text editor buffer.
        if self.active_buffer().is_some() {
            self.handle_text_editor_key(key, ctrl, alt, shift, super_key);
            return;
        }

        // Welcome screen (or image placeholder).
        match key.code {
            KeyCode::Enter => {
                if self.sidebar_visible && self.sidebar_view == SidebarView::Files {
                    self.tree_activate_cursor();
                } else {
                    self.open_file_picker();
                }
            }
            KeyCode::Char('/') | KeyCode::Char('F') => self.dispatch(Action::Open),
            KeyCode::Tab | KeyCode::Esc if self.sidebar_visible => {
                self.focus = Focus::Tree;
            }
            _ => {}
        }
    }

    fn handle_page_key(&mut self, kind: PageKind, key: &KeyEvent) {
        let page = self.hit.viewports.page_list.max(10) as usize;
        match kind {
            PageKind::AllChanges | PageKind::Commit | PageKind::Compare | PageKind::PullRequest => {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            p.scroll = p.scroll.saturating_sub(1);
                            p.cursor = p.cursor.saturating_sub(1);
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            let max = p.rows.len().saturating_sub(1);
                            p.scroll = (p.scroll + 1).min(max);
                            p.cursor = (p.cursor + 1).min(max);
                        }
                    }
                    KeyCode::PageUp => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            p.scroll = p.scroll.saturating_sub(page);
                            p.cursor = p.scroll;
                        }
                    }
                    KeyCode::PageDown => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            let max = p.rows.len().saturating_sub(1);
                            p.scroll = (p.scroll + page).min(max);
                            p.cursor = p.scroll;
                        }
                    }
                    KeyCode::Home => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            p.scroll = 0;
                            p.cursor = 0;
                        }
                    }
                    KeyCode::End => {
                        if let Some(p) = self.diff_pages.get_mut(&kind) {
                            let max = p.rows.len().saturating_sub(1);
                            p.scroll = max.saturating_sub(page);
                            p.cursor = max;
                        }
                    }
                    KeyCode::Char('s' | 'S') => self.dispatch(Action::GitDiffLayout),
                    KeyCode::Char('w') => {
                        let next = !self.config.diff_wrap;
                        self.patch_user("diffWrap", serde_json::json!(next));
                        self.say(if next { "Diff wrap on" } else { "Diff wrap off" });
                    }
                    KeyCode::Tab => self.diff_jump_row(kind, true, false),
                    KeyCode::BackTab => self.diff_jump_row(kind, false, false),
                    KeyCode::Char(']') => self.diff_jump_row(kind, true, true),
                    KeyCode::Char('[') => self.diff_jump_row(kind, false, true),
                    KeyCode::Left | KeyCode::Char('h') => self.diff_set_fold(kind, true),
                    KeyCode::Right | KeyCode::Char('l') => self.diff_set_fold(kind, false),
                    KeyCode::Char('o') => {
                        if kind == PageKind::PullRequest {
                            self.dispatch(Action::GitOpenPullRequestWeb);
                        } else if kind == PageKind::Commit {
                            self.dispatch(Action::GitOpenCommitWeb);
                        } else {
                            self.diff_open_selected_file(kind);
                        }
                    }
                    KeyCode::Enter => self.diff_activate_row(kind),
                    KeyCode::Char(' ') => self.diff_toggle_fold_or_viewed(kind),
                    KeyCode::Char('r') => {
                        if let Some(p) = self.diff_pages.get(&kind) {
                            let src = p.source.clone();
                            let back = p.back.clone();
                            self.open_diff_page(kind, src, back);
                        }
                    }
                    KeyCode::Esc => {
                        let back = self.diff_pages.get(&kind).and_then(|p| p.back.clone());
                        if let Some(b) = back
                            && self.tabs.contains(&b)
                        {
                            self.activate(b);
                        } else if self.sidebar_visible {
                            self.sidebar_view = SidebarView::Git;
                            self.focus = Focus::Tree;
                        } else {
                            self.close_page(kind);
                        }
                    }
                    _ => {}
                }
            }
            PageKind::Graph => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.graph.cursor = self.graph.cursor.saturating_sub(1);
                    follow_scroll(self.graph.cursor, &mut self.graph.scroll, page);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !self.graph.rows.is_empty() {
                        self.graph.cursor = (self.graph.cursor + 1).min(self.graph.rows.len() - 1);
                        follow_scroll(self.graph.cursor, &mut self.graph.scroll, page);
                    }
                }
                KeyCode::PageUp => {
                    self.graph.cursor = self.graph.cursor.saturating_sub(page);
                    follow_scroll(self.graph.cursor, &mut self.graph.scroll, page);
                }
                KeyCode::PageDown => {
                    if !self.graph.rows.is_empty() {
                        self.graph.cursor = (self.graph.cursor + page).min(self.graph.rows.len() - 1);
                        follow_scroll(self.graph.cursor, &mut self.graph.scroll, page);
                    }
                }
                KeyCode::Enter => {
                    if let Some(row) = self.graph.rows.get(self.graph.cursor).cloned() {
                        self.open_diff_page(
                            PageKind::Commit,
                            DiffSource::Commit(row.oid),
                            Some(TabId::Page(PageKind::Graph)),
                        );
                    }
                }
                KeyCode::Char('o') => self.dispatch(Action::GitOpenCommitWeb),
                KeyCode::Char('r') => self.open_commit_graph(),
                KeyCode::Esc => {
                    if self.sidebar_visible {
                        self.focus = Focus::Tree;
                    } else {
                        self.close_page(PageKind::Graph);
                    }
                }
                _ => {}
            },
            PageKind::Settings => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.settings_move(-1),
                KeyCode::Down | KeyCode::Char('j') => self.settings_move(1),
                KeyCode::PageUp => self.settings_move(-(page as isize)),
                KeyCode::PageDown => self.settings_move(page as isize),
                KeyCode::Left | KeyCode::Char('h') => self.settings_step(-1),
                KeyCode::Right | KeyCode::Char('l') => self.settings_step(1),
                KeyCode::Enter | KeyCode::Char(' ') => self.settings_activate(),
                KeyCode::Backspace | KeyCode::Delete => self.settings_reset(),
                KeyCode::Tab => {
                    self.settings.scope = match self.settings.scope {
                        ConfigScope::User => ConfigScope::Project,
                        ConfigScope::Project => ConfigScope::User,
                    };
                    self.ensure_settings_cursor();
                }
                KeyCode::Esc => {
                    if self.sidebar_visible {
                        self.focus = Focus::Tree;
                    } else {
                        self.close_page(PageKind::Settings);
                    }
                }
                _ => {}
            },
            PageKind::LspStatus => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.lsp_page.cursor = self.lsp_page.cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let count = self.lsp.as_ref().map(|l| l.status().len()).unwrap_or(0);
                    if count > 0 {
                        self.lsp_page.cursor = (self.lsp_page.cursor + 1).min(count - 1);
                    }
                }
                KeyCode::Char('r') => self.dispatch(Action::ProblemsRestart),
                KeyCode::Esc => {
                    if self.sidebar_visible {
                        self.focus = Focus::Tree;
                    } else {
                        self.close_page(PageKind::LspStatus);
                    }
                }
                _ => {}
            },
        }
    }

    pub(crate) fn diff_activate_row(&mut self, kind: PageKind) {
        let Some(page) = self.diff_pages.get(&kind) else { return };
        let Some(row) = page.rows.get(page.cursor).cloned() else { return };
        match row {
            DiffRow::FileHeader { file, .. } => {
                if let Some(p) = self.diff_pages.get_mut(&kind)
                    && let Some(doc) = &mut p.doc
                    && let Some(df) = doc.files.get_mut(file)
                {
                    df.folded = !df.folded;
                }
                self.rebuild_diff_rows(kind);
            }
            DiffRow::Line { file, line } => {
                let target = self
                    .diff_pages
                    .get(&kind)
                    .and_then(|p| p.doc.as_ref())
                    .and_then(|d| d.files.get(file))
                    .map(|df| (df.path.clone(), line.new_no.or(line.old_no).unwrap_or(1).saturating_sub(1)));
                if let Some((path, ln)) = target
                    && path.exists()
                {
                    self.open_at(&path, ln, 0);
                }
            }
            DiffRow::Split { file, right, left } => {
                let ln = right
                    .and_then(|l| l.new_no)
                    .or_else(|| left.and_then(|l| l.old_no))
                    .unwrap_or(1)
                    .saturating_sub(1);
                let path = self
                    .diff_pages
                    .get(&kind)
                    .and_then(|p| p.doc.as_ref())
                    .and_then(|d| d.files.get(file))
                    .map(|df| df.path.clone());
                if let Some(path) = path
                    && path.exists()
                {
                    self.open_at(&path, ln, 0);
                }
            }
            _ => {}
        }
    }

    fn diff_jump_row(&mut self, kind: PageKind, forward: bool, hunk: bool) {
        let Some(p) = self.diff_pages.get_mut(&kind) else { return };
        let len = p.rows.len();
        if len == 0 {
            return;
        }
        let matches = |r: &DiffRow| {
            if hunk {
                matches!(r, DiffRow::HunkHeader { .. } | DiffRow::FileHeader { .. })
            } else {
                matches!(r, DiffRow::FileHeader { .. })
            }
        };
        let target = if forward {
            ((p.cursor + 1)..len)
                .find(|&i| matches(&p.rows[i]))
                .or_else(|| (0..=p.cursor).find(|&i| matches(&p.rows[i])))
        } else {
            (0..p.cursor)
                .rev()
                .find(|&i| matches(&p.rows[i]))
                .or_else(|| (p.cursor..len).rev().find(|&i| matches(&p.rows[i])))
        };
        if let Some(idx) = target {
            p.cursor = idx;
            p.scroll = idx;
        }
    }

    fn diff_set_fold(&mut self, kind: PageKind, fold: bool) {
        let file_idx = self.diff_pages.get(&kind).and_then(|p| match p.rows.get(p.cursor)? {
            DiffRow::FileHeader { file, .. }
            | DiffRow::HunkHeader { file, .. }
            | DiffRow::Line { file, .. }
            | DiffRow::Split { file, .. }
            | DiffRow::Gap { file, .. }
            | DiffRow::Binary { file } => Some(*file),
            DiffRow::Blank => None,
        });
        let Some(file) = file_idx else { return };
        if let Some(p) = self.diff_pages.get_mut(&kind)
            && let Some(doc) = &mut p.doc
            && let Some(df) = doc.files.get_mut(file)
        {
            df.folded = fold;
        }
        self.rebuild_diff_rows(kind);
        if let Some(p) = self.diff_pages.get_mut(&kind)
            && let Some(header_idx) = p
                .rows
                .iter()
                .position(|r| matches!(r, DiffRow::FileHeader { file: f, .. } if *f == file))
        {
            p.cursor = header_idx;
            if p.scroll > header_idx {
                p.scroll = header_idx;
            }
        }
    }

    fn diff_open_selected_file(&mut self, kind: PageKind) {
        let target = self.diff_pages.get(&kind).and_then(|p| {
            let file_idx = match p.rows.get(p.cursor)? {
                DiffRow::FileHeader { file, .. }
                | DiffRow::HunkHeader { file, .. }
                | DiffRow::Line { file, .. }
                | DiffRow::Split { file, .. }
                | DiffRow::Gap { file, .. }
                | DiffRow::Binary { file } => *file,
                DiffRow::Blank => return None,
            };
            p.doc.as_ref()?.files.get(file_idx).map(|f| f.path.clone())
        });
        if let Some(path) = target
            && path.exists()
        {
            self.open_file(&path, false);
        }
    }

    fn diff_toggle_fold_or_viewed(&mut self, kind: PageKind) {
        let Some(page) = self.diff_pages.get(&kind) else { return };
        let Some(DiffRow::FileHeader { file, .. }) = page.rows.get(page.cursor) else { return };
        let file = *file;
        if kind == PageKind::PullRequest
            && let Some(pr) = self.last_pr.clone()
            && let Some(p) = self.diff_pages.get_mut(&kind)
            && let Some(doc) = &mut p.doc
            && let Some(df) = doc.files.get_mut(file)
        {
            let next = !df.viewed.unwrap_or(false);
            df.viewed = Some(next);
            let rel = df.rel.clone();
            self.rebuild_diff_rows(kind);
            let root = self.root.clone();
            self.spawn(move || {
                let res = core::git::set_pr_file_viewed(&root, &pr, &rel, next);
                Some(BgMessage::GitDone { label: "PR viewed".into(), result: res })
            });
            return;
        }
        if let Some(p) = self.diff_pages.get_mut(&kind)
            && let Some(doc) = &mut p.doc
            && let Some(df) = doc.files.get_mut(file)
        {
            df.folded = !df.folded;
        }
        self.rebuild_diff_rows(kind);
    }

    fn handle_text_editor_key(
        &mut self,
        key: &KeyEvent,
        ctrl: bool,
        alt: bool,
        shift: bool,
        super_key: bool,
    ) {
        let primary = ctrl || super_key;

        // Vim mode gets first turn when enabled (only when Cmd/SUPER is not held).
        if self.vim_on() && !super_key {
            let outcome = {
                let Some(path) = self.active_path().cloned() else { return };
                let Some(buf) = self.buffers.get_mut(&path) else { return };
                let out = self.vim.handle_key(&mut buf.doc, key);
                if out.consumed {
                    buf.scroll.free_scroll = false;
                }
                if out.center {
                    buf.scroll.center_pending = true;
                }
                out
            };
            if let Some(yanked) = outcome.yanked {
                self.copy_text(&yanked);
            }
            if outcome.edited {
                self.schedule_lsp_change();
            }
            if outcome.consumed {
                return;
            }
            // In Vim Normal mode, Esc returns to sidebar if visible.
            if key.code == KeyCode::Esc && self.vim.mode() == VimMode::Normal {
                if self.problem_card.is_some() {
                    self.problem_card = None;
                    self.bump_deco();
                } else if self.sidebar_visible {
                    self.focus = Focus::Tree;
                }
                return;
            }
        }

        let page_h = self.hit.viewports.editor_text.height.max(10) as usize;

        match key.code {
            KeyCode::Esc => {
                if self.problem_card.is_some() {
                    self.problem_card = None;
                    self.bump_deco();
                } else if self.active_buffer().and_then(|b| b.doc.selection()).is_some() {
                    self.apply_editor_cmd(EditCommand::ClearSelection);
                } else if self.sidebar_visible {
                    self.focus = Focus::Tree;
                }
            }
            KeyCode::Char('z' | 'Z') if primary && shift && !alt => self.apply_editor_cmd(EditCommand::Redo),
            KeyCode::Char('z' | 'Z') if primary && !alt => self.apply_editor_cmd(EditCommand::Undo),
            KeyCode::Char('y' | 'Y') if primary && !alt => self.apply_editor_cmd(EditCommand::Redo),
            KeyCode::Char('a' | 'A') if primary && !alt => self.apply_editor_cmd(EditCommand::SelectAll),
            KeyCode::Char('x' | 'X') if primary && !alt => {
                if let Some(sel) = self.active_buffer().and_then(|b| b.doc.selected_text())
                    && !sel.is_empty()
                {
                    self.copy_text(&sel);
                    self.apply_editor_cmd(EditCommand::Backspace);
                } else if let Some(line) = self.active_buffer().map(|b| {
                    let l = b.doc.cursor().line;
                    format!("{}\n", b.doc.line(l))
                }) {
                    self.copy_text(&line);
                    self.apply_editor_cmd(EditCommand::DeleteLines);
                }
            }
            KeyCode::Char('v' | 'V') if primary && !alt => {
                if let Some(text) = core::clipboard::paste() {
                    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.apply_editor_cmd(EditCommand::InsertText(norm));
                }
            }
            KeyCode::Char('/' | 'l' | 'L' | '_') if primary && !alt => {
                self.dispatch(Action::EditorToggleComment)
            }
            KeyCode::Char(' ') if ctrl && !alt => self.dispatch(Action::EditorComplete),
            KeyCode::Char('u') if ctrl && !alt => self.apply_editor_cmd(EditCommand::DeleteToLineStart),
            KeyCode::Char('d') if ctrl && !alt => {
                self.apply_editor_cmd(EditCommand::Move { motion: Motion::PageDown(page_h), extend: shift });
            }
            KeyCode::Up if alt && shift => self.apply_editor_cmd(EditCommand::DuplicateLines { up: true }),
            KeyCode::Down if alt && shift => self.apply_editor_cmd(EditCommand::DuplicateLines { up: false }),
            KeyCode::Up if alt => self.apply_editor_cmd(EditCommand::MoveLines { up: true }),
            KeyCode::Down if alt => self.apply_editor_cmd(EditCommand::MoveLines { up: false }),
            KeyCode::Tab => self.apply_editor_cmd(EditCommand::Indent),
            KeyCode::BackTab => self.apply_editor_cmd(EditCommand::Outdent),
            KeyCode::Enter if !alt && !ctrl && !super_key => self.apply_editor_cmd(EditCommand::Newline),
            KeyCode::Backspace => {
                let cmd = if super_key {
                    EditCommand::DeleteToLineStart
                } else if ctrl || alt {
                    EditCommand::DeleteWordLeft
                } else {
                    EditCommand::Backspace
                };
                self.apply_editor_cmd(cmd);
            }
            KeyCode::Delete => {
                let cmd = if ctrl || alt { EditCommand::DeleteWordRight } else { EditCommand::Delete };
                self.apply_editor_cmd(cmd);
            }
            KeyCode::Left => {
                let motion = if super_key {
                    Motion::LineStart
                } else if ctrl || alt {
                    Motion::WordLeft
                } else {
                    Motion::Left
                };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::Right => {
                let motion = if super_key {
                    Motion::LineEnd
                } else if ctrl || alt {
                    Motion::WordRight
                } else {
                    Motion::Right
                };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::Up => {
                let motion = if super_key { Motion::DocStart } else { Motion::Up };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::Down => {
                let motion = if super_key { Motion::DocEnd } else { Motion::Down };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::Home => {
                let motion = if primary { Motion::DocStart } else { Motion::LineStart };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::End => {
                let motion = if primary { Motion::DocEnd } else { Motion::LineEnd };
                self.apply_editor_cmd(EditCommand::Move { motion, extend: shift });
            }
            KeyCode::PageUp => {
                self.apply_editor_cmd(EditCommand::Move { motion: Motion::PageUp(page_h), extend: shift });
            }
            KeyCode::PageDown => {
                self.apply_editor_cmd(EditCommand::Move { motion: Motion::PageDown(page_h), extend: shift });
            }
            KeyCode::Char(c) if !ctrl && !alt && !super_key => {
                self.apply_editor_cmd(EditCommand::InsertChar(c));
            }
            _ => {}
        }
    }
}
