//! Overlay state machine: prompts, confirms, choices, fuzzy lists (palette, file/tab/branch/
//! workspace/location pickers), in-file & project search/replace, problems, help, completion, hover.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::commands::{build_commands, flatten_leaves};
use crate::app::panes::follow_scroll;
use crate::app::settings;
use crate::app::state::*;
use crate::core;
use crate::types::*;

// ── TextField editing helpers ──

fn char_to_byte(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map(|(b, _)| b).unwrap_or(s.len())
}

pub(crate) fn field_insert_str(tf: &mut TextField, text: &str) {
    let clean: String = text.chars().filter(|&c| c != '\r' && c != '\n').collect();
    if clean.is_empty() {
        return;
    }
    let len = tf.value.chars().count();
    tf.cursor = tf.cursor.min(len);
    let b = char_to_byte(&tf.value, tf.cursor);
    tf.value.insert_str(b, &clean);
    tf.cursor += clean.chars().count();
}

pub(crate) fn field_handle_key(tf: &mut TextField, key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);
    let primary = ctrl || super_key;
    let len = tf.value.chars().count();
    tf.cursor = tf.cursor.min(len);

    match key.code {
        KeyCode::Left => {
            if super_key {
                tf.cursor = 0;
            } else if ctrl || alt {
                let chars: Vec<char> = tf.value.chars().collect();
                let mut i = tf.cursor;
                while i > 0 && !chars[i - 1].is_alphanumeric() {
                    i -= 1;
                }
                while i > 0 && chars[i - 1].is_alphanumeric() {
                    i -= 1;
                }
                tf.cursor = i;
            } else {
                tf.cursor = tf.cursor.saturating_sub(1);
            }
            true
        }
        KeyCode::Right => {
            if super_key {
                tf.cursor = len;
            } else if ctrl || alt {
                let chars: Vec<char> = tf.value.chars().collect();
                let mut i = tf.cursor;
                while i < chars.len() && chars[i].is_alphanumeric() {
                    i += 1;
                }
                while i < chars.len() && !chars[i].is_alphanumeric() {
                    i += 1;
                }
                tf.cursor = i;
            } else {
                tf.cursor = (tf.cursor + 1).min(len);
            }
            true
        }
        KeyCode::Home => {
            tf.cursor = 0;
            true
        }
        KeyCode::End => {
            tf.cursor = len;
            true
        }
        KeyCode::Backspace => {
            if tf.cursor == 0 {
                return false;
            }
            if super_key {
                let b = char_to_byte(&tf.value, tf.cursor);
                tf.value.replace_range(..b, "");
                tf.cursor = 0;
            } else if ctrl || alt {
                let chars: Vec<char> = tf.value.chars().collect();
                let mut i = tf.cursor;
                while i > 0 && !chars[i - 1].is_alphanumeric() {
                    i -= 1;
                }
                while i > 0 && chars[i - 1].is_alphanumeric() {
                    i -= 1;
                }
                let b0 = char_to_byte(&tf.value, i);
                let b1 = char_to_byte(&tf.value, tf.cursor);
                tf.value.replace_range(b0..b1, "");
                tf.cursor = i;
            } else {
                let b0 = char_to_byte(&tf.value, tf.cursor - 1);
                let b1 = char_to_byte(&tf.value, tf.cursor);
                tf.value.replace_range(b0..b1, "");
                tf.cursor -= 1;
            }
            true
        }
        KeyCode::Delete => {
            if tf.cursor >= len {
                return false;
            }
            let b0 = char_to_byte(&tf.value, tf.cursor);
            let b1 = char_to_byte(&tf.value, tf.cursor + 1);
            tf.value.replace_range(b0..b1, "");
            true
        }
        KeyCode::Char('a' | 'A') if primary => {
            tf.cursor = 0;
            true
        }
        KeyCode::Char('e') if ctrl => {
            tf.cursor = len;
            true
        }
        KeyCode::Char('u') if ctrl => {
            let b = char_to_byte(&tf.value, tf.cursor);
            tf.value.replace_range(..b, "");
            tf.cursor = 0;
            true
        }
        KeyCode::Char('k') if ctrl => {
            let b = char_to_byte(&tf.value, tf.cursor);
            tf.value.truncate(b);
            true
        }
        KeyCode::Char('w') if ctrl => {
            if tf.cursor == 0 {
                return false;
            }
            let chars: Vec<char> = tf.value.chars().collect();
            let mut i = tf.cursor;
            while i > 0 && !chars[i - 1].is_alphanumeric() {
                i -= 1;
            }
            while i > 0 && chars[i - 1].is_alphanumeric() {
                i -= 1;
            }
            let b0 = char_to_byte(&tf.value, i);
            let b1 = char_to_byte(&tf.value, tf.cursor);
            tf.value.replace_range(b0..b1, "");
            tf.cursor = i;
            true
        }
        KeyCode::Char('v' | 'V') if primary => {
            if let Some(pasted) = core::clipboard::paste() {
                field_insert_str(tf, &pasted);
                true
            } else {
                false
            }
        }
        KeyCode::Char(c) if !ctrl && !alt && !super_key => {
            let b = char_to_byte(&tf.value, tf.cursor);
            tf.value.insert(b, c);
            tf.cursor += 1;
            true
        }
        _ => false,
    }
}

fn prompt_history_key(kind: &PromptKind) -> &'static str {
    match kind {
        PromptKind::NewFile(_) => "new_file",
        PromptKind::NewFolder(_) => "new_folder",
        PromptKind::Rename(_) => "rename",
        PromptKind::GotoLine => "goto",
        PromptKind::Commit { .. } => "commit",
        PromptKind::NewBranch { .. } => "new_branch",
        PromptKind::RenameBranch(_) => "rename_branch",
        PromptKind::NewTag => "new_tag",
        PromptKind::NewWorktree => "new_worktree",
        PromptKind::RemoteAddName => "remote_name",
        PromptKind::RemoteAddUrl(_) => "remote_url",
        PromptKind::ReviewNote { .. } => "review_note",
        PromptKind::ReviewReply(_) => "review_reply",
        PromptKind::WorkspaceOpen => "workspace_open",
        PromptKind::WorkspaceSymbol => "workspace_symbol",
        PromptKind::SettingText(_) => "setting_text",
    }
}

fn command_to_entry(item: CommandItem, detail: String) -> ListEntry {
    let has_children = matches!(item.action, CommandAction::Children(_));
    let list_item = ListItem {
        label: item.label.clone(),
        detail,
        hint: item.hint.clone().unwrap_or_default(),
        checked: item.checked,
        has_children,
        matched: Vec::new(),
    };
    ListEntry { item: list_item, payload: Payload::Command(item) }
}

/// Split optional `:line[:col]` (1-indexed) off the end of a file-picker query.
pub(crate) fn split_file_query(raw: &str) -> (&str, Option<usize>, Option<usize>) {
    let s = raw.trim();
    let Some((head, last)) = s.rsplit_once(':') else {
        return (s, None, None);
    };
    if last.is_empty() || !last.chars().all(|c| c.is_ascii_digit()) {
        return (s, None, None);
    }
    let Ok(n1) = last.parse::<usize>() else {
        return (s, None, None);
    };
    if let Some((base, mid)) = head.rsplit_once(':')
        && !base.is_empty()
        && !mid.is_empty()
        && mid.chars().all(|c| c.is_ascii_digit())
        && let Ok(line1) = mid.parse::<usize>()
    {
        return (base, Some(line1.saturating_sub(1)), Some(n1.saturating_sub(1)));
    }
    if head.is_empty() {
        return (s, None, None);
    }
    (head, Some(n1.saturating_sub(1)), None)
}

fn is_windows_abs(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn normalize_slashes(s: &str) -> String {
    s.replace('\\', "/")
}

/// Expand leading `~` / `~/...` or absolute path (`/…`, `C:\…`) to a slash-normalized path string.
/// Returns `None` for normal workspace-relative queries.
fn expand_file_search_query(q: &str, home: Option<&Path>) -> Option<String> {
    if q == "~" {
        return home.map(|h| {
            let base = normalize_slashes(&h.to_string_lossy());
            let base = base.trim_end_matches('/');
            format!("{base}/")
        });
    }
    if let Some(rest) = q.strip_prefix("~/").or_else(|| q.strip_prefix("~\\")) {
        return home.map(|h| {
            let base = normalize_slashes(&h.to_string_lossy());
            let base = base.trim_end_matches('/');
            format!("{base}/{}", normalize_slashes(rest))
        });
    }
    if q.starts_with('/') || is_windows_abs(q) {
        return Some(normalize_slashes(q));
    }
    None
}

fn shorten_with_home(path: &Path, home: Option<&Path>) -> String {
    let p_norm = normalize_slashes(&path.to_string_lossy());
    if let Some(h) = home {
        let h_norm = normalize_slashes(&h.to_string_lossy());
        let h_trim = h_norm.trim_end_matches('/');
        if !h_trim.is_empty() {
            if p_norm == h_trim {
                return "~".into();
            }
            if let Some(rest) = p_norm.strip_prefix(h_trim).and_then(|r| r.strip_prefix('/')) {
                return format!("~/{rest}");
            }
        }
    }
    p_norm
}

/// If `expanded` (slash-normalized) lies inside `root`, return the relative path (may be `""`).
fn strip_root_prefix(expanded: &str, root: &Path) -> Option<String> {
    let strip_from = |cand: &str, root_str: &str| -> Option<String> {
        let r = root_str.trim_end_matches('/');
        if r.is_empty() {
            return None;
        }
        if cand == r {
            return Some(String::new());
        }
        cand.strip_prefix(r)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(str::to_string)
    };

    let root_norm = normalize_slashes(&root.to_string_lossy());
    if let Some(rel) = strip_from(expanded, &root_norm) {
        return Some(rel);
    }
    // Handle macOS `/var` vs `/private/var` symlinks cleanly.
    if let Ok(canon_root) = std::fs::canonicalize(root) {
        let canon_root_norm = normalize_slashes(&canon_root.to_string_lossy());
        if let Some(rel) = strip_from(expanded, &canon_root_norm) {
            return Some(rel);
        }
        let exp_path = Path::new(expanded);
        if let Ok(canon_exp) = std::fs::canonicalize(exp_path) {
            let canon_exp_norm = normalize_slashes(&canon_exp.to_string_lossy());
            if let Some(rel) = strip_from(&canon_exp_norm, &canon_root_norm) {
                return Some(rel);
            }
        } else if let Some(parent) = exp_path.parent()
            && let Some(leaf) = exp_path.file_name()
            && let Ok(canon_parent) = std::fs::canonicalize(parent)
        {
            let joined = canon_parent.join(leaf);
            let joined_norm = normalize_slashes(&joined.to_string_lossy());
            if let Some(rel) = strip_from(&joined_norm, &canon_root_norm) {
                return Some(rel);
            }
        }
    }
    None
}

/// Return `(group_index, header_flat_index)` for the group containing `target`.
fn search_group_at(groups: &[SearchFileGroup], target: usize) -> Option<(usize, usize)> {
    let mut flat = 0usize;
    for (gi, g) in groups.iter().enumerate() {
        let header = flat;
        let len = 1 + if g.folded { 0 } else { g.matches.len() };
        if target < flat + len {
            return Some((gi, header));
        }
        flat += len;
    }
    None
}

/// Whether `flat` points to an unfolded file header that has matches below it.
fn is_unfolded_header(groups: &[SearchFileGroup], flat: usize) -> bool {
    matches!(search_row_at(groups, flat), Some(SearchRowRef::Header(gi)) if !groups[gi].folded && !groups[gi].matches.is_empty())
}

/// Count flat visible rows of project search groups (file header + its hits if not folded).
pub(crate) fn search_flat_len(groups: &[SearchFileGroup]) -> usize {
    groups.iter().map(|g| 1 + if g.folded { 0 } else { g.matches.len() }).sum()
}

pub(crate) enum SearchRowRef<'a> {
    Header(usize),
    Hit(&'a SearchMatch),
}

pub(crate) fn search_row_at(groups: &[SearchFileGroup], mut flat: usize) -> Option<SearchRowRef<'_>> {
    for (gi, g) in groups.iter().enumerate() {
        if flat == 0 {
            return Some(SearchRowRef::Header(gi));
        }
        flat -= 1;
        if !g.folded {
            if flat < g.matches.len() {
                return Some(SearchRowRef::Hit(&g.matches[flat]));
            }
            flat -= g.matches.len();
        }
    }
    None
}

