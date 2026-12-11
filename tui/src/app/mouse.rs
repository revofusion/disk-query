//! Mouse event handling via `HitMap`: clicks, double-click tab pinning / tree open / word select,
//! divider & scrollbar & selection drags, and wheel scrolling.

use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use crate::app::overlays::search_flat_len;
use crate::app::panes::follow_scroll;
use crate::app::state::*;
use crate::editor;
use crate::types::*;

const DOUBLE_CLICK_MS: u64 = 400;

/// Only targets that paint a hover tint need a redraw when the mouse enters/leaves them.
/// Moving the mouse across `EditorText`, `EditorScrollbar`, or empty space never redraws.
fn is_hover_sensitive(target: &HitTarget) -> bool {
    !matches!(
        target,
        HitTarget::EditorText
            | HitTarget::EditorScrollbar
            | HitTarget::OverlayPanel
            | HitTarget::OverlayBackdrop
    )
}

/// Wheel-scroll a list viewport, clamping `scroll` to `0..=len.saturating_sub(vis_h)`
/// and keeping `cursor` inside `[scroll .. scroll + vis_h - 1]` so `follow()` does not
/// snap the viewport back to the old cursor row.
fn wheel_list(len: usize, vis_h: usize, scroll: &mut usize, cursor: &mut usize, delta: isize) {
    if len == 0 {
        return;
    }
    let h = vis_h.max(1);
    let max_scroll = len.saturating_sub(h);
    *scroll = (*scroll as isize + delta).clamp(0, max_scroll as isize) as usize;
    let lo = *scroll;
    let hi = (*scroll + h - 1).min(len - 1);
    if *cursor < lo {
        *cursor = lo;
    } else if *cursor > hi {
        *cursor = hi;
    }
}

impl App {
    fn point_in_sidebar(&self, col: u16, row: u16) -> bool {
        let sr = self.hit.viewports.sidebar_rect;
        let in_sidebar_rect = sr.width > 0
            && sr.height > 0
            && col >= sr.x
            && col < sr.x.saturating_add(sr.width)
            && row >= sr.y
            && row < sr.y.saturating_add(sr.height);
        in_sidebar_rect
            || self.hit.hit(col, row).is_some_and(|h| {
                matches!(
                    h.target,
                    HitTarget::SidebarTab(_)
                        | HitTarget::SidebarRow(_)
                        | HitTarget::ServerRow(_)
                        | HitTarget::ServerToggleExpand(_)
                        | HitTarget::TreeSortToggle
                        | HitTarget::CollapseAll
                        | HitTarget::ProjectName
                        | HitTarget::CommitMessage
                        | HitTarget::CommitButton
                        | HitTarget::SyncButton
                        | HitTarget::ExtensionsQuery
                )
            })
    }

    fn point_in_tabs(&self, col: u16, row: u16) -> bool {
        let tr = self.hit.viewports.tabs_rect;
        tr.width > 0
            && tr.height > 0
            && row >= tr.y
            && row < tr.y.saturating_add(tr.height)
            && col >= tr.x
            && col < tr.x.saturating_add(tr.width)
    }

    fn scroll_tabs_by(&mut self, delta: isize) -> bool {
        let vw = self.hit.viewports.tabs_rect.width;
        let total = self.hit.viewports.tabs_content_width;
        let max_scroll = total.saturating_sub(vw);
        let next = (self.tab_scroll_x as isize + delta).clamp(0, max_scroll as isize) as u16;
        if next != self.tab_scroll_x {
            self.tab_scroll_x = next;
            true
        } else {
            false
        }
    }

    /// Horizontal scroll (`ScrollLeft` / `ScrollRight`) in the tab bar or text editor (when wrap is off).
    pub(crate) fn handle_hwheel(&mut self, col: u16, row: u16, delta: isize) -> bool {
        if delta == 0 || !self.overlays.is_empty() {
            return false;
        }
        if self.point_in_tabs(col, row) {
            return self.scroll_tabs_by(delta);
        }
        if self.point_in_sidebar(col, row)
            || self.preview.is_some()
            || self.active_page().is_some()
            || self.is_rendered_active()
            || self.config.wrap
        {
            return false;
        }
        if let Some(buf) = self.active_buffer_mut() {
            let next = (buf.scroll.hscroll as isize + delta).max(0) as usize;
            if next != buf.scroll.hscroll {
                buf.scroll.hscroll = next;
                buf.scroll.free_scroll = true;
                return true;
            }
        }
        false
    }