impl App {
    // ── Pushers ──

    pub(crate) fn push_prompt(&mut self, kind: PromptKind, title: &str, initial: &str, placeholder: &str) {
        let key = prompt_history_key(&kind);
        let history = self.prompt_history.get(key).cloned().unwrap_or_default();
        let mut f = field(initial);
        f.placeholder = placeholder.to_string();
        self.overlays.push(Overlay::Prompt(Prompt {
            kind,
            title: title.to_string(),
            field: f,
            error: None,
            history,
            history_at: None,
        }));
    }

    pub(crate) fn push_confirm(
        &mut self,
        kind: ConfirmKind,
        title: &str,
        message: &str,
        verb: &str,
        danger: bool,
    ) {
        self.overlays.push(Overlay::Confirm(Confirm {
            kind,
            view: ConfirmOverlay {
                title: title.to_string(),
                message: message.to_string(),
                verb: verb.to_string(),
                danger,
                confirm_selected: true,
            },
        }));
    }

    pub(crate) fn push_choice(
        &mut self,
        kind: ChoiceKind,
        title: &str,
        message: &str,
        choices: Vec<ChoiceItem>,
    ) {
        self.overlays.push(Overlay::Choice(Choice {
            kind,
            view: ChoiceOverlay {
                title: title.to_string(),
                message: message.to_string(),
                choices,
                selected: 0,
            },
        }));
    }

    pub(crate) fn confirm_close_dirty(&mut self, ids: Vec<TabId>) {
        let names: Vec<String> = ids
            .iter()
            .filter_map(|id| match id {
                TabId::File(p) if self.buffers.get(p).is_some_and(|b| b.dirty()) => Some(basename(p)),
                _ => None,
            })
            .collect();
        let msg = if names.len() == 1 {
            format!("Unsaved edits in {} will be lost. Close anyway?", names[0])
        } else {
            format!("Unsaved edits in {} will be lost. Close anyway?", names.join(", "))
        };
        self.push_confirm(ConfirmKind::CloseDirty(ids), "Unsaved changes", &msg, "close without saving", true);
    }

    pub(crate) fn choose_disk_clash(&mut self, path: &Path, deleted: bool) {
        let title = if deleted { "File deleted on disk" } else { "File changed on disk" };
        let msg = if deleted {
            format!("{} was deleted on disk since it was opened.", basename(path))
        } else {
            format!("{} changed on disk since it was opened.", basename(path))
        };
        let mut choices = vec![ChoiceItem {
            id: "overwrite".into(),
            label: "Overwrite disk with buffer".into(),
            note: "keep your edits".into(),
        }];
        if !deleted {
            choices.push(ChoiceItem {
                id: "reload".into(),
                label: "Reload from disk".into(),
                note: "discard your edits".into(),
            });
        }
        choices.push(ChoiceItem {
            id: "cancel".into(),
            label: "Cancel".into(),
            note: String::new(),
        });
        self.push_choice(ChoiceKind::DiskClash(path.to_path_buf()), title, &msg, choices);
    }

    pub(crate) fn build_palette_commands(&self) -> Vec<CommandItem> {
        let active_theme = self.wanted_theme();
        let active_icon = self.wanted_icons();
        build_commands(
            &self.keymap,
            &self.config.keybindings,
            &self.themes,
            &active_theme,
            &self.icon_themes,
            &active_icon,
        )
    }

    pub(crate) fn open_palette(&mut self) {
        let cmds = self.build_palette_commands();
        let entries: Vec<ListEntry> = cmds.into_iter().map(|c| command_to_entry(c, String::new())).collect();
        self.open_list(ListKind::Palette, ListPurpose::Palette, "Commands", entries, "No matching commands");
    }

    pub(crate) fn open_file_picker(&mut self) {
        if let Some(files) = self.file_list.clone() {
            let entries = self.file_list_entries(&files);
            self.open_list(ListKind::Files, ListPurpose::OpenFile, "Open file", entries, "No files found");
            return;
        }
        let req = self.next_request();
        self.req.files = req;
        let mut list = ListState {
            kind: ListKind::Files,
            purpose: ListPurpose::OpenFile,
            title: "Open file".into(),
            query: TextField { value: String::new(), cursor: 0, placeholder: "Type to filter files…".into() },
            entries: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            empty: "Scanning files…".into(),
            stack: Vec::new(),
            request: req,
            loading: true,
            external_entries: false,
        };
        Self::filter_list_entries(&mut list);
        self.overlays.push(Overlay::List(Box::new(list)));
        let root = self.root.clone();
        let remote_host = self.remote_host().map(str::to_string);
        self.spawn(move || {
            let files = if let Some(host) = remote_host {
                core::remote::list_all_files(&host, &root, 20_000)
            } else {
                core::fs::list_all_files(&root, 20_000)
            };
            Some(BgMessage::FileList { request: req, files })
        });
    }

    pub(crate) fn open_server_picker(&mut self) {
        if self.servers.entries.len() <= 1 && self.persist {
            self.refresh_servers();
        }
        let entries: Vec<ListEntry> = self
            .servers
            .entries
            .iter()
            .map(|s| {
                let src = match s.source {
                    ServerSource::Local => "local",
                    ServerSource::Herdr => "herdr",
                    ServerSource::SshConfig => "ssh",
                    ServerSource::Config => "config",
                };
                let detail = match &s.disk_summary {
                    Some(ds) => format!("{src} · {} · {ds}", s.root),
                    None => format!("{src} · {}", s.root),
                };
                ListEntry {
                    item: ListItem {
                        label: s.label.clone(),
                        detail,
                        hint: if s.dq_available { "dq".into() } else { String::new() },
                        checked: s.id == self.servers.active_id,
                        has_children: false,
                        matched: Vec::new(),
                    },
                    payload: Payload::Text(s.id.clone()),
                }
            })
            .collect();
        self.open_list(
            ListKind::Servers,
            ListPurpose::Servers,
            "Switch server",
            entries,
            "No servers found",
        );
    }

    pub(crate) fn file_list_entries(&self, files: &[String]) -> Vec<ListEntry> {
        use std::collections::HashSet;

        let mut seen: HashSet<String> = HashSet::new();
        let mut open_set: HashSet<String> = HashSet::new();
        let mut ordered: Vec<String> = Vec::with_capacity(files.len());

        // Helper to normalize relative path under `self.root` with `/` separators.
        let rel_of = |p: &Path| -> Option<String> {
            p.strip_prefix(&self.root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .filter(|s| !s.is_empty())
        };

        let project_files: Vec<String> = files.iter().map(|r| r.replace('\\', "/")).collect();
        let project_set: HashSet<&str> = project_files.iter().map(String::as_str).collect();

        // 1. Active file first, then other open file tabs (VS Code Quick Open recency feel).
        if let Some(active) = self.active_path()
            && let Some(rel) = rel_of(active)
        {
            open_set.insert(rel.clone());
            if seen.insert(rel.clone()) {
                ordered.push(rel);
            }
        }
        for id in self.tabs.iter().rev() {
            if let TabId::File(p) = id
                && let Some(rel) = rel_of(p)
            {
                open_set.insert(rel.clone());
                if seen.insert(rel.clone()) {
                    ordered.push(rel);
                }
            }
        }
        // 2. Recently closed files (most recent first) if still present in the workspace file list.
        for id in self.closed.iter().rev() {
            if let TabId::File(p) = id
                && let Some(rel) = rel_of(p)
                && project_set.contains(rel.as_str())
                && seen.insert(rel.clone())
            {
                ordered.push(rel);
            }
        }
        // 3. Remaining project files in clean path order.
        let mut rest: Vec<String> = project_files
            .into_iter()
            .filter(|r| seen.insert(r.clone()))
            .collect();
        rest.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
        ordered.extend(rest);

        ordered
            .into_iter()
            .map(|rel| {
                let path = self.root.join(&rel);
                let is_open = open_set.contains(&rel);
                ListEntry {
                    item: ListItem {
                        label: rel,
                        detail: String::new(),
                        hint: if is_open { "open".into() } else { String::new() },
                        checked: self.active_path() == Some(&path),
                        has_children: false,
                        matched: Vec::new(),
                    },
                    payload: Payload::Path(path),
                }
            })
            .collect()
    }

    pub(crate) fn open_tab_picker(&mut self) {
        let entries: Vec<ListEntry> = self
            .tabs
            .iter()
            .map(|id| {
                let (label, detail) = match id {
                    TabId::File(p) => (
                        basename(p),
                        p.parent()
                            .and_then(|d| d.strip_prefix(&self.root).ok())
                            .map(|d| d.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default(),
                    ),
                    TabId::Page(k) => (k.title().to_string(), "page".to_string()),
                };
                ListEntry {
                    item: ListItem {
                        label,
                        detail,
                        hint: String::new(),
                        checked: self.active.as_ref() == Some(id),
                        has_children: false,
                        matched: Vec::new(),
                    },
                    payload: Payload::Tab(id.clone()),
                }
            })
            .collect();
        self.open_list(ListKind::Tabs, ListPurpose::SwitchTab, "Open tabs", entries, "No open tabs");
    }

    pub(crate) fn open_list(
        &mut self,
        kind: ListKind,
        purpose: ListPurpose,
        title: &str,
        entries: Vec<ListEntry>,
        empty: &str,
    ) {
        let mut list = ListState {
            kind,
            purpose,
            title: title.to_string(),
            query: TextField { value: String::new(), cursor: 0, placeholder: "Type to filter…".into() },
            entries,
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            empty: empty.to_string(),
            stack: Vec::new(),
            request: 0,
            loading: false,
            external_entries: false,
        };
        Self::filter_list_entries(&mut list);
        self.overlays.push(Overlay::List(Box::new(list)));
        self.sync_list_preview();
    }

    pub(crate) fn open_branch_picker(&mut self, purpose: ListPurpose, title: &str) {
        let req = self.next_request();
        self.req.branches = req;
        let list = ListState {
            kind: ListKind::Branches,
            purpose,
            title: title.to_string(),
            query: TextField { value: String::new(), cursor: 0, placeholder: "Type to filter branches…".into() },
            entries: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            empty: "Loading branches…".into(),
            stack: Vec::new(),
            request: req,
            loading: true,
            external_entries: false,
        };
        self.overlays.push(Overlay::List(Box::new(list)));
        let root = self.root.clone();
        self.spawn(move || {
            let branches = core::git::branches(&root);
            Some(BgMessage::Branches { request: req, branches })
        });
    }

    pub(crate) fn open_search(&mut self, scope: SearchScope, with_replace: bool) {
        if scope == SearchScope::File && self.active_buffer().is_none() {
            self.warn("Open a file to search in it");
            return;
        }
        // Close an existing search overlay if one is open.
        if matches!(self.overlays.last(), Some(Overlay::Search(_))) {
            self.close_top_overlay();
        }
        let mem = self.search_memory.get(&scope).cloned().unwrap_or_default();
        let initial_query = self
            .active_buffer()
            .and_then(|b| b.doc.selected_text())
            .filter(|s| !s.contains('\n') && !s.is_empty() && s.len() <= 120)
            .unwrap_or(mem.query);
        let mut q = field(&initial_query);
        q.placeholder = if scope == SearchScope::File { "Find in file…".into() } else { "Find in project…".into() };
        let replace = with_replace.then(|| TextField {
            value: String::new(),
            cursor: 0,
            placeholder: "Replace with…".into(),
        });
        let path = self.active_path().cloned();
        let search = SearchUi {
            scope,
            query: q,
            replace,
            replace_focused: false,
            options: mem.options,
            matches: Vec::new(),
            current: 0,
            groups: Vec::new(),
            selected: 0,
            scroll: 0,
            scanning: false,
            error: None,
            request: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            debounce: None,
            path,
            preview_cache: None,
        };
        self.overlays.push(Overlay::Search(Box::new(search)));
        self.trigger_search_update(true);
    }

    pub(crate) fn open_problems(&mut self) {
        let rows: Vec<ProblemRow> = self
            .all_diagnostics()
            .into_iter()
            .map(|d| ProblemRow { rel: self.rel(&d.path), diagnostic: d })
            .collect();
        self.overlays.push(Overlay::Problems(ProblemsUi { rows, selected: 0, scroll: 0 }));
    }

    pub(crate) fn open_help(&mut self) {
        self.overlays.push(Overlay::Help { scroll: 0 });
    }

    pub(crate) fn open_hover(&mut self, title: String, lines: Vec<String>) {
        self.overlays.push(Overlay::Hover { title, lines });
    }

    pub(crate) fn close_top_overlay(&mut self) {
        if let Some(ov) = self.overlays.pop() {
            match ov {
                Overlay::List(_) => {
                    let changed = self.theme_preview.take().is_some() | self.icon_preview.take().is_some();
                    if changed {
                        self.apply_theme();
                    }
                }
                Overlay::Search(s) => {
                    s.cancel.store(true, Ordering::Relaxed);
                    self.bump_deco();
                    self.search_memory.insert(
                        s.scope,
                        SearchMemory {
                            query: s.query.value,
                            options: s.options,
                            index: s.current,
                            folded: s.groups.iter().filter(|g| g.folded).map(|g| g.path.clone()).collect(),
                        },
                    );
                }
                _ => {}
            }
        }
    }

    // ── List filtering & live preview ──

    /// When browsing a Proxmox LXC container hosted on a remote Proxmox server (e.g.
    /// `pv1` with `self.root = /nvme/guests/subvol-403-disk-0`), return the container's
    /// host-side mountpoint prefix so container-relative paths like `/tmp/foo.md` resolve
    /// inside the container instead of on the Proxmox host.
    pub(crate) fn active_container_mountpoint(&self) -> Option<String> {
        if !self.is_remote() {
            return None;
        }
        if let Some(s) = self.active_server()
            && let Some(mp) = s
                .containers
                .iter()
                .filter_map(|c| c.mountpoint.as_deref())
                .filter(|mp| !mp.is_empty() && self.root.starts_with(mp))
                .max_by_key(|mp| mp.len())
        {
            return Some(mp.trim_end_matches('/').to_string());
        }
        // Fallback if container metadata isn't populated yet: match `.../subvol-<id>-disk-<n>`.
        let root_str = normalize_slashes(&self.root.to_string_lossy());
        let mut prefix = String::new();
        for comp in root_str.split('/').filter(|c| !c.is_empty()) {
            prefix.push('/');
            prefix.push_str(comp);
            if let Some(rest) = comp.strip_prefix("subvol-")
                && let Some((id_part, disk_part)) = rest.split_once("-disk-")
                && !id_part.is_empty()
                && id_part.bytes().all(|b| b.is_ascii_digit())
                && !disk_part.is_empty()
                && disk_part.bytes().all(|b| b.is_ascii_digit())
            {
                return Some(prefix);
            }
        }
        None
    }

    pub(crate) fn active_home_dir(&self) -> Option<PathBuf> {
        if let Some(h) = &self.home_override {
            return Some(h.clone());
        }
        if self.is_remote() {
            if let Some(mp) = self.active_container_mountpoint() {
                let root_norm = normalize_slashes(&self.root.to_string_lossy());
                if let Some(after_mp) = root_norm.strip_prefix(&mp)
                    && let Some(after_home) = after_mp.strip_prefix("/home/")
                    && let Some(user) = after_home.split('/').next()
                    && !user.is_empty()
                {
                    return Some(PathBuf::from(&mp).join("home").join(user));
                }
                return Some(PathBuf::from(mp).join("root"));
            }
            if let Some(entry) = self.servers.entries.iter().find(|e| e.id == self.servers.active_id)
                && !entry.root.is_empty()
                && entry.root != "~"
            {
                return Some(PathBuf::from(&entry.root));
            }
            return Some(self.root.clone());
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }

    fn filter_file_entries_with_query(list: &mut ListState, q: &str) {
        if q.is_empty() {
            list.filtered = (0..list.entries.len()).map(|i| (i, Vec::new())).collect();
        } else {
            let mut scored: Vec<(usize, i32, usize, Vec<usize>)> = Vec::new();
            for (idx, entry) in list.entries.iter().enumerate() {
                if let Some((score, matched)) = core::search::fuzzy_match_path(q, &entry.item.label) {
                    scored.push((idx, score, entry.item.label.len(), matched));
                }
            }
            scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)).then(a.0.cmp(&b.0)));
            list.filtered = scored.into_iter().map(|(i, _, _, m)| (i, m)).collect();
        }
        list.selected = 0;
        list.scroll = 0;
    }

    fn browse_external_path(
        &self,
        expanded: &str,
        raw_q: &str,
        home: Option<&Path>,
    ) -> (Vec<ListEntry>, Vec<(usize, Vec<usize>)>) {
        if self.is_remote() {
            let trimmed = expanded.trim_end_matches('/');
            if trimmed.is_empty() {
                return (Vec::new(), Vec::new());
            }
            let container_mp = self.active_container_mountpoint();
            if let Some(mp) = container_mp
                && expanded.starts_with('/')
                && !expanded.starts_with(&mp)
            {
                let ct_path = PathBuf::from(format!("{mp}/{}", expanded.trim_start_matches('/')));
                let host_path = PathBuf::from(expanded);
                let ct_entry = ListEntry {
                    item: ListItem {
                        label: expanded.to_string(),
                        detail: String::new(),
                        hint: "container".into(),
                        checked: self.active_path() == Some(&ct_path),
                        has_children: false,
                        matched: Vec::new(),
                    },
                    payload: Payload::Path(ct_path),
                };
                let host_entry = ListEntry {
                    item: ListItem {
                        label: shorten_with_home(&host_path, home),
                        detail: String::new(),
                        hint: "host".into(),
                        checked: self.active_path() == Some(&host_path),
                        has_children: false,
                        matched: Vec::new(),
                    },
                    payload: Payload::Path(host_path),
                };
                return (vec![ct_entry, host_entry], vec![(0, Vec::new()), (1, Vec::new())]);
            }
            let target = PathBuf::from(expanded);
            let label = shorten_with_home(&target, home);
            let entry = ListEntry {
                item: ListItem {
                    label,
                    detail: String::new(),
                    hint: "remote".into(),
                    checked: self.active_path() == Some(&target),
                    has_children: false,
                    matched: Vec::new(),
                },
                payload: Payload::Path(target),
            };
            return (vec![entry], vec![(0, Vec::new())]);
        }

        let path = PathBuf::from(expanded);
        let ends_sep = raw_q == "~" || raw_q.ends_with('/') || raw_q.ends_with('\\');

        let (scan_dir, leaf_query, exact_target): (Option<PathBuf>, String, Option<PathBuf>) =
            if ends_sep && path.is_dir() {
                (Some(path), String::new(), None)
            } else if !ends_sep && (path.is_file() || path.is_dir()) {
                let leaf = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (path.parent().map(Path::to_path_buf), leaf, Some(path))
            } else if let Some((parent_str, leaf)) = expanded.rsplit_once('/') {
                let parent_path = if parent_str.is_empty() {
                    PathBuf::from("/")
                } else if is_windows_abs(parent_str) && parent_str.len() == 2 {
                    PathBuf::from(format!("{parent_str}/"))
                } else {
                    PathBuf::from(parent_str)
                };
                let dir = parent_path.is_dir().then_some(parent_path);
                (dir, leaf.to_string(), None)
            } else {
                (None, String::new(), None)
            };

        let Some(dir) = scan_dir else {
            return (Vec::new(), Vec::new());
        };
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            return (Vec::new(), Vec::new());
        };

        let show_hidden = self.config.show_dotfiles || leaf_query.starts_with('.');
        let mut raw_items: Vec<(i32, bool, String, ListEntry, Vec<usize>)> = Vec::new();
        for dent in read_dir.flatten() {
            let name = dent.file_name().to_string_lossy().into_owned();
            if name.is_empty() || (!show_hidden && name.starts_with('.')) {
                continue;
            }
            let entry_path = dent.path();
            let is_dir = entry_path.is_dir();
            let mut label = shorten_with_home(&entry_path, home);
            if is_dir && !label.ends_with('/') {
                label.push('/');
            }
            let prefix_chars = label
                .trim_end_matches('/')
                .rsplit_once('/')
                .map(|(head, _)| head.chars().count() + 1)
                .unwrap_or(0);
            let is_exact = exact_target.as_ref().is_some_and(|e| e == &entry_path);

            let (score, matched) = if leaf_query.is_empty() {
                (0, Vec::new())
            } else if let Some((s, m)) = core::search::fuzzy_match_path(&leaf_query, &name) {
                let shifted: Vec<usize> = m.into_iter().map(|i| i + prefix_chars).collect();
                (s + if is_exact { 500_000 } else { 0 }, shifted)
            } else if is_exact {
                (500_000, Vec::new())
            } else {
                continue;
            };

            let item = ListItem {
                label: label.clone(),
                detail: String::new(),
                hint: if is_dir { "dir".into() } else { String::new() },
                checked: !is_dir && self.active_path() == Some(&entry_path),
                has_children: is_dir,
                matched: Vec::new(),
            };
            raw_items.push((
                score,
                is_dir,
                name.to_lowercase(),
                ListEntry { item, payload: Payload::Path(entry_path) },
                matched,
            ));
        }