    fn scroll_sidebar_by(&mut self, delta: isize) {
        let side_h = usize::from(self.hit.viewports.sidebar_list).max(1);
        match self.sidebar_view {
            SidebarView::Files => {
                let len = self.tree.rows.len();
                wheel_list(len, side_h, &mut self.tree.scroll, &mut self.tree.cursor, delta);
            }
            SidebarView::Git => {
                let len = self.git.rows.len();
                wheel_list(len, side_h, &mut self.git.scroll, &mut self.git.cursor, delta);
            }
            SidebarView::Extensions => {
                let len = self.ext_rows().len();
                wheel_list(len, side_h, &mut self.ext.scroll, &mut self.ext.cursor, delta);
            }
            SidebarView::Servers => {
                let len = self.server_panel_items().len();
                wheel_list(len, side_h, &mut self.servers.scroll, &mut self.servers.cursor, delta);
            }
        }
    }

    pub(crate) fn handle_mouse(&mut self, ev: MouseEvent) -> bool {
        let (col, row) = (ev.column, ev.row);
        self.mouse = Some((col, row));

        match ev.kind {
            MouseEventKind::Moved => {
                let hit_target = self.hit.hit(col, row).map(|h| h.target.clone());
                let mut changed = false;
                if let Some(HitTarget::OverlayItem(i)) = &hit_target
                    && let Some(Overlay::ContextMenu { entries, selected, .. }) = self.overlays.last_mut()
                    && entries.get(*i).is_some_and(|(item, _)| item.enabled)
                    && *selected != *i
                {
                    *selected = *i;
                    changed = true;
                }
                let next = hit_target.filter(is_hover_sensitive);
                if next != self.hover_target {
                    self.hover_target = next;
                    changed = true;
                }
                changed
            }
            MouseEventKind::Up(_) => {
                if let Some(drag) = self.drag.take() {
                    if drag == Drag::Divider {
                        self.user_config.sidebar_width = self.config.sidebar_width;
                        self.save_layer(ConfigScope::User);
                    }
                    true
                } else {
                    false
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => self.handle_drag(col, row),
            MouseEventKind::ScrollUp => {
                self.handle_wheel(col, row, -1);
                true
            }
            MouseEventKind::ScrollDown => {
                self.handle_wheel(col, row, 1);
                true
            }
            MouseEventKind::ScrollLeft => self.handle_hwheel(col, row, -2),
            MouseEventKind::ScrollRight => self.handle_hwheel(col, row, 2),
            MouseEventKind::Down(MouseButton::Middle) => {
                if let Some(hit) = self.hit.hit(col, row).cloned()
                    && let HitTarget::Tab(idx) = hit.target
                    && let Some(id) = self.tabs.get(idx).cloned()
                {
                    self.close_tab(&id, false);
                    return true;
                }
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.peek {
                    self.peek = false;
                }
                self.handle_left_click(col, row);
                true
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.peek {
                    self.peek = false;
                }
                self.handle_right_click(col, row)
            }
            _ => false,
        }
    }

    fn handle_drag(&mut self, col: u16, row: u16) -> bool {
        let Some(drag) = self.drag else { return false };
        match drag {
            Drag::Divider => {
                let raw = match self.config.sidebar_position {
                    SidebarPosition::Left => col,
                    SidebarPosition::Right => self.screen.0.saturating_sub(col.saturating_add(1)),
                };
                let clamped = raw.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
                let next = SidebarWidth::Fixed(clamped);
                if self.config.sidebar_width != next {
                    self.config.sidebar_width = next;
                    true
                } else {
                    false
                }
            }
            Drag::Scrollbar { grab } => {
                self.scroll_editor_to_track_row(row, grab);
                true
            }
            Drag::Select => {
                let area = self.hit.viewports.editor_text;
                if let Some(view) = &self.last_view
                    && area.height > 0
                {
                    let r = row.saturating_sub(area.y).min(area.height.saturating_sub(1)) as usize;
                    let c = col.saturating_sub(area.x) as usize + view.hscroll;
                    if let Some(pos) = editor::view::screen_to_pos(view, r, c) {
                        let cur = self.active_buffer().map(|b| b.doc.cursor());
                        if cur != Some(pos) {
                            self.apply_editor_cmd(EditCommand::SetCursor { pos, extend: true });
                            return true;
                        }
                    }
                }
                false
            }
        }
    }

    /// Scroll so the thumb's top sits `grab` rows above the pointer's track row, using
    /// the geometry of the view that was drawn (`thumb`'s exact inverse).
    fn scroll_editor_to_track_row(&mut self, row: u16, grab: usize) {
        let area = self.hit.viewports.editor_text;
        let Some(view) = &self.last_view else { return };
        let height = view.track.len();
        if area.height == 0 || height == 0 {
            return;
        }
        let rel = usize::from(row.saturating_sub(area.y)).min(height - 1);
        let top = editor::view::top_for_thumb(view.scroll_lines, height, view.max_top, rel.saturating_sub(grab));
        if let Some(buf) = self.active_buffer_mut() {
            buf.scroll.top_line = top;
            buf.scroll.top_segment = 0;
            buf.scroll.center_pending = false;
            buf.scroll.free_scroll = true;
        }
    }

    /// Rows between the drawn thumb's top and track row `row`: kept while dragging when
    /// the thumb itself is pressed; a press elsewhere on the track centres the thumb there.
    fn scrollbar_grab(&self, row: u16) -> usize {
        let Some(view) = &self.last_view else { return 0 };
        let rel = usize::from(row.saturating_sub(self.hit.viewports.editor_text.y));
        let Some(start) = view.track.iter().position(|c| c.thumb) else { return 0 };
        let len = view.track[start..].iter().take_while(|c| c.thumb).count();
        if (start..start + len).contains(&rel) { rel - start } else { len / 2 }
    }

    pub(crate) fn handle_wheel(&mut self, col: u16, row: u16, delta: isize) {
        let ov_h = usize::from(self.hit.viewports.overlay_list).max(12);
        // 1. Overlays capture wheel when open.
        if let Some(top) = self.overlays.last_mut() {
            match top {
                Overlay::List(l) => {
                    wheel_list(l.filtered.len(), ov_h, &mut l.scroll, &mut l.selected, delta);
                }
                Overlay::Search(s) if s.scope == SearchScope::Project => {
                    let len = search_flat_len(&s.groups);
                    wheel_list(len, ov_h, &mut s.scroll, &mut s.selected, delta);
                }
                Overlay::Problems(p) => {
                    wheel_list(p.rows.len(), ov_h, &mut p.scroll, &mut p.selected, delta);
                }
                Overlay::Help { scroll } => {
                    *scroll = (*scroll as isize + delta).max(0) as usize;
                }
                _ => {}
            }
            return;
        }

        // 2. Tab bar horizontal wheel scroll when hovering over the tab strip.
        if self.point_in_tabs(col, row) {
            self.scroll_tabs_by(delta * 3);
            return;
        }

        // 3. Sidebar scroll if cursor is anywhere inside `sidebar_rect` (including empty space below rows).
        if self.point_in_sidebar(col, row) {
            self.scroll_sidebar_by(delta);
            return;
        }

        // 3. Editor slot (preview, page, markdown, or text buffer).
        if let Some(p) = &mut self.preview {
            p.scroll = (p.scroll as isize + delta).max(0) as usize;
            return;
        }
        if let Some(kind) = self.active_page() {
            let page_h = usize::from(self.hit.viewports.page_list).max(1);
            match kind {
                PageKind::AllChanges | PageKind::Commit | PageKind::Compare | PageKind::PullRequest => {
                    if let Some(p) = self.diff_pages.get_mut(&kind) {
                        let len = p.rows.len();
                        wheel_list(len, page_h, &mut p.scroll, &mut p.cursor, delta);
                    }
                }
                PageKind::Graph => {
                    let len = self.graph.rows.len();
                    wheel_list(len, page_h, &mut self.graph.scroll, &mut self.graph.cursor, delta);
                }
                PageKind::Settings => {
                    let len = self.settings_rows().len();
                    wheel_list(len, page_h, &mut self.settings.scroll, &mut self.settings.cursor, delta);
                }
                PageKind::LspStatus => {
                    self.lsp_page.scroll = (self.lsp_page.scroll as isize + delta).max(0) as usize;
                }
            }
            return;
        }
        if self.is_rendered_active() {
            if let Some(buf) = self.active_buffer_mut() {
                buf.md_scroll = (buf.md_scroll as isize + delta).max(0) as usize;
            }
            return;
        }
        let area = self.hit.viewports.editor_text;
        if area.width > 0 && area.height > 0 {
            let opts = self.current_view_options(area.width, area.height);
            if let Some(buf) = self.active_buffer_mut() {
                editor::view::scroll_by(&buf.doc, &opts, &mut buf.scroll, delta);
            }
        }
    }

    fn handle_left_click(&mut self, col: u16, row: u16) {
        let Some(hit) = self.hit.hit(col, row).cloned() else { return };
        let dbl = self.last_click.as_ref().is_some_and(|(at, prev)| {
            at.elapsed() < Duration::from_millis(DOUBLE_CLICK_MS) && prev == &hit.target
        });
        self.last_click = Some((Instant::now(), hit.target.clone()));

        match hit.target {
            HitTarget::SidebarTab(view) => {
                self.show_sidebar_view(view);
            }
            HitTarget::SidebarRow(idx) => {
                self.focus = Focus::Tree;
                self.git.editing = false;
                match self.sidebar_view {
                    SidebarView::Files => {
                        if let Some(node) = self.tree.rows.get(idx).cloned() {
                            self.tree.cursor = idx;
                            self.tree_clear_marks();
                            self.keep_tree_visible();
                            if node.is_dir {
                                self.tree_toggle_expand(&node.path);
                            } else {
                                self.preview = None;
                                // Single click opens preview tab; double click pins it.
                                self.open_file(&node.path, !dbl);
                            }
                        }
                    }
                    SidebarView::Git => {
                        self.git_open_row(idx);
                    }
                    SidebarView::Extensions => {
                        self.ext.cursor = idx;
                        if dbl {
                            self.ext_activate();
                        }
                    }
                    SidebarView::Servers => {
                        self.servers_activate(idx);
                    }
                }
            }
            HitTarget::ServerRow(idx) => {
                self.focus = Focus::Tree;
                self.sidebar_view = SidebarView::Servers;
                self.servers_activate(idx);
            }
            HitTarget::ServerToggleExpand(idx) => {
                self.focus = Focus::Tree;
                self.sidebar_view = SidebarView::Servers;
                self.servers.cursor = idx;
                self.servers_toggle_expand(idx, None);
            }
            HitTarget::TreeSortToggle => self.dispatch(Action::TreeToggleSort),
            HitTarget::StatusServer => self.dispatch(Action::SwitchServer),
            HitTarget::StatusSearch => self.dispatch(Action::Open),
            HitTarget::CollapseAll => self.dispatch(Action::ViewCollapse),
            HitTarget::ProjectName => self.dispatch(Action::WorkspaceSwitch),
            HitTarget::CommitMessage => {
                self.focus = Focus::Tree;
                self.sidebar_view = SidebarView::Git;
                self.git.editing = true;
            }
            HitTarget::CommitButton => {
                let msg = self.git.message.value.clone();
                if msg.trim().is_empty() {
                    self.dispatch(Action::GitCommit);
                } else {
                    self.git_commit_with_message(msg, false, CommitThen::Nothing);
                }
            }
            HitTarget::SyncButton => {
                if self.git.repo.upstream.as_ref().and_then(|u| u.name.as_ref()).is_some() {
                    self.dispatch(Action::GitSync);
                } else {
                    self.dispatch(Action::GitPush);
                }
            }
            HitTarget::ExtensionsQuery => {
                self.focus = Focus::Tree;
                self.sidebar_view = SidebarView::Extensions;
                if self.ext.query.is_none() {
                    self.ext.query = Some(TextField {
                        value: String::new(),
                        cursor: 0,
                        placeholder: "Filter extensions…".into(),
                    });
                }
            }
            HitTarget::Divider => {
                self.drag = Some(Drag::Divider);
            }
            HitTarget::NavBack => self.dispatch(Action::NavBack),
            HitTarget::NavForward => self.dispatch(Action::NavForward),
            HitTarget::Tab(idx) => {
                if let Some(id) = self.tabs.get(idx).cloned() {
                    if dbl && let TabId::File(p) = &id {
                        self.pin_tab(p);
                    }
                    self.activate(id);
                    self.keep_active_tab_visible();
                    self.focus = Focus::Editor;
                }
            }
            HitTarget::TabClose(idx) => {
                if let Some(id) = self.tabs.get(idx).cloned() {
                    self.close_tab(&id, false);
                }
            }
            HitTarget::MarkdownToggle => self.toggle_rendered(),
            HitTarget::EditorText => {
                self.focus = Focus::Editor;
                if let Some(view) = &self.last_view {
                    let r = row.saturating_sub(hit.area.y) as usize;
                    let c = col.saturating_sub(hit.area.x) as usize + view.hscroll;
                    if let Some(pos) = editor::view::screen_to_pos(view, r, c) {
                        self.apply_editor_cmd(EditCommand::SetCursor { pos, extend: false });
                        if dbl {
                            self.apply_editor_cmd(EditCommand::SelectWord);
                        } else {
                            self.drag = Some(Drag::Select);
                        }
                    }
                }
            }
            HitTarget::EditorGutter(visual_row) => {
                self.focus = Focus::Editor;
                let line = self
                    .last_view
                    .as_ref()
                    .and_then(|v| v.rows.get(visual_row))
                    .and_then(|r| r.line);
                if let Some(line) = line {
                    let tab_size = self.config.tab_size;
                    if let Some(buf) = self.active_buffer_mut() {
                        buf.doc.toggle_fold(line, tab_size);
                        self.bump_deco();
                    }
                }
            }
            HitTarget::EditorScrollbar => {
                self.focus = Focus::Editor;
                let grab = self.scrollbar_grab(row);
                self.drag = Some(Drag::Scrollbar { grab });
                self.scroll_editor_to_track_row(row, grab);
            }
            HitTarget::PageRow(idx) => {
                self.focus = Focus::Editor;
                if let Some(kind) = self.active_page() {
                    match kind {
                        PageKind::AllChanges | PageKind::Commit | PageKind::Compare | PageKind::PullRequest => {
                            if let Some(p) = self.diff_pages.get_mut(&kind) {
                                p.cursor = idx.min(p.rows.len().saturating_sub(1));
                            }
                            self.diff_activate_row(kind);
                        }
                        PageKind::Graph => {
                            if idx < self.graph.rows.len() {
                                self.graph.cursor = idx;
                                if dbl {
                                    let oid = self.graph.rows[idx].oid.clone();
                                    self.open_diff_page(
                                        PageKind::Commit,
                                        DiffSource::Commit(oid),
                                        Some(TabId::Page(PageKind::Graph)),
                                    );
                                }
                            }
                        }
                        PageKind::Settings => {
                            let rows = self.settings_rows();
                            if rows.get(idx).is_some_and(|r| !r.section) {
                                self.settings.cursor = idx;
                                let h = self.hit.viewports.page_list.max(1) as usize;
                                follow_scroll(self.settings.cursor, &mut self.settings.scroll, h);
                                self.settings_activate();
                            }
                        }
                        PageKind::LspStatus => {
                            self.lsp_page.cursor = idx;
                        }
                    }
                }
            }
            HitTarget::SettingsScope => {
                self.settings.scope = match self.settings.scope {
                    ConfigScope::User => ConfigScope::Project,
                    ConfigScope::Project => ConfigScope::User,
                };
                self.ensure_settings_cursor();
            }
            HitTarget::StatusBranch => self.dispatch(Action::GitBranchSwitch),
            HitTarget::StatusSync => self.dispatch(Action::GitSync),
            HitTarget::StatusChanges => self.dispatch(Action::ViewGit),
            HitTarget::StatusProblems => self.dispatch(Action::ProblemsList),
            HitTarget::StatusDirty => self.dispatch(Action::Save),
            HitTarget::StatusCursor => self.dispatch(Action::Goto),
            HitTarget::StatusHint(action) => self.dispatch(action),
            HitTarget::OverlayItem(idx) => match self.overlays.last_mut() {
                Some(Overlay::Choice(c)) => {
                    if idx < c.view.choices.len() {
                        c.view.selected = idx;
                        self.execute_choice();
                    }
                }
                Some(Overlay::List(l)) => {
                    if idx < l.filtered.len() {
                        l.selected = idx;
                        self.activate_list_selected();
                    }
                }
                Some(Overlay::Search(s)) => {
                    s.selected = idx;
                    self.activate_project_search_selected();
                }
                Some(Overlay::Problems(p)) => {
                    if let Some(d) = p.rows.get(idx).map(|r| r.diagnostic.clone()) {
                        self.close_top_overlay();
                        self.open_at(&d.path, d.line, d.col);
                    }
                }
                Some(Overlay::Completion { items, .. }) => {
                    if let Some(ins) = items.get(idx).map(|i| i.insert_text.clone()) {
                        self.close_top_overlay();
                        self.apply_completion(&ins);
                    }
                }
                Some(Overlay::ContextMenu { .. }) => {
                    self.execute_context_menu_item(idx);
                }
                _ => {}
            },
            HitTarget::OverlayConfirm => {
                self.execute_confirm();
            }
            HitTarget::OverlayCancel | HitTarget::OverlayBackdrop => {
                self.close_top_overlay();
            }
            HitTarget::OverlayPanel => {}
        }
    }

    fn hit_under_overlay(&self, col: u16, row: u16) -> Option<HitRegion> {
        self.hit
            .regions
            .iter()
            .rev()
            .find(|r| {
                col >= r.area.x
                    && col < r.area.right()
                    && row >= r.area.y
                    && row < r.area.bottom()
                    && !matches!(
                        r.target,
                        HitTarget::OverlayBackdrop
                            | HitTarget::OverlayPanel
                            | HitTarget::OverlayItem(_)
                            | HitTarget::OverlayConfirm
                            | HitTarget::OverlayCancel
                    )
            })
            .cloned()
    }

    fn handle_right_click(&mut self, col: u16, row: u16) -> bool {
        let mut popped = false;
        if matches!(self.overlays.last(), Some(Overlay::ContextMenu { .. })) {
            self.overlays.pop();
            popped = true;
        }
        // If another modal overlay is open, ignore right-click cleanly.
        if !self.overlays.is_empty() {
            return popped;
        }

        let Some(hit) = self.hit_under_overlay(col, row) else {
            return popped;
        };

        let cm_item = |label: &str, shortcut: &str, enabled: bool, danger: bool, separator_before: bool| {
            ContextMenuItem {
                label: label.into(),
                shortcut: shortcut.into(),
                enabled,
                danger,
                separator_before,
            }
        };

        match hit.target {
            HitTarget::SidebarRow(idx) if self.sidebar_view == SidebarView::Files => {
                let Some(node) = self.tree.rows.get(idx).cloned() else {
                    return popped;
                };
                self.tree.cursor = idx;
                self.tree_clear_marks();
                self.focus = Focus::Tree;
                self.keep_tree_visible();
                let path = node.path;
                let entries = if node.is_dir {
                    let can_paste = !self.tree.clip.is_empty();
                    vec![
                        (cm_item("New File…", "a", true, false, false), ContextMenuAction::NewFileIn(path.clone())),
                        (cm_item("New Folder…", "A", true, false, false), ContextMenuAction::NewFolderIn(path.clone())),
                        (cm_item("Open as Workspace Root", "", true, false, false), ContextMenuAction::OpenWorkspaceRoot(path.clone())),
                        (cm_item("Copy Path", "", true, false, true), ContextMenuAction::CopyPath(path.clone())),
                        (cm_item("Copy Relative Path", "", true, false, false), ContextMenuAction::CopyRelativePath(path.clone())),
                        (cm_item("Cut", "x", true, false, true), ContextMenuAction::TreeCut(path.clone())),
                        (cm_item("Copy", "c", true, false, false), ContextMenuAction::TreeCopy(path.clone())),
                        (cm_item("Paste", "p", can_paste, false, false), ContextMenuAction::TreePaste(path.clone())),
                        (cm_item("Rename", "r", true, false, true), ContextMenuAction::RenamePath(path.clone())),
                        (cm_item("Delete", "d", true, true, false), ContextMenuAction::DeletePath(path)),
                    ]
                } else {
                    vec![
                        (cm_item("Open", "", true, false, false), ContextMenuAction::OpenFile { path: path.clone(), preview: false }),
                        (cm_item("Open Preview", "", true, false, false), ContextMenuAction::OpenFile { path: path.clone(), preview: true }),
                        (cm_item("Copy Path", "", true, false, true), ContextMenuAction::CopyPath(path.clone())),
                        (cm_item("Copy Relative Path", "", true, false, false), ContextMenuAction::CopyRelativePath(path.clone())),
                        (cm_item("Cut", "x", true, false, true), ContextMenuAction::TreeCut(path.clone())),
                        (cm_item("Copy", "c", true, false, false), ContextMenuAction::TreeCopy(path.clone())),
                        (cm_item("Rename", "r", true, false, true), ContextMenuAction::RenamePath(path.clone())),
                        (cm_item("Delete", "d", true, true, false), ContextMenuAction::DeletePath(path)),
                    ]
                };
                self.open_context_menu(col, row, entries);
                true
            }
            HitTarget::Tab(idx) => {
                let Some(id) = self.tabs.get(idx).cloned() else {
                    return popped;
                };
                let has_others = self.tabs.len() > 1;
                let mut entries = vec![
                    (cm_item("Close", "⌘W", true, false, false), ContextMenuAction::TabClose(id.clone())),
                    (cm_item("Close Others", "", has_others, false, false), ContextMenuAction::TabCloseOthers(id.clone())),
                ];
                if let TabId::File(p) = id {
                    entries.push((cm_item("Copy Path", "", true, false, true), ContextMenuAction::CopyPath(p.clone())));
                    entries.push((cm_item("Copy Relative Path", "", true, false, false), ContextMenuAction::CopyRelativePath(p)));
                }
                self.open_context_menu(col, row, entries);
                true
            }
            HitTarget::EditorText => {
                self.focus = Focus::Editor;
                let has_buf = self.active_buffer().is_some();
                let has_sel = self
                    .active_buffer()
                    .and_then(|b| b.doc.selected_text())
                    .is_some_and(|s| !s.is_empty());
                let mut entries = vec![
                    (cm_item("Copy", "⌘C", has_sel, false, false), ContextMenuAction::EditorCopy),
                    (cm_item("Cut", "⌘X", has_buf, false, false), ContextMenuAction::EditorCut),
                    (cm_item("Paste", "⌘V", has_buf, false, false), ContextMenuAction::EditorPaste),
                    (cm_item("Find in File", "⌘F", has_buf, false, true), ContextMenuAction::EditorFindInFile),
                ];
                if let Some(p) = self.active_path().cloned() {
                    entries.push((cm_item("Copy Path", "", true, false, true), ContextMenuAction::CopyPath(p.clone())));
                    entries.push((cm_item("Copy Relative Path", "", true, false, false), ContextMenuAction::CopyRelativePath(p)));
                }
                self.open_context_menu(col, row, entries);
                true
            }
            _ => popped,
        }
    }
}