        if leaf_query.is_empty() {
            raw_items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        } else {
            raw_items.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.2.len().cmp(&b.2.len()))
                    .then_with(|| a.2.cmp(&b.2))
            });
        }
        raw_items.truncate(500);

        let mut entries = Vec::with_capacity(raw_items.len());
        let mut filtered = Vec::with_capacity(raw_items.len());
        for (idx, (_, _, _, entry, matched)) in raw_items.into_iter().enumerate() {
            entries.push(entry);
            filtered.push((idx, matched));
        }
        (entries, filtered)
    }

    pub(crate) fn filter_list_entries(list: &mut ListState) {
        if list.kind == ListKind::Files {
            let q = if list.purpose == ListPurpose::OpenFile {
                split_file_query(&list.query.value).0.to_string()
            } else {
                list.query.value.trim().to_string()
            };
            Self::filter_file_entries_with_query(list, &q);
            return;
        }
        let q = list.query.value.trim();
        if q.is_empty() {
            list.filtered = (0..list.entries.len()).map(|i| (i, Vec::new())).collect();
        } else {
            let mut scored: Vec<(usize, i64, Vec<usize>)> = Vec::new();
            for (idx, entry) in list.entries.iter().enumerate() {
                if let Some((score, matched)) = core::search::fuzzy_match(q, &entry.item.label) {
                    scored.push((idx, score + 100, matched));
                } else if !entry.item.detail.is_empty() {
                    let combined = format!("{} {}", entry.item.detail, entry.item.label);
                    if let Some((score, _)) = core::search::fuzzy_match(q, &combined) {
                        scored.push((idx, score, Vec::new()));
                    }
                }
            }
            scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            list.filtered = scored.into_iter().map(|(i, _, m)| (i, m)).collect();
        }
        list.selected = 0;
        list.scroll = 0;
    }

    pub(crate) fn refilter_top_list(&mut self) {
        let purpose = match self.overlays.last() {
            Some(Overlay::List(l)) => l.purpose.clone(),
            _ => return,
        };
        if purpose == ListPurpose::Palette {
            let cmds = self.build_palette_commands();
            if let Some(Overlay::List(list)) = self.overlays.last_mut() {
                if list.query.value.trim().is_empty() {
                    let level = list.stack.last().map(|(_, c)| c.clone()).unwrap_or(cmds);
                    list.entries = level.into_iter().map(|c| command_to_entry(c, String::new())).collect();
                } else {
                    let leaves = flatten_leaves(&cmds);
                    list.entries = leaves
                        .into_iter()
                        .map(|(trail, item)| command_to_entry(item, trail))
                        .collect();
                }
                Self::filter_list_entries(list);
            }
        } else if purpose == ListPurpose::OpenFile {
            let raw_q = match self.overlays.last() {
                Some(Overlay::List(l)) => split_file_query(&l.query.value).0.to_string(),
                _ => return,
            };
            let home = self.active_home_dir();
            if let Some(expanded) = expand_file_search_query(&raw_q, home.as_deref()) {
                let effective_expanded = if let Some(mp) = self.active_container_mountpoint()
                    && expanded.starts_with('/')
                    && !expanded.starts_with(&mp)
                {
                    format!("{mp}/{}", expanded.trim_start_matches('/'))
                } else {
                    expanded.clone()
                };
                if let Some(rel_q) = strip_root_prefix(&effective_expanded, &self.root) {
                    let need_restore = matches!(
                        self.overlays.last(),
                        Some(Overlay::List(l)) if l.external_entries
                    );
                    let restored = need_restore
                        .then(|| self.file_list.as_deref().map(|f| self.file_list_entries(f)).unwrap_or_default());
                    let is_remote = self.is_remote();
                    let matched_inside = if let Some(Overlay::List(list)) = self.overlays.last_mut() {
                        if let Some(entries) = restored {
                            list.entries = entries;
                            list.external_entries = false;
                        }
                        Self::filter_file_entries_with_query(list, &rel_q);
                        // If the user typed an explicit `~` or `/` path to an existing subdir
                        // inside `self.root`, surface that folder as a clickable/enterable entry too!
                        let exp_path = PathBuf::from(&effective_expanded);
                        if !is_remote && !rel_q.is_empty() && exp_path.is_dir() && exp_path != self.root {
                            let mut lbl = rel_q.trim_end_matches('/').to_string();
                            lbl.push('/');
                            let dir_idx = list.entries.len();
                            list.entries.push(ListEntry {
                                item: ListItem {
                                    label: lbl,
                                    detail: String::new(),
                                    hint: "dir".into(),
                                    checked: false,
                                    has_children: true,
                                    matched: Vec::new(),
                                },
                                payload: Payload::Path(exp_path),
                            });
                            list.filtered.insert(0, (dir_idx, Vec::new()));
                            list.external_entries = true;
                        }
                        !list.filtered.is_empty() || rel_q.is_empty()
                    } else {
                        false
                    };
                    if !matched_inside {
                        let (entries, filtered) = self.browse_external_path(&expanded, &raw_q, home.as_deref());
                        if !entries.is_empty()
                            && let Some(Overlay::List(list)) = self.overlays.last_mut()
                        {
                            list.entries = entries;
                            list.filtered = filtered;
                            list.selected = 0;
                            list.scroll = 0;
                            list.external_entries = true;
                        }
                    }
                } else {
                    let (entries, filtered) = self.browse_external_path(&expanded, &raw_q, home.as_deref());
                    if let Some(Overlay::List(list)) = self.overlays.last_mut() {
                        list.entries = entries;
                        list.filtered = filtered;
                        list.selected = 0;
                        list.scroll = 0;
                        list.external_entries = true;
                    }
                }
            } else {
                let need_restore = matches!(
                    self.overlays.last(),
                    Some(Overlay::List(l)) if l.external_entries
                );
                let restored = need_restore
                    .then(|| self.file_list.as_deref().map(|f| self.file_list_entries(f)).unwrap_or_default());
                if let Some(Overlay::List(list)) = self.overlays.last_mut() {
                    if let Some(entries) = restored {
                        list.entries = entries;
                        list.external_entries = false;
                    }
                    Self::filter_list_entries(list);
                }
            }
        } else if let Some(Overlay::List(list)) = self.overlays.last_mut() {
            Self::filter_list_entries(list);
        }
        self.sync_list_preview();
    }

    pub(crate) fn sync_list_preview(&mut self) {
        let mut next_theme: Option<String> = None;
        let mut next_icon: Option<String> = None;
        if let Some(Overlay::List(list)) = self.overlays.last()
            && let Some(&(idx, _)) = list.filtered.get(list.selected)
            && let Some(entry) = list.entries.get(idx)
        {
            match &entry.payload {
                Payload::Command(CommandItem { action: CommandAction::SetTheme(id), .. }) => {
                    next_theme = Some(id.clone());
                }
                Payload::Command(CommandItem { action: CommandAction::SetIconTheme(id), .. }) => {
                    next_icon = Some(id.clone());
                }
                _ => {}
            }
        }
        if self.theme_preview != next_theme || self.icon_preview != next_icon {
            self.theme_preview = next_theme;
            self.icon_preview = next_icon;
            self.apply_theme();
        }
    }

    // ── Search update & replace ──

    pub(crate) fn trigger_search_update(&mut self, immediate: bool) {
        let Some(Overlay::Search(search)) = self.overlays.last_mut() else { return };
        let scope = search.scope;
        let query = search.query.value.clone();
        let options = search.options;
        match scope {
            SearchScope::File => {
                search.error = None;
                let text = self.active_buffer().map(|b| b.doc.text()).unwrap_or_default();
                let cur_pos = self.active_buffer().map(|b| b.doc.cursor()).unwrap_or_default();
                if query.is_empty() {
                    if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                        s.matches.clear();
                        s.current = 0;
                    }
                    return;
                }
                match core::search::find_in_text(&text, &query, options) {
                    Ok(matches) => {
                        let next_idx = matches
                            .iter()
                            .position(|m| (m.line, m.col) >= (cur_pos.line, cur_pos.col))
                            .unwrap_or(0);
                        let target = matches.get(next_idx).cloned();
                        if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                            s.matches = matches;
                            s.current = next_idx;
                            s.error = None;
                        }
                        self.bump_deco();
                        if let Some(m) = target {
                            self.goto_pos(m.line, m.col);
                        }
                    }
                    Err(e) => {
                        if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                            s.matches.clear();
                            s.current = 0;
                            s.error = Some(e);
                        }
                    }
                }
            }
            SearchScope::Project => {
                search.cancel.store(true, Ordering::Relaxed);
                search.error = None;
                if query.chars().count() < core::search::MIN_QUERY {
                    search.groups.clear();
                    search.selected = 0;
                    search.scroll = 0;
                    search.scanning = false;
                    search.debounce = None;
                    return;
                }
                if let Err(e) = core::search::build_regex(&query, options) {
                    search.groups.clear();
                    search.scanning = false;
                    search.debounce = None;
                    search.error = Some(e);
                    return;
                }
                if immediate {
                    search.debounce = None;
                    self.launch_project_search();
                } else {
                    search.debounce = Some(Instant::now() + Duration::from_millis(120));
                }
            }
        }
    }

    pub(crate) fn launch_project_search(&mut self) {
        let req = self.next_request();
        let (query, options, cancel) = {
            let Some(Overlay::Search(s)) = self.overlays.last_mut() else { return };
            s.cancel.store(true, Ordering::Relaxed);
            let cancel = Arc::new(AtomicBool::new(false));
            s.cancel = cancel.clone();
            s.request = req;
            s.groups.clear();
            s.selected = 0;
            s.scroll = 0;
            s.scanning = true;
            s.debounce = None;
            (s.query.value.clone(), s.options, cancel)
        };
        let root = self.root.clone();
        let remote_host = self.remote_host().map(str::to_string);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Some(host) = remote_host {
                let groups = core::remote::search_project(&host, &root, &query, options, 5_000)
                    .unwrap_or_default();
                let _ = tx.send(AppEvent::Bg(Box::new(BgMessage::SearchResults {
                    request: req,
                    groups,
                    done: true,
                })));
                return;
            }
            let mut on_batch = |groups: Vec<SearchFileGroup>| {
                let _ = tx.send(AppEvent::Bg(Box::new(BgMessage::SearchResults {
                    request: req,
                    groups,
                    done: false,
                })));
            };
            let _ = core::search::search_project(&root, &query, options, &cancel, 5_000, &mut on_batch);
            let _ = tx.send(AppEvent::Bg(Box::new(BgMessage::SearchResults {
                request: req,
                groups: Vec::new(),
                done: true,
            })));
        });
    }

    fn search_jump_file(&mut self, delta: isize) {
        let target = {
            let Some(Overlay::Search(s)) = self.overlays.last_mut() else { return };
            if s.matches.is_empty() {
                return;
            }
            let n = s.matches.len() as isize;
            s.current = (((s.current as isize + delta) % n) + n) as usize % s.matches.len();
            s.matches[s.current].clone()
        };
        self.bump_deco();
        self.goto_pos(target.line, target.col);
    }

    fn search_replace_in_file(&mut self, all: bool) {
        let (query, replacement, options, current_match) = {
            let Some(Overlay::Search(s)) = self.overlays.last() else { return };
            let Some(rep) = &s.replace else { return };
            (s.query.value.clone(), rep.value.clone(), s.options, s.matches.get(s.current).cloned())
        };
        let Some(buf) = self.active_buffer_mut() else { return };
        let text = buf.doc.text();
        let only = if all { None } else { current_match.as_ref() };
        if !all && only.is_none() {
            return;
        }
        match core::search::replace_in_text(&text, &query, &replacement, options, only) {
            Ok((new_text, count)) if count > 0 => {
                buf.doc.apply(EditCommand::ReplaceAll(new_text));
                self.schedule_lsp_change();
                self.say(format!("Replaced {}{}", plural(count, "match"), options.flags_suffix()));
                self.trigger_search_update(true);
            }
            Ok(_) => self.say("Nothing replaced"),
            Err(e) => self.error(e),
        }
    }

    // ── Overlay key dispatch ──

    pub(crate) fn handle_overlay_key(&mut self, key: &KeyEvent) -> bool {
        let Some(top) = self.overlays.last() else { return false };
        match top {
            Overlay::Prompt(_) => self.handle_prompt_key(key),
            Overlay::Confirm(_) => self.handle_confirm_key(key),
            Overlay::Choice(_) => self.handle_choice_key(key),
            Overlay::List(_) => self.handle_list_key(key),
            Overlay::Search(_) => self.handle_search_key(key),
            Overlay::Problems(_) => self.handle_problems_key(key),
            Overlay::Help { .. } => self.handle_help_key(key),
            Overlay::Completion { .. } => self.handle_completion_key(key),
            Overlay::Hover { .. } => {
                self.close_top_overlay();
                matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q'))
            }
            Overlay::ContextMenu { .. } => self.handle_context_menu_key(key),
        }
    }

    fn handle_context_menu_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(Overlay::ContextMenu { entries, selected, .. }) = self.overlays.last_mut() {
                    let n = entries.len();
                    if n > 0 {
                        for step in 1..=n {
                            let cand = (*selected + n - step) % n;
                            if entries[cand].0.enabled {
                                *selected = cand;
                                break;
                            }
                        }
                    }
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(Overlay::ContextMenu { entries, selected, .. }) = self.overlays.last_mut() {
                    let n = entries.len();
                    if n > 0 {
                        for step in 1..=n {
                            let cand = (*selected + step) % n;
                            if entries[cand].0.enabled {
                                *selected = cand;
                                break;
                            }
                        }
                    }
                }
                true
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let idx = match self.overlays.last() {
                    Some(Overlay::ContextMenu { selected, .. }) => Some(*selected),
                    _ => None,
                };
                if let Some(i) = idx {
                    self.execute_context_menu_item(i);
                }
                true
            }
            _ => true,
        }
    }

    pub(crate) fn open_context_menu(
        &mut self,
        x: u16,
        y: u16,
        entries: Vec<(ContextMenuItem, ContextMenuAction)>,
    ) {
        if entries.is_empty() {
            return;
        }
        let selected = entries.iter().position(|(item, _)| item.enabled).unwrap_or(0);
        self.overlays.push(Overlay::ContextMenu { x, y, entries, selected });
    }

    pub(crate) fn execute_context_menu_item(&mut self, idx: usize) {
        let action = match self.overlays.last() {
            Some(Overlay::ContextMenu { entries, .. }) => match entries.get(idx) {
                Some((item, act)) if item.enabled => Some(act.clone()),
                _ => return,
            },
            _ => return,
        };
        let Some(act) = action else { return };
        self.close_top_overlay();
        match act {
            ContextMenuAction::NewFileIn(dir) => {
                self.push_prompt(PromptKind::NewFile(dir), "New file", "", "path/to/file.rs");
            }
            ContextMenuAction::NewFolderIn(dir) => {
                self.push_prompt(PromptKind::NewFolder(dir), "New folder", "", "folder-name");
            }
            ContextMenuAction::OpenWorkspaceRoot(dir) => {
                if self.is_remote() {
                    let sid = self.servers.active_id.clone();
                    self.connect_server_at(&sid, Some(dir));
                } else {
                    self.switch_workspace(&dir, false);
                    self.sidebar_visible = true;
                    self.sidebar_view = SidebarView::Files;
                    self.focus = Focus::Tree;
                }
            }
            ContextMenuAction::OpenFile { path, preview } => {
                self.preview = None;
                self.open_file(&path, preview);
                self.focus = Focus::Editor;
            }
            ContextMenuAction::CopyPath(path) => {
                let s = path.to_string_lossy().into_owned();
                self.copy_text(&s);
                self.say("Copied path");
            }
            ContextMenuAction::CopyRelativePath(path) => {
                let rel = path
                    .strip_prefix(&self.root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().into_owned());
                self.copy_text(&rel);
                self.say("Copied relative path");
            }
            ContextMenuAction::TreeCut(path) => {
                self.tree.clip = vec![path];
                self.tree.clip_cut = true;
                self.say("Cut 1 item — press p to move");
            }
            ContextMenuAction::TreeCopy(path) => {
                self.tree.clip = vec![path];
                self.tree.clip_cut = false;
                self.say("Copied 1 item — press p to paste");
            }
            ContextMenuAction::TreePaste(dir) => {
                if let Some(i) = self.tree.rows.iter().position(|n| n.path == dir) {
                    self.tree.cursor = i;
                }
                self.tree_paste();
            }
            ContextMenuAction::RenamePath(path) => {
                let name = basename(&path);
                self.push_prompt(PromptKind::Rename(path), "Rename", &name, "New name");
            }
            ContextMenuAction::DeletePath(path) => {
                let msg = format!("Delete \"{}\" permanently?", basename(&path));
                self.push_confirm(ConfirmKind::Delete(vec![path]), "Delete", &msg, "delete", true);
            }
            ContextMenuAction::TabClose(id) => {
                self.close_tab(&id, false);
            }
            ContextMenuAction::TabCloseOthers(id) => {
                let others: Vec<TabId> = self.tabs.iter().filter(|t| *t != &id).cloned().collect();
                if others.is_empty() {
                    self.say("No other tabs");
                } else {
                    self.close_tabs(others, "Closed other tabs");
                }
            }
            ContextMenuAction::EditorCopy => {
                if let Some(sel) = self.active_buffer().and_then(|b| b.doc.selected_text())
                    && !sel.is_empty()
                {
                    self.copy_text(&sel);
                    self.say("Copied");
                }
            }
            ContextMenuAction::EditorCut => {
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
            ContextMenuAction::EditorPaste => {
                if let Some(text) = core::clipboard::paste() {
                    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.apply_editor_cmd(EditCommand::InsertText(norm));
                }
            }
            ContextMenuAction::EditorFindInFile => {
                self.dispatch(Action::FindFile);
            }
        }
    }

    fn handle_prompt_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Enter => {
                self.submit_prompt();
                true
            }
            KeyCode::Up => {
                if let Some(Overlay::Prompt(p)) = self.overlays.last_mut()
                    && !p.history.is_empty()
                {
                    let next = match p.history_at {
                        None => 0,
                        Some(i) => (i + 1).min(p.history.len() - 1),
                    };
                    p.history_at = Some(next);
                    p.field.value = p.history[next].clone();
                    p.field.cursor = p.field.value.chars().count();
                    p.error = None;
                }
                true
            }
            KeyCode::Down => {
                if let Some(Overlay::Prompt(p)) = self.overlays.last_mut()
                    && let Some(i) = p.history_at
                {
                    if i == 0 {
                        p.history_at = None;
                        p.field.value.clear();
                        p.field.cursor = 0;
                    } else {
                        p.history_at = Some(i - 1);
                        p.field.value = p.history[i - 1].clone();
                        p.field.cursor = p.field.value.chars().count();
                    }
                    p.error = None;
                }
                true
            }
            _ => {
                if let Some(Overlay::Prompt(p)) = self.overlays.last_mut()
                    && field_handle_key(&mut p.field, key)
                {
                    p.error = None;
                }
                true
            }
        }
    }

    fn handle_confirm_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.close_top_overlay();
                true
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                if let Some(Overlay::Confirm(c)) = self.overlays.last_mut() {
                    c.view.confirm_selected = !c.view.confirm_selected;
                }
                true
            }
            KeyCode::Char('y' | 'Y') => {
                self.execute_confirm();
                true
            }
            KeyCode::Enter => {
                let yes = matches!(self.overlays.last(), Some(Overlay::Confirm(c)) if c.view.confirm_selected);
                if yes {
                    self.execute_confirm();
                } else {
                    self.close_top_overlay();
                }
                true
            }
            _ => true,
        }
    }

    fn handle_choice_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(Overlay::Choice(c)) = self.overlays.last_mut()
                    && !c.view.choices.is_empty()
                {
                    c.view.selected = if c.view.selected == 0 {
                        c.view.choices.len() - 1
                    } else {
                        c.view.selected - 1
                    };
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(Overlay::Choice(c)) = self.overlays.last_mut()
                    && !c.view.choices.is_empty()
                {
                    c.view.selected = (c.view.selected + 1) % c.view.choices.len();
                }
                true
            }
            KeyCode::Enter => {
                self.execute_choice();
                true
            }
            KeyCode::Char(d @ '1'..='9') => {
                let idx = (d as u8 - b'1') as usize;
                let valid = matches!(
                    self.overlays.last(),
                    Some(Overlay::Choice(c)) if idx < c.view.choices.len()
                );
                if valid {
                    if let Some(Overlay::Choice(c)) = self.overlays.last_mut() {
                        c.view.selected = idx;
                    }
                    self.execute_choice();
                }
                true
            }
            _ => true,
        }
    }

    fn handle_list_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let h = self.hit.viewports.overlay_list.max(1) as usize;
        match key.code {
            KeyCode::Esc => {
                let popped_sub = if let Some(Overlay::List(l)) = self.overlays.last_mut() {
                    if !l.stack.is_empty() && l.query.value.is_empty() {
                        l.stack.pop();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if popped_sub {
                    self.refilter_top_list();
                } else {
                    self.close_top_overlay();
                }
                true
            }
            KeyCode::Backspace
                if matches!(
                    self.overlays.last(),
                    Some(Overlay::List(l)) if l.query.value.is_empty() && !l.stack.is_empty()
                ) =>
            {
                if let Some(Overlay::List(l)) = self.overlays.last_mut() {
                    l.stack.pop();
                }
                self.refilter_top_list();
                true
            }
            KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || ctrl => {
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && !l.filtered.is_empty()
                {
                    l.selected = if l.selected == 0 { l.filtered.len() - 1 } else { l.selected - 1 };
                    follow_scroll(l.selected, &mut l.scroll, h);
                }
                self.sync_list_preview();
                true
            }
            KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || ctrl => {
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && !l.filtered.is_empty()
                {
                    l.selected = (l.selected + 1) % l.filtered.len();
                    follow_scroll(l.selected, &mut l.scroll, h);
                }
                self.sync_list_preview();
                true
            }
            KeyCode::PageUp => {
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && !l.filtered.is_empty()
                {
                    l.selected = l.selected.saturating_sub(h);
                    follow_scroll(l.selected, &mut l.scroll, h);
                }
                self.sync_list_preview();
                true
            }
            KeyCode::PageDown => {
                if let Some(Overlay::List(l)) = self.overlays.last_mut()
                    && !l.filtered.is_empty()
                {
                    l.selected = (l.selected + h).min(l.filtered.len() - 1);
                    follow_scroll(l.selected, &mut l.scroll, h);
                }
                self.sync_list_preview();
                true
            }
            KeyCode::Delete
                if matches!(
                    self.overlays.last(),
                    Some(Overlay::List(l)) if l.purpose == ListPurpose::Stashes
                ) =>
            {
                let stash_ref = match self.overlays.last() {
                    Some(Overlay::List(l)) => l
                        .filtered
                        .get(l.selected)
                        .and_then(|(idx, _)| l.entries.get(*idx))
                        .and_then(|e| match &e.payload {
                            Payload::Text(r) => Some(r.clone()),
                            _ => None,
                        }),
                    _ => None,
                };
                if let Some(r) = stash_ref {
                    self.close_top_overlay();
                    self.push_confirm(
                        ConfirmKind::DropStash(r.clone()),
                        "Drop stash",
                        &format!("Drop {r} permanently?"),
                        "drop",
                        true,
                    );
                }
                true
            }
            KeyCode::Tab
                if matches!(
                    self.overlays.last(),
                    Some(Overlay::List(l)) if l.purpose == ListPurpose::OpenFile
                ) =>
            {
                let dir_path = match self.overlays.last() {
                    Some(Overlay::List(l)) => l
                        .filtered
                        .get(l.selected)
                        .and_then(|(idx, _)| l.entries.get(*idx))
                        .and_then(|e| match &e.payload {
                            Payload::Path(p) if !self.is_remote() && p.is_dir() => Some(p.clone()),
                            _ => None,
                        }),
                    _ => None,
                };
                if let Some(p) = dir_path {
                    let home = self.active_home_dir();
                    let mut next = shorten_with_home(&p, home.as_deref());
                    if !next.ends_with('/') {
                        next.push('/');
                    }
                    if let Some(Overlay::List(l)) = self.overlays.last_mut() {
                        l.query.cursor = next.chars().count();
                        l.query.value = next;
                    }
                    self.refilter_top_list();
                }
                true
            }
            KeyCode::Enter => {
                self.activate_list_selected();
                true
            }
            _ => {
                let mut edited = false;
                if let Some(Overlay::List(l)) = self.overlays.last_mut() {
                    let prev = l.query.value.clone();
                    field_handle_key(&mut l.query, key);
                    edited = l.query.value != prev;
                }
                if edited {
                    self.refilter_top_list();
                }
                true
            }
        }
    }

    fn handle_search_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let h = self.hit.viewports.overlay_list.max(1) as usize;
        let scope = match self.overlays.last() {
            Some(Overlay::Search(s)) => s.scope,
            _ => return false,
        };
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Tab => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    if scope == SearchScope::Project && s.replace.is_none() {
                        if let Some((gi, header)) = search_group_at(&s.groups, s.selected) {
                            let folded = !s.groups[gi].folded;
                            s.groups[gi].folded = folded;
                            s.selected = if folded || s.groups[gi].matches.is_empty() {
                                header
                            } else {
                                header + 1
                            };
                            follow_scroll(s.selected, &mut s.scroll, h);
                        }
                    } else if s.replace.is_none() {
                        s.replace = Some(TextField {
                            value: String::new(),
                            cursor: 0,
                            placeholder: "Replace with…".into(),
                        });
                        s.replace_focused = true;
                    } else {
                        s.replace_focused = !s.replace_focused;
                    }
                }
                true
            }
            KeyCode::BackTab if scope == SearchScope::Project => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut()
                    && !s.groups.is_empty()
                {
                    let fold_all = s.groups.iter().any(|g| !g.folded);
                    for g in &mut s.groups {
                        g.folded = fold_all;
                    }
                    let len = search_flat_len(&s.groups);
                    s.selected = if fold_all {
                        s.selected.min(len.saturating_sub(1))
                    } else if !s.groups[0].matches.is_empty() {
                        1
                    } else {
                        0
                    };
                    s.scroll = 0;
                    follow_scroll(s.selected, &mut s.scroll, h);
                }
                true
            }
            KeyCode::Char('c') if ctrl || alt => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    s.options.case_sensitive = !s.options.case_sensitive;
                }
                self.trigger_search_update(true);
                true
            }
            KeyCode::Char('w') if ctrl || alt => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    s.options.whole_word = !s.options.whole_word;
                }
                self.trigger_search_update(true);
                true
            }
            KeyCode::Char('r') if ctrl || alt => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    s.options.regex = !s.options.regex;
                }
                self.trigger_search_update(true);
                true
            }
            KeyCode::Char('a') if ctrl && matches!(self.overlays.last(), Some(Overlay::Search(s)) if s.replace_focused) => {
                if scope == SearchScope::File {
                    self.search_replace_in_file(true);
                } else {
                    self.confirm_project_replace();
                }
                true
            }
            KeyCode::Enter => {
                let rep_focused = matches!(self.overlays.last(), Some(Overlay::Search(s)) if s.replace_focused);
                if scope == SearchScope::File {
                    if rep_focused {
                        self.search_replace_in_file(false);
                    } else {
                        self.search_jump_file(if shift { -1 } else { 1 });
                    }
                } else if rep_focused {
                    self.confirm_project_replace();
                } else {
                    self.activate_project_search_selected();
                }
                true
            }
            KeyCode::Up => {
                if scope == SearchScope::File {
                    self.search_jump_file(-1);
                } else if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    let len = search_flat_len(&s.groups);
                    if len > 0 {
                        let mut next = if s.selected == 0 { len - 1 } else { s.selected - 1 };
                        for _ in 0..len {
                            if !is_unfolded_header(&s.groups, next) {
                                break;
                            }
                            next = if next == 0 { len - 1 } else { next - 1 };
                        }
                        s.selected = next;
                        follow_scroll(s.selected, &mut s.scroll, h);
                    }
                }
                true
            }
            KeyCode::Down => {
                if scope == SearchScope::File {
                    self.search_jump_file(1);
                } else if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    let len = search_flat_len(&s.groups);
                    if len > 0 {
                        let mut next = (s.selected + 1) % len;
                        for _ in 0..len {
                            if !is_unfolded_header(&s.groups, next) {
                                break;
                            }
                            next = (next + 1) % len;
                        }
                        s.selected = next;
                        follow_scroll(s.selected, &mut s.scroll, h);
                    }
                }
                true
            }
            KeyCode::PageUp if scope == SearchScope::Project => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    s.selected = s.selected.saturating_sub(h);
                    follow_scroll(s.selected, &mut s.scroll, h);
                }
                true
            }
            KeyCode::PageDown if scope == SearchScope::Project => {
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    let len = search_flat_len(&s.groups);
                    if len > 0 {
                        s.selected = (s.selected + h).min(len - 1);
                        follow_scroll(s.selected, &mut s.scroll, h);
                    }
                }
                true
            }
            _ => {
                let mut query_changed = false;
                if let Some(Overlay::Search(s)) = self.overlays.last_mut() {
                    if s.replace_focused {
                        if let Some(rep) = &mut s.replace {
                            field_handle_key(rep, key);
                        }
                    } else {
                        let prev = s.query.value.clone();
                        field_handle_key(&mut s.query, key);
                        query_changed = s.query.value != prev;
                    }
                }
                if query_changed {
                    self.trigger_search_update(scope == SearchScope::File);
                }
                true
            }
        }
    }

    fn confirm_project_replace(&mut self) {
        let Some(Overlay::Search(s)) = self.overlays.last() else { return };
        let Some(rep) = &s.replace else { return };
        if s.groups.is_empty() {
            self.warn("No matches to replace");
            return;
        }
        let paths: Vec<PathBuf> = s.groups.iter().map(|g| g.path.clone()).collect();
        let total: usize = s.groups.iter().map(|g| g.matches.len()).sum();
        let query = s.query.value.clone();
        let replacement = rep.value.clone();
        let options = s.options;
        let msg = format!(
            "Replace {} across {}?",
            plural(total, "match"),
            plural(paths.len(), "file")
        );
        self.push_confirm(
            ConfirmKind::ReplaceProject { query, replacement, options, paths },
            "Replace in project",
            &msg,
            "replace all",
            true,
        );
    }

    pub(crate) fn activate_project_search_selected(&mut self) {
        let action = {
            let Some(Overlay::Search(s)) = self.overlays.last_mut() else { return };
            match search_row_at(&s.groups, s.selected) {
                Some(SearchRowRef::Header(gi)) => {
                    s.groups[gi].folded = !s.groups[gi].folded;
                    None
                }
                Some(SearchRowRef::Hit(m)) => m.path.clone().map(|p| (p, m.line, m.col)),
                None => None,
            }
        };
        if let Some((path, line, col)) = action {
            self.close_top_overlay();
            self.open_at(&path, line, col);
        }
    }

    fn handle_problems_key(&mut self, key: &KeyEvent) -> bool {
        let h = self.hit.viewports.overlay_list.max(1) as usize;
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(Overlay::Problems(p)) = self.overlays.last_mut()
                    && !p.rows.is_empty()
                {
                    p.selected = if p.selected == 0 { p.rows.len() - 1 } else { p.selected - 1 };
                    follow_scroll(p.selected, &mut p.scroll, h);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(Overlay::Problems(p)) = self.overlays.last_mut()
                    && !p.rows.is_empty()
                {
                    p.selected = (p.selected + 1) % p.rows.len();
                    follow_scroll(p.selected, &mut p.scroll, h);
                }
                true
            }
            KeyCode::Enter => {
                let target = match self.overlays.last() {
                    Some(Overlay::Problems(p)) => p.rows.get(p.selected).map(|r| r.diagnostic.clone()),
                    _ => None,
                };
                if let Some(d) = target {
                    self.close_top_overlay();
                    self.open_at(&d.path, d.line, d.col);
                }
                true
            }
            _ => true,
        }
    }

    fn handle_help_key(&mut self, key: &KeyEvent) -> bool {
        let step = self.hit.viewports.overlay_list.max(10) as usize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.close_top_overlay();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(Overlay::Help { scroll }) = self.overlays.last_mut() {
                    *scroll = scroll.saturating_sub(1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(Overlay::Help { scroll }) = self.overlays.last_mut() {
                    *scroll += 1;
                }
                true
            }
            KeyCode::PageUp => {
                if let Some(Overlay::Help { scroll }) = self.overlays.last_mut() {
                    *scroll = scroll.saturating_sub(step);
                }
                true
            }
            KeyCode::PageDown => {
                if let Some(Overlay::Help { scroll }) = self.overlays.last_mut() {
                    *scroll += step;
                }
                true
            }
            KeyCode::Home => {
                if let Some(Overlay::Help { scroll }) = self.overlays.last_mut() {
                    *scroll = 0;
                }
                true
            }
            _ => true,
        }
    }

    fn handle_completion_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.close_top_overlay();
                true
            }
            KeyCode::Up => {
                if let Some(Overlay::Completion { items, selected, .. }) = self.overlays.last_mut()
                    && !items.is_empty()
                {
                    *selected = if *selected == 0 { items.len() - 1 } else { *selected - 1 };
                }
                true
            }
            KeyCode::Down => {
                if let Some(Overlay::Completion { items, selected, .. }) = self.overlays.last_mut()
                    && !items.is_empty()
                {
                    *selected = (*selected + 1) % items.len();
                }
                true
            }
            KeyCode::Tab | KeyCode::Enter => {
                let insert = match self.overlays.last() {
                    Some(Overlay::Completion { items, selected, .. }) => {
                        items.get(*selected).map(|i| i.insert_text.clone())
                    }
                    _ => None,
                };
                self.close_top_overlay();
                if let Some(text) = insert {
                    self.apply_completion(&text);
                }
                true
            }
            _ => {
                // Any other key dismisses completion and lets the editor handle it.
                self.close_top_overlay();
                false
            }
        }
    }

    pub(crate) fn apply_completion(&mut self, insert: &str) {
        let Some(buf) = self.active_buffer_mut() else { return };
        let pos = buf.doc.cursor();
        let line = buf.doc.line(pos.line);
        let chars: Vec<char> = line.chars().collect();
        let mut start = pos.col.min(chars.len());
        while start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == '_') {
            start -= 1;
        }
        buf.scroll.free_scroll = false;
        buf.doc.apply(EditCommand::ReplaceRange {
            start: CursorPos::new(pos.line, start),
            end: pos,
            text: insert.to_string(),
        });
        self.schedule_lsp_change();
    }

    // ── Submissions & Activations ──

    fn record_prompt_history(&mut self, key: &str, value: &str) {
        if value.is_empty() {
            return;
        }
        let hist = self.prompt_history.entry(key.to_string()).or_default();
        hist.retain(|v| v != value);
        hist.insert(0, value.to_string());
        if hist.len() > 20 {
            hist.truncate(20);
        }
    }

    fn set_prompt_error(&mut self, msg: String) {
        if let Some(Overlay::Prompt(p)) = self.overlays.last_mut() {
            p.error = Some(msg);
        }
    }

    fn submit_prompt(&mut self) {
        let Some(Overlay::Prompt(p)) = self.overlays.last() else { return };
        let kind = p.kind.clone();
        let raw = p.field.value.clone();
        let trimmed = raw.trim().to_string();
        let hkey = prompt_history_key(&kind);

        match kind {
            PromptKind::NewFile(dir) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a file name".into());
                    return;
                }
                let dest = dir.join(&trimmed);
                if let Some(host) = self.remote_host().map(str::to_string) {
                    if let Err(e) = core::remote::create_file(&host, &dest) {
                        self.set_prompt_error(e.to_string());
                        return;
                    }
                    self.record_prompt_history(hkey, &trimmed);
                    self.close_top_overlay();
                    self.file_list = None;
                    self.tree.remote_children.remove(&dir);
                    self.invalidate_remote_dir(&dir);
                    self.tree_toggle_expand(&dir);
                    self.tree.expanded.insert(dir.clone());
                    self.open_file(&dest, false);
                    self.notify_dq_and_refresh_sizes(&dir);
                    self.say(format!("Created {}", basename(&dest)));
                    return;
                }
                if dest.exists() {
                    self.set_prompt_error("Already exists".into());
                    return;
                }
                if let Err(e) = core::fs::create_file(&dest) {
                    self.set_prompt_error(e.to_string());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.file_list = None;
                self.refresh_tree();
                self.open_file(&dest, false);
                self.refresh_git();
                self.notify_dq_and_refresh_sizes(&dir);
                self.say(format!("Created {}", basename(&dest)));
            }
            PromptKind::NewFolder(dir) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a folder name".into());
                    return;
                }
                let dest = dir.join(&trimmed);
                if let Some(host) = self.remote_host().map(str::to_string) {
                    if let Err(e) = core::remote::create_dir(&host, &dest) {
                        self.set_prompt_error(e.to_string());
                        return;
                    }
                    self.record_prompt_history(hkey, &trimmed);
                    self.close_top_overlay();
                    self.tree.remote_children.remove(&dir);
                    self.invalidate_remote_dir(&dir);
                    self.tree.expanded.insert(dir.clone());
                    self.notify_dq_and_refresh_sizes(&dir);
                    self.say(format!("Created folder {}", basename(&dest)));
                    return;
                }
                if dest.exists() {
                    self.set_prompt_error("Already exists".into());
                    return;
                }
                if let Err(e) = core::fs::create_dir(&dest) {
                    self.set_prompt_error(e.to_string());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.tree.expanded.insert(dir.clone());
                self.refresh_tree();
                self.reveal(&dest);
                self.notify_dq_and_refresh_sizes(&dir);
                self.say(format!("Created folder {}", basename(&dest)));
            }
            PromptKind::Rename(src) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a new name".into());
                    return;
                }
                let Some(parent) = src.parent() else {
                    self.close_top_overlay();
                    return;
                };
                let dest = parent.join(&trimmed);
                if dest == src {
                    self.close_top_overlay();
                    return;
                }
                let parent_buf = parent.to_path_buf();
                if let Some(host) = self.remote_host().map(str::to_string) {
                    if let Err(e) = core::remote::rename_path(&host, &src, &dest) {
                        self.set_prompt_error(e.to_string());
                        return;
                    }
                    self.close_top_overlay();
                    self.remap_paths(&src, &dest);
                    self.file_list = None;
                    self.tree.remote_children.remove(&parent_buf);
                    self.invalidate_remote_dir(&parent_buf);
                    self.refresh_tree();
                    self.notify_dq_and_refresh_sizes(&parent_buf);
                    self.say(format!("Renamed to {}", basename(&dest)));
                    return;
                }
                if dest.exists() {
                    self.set_prompt_error("Name already taken".into());
                    return;
                }
                if let Err(e) = core::fs::rename_path(&src, &dest) {
                    self.set_prompt_error(e.to_string());
                    return;
                }
                self.close_top_overlay();
                self.remap_paths(&src, &dest);
                self.file_list = None;
                self.refresh_tree();
                self.reveal(&dest);
                self.refresh_git();
                self.notify_dq_and_refresh_sizes(&parent_buf);
                self.say(format!("Renamed to {}", basename(&dest)));
            }
            PromptKind::GotoLine => {
                let parts: Vec<&str> = trimmed.split(':').collect();
                let Ok(line1) = parts[0].trim().parse::<usize>() else {
                    self.set_prompt_error("Enter a line number (e.g. 42 or 42:10)".into());
                    return;
                };
                let col1 = parts.get(1).and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(1);
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.goto_pos(line1.saturating_sub(1), col1.saturating_sub(1));
                self.focus = Focus::Editor;
            }
            PromptKind::Commit { amend, then } => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a commit message".into());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.git_commit_with_message(trimmed, amend, then);
            }
            PromptKind::NewBranch { from } => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a branch name".into());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                let root = self.root.clone();
                self.git_run_op("Creating branch", move || {
                    core::git::create_branch(&root, &trimmed, from.as_deref())
                });
            }
            PromptKind::RenameBranch(old) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a branch name".into());
                    return;
                }
                self.close_top_overlay();
                let root = self.root.clone();
                self.git_run_op("Renaming branch", move || core::git::rename_branch(&root, &old, &trimmed));
            }
            PromptKind::NewTag => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a tag name".into());
                    return;
                }
                self.close_top_overlay();
                let root = self.root.clone();
                self.git_run_op("Creating tag", move || {
                    let out = std::process::Command::new("git")
                        .args(["tag", &trimmed])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Created tag {trimmed}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            PromptKind::NewWorktree => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a branch or path".into());
                    return;
                }
                self.close_top_overlay();
                let root = self.root.clone();
                let target = root
                    .parent()
                    .unwrap_or(&root)
                    .join(format!("{}-{}", basename(&root), trimmed.replace('/', "-")));
                self.git_run_op("Creating worktree", move || {
                    let out = std::process::Command::new("git")
                        .args(["worktree", "add", "-b", &trimmed, &target.to_string_lossy()])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Created worktree {}", target.display()))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            PromptKind::RemoteAddName => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a remote name".into());
                    return;
                }
                self.close_top_overlay();
                self.push_prompt(PromptKind::RemoteAddUrl(trimmed), "Remote URL", "", "https://… or git@…");
            }
            PromptKind::RemoteAddUrl(name) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a remote URL".into());
                    return;
                }
                self.close_top_overlay();
                let root = self.root.clone();
                self.git_run_op("Adding remote", move || {
                    let out = std::process::Command::new("git")
                        .args(["remote", "add", &name, &trimmed])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Added remote {name}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            PromptKind::ReviewNote { kind, path, line, end_line } => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a remark".into());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.review_add(path, line, end_line, kind, trimmed);
            }
            PromptKind::ReviewReply(parent_id) => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a reply".into());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.review_reply(parent_id, trimmed);
            }
            PromptKind::WorkspaceOpen => {
                if trimmed.is_empty() {
                    self.set_prompt_error("Enter a folder path".into());
                    return;
                }
                let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
                    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(&trimmed))
                } else {
                    PathBuf::from(&trimmed)
                };
                let resolved = if expanded.is_absolute() { expanded } else { self.root.join(expanded) };
                if !resolved.is_dir() {
                    self.set_prompt_error("Not an existing folder".into());
                    return;
                }
                self.record_prompt_history(hkey, &trimmed);
                self.close_top_overlay();
                self.switch_workspace(&resolved, false);
            }
            PromptKind::WorkspaceSymbol => {
                self.close_top_overlay();
                if trimmed.is_empty() {
                    return;
                }
                self.say(format!("Workspace symbol search for \"{trimmed}\" requires a running LSP"));
            }
            PromptKind::SettingText(key) => {
                match settings::parse_text(&key, &raw) {
                    Ok(val) => {
                        self.close_top_overlay();
                        self.set_setting_value(&key, val);
                    }
                    Err(e) => self.set_prompt_error(e),
                }
            }
        }
    }

    pub(crate) fn execute_confirm(&mut self) {
        let Some(Overlay::Confirm(c)) = self.overlays.pop() else { return };
        match c.kind {
            ConfirmKind::Delete(paths) => {
                let res = if let Some(host) = self.remote_host().map(str::to_string) {
                    core::remote::delete_paths(&host, &paths)
                } else {
                    core::fs::delete_paths(&paths)
                };
                match res {
                    Ok(()) => {
                        for p in &paths {
                            if let Some(parent) = p.parent() {
                                self.tree.remote_children.remove(parent);
                                self.invalidate_remote_dir(parent);
                            }
                            let to_close: Vec<TabId> = self
                                .tabs
                                .iter()
                                .filter(|t| matches!(t, TabId::File(fp) if fp == p || fp.starts_with(p)))
                                .cloned()
                                .collect();
                            for id in to_close {
                                self.close_tab(&id, true);
                            }
                        }
                        self.tree_clear_marks();
                        self.file_list = None;
                        self.refresh_tree();
                        self.refresh_git();
                        if let Some(parent) = paths.first().and_then(|p| p.parent()) {
                            self.notify_dq_and_refresh_sizes(parent);
                        }
                        self.say(format!("Deleted {}", plural(paths.len(), "item")));
                    }
                    Err(e) => self.error(format!("Delete failed: {e}")),
                }
            }
            ConfirmKind::CloseDirty(ids) => {
                for id in &ids {
                    self.close_tab(id, true);
                }
            }
            ConfirmKind::Quit => {
                self.quit = true;
            }
            ConfirmKind::Discard(changes) => {
                let root = self.root.clone();
                let affected: Vec<PathBuf> = changes.iter().map(|c| c.path.clone()).collect();
                self.git_run_op("Discarding changes", move || core::git::discard(&root, &changes));
                // Clean open buffers for discarded paths once git returns (sync_from_disk will reload).
                for p in affected {
                    if let Some(buf) = self.buffers.get_mut(&p) {
                        buf.meta.mtime = 0;
                        buf.meta.saved.clear();
                        buf.dirty_cache.set(None);
                    }
                }
            }
            ConfirmKind::ReplaceProject { query, replacement, options, paths } => {
                self.close_top_overlay(); // also close search overlay
                self.set_busy("Replacing in project");
                self.spawn(move || {
                    let res = core::search::replace_in_files(&paths, &query, &replacement, options).map(
                        |(files, reps)| {
                            format!(
                                "Replaced {} across {}",
                                plural(reps, "match"),
                                plural(files, "file")
                            )
                        },
                    );
                    Some(BgMessage::BulkDone { label: "Replace".into(), result: res })
                });
            }
            ConfirmKind::UndoCommit => {
                let root = self.root.clone();
                self.git_run_op("Undoing last commit", move || core::git::undo_commit(&root));
            }
            ConfirmKind::CommitAll { message, amend, then } => {
                let paths: Vec<PathBuf> = self.git.repo.changes.iter().map(|c| c.path.clone()).collect();
                self.git_execute_commit(message, Some(paths), amend, then);
            }
            ConfirmKind::DropStash(reference) => {
                let root = self.root.clone();
                self.git_run_op("Dropping stash", move || {
                    let out = std::process::Command::new("git")
                        .args(["stash", "drop", &reference])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Dropped {reference}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            ConfirmKind::RemoveRemote(name) => {
                let root = self.root.clone();
                self.git_run_op("Removing remote", move || {
                    let out = std::process::Command::new("git")
                        .args(["remote", "remove", &name])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Removed remote {name}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            ConfirmKind::RemoveWorktree(path) => {
                let root = self.root.clone();
                self.git_run_op("Removing worktree", move || {
                    let out = std::process::Command::new("git")
                        .args(["worktree", "remove", &path.to_string_lossy()])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Removed worktree {}", path.display()))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            ConfirmKind::DeleteBranch { name, force } => {
                let root = self.root.clone();
                self.git_run_op("Deleting branch", move || core::git::delete_branch(&root, &name, force));
            }
            ConfirmKind::MergeBranch(name) => {
                let root = self.root.clone();
                self.git_run_op("Merging branch", move || core::git::merge_branch(&root, &name));
            }
            ConfirmKind::SwitchWorkspace(dir) => {
                self.switch_workspace(&dir, true);
            }
        }
    }

    pub(crate) fn execute_choice(&mut self) {
        let Some(Overlay::Choice(c)) = self.overlays.pop() else { return };
        let Some(chosen) = c.view.choices.get(c.view.selected) else { return };
        let id = chosen.id.clone();
        match c.kind {
            ChoiceKind::ReviewKind { path, line, end_line } => {
                let kind = match id.as_str() {
                    "issue" => NoteKind::Issue,
                    "suggestion" => NoteKind::Suggestion,
                    "question" => NoteKind::Question,
                    _ => NoteKind::Note,
                };
                self.push_prompt(
                    PromptKind::ReviewNote { kind, path, line, end_line },
                    &format!("{} note (line {})", kind.label(), line + 1),
                    "",
                    "Write review remark…",
                );
            }
            ChoiceKind::DiskClash(path) => {
                self.resolve_disk_clash(&path, &id);
            }
            ChoiceKind::Conflict(idx) => {
                self.resolve_conflict_at(idx, &id);
            }
        }
    }

    fn open_dir_in_sidebar(&mut self, dir: PathBuf) {
        self.sidebar_visible = true;
        self.sidebar_view = SidebarView::Files;
        self.focus = Focus::Tree;

        let inside_root = dir == self.root
            || dir.starts_with(&self.root)
            || (!self.is_remote()
                && std::fs::canonicalize(&self.root).ok().is_some_and(|cr| {
                    std::fs::canonicalize(&dir)
                        .ok()
                        .is_some_and(|cd| cd == cr || cd.starts_with(&cr))
                }));

        if inside_root {
            let target = if dir == self.root || dir.starts_with(&self.root) {
                dir
            } else if let (Ok(cr), Ok(cd)) =
                (std::fs::canonicalize(&self.root), std::fs::canonicalize(&dir))
            {
                cd.strip_prefix(&cr).map(|rel| self.root.join(rel)).unwrap_or(dir)
            } else {
                dir
            };
            if target == self.root {
                self.refresh_tree();
                self.tree.cursor = 0;
                self.tree.scroll = 0;
            } else {
                self.tree.expanded.insert(target.clone());
                let mut cur = target.parent();
                while let Some(anc) = cur {
                    if anc == self.root {
                        break;
                    }
                    if anc.starts_with(&self.root) {
                        self.tree.expanded.insert(anc.to_path_buf());
                        cur = anc.parent();
                    } else {
                        break;
                    }
                }
                self.refresh_tree();
                if let Some(idx) = self.tree.rows.iter().position(|n| n.path == target) {
                    self.tree.cursor = idx;
                    self.keep_tree_visible();
                }
            }
        } else if self.is_remote() {
            let sid = self.servers.active_id.clone();
            self.connect_server_at(&sid, Some(dir));
        } else {
            self.switch_workspace(&dir, false);
            self.sidebar_visible = true;
            self.sidebar_view = SidebarView::Files;
            self.focus = Focus::Tree;
        }
    }

    pub(crate) fn activate_list_selected(&mut self) {
        let (purpose, payload, is_dir_entry, file_jump) = {
            let Some(Overlay::List(l)) = self.overlays.last() else { return };
            let Some(&(idx, _)) = l.filtered.get(l.selected) else { return };
            let Some(entry) = l.entries.get(idx) else { return };
            let jump = if l.purpose == ListPurpose::OpenFile {
                let (_, line, col) = split_file_query(&l.query.value);
                line.map(|ln| (ln, col.unwrap_or(0)))
            } else {
                None
            };
            (l.purpose.clone(), entry.payload.clone(), entry.item.has_children, jump)
        };

        // Palette submenu drills in instead of closing.
        if let Payload::Command(CommandItem { label, action: CommandAction::Children(children), .. }) = &payload {
            if let Some(Overlay::List(l)) = self.overlays.last_mut() {
                l.stack.push((label.clone(), children.clone()));
                l.query.value.clear();
                l.query.cursor = 0;
            }
            self.refilter_top_list();
            return;
        }

        // Clear previews before closing so theme/icon selection commits cleanly.
        if matches!(
            &payload,
            Payload::Command(CommandItem {
                action: CommandAction::SetTheme(_) | CommandAction::SetIconTheme(_),
                ..
            })
        ) {
            self.theme_preview = None;
            self.icon_preview = None;
        }
        self.close_top_overlay();

        match (purpose, payload) {
            (ListPurpose::Palette, Payload::Command(cmd)) => match cmd.action {
                CommandAction::Run(action) => self.dispatch(action),
                CommandAction::SetTheme(id) => {
                    self.patch_user("theme", serde_json::json!(id));
                    self.say(format!("Theme: {}", self.theme_label(&id)));
                }
                CommandAction::SetIconTheme(id) => {
                    self.patch_user("iconTheme", serde_json::json!(id));
                    self.say(format!("File icons: {}", self.icon_label(&id)));
                }
                CommandAction::Children(_) => {}
            },
            (ListPurpose::OpenFile, Payload::Path(p)) => {
                if is_dir_entry || (!self.is_remote() && p.is_dir()) {
                    self.open_dir_in_sidebar(p);
                } else if self.open_file(&p, false)
                    && let Some((line, col)) = file_jump
                {
                    self.goto_pos(line, col);
                }
            }
            (ListPurpose::SwitchTab, Payload::Tab(id)) => {
                if let TabId::File(p) = &id {
                    self.reveal(&p.clone());
                }
                self.activate(id);
                self.focus = Focus::Editor;
            }
            (ListPurpose::SwitchBranch, Payload::Text(name)) => {
                let root = self.root.clone();
                self.git_run_op("Switching branch", move || core::git::switch_branch(&root, &name));
            }
            (ListPurpose::MergeBranch, Payload::Text(name)) => {
                self.push_confirm(
                    ConfirmKind::MergeBranch(name.clone()),
                    "Merge branch",
                    &format!("Merge \"{name}\" into the current branch?"),
                    "merge",
                    false,
                );
            }
            (ListPurpose::DeleteBranch(force), Payload::Text(name)) => {
                self.push_confirm(
                    ConfirmKind::DeleteBranch { name: name.clone(), force },
                    "Delete branch",
                    &format!("Delete branch \"{name}\"{}?", if force { " (force)" } else { "" }),
                    "delete",
                    true,
                );
            }
            (ListPurpose::RenameBranch, Payload::Text(old)) => {
                self.push_prompt(PromptKind::RenameBranch(old.clone()), "Rename branch", &old, "New branch name");
            }
            (ListPurpose::NewBranchFrom, Payload::Text(from)) => {
                self.push_prompt(
                    PromptKind::NewBranch { from: Some(from.clone()) },
                    &format!("New branch from {from}"),
                    "",
                    "Branch name",
                );
            }
            (ListPurpose::CompareBase, Payload::Text(base)) => {
                self.git_compare_base = Some(base.clone());
                self.open_diff_page(PageKind::Compare, DiffSource::Compare(base), None);
            }
            (ListPurpose::Workspace, Payload::Path(dir)) => {
                self.switch_workspace(&dir, false);
            }
            (ListPurpose::WorktreeSwitch, Payload::Path(dir)) => {
                self.switch_workspace(&dir, false);
            }
            (ListPurpose::WorktreeRemove, Payload::Path(dir)) => {
                self.push_confirm(
                    ConfirmKind::RemoveWorktree(dir.clone()),
                    "Remove worktree",
                    &format!("Remove worktree {}?", dir.display()),
                    "remove",
                    true,
                );
            }
            (ListPurpose::Locations, Payload::Hit(m)) => {
                if let Some(path) = m.path {
                    self.open_at(&path, m.line, m.col);
                } else {
                    self.goto_pos(m.line, m.col);
                }
            }
            (ListPurpose::Stashes, Payload::Text(reference)) => {
                let root = self.root.clone();
                let r = reference.clone();
                self.git_run_op("Applying stash", move || {
                    let out = std::process::Command::new("git")
                        .args(["stash", "apply", &r])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Applied {r}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            (ListPurpose::FileHistory, Payload::Text(oid)) => {
                self.open_diff_page(PageKind::Commit, DiffSource::Commit(oid), self.active.clone());
            }
            (ListPurpose::DeleteTag, Payload::Text(tag)) => {
                let root = self.root.clone();
                self.git_run_op("Deleting tag", move || {
                    let out = std::process::Command::new("git")
                        .args(["tag", "-d", &tag])
                        .current_dir(&root)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if out.status.success() {
                        Ok(format!("Deleted tag {tag}"))
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
                    }
                });
            }
            (ListPurpose::RemoveRemote, Payload::Text(name)) => {
                self.push_confirm(
                    ConfirmKind::RemoveRemote(name.clone()),
                    "Remove remote",
                    &format!("Remove remote \"{name}\"?"),
                    "remove",
                    true,
                );
            }
            (ListPurpose::SettingPick(key), Payload::Json(val)) => {
                self.set_setting_value(&key, val);
            }
            (ListPurpose::Servers, Payload::Text(server_id)) => {
                self.connect_server(&server_id);
            }
            _ => {}
        }
    }
}
