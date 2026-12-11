//! The editable document: lines, cursor, selection, undo/redo, folds.

use std::cell::{Cell, RefCell};
use std::time::Instant;

use crate::editor::folds;
use crate::editor::history::{CaretState, EditKind, Entry, History, Splice};
use crate::editor::textops::{
    byte_of, cell_column, char_at, char_len, class_of, first_non_blank, indent_of, is_blank,
    is_word_char, outdent_width, slice_chars,
};
use crate::editor::view::LayoutCache;
use crate::types::{CursorPos, EditCommand, EditOutcome, FoldRange, Motion, Selection};

/// Auto-closing pairs (druk `typing.ts`).
const PAIRS: [(char, char); 6] = [('"', '"'), ('\'', '\''), ('(', ')'), ('[', ']'), ('`', '`'), ('{', '}')];

fn closer_of(c: char) -> Option<char> {
    PAIRS.iter().find(|(o, _)| *o == c).map(|(_, cl)| *cl)
}

fn is_closer(c: char) -> bool {
    PAIRS.iter().any(|(_, cl)| *cl == c)
}

/// How the selection is derived from anchor + cursor. Vim's visual modes select the
/// char under the caret (inclusive) or whole lines while the caret stays put.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SelMode {
    #[default]
    Plain,
    VisualChar,
    VisualLine,
}

/// One open file's text and editing state. Text is LF-only.
///
/// Invariants: at least one line; cursor/selection always clamped to the text;
/// `version()` increments on every text change (cache key for highlighting).
#[derive(Debug, Clone)]
pub struct Document {
    lines: Vec<String>,
    cursor: CursorPos,
    /// Remembered column for vertical motion.
    desired_col: usize,
    anchor: Option<CursorPos>,
    version: u64,
    /// Collapsed folds, sorted by `start`.
    folds: Vec<FoldRange>,
    history: History,
    tab_size: u8,
    sel_mode: SelMode,
    /// Splices of the edit transaction in progress.
    op: Vec<Splice>,
    tx_depth: usize,
    /// Cached `(version, tab_size, has_foldable)` so `build_view` is strictly O(visible rows)
    /// even on large flat/unindented files.
    foldable_cache: Cell<Option<(u64, u8, bool)>>,
    /// Wrap layouts of long lines, so redraws and cursor moves stay O(visible rows) on
    /// multi-megabyte lines.
    layout_cache: RefCell<LayoutCache>,
}

impl Default for Document {
    fn default() -> Self {
        Self::new("")
    }
}

impl Document {
    pub fn new(text: &str) -> Self {
        let text = normalize(text);
        Document {
            lines: text.split('\n').map(String::from).collect(),
            cursor: CursorPos::default(),
            desired_col: 0,
            anchor: None,
            version: 0,
            folds: Vec::new(),
            history: History::default(),
            tab_size: 2,
            sel_mode: SelMode::Plain,
            op: Vec::new(),
            tx_depth: 0,
            foldable_cache: Cell::new(None),
            layout_cache: RefCell::default(),
        }
    }

    /// The whole text (folded lines included), LF-joined.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Line `i` (empty string past the end).
    pub fn line(&self, i: usize) -> &str {
        self.lines.get(i).map(String::as_str).unwrap_or("")
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn cursor(&self) -> CursorPos {
        self.cursor
    }

    /// Indent unit for Tab, outdent, auto-indent (`tabSize`, 1..=16; default 2).
    pub fn set_tab_size(&mut self, tab_size: u8) {
        self.tab_size = tab_size.clamp(1, 16);
    }

    pub fn tab_size(&self) -> u8 {
        self.tab_size
    }

    /// Char length of line `i`.
    pub fn line_len(&self, i: usize) -> usize {
        char_len(self.line(i))
    }

    /// The active selection, None when empty.
    pub fn selection(&self) -> Option<Selection> {
        let anchor = self.anchor?;
        match self.sel_mode {
            SelMode::Plain => {
                let s = Selection { anchor, head: self.cursor };
                (!s.is_empty()).then_some(s)
            }
            SelMode::VisualChar => {
                // Inclusive of the char under whichever end comes last.
                let (start, end) = if anchor <= self.cursor { (anchor, self.cursor) } else { (self.cursor, anchor) };
                let end = self.step_right_inclusive(end);
                if anchor <= self.cursor {
                    Some(Selection { anchor: start, head: end })
                } else {
                    Some(Selection { anchor: end, head: start })
                }
            }
            SelMode::VisualLine => {
                let (a, b) = if anchor.line <= self.cursor.line {
                    (anchor.line, self.cursor.line)
                } else {
                    (self.cursor.line, anchor.line)
                };
                let start = CursorPos::new(a, 0);
                let end = if b + 1 < self.lines.len() {
                    CursorPos::new(b + 1, 0)
                } else {
                    CursorPos::new(b, self.line_len(b))
                };
                if start == end {
                    // A single empty last line: still a (zero-width) line selection.
                    return Some(Selection { anchor: start, head: end });
                }
                if anchor.line <= self.cursor.line {
                    Some(Selection { anchor: start, head: end })
                } else {
                    Some(Selection { anchor: end, head: start })
                }
            }
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection()?;
        let (s, e) = sel.ordered();
        let t = self.text_range(s, e);
        (!t.is_empty()).then_some(t)
    }

    /// Apply an edit; text-changing commands record undo (typing bursts coalesce,
    /// broken by cursor jumps, newline, or 1 s idle) and unfold any fold they touch.
    pub fn apply(&mut self, cmd: EditCommand) -> EditOutcome {
        let v0 = self.version;
        let before = (self.cursor, self.selection());
        if !matches!(cmd, EditCommand::Undo | EditCommand::Redo) {
            // Any regular command leaves vim's visual selection shape behind.
            if self.sel_mode != SelMode::Plain {
                let sel = self.selection();
                self.sel_mode = SelMode::Plain;
                if let Some(s) = sel {
                    self.anchor = Some(s.anchor);
                    self.cursor = s.head;
                }
            }
        }
        match cmd {
            EditCommand::InsertChar(c) => self.tx(EditKind::Insert, |d| d.insert_char(c)),
            EditCommand::InsertText(t) => self.tx(EditKind::Other, |d| {
                d.delete_selection();
                let t = normalize(&t);
                d.insert_at_cursor(&t);
            }),
            EditCommand::Newline => self.tx(EditKind::Other, |d| d.newline()),
            EditCommand::Backspace => self.tx(EditKind::Delete, |d| d.backspace()),
            EditCommand::Delete => self.tx(EditKind::Delete, |d| d.delete_forward()),
            EditCommand::DeleteWordLeft => self.tx(EditKind::Delete, |d| {
                if !d.delete_selection() {
                    let to = d.cursor;
                    let from = d.word_left_pos(to);
                    d.delete_between(from, to);
                }
            }),
            EditCommand::DeleteWordRight => self.tx(EditKind::Delete, |d| {
                if !d.delete_selection() {
                    let from = d.cursor;
                    let to = d.word_right_pos(from);
                    d.delete_between(from, to);
                }
            }),
            EditCommand::DeleteToLineStart => self.tx(EditKind::Delete, |d| {
                if !d.delete_selection() {
                    let c = d.cursor;
                    if c.col > 0 {
                        d.delete_between(CursorPos::new(c.line, 0), c);
                    } else if c.line > 0 {
                        let prev = CursorPos::new(c.line - 1, d.line_len(c.line - 1));
                        d.delete_between(prev, c);
                    }
                }
            }),
            EditCommand::Move { motion, extend } => {
                self.history.seal();
                self.do_move(motion, extend);
            }
            EditCommand::SetCursor { pos, extend } => {
                self.history.seal();
                let pos = self.clamp(pos);
                self.reveal(pos.line);
                self.place(pos, extend);
                self.desired_col = self.cursor.col;
            }
            EditCommand::SelectAll => {
                self.history.seal();
                let last = self.lines.len() - 1;
                self.anchor = Some(CursorPos::new(0, 0));
                self.cursor = CursorPos::new(last, self.line_len(last));
                self.desired_col = self.cursor.col;
            }
            EditCommand::SelectWord => {
                self.history.seal();
                if let Some((s, e)) = self.word_range_at(self.cursor) {
                    let l = self.cursor.line;
                    self.anchor = Some(CursorPos::new(l, s));
                    self.cursor = CursorPos::new(l, e);
                    self.desired_col = e;
                }
            }
            EditCommand::SelectLine => {
                self.history.seal();
                self.select_line();
            }
            EditCommand::ClearSelection => {
                self.anchor = None;
            }
            EditCommand::Indent => self.tx(EditKind::Insert, |d| d.indent()),
            EditCommand::Outdent => self.tx(EditKind::Other, |d| d.outdent()),
            EditCommand::ToggleComment { line_comment } => {
                self.tx(EditKind::Other, |d| d.toggle_comment(&line_comment))
            }
            EditCommand::MoveLines { up } => self.tx(EditKind::Other, |d| d.move_lines(up)),
            EditCommand::DuplicateLines { up } => self.tx(EditKind::Other, |d| d.duplicate_lines(up)),
            EditCommand::DeleteLines => self.tx(EditKind::Other, |d| d.delete_lines()),
            EditCommand::Undo => {
                self.undo();
            }
            EditCommand::Redo => {
                self.redo();
            }
            EditCommand::ReplaceAll(text) => self.tx(EditKind::Other, |d| {
                let text = normalize(&text);
                let new: Vec<String> = text.split('\n').map(String::from).collect();
                let last = d.lines.len() - 1;
                d.anchor = None;
                d.set_lines_range(0, last, new);
                d.cursor = d.clamp(d.cursor);
                d.desired_col = d.cursor.col;
            }),
            EditCommand::ReplaceRange { start, end, text } => self.tx(EditKind::Other, |d| {
                let (s, e) = order(d.clamp(start), d.clamp(end));
                let text = normalize(&text);
                d.anchor = None;
                let at = d.edit(s, e, &text);
                d.cursor = at;
                d.desired_col = at.col;
            }),
        }
        self.cursor = self.clamp(self.cursor);
        if let Some(a) = self.anchor {
            self.anchor = Some(self.clamp(a));
        }
        let after = (self.cursor, self.selection());
        EditOutcome { text_changed: self.version != v0, cursor_moved: before != after }
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Current collapsed folds, sorted by start line.
    pub fn folds(&self) -> &[FoldRange] {
        &self.folds
    }

    /// Cached check of whether any line starts a foldable block at `tab_size`
    /// (keyed on `(version, tab_size)` so viewport builds never re-scan flat files).
    pub fn has_foldable(&self, tab_size: u8) -> bool {
        let tab = tab_size.max(1);
        if let Some((v, t, ans)) = self.foldable_cache.get()
            && v == self.version
            && t == tab
        {
            return ans;
        }
        let ans = folds::has_foldable(&self.lines, tab);
        self.foldable_cache.set(Some((self.version, tab, ans)));
        ans
    }

    /// Wrap layouts of long lines, owned by `view` (keyed there on version and geometry).
    pub(crate) fn layout_cache(&self) -> &RefCell<LayoutCache> {
        &self.layout_cache
    }

    /// Collapse the innermost foldable block containing the cursor line.
    pub fn fold_at_cursor(&mut self, tab_size: u8) -> bool {
        let line = self.cursor.line;
        let regions = folds::foldable_regions(&self.lines, tab_size);
        // Innermost first: skip regions that are already collapsed.
        let mut candidates: Vec<FoldRange> =
            regions.into_iter().filter(|r| r.start <= line && line <= r.end).collect();
        candidates.sort_by(|a, b| b.start.cmp(&a.start).then(a.end.cmp(&b.end)));
        for r in candidates {
            if self.folds.iter().any(|f| f.start == r.start) || self.is_hidden(r.start) {
                continue;
            }
            self.add_fold(r);
            return true;
        }
        false
    }

    pub fn unfold_at_cursor(&mut self) -> bool {
        let line = self.cursor.line;
        if let Some(i) = self.folds.iter().position(|f| f.start == line) {
            self.folds.remove(i);
            return true;
        }
        // Otherwise the innermost collapsed fold containing the line.
        let best = self
            .folds
            .iter()
            .enumerate()
            .filter(|(_, f)| f.start <= line && line <= f.end)
            .max_by_key(|(_, f)| f.start)
            .map(|(i, _)| i);
        if let Some(i) = best {
            self.folds.remove(i);
            return true;
        }
        false
    }

    /// Toggle the fold anchored at `line` (gutter click).
    pub fn toggle_fold(&mut self, line: usize, tab_size: u8) -> bool {
        if let Some(i) = self.folds.iter().position(|f| f.start == line) {
            self.folds.remove(i);
            return true;
        }
        match folds::region_at(&self.lines, line, tab_size) {
            Some(r) => {
                self.add_fold(r);
                true
            }
            None => false,
        }
    }

    pub fn fold_all(&mut self, tab_size: u8) {
        let regions = folds::foldable_regions(&self.lines, tab_size);
        let mut seen = std::collections::HashSet::new();
        self.folds = regions
            .into_iter()
            .filter(|r| seen.insert(r.start))
            .map(|r| FoldRange { collapsed: true, ..r })
            .collect();
        self.after_fold_change();
    }

    pub fn unfold_all(&mut self) {
        self.folds.clear();
    }

    /// Is `line` hidden inside a collapsed fold?
    pub fn is_hidden(&self, line: usize) -> bool {
        self.folds.iter().any(|f| f.start < line && line <= f.end)
    }

    /// Lines hidden under the fold anchored at `line` (0 when not an anchor).
    pub fn hidden_under(&self, line: usize) -> usize {
        if self.is_hidden(line) {
            return 0;
        }
        self.folds.iter().filter(|f| f.start == line).map(|f| f.end - f.start).max().unwrap_or(0)
    }

    /// The next visible line after `line`.
    pub fn next_visible(&self, line: usize) -> Option<usize> {
        let mut l = line + 1;
        loop {
            if l >= self.lines.len() {
                return None;
            }
            match self.folds.iter().filter(|f| f.start < l && l <= f.end).map(|f| f.end).max() {
                Some(end) => l = end + 1,
                None => return Some(l),
            }
        }
    }

    /// The previous visible line before `line`.
    pub fn prev_visible(&self, line: usize) -> Option<usize> {
        let mut l = line.checked_sub(1)?;
        loop {
            match self.folds.iter().filter(|f| f.start < l && l <= f.end).map(|f| f.start).min() {
                Some(start) => l = start,
                None => return Some(l),
            }
        }
    }

    /// Nearest visible line at or above `line` (its fold anchor when hidden).
    pub fn visible_anchor(&self, line: usize) -> usize {
        let mut l = line.min(self.lines.len() - 1);
        while let Some(start) = self.folds.iter().filter(|f| f.start < l && l <= f.end).map(|f| f.start).min() {
            l = start;
        }
        l
    }

    /// Number of visible (not folded away) lines.
    pub fn visible_line_count(&self) -> usize {
        if self.folds.is_empty() {
            return self.lines.len();
        }
        let mut hidden = vec![false; self.lines.len()];
        for f in &self.folds {
            for h in hidden.iter_mut().take(f.end + 1).skip(f.start + 1) {
                *h = true;
            }
        }
        hidden.iter().filter(|h| !**h).count()
    }

    /// Strip trailing whitespace and make sure the text ends with a newline
    /// (`trimOnSave`, druk's `trimTrailing`); undoable. True when the text changed.
    pub fn trim_for_save(&mut self) -> bool {
        let v0 = self.version;
        self.tx(EditKind::Other, |d| {
            let mut new: Vec<String> =
                d.lines.iter().map(|l| l.trim_end_matches([' ', '\t']).to_string()).collect();
            if new.last().is_some_and(|l| !l.is_empty()) {
                new.push(String::new());
            }
            let last = d.lines.len() - 1;
            d.set_lines_range(0, last, new);
            d.cursor = d.clamp(d.cursor);
            if let Some(a) = d.anchor {
                d.anchor = Some(d.clamp(a));
            }
        });
        self.version != v0
    }

    // ── crate-internal API (vim, view) ───────────────────────────────────────

    /// Set the raw selection shape (vim visual modes).
    pub(crate) fn set_selection_mode(&mut self, anchor: Option<CursorPos>, mode: SelMode) {
        self.anchor = anchor.map(|a| self.clamp(a));
        self.sel_mode = if anchor.is_some() { mode } else { SelMode::Plain };
    }

    /// Move the caret (no selection change), revealing folds; remembers the column.
    pub(crate) fn set_cursor(&mut self, pos: CursorPos) {
        let pos = self.clamp(pos);
        if self.cursor != pos {
            self.history.seal();
        }
        self.reveal(pos.line);
        self.cursor = pos;
        self.desired_col = pos.col;
    }

    /// Move the caret vertically keeping the desired column (skips folded lines).
    pub(crate) fn set_cursor_line_keep_col(&mut self, line: usize) {
        let line = self.visible_anchor(line.min(self.lines.len() - 1));
        let col = self.desired_col.min(self.line_len(line));
        self.cursor = CursorPos::new(line, col);
        self.history.seal();
    }

    pub(crate) fn desired_col(&self) -> usize {
        self.desired_col
    }

    pub(crate) fn set_desired_col(&mut self, col: usize) {
        self.desired_col = col;
    }

    /// Text between two positions (ordered or not).
    pub(crate) fn text_range(&self, a: CursorPos, b: CursorPos) -> String {
        let (s, e) = order(self.clamp(a), self.clamp(b));
        if s.line == e.line {
            return slice_chars(&self.lines[s.line], s.col, e.col).to_string();
        }
        let mut out = String::new();
        out.push_str(slice_chars(&self.lines[s.line], s.col, usize::MAX));
        for l in &self.lines[s.line + 1..e.line] {
            out.push('\n');
            out.push_str(l);
        }
        out.push('\n');
        out.push_str(slice_chars(&self.lines[e.line], 0, e.col));
        out
    }

    /// Run `f` as one undo step.
    pub(crate) fn transaction<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let mut out = None;
        self.tx(EditKind::Other, |d| out = Some(f(d)));
        out.expect("transaction body ran")
    }

    /// Replace `[a, b)` with `text` (inside a transaction or as its own undo step);
    /// returns the end of the inserted text.
    pub(crate) fn replace(&mut self, a: CursorPos, b: CursorPos, text: &str) -> CursorPos {
        let (s, e) = order(self.clamp(a), self.clamp(b));
        let mut at = s;
        self.tx(EditKind::Other, |d| at = d.edit(s, e, text));
        at
    }

    /// Position one char after `p`, crossing line breaks; clamped at the end.
    pub(crate) fn step_right(&self, p: CursorPos) -> CursorPos {
        if p.col < self.line_len(p.line) {
            CursorPos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.lines.len() {
            CursorPos::new(p.line + 1, 0)
        } else {
            p
        }
    }

    /// Position one char before `p`, crossing line breaks.
    pub(crate) fn step_left(&self, p: CursorPos) -> CursorPos {
        if p.col > 0 {
            CursorPos::new(p.line, p.col - 1)
        } else if p.line > 0 {
            CursorPos::new(p.line - 1, self.line_len(p.line - 1))
        } else {
            p
        }
    }

    pub(crate) fn seal_history(&mut self) {
        self.history.seal();
    }

    // ── internals ───────────────────────────────────────────────────────────

    fn step_right_inclusive(&self, p: CursorPos) -> CursorPos {
        let len = self.line_len(p.line);
        if p.col < len {
            CursorPos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.lines.len() {
            // Visual selection on an empty line / line end covers the line break.
            CursorPos::new(p.line + 1, 0)
        } else {
            p
        }
    }

    fn caret(&self) -> CaretState {
        CaretState { cursor: self.cursor, anchor: self.anchor }
    }

    fn clamp(&self, p: CursorPos) -> CursorPos {
        let line = p.line.min(self.lines.len() - 1);
        CursorPos::new(line, p.col.min(self.line_len(line)))
    }

    /// Run an edit body, recording its splices as one undo entry.
    fn tx(&mut self, kind: EditKind, f: impl FnOnce(&mut Self)) {
        if self.tx_depth > 0 {
            f(self);
            return;
        }
        let before = self.caret();
        self.tx_depth += 1;
        f(self);
        self.tx_depth -= 1;
        let splices = std::mem::take(&mut self.op);
        if splices.is_empty() {
            return;
        }
        let after = self.caret();
        self.history.record(Entry { splices, before, after, kind, at: Instant::now() });
    }

    /// Replace `[s, e)` (ordered, clamped) with `text`, recording the splice.
    fn edit(&mut self, s: CursorPos, e: CursorPos, text: &str) -> CursorPos {
        if s == e && text.is_empty() {
            return s;
        }
        let (removed, end) = self.raw_splice(s, e, text);
        if removed == text {
            return end;
        }
        self.op.push(Splice { start: s, removed, inserted: text.to_string() });
        end
    }

    /// The primitive text change: no history, adjusts folds, bumps the version.
    fn raw_splice(&mut self, s: CursorPos, e: CursorPos, text: &str) -> (String, CursorPos) {
        let removed = self.text_range(s, e);
        let first = &self.lines[s.line];
        let prefix = first[..byte_of(first, s.col)].to_string();
        let last = &self.lines[e.line];
        let suffix = last[byte_of(last, e.col)..].to_string();
        let mut pieces: Vec<String> = text.split('\n').map(String::from).collect();
        let n = pieces.len();
        let end = if n == 1 {
            CursorPos::new(s.line, s.col + char_len(&pieces[0]))
        } else {
            CursorPos::new(s.line + n - 1, char_len(&pieces[n - 1]))
        };
        pieces[0].insert_str(0, &prefix);
        pieces[n - 1].push_str(&suffix);
        self.lines.splice(s.line..=e.line, pieces);
        if removed != text {
            self.adjust_folds(s.line, e.line, n);
            self.version += 1;
        }
        (removed, end)
    }

    /// Lines `first..=last` became `count` lines: drop touched folds, shift later ones.
    fn adjust_folds(&mut self, first: usize, last: usize, count: usize) {
        if self.folds.is_empty() {
            return;
        }
        let delta = count as isize - (last - first + 1) as isize;
        let total = self.lines.len();
        self.folds.retain_mut(|f| {
            if f.end < first {
                true
            } else if f.start > last {
                f.start = (f.start as isize + delta) as usize;
                f.end = (f.end as isize + delta) as usize;
                f.end < total
            } else {
                false
            }
        });
    }

    fn add_fold(&mut self, r: FoldRange) {
        self.folds.retain(|f| f.start != r.start);
        self.folds.push(FoldRange { collapsed: true, ..r });
        self.folds.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        self.after_fold_change();
    }

    /// Keep the caret (and anchor) out of hidden lines.
    fn after_fold_change(&mut self) {
        let l = self.visible_anchor(self.cursor.line);
        if l != self.cursor.line {
            self.cursor = CursorPos::new(l, self.desired_col.min(self.line_len(l)));
        }
    }

    /// Unfold whatever hides `line`.
    fn reveal(&mut self, line: usize) {
        self.folds.retain(|f| !(f.start < line && line <= f.end));
    }

    fn place(&mut self, pos: CursorPos, extend: bool) {
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = pos;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    /// Delete the selection; true when there was one.
    fn delete_selection(&mut self) -> bool {
        let Some(sel) = self.selection() else {
            self.anchor = None;
            return false;
        };
        let (s, e) = sel.ordered();
        self.anchor = None;
        self.edit(s, e, "");
        self.cursor = s;
        self.desired_col = s.col;
        true
    }

    fn delete_between(&mut self, a: CursorPos, b: CursorPos) {
        let (s, e) = order(a, b);
        if s == e {
            return;
        }
        self.edit(s, e, "");
        self.cursor = s;
        self.desired_col = s.col;
    }

    fn insert_at_cursor(&mut self, text: &str) {
        let at = self.edit(self.cursor, self.cursor, text);
        self.cursor = at;
        self.desired_col = at.col;
    }

    fn insert_char(&mut self, c: char) {
        if c == '\n' {
            self.newline();
            return;
        }
        self.delete_selection();
        let line = self.line(self.cursor.line).to_string();
        let col = self.cursor.col;
        let next = char_at(&line, col);
        if is_closer(c) && next == Some(c) {
            // Type over the auto-inserted closer.
            self.cursor.col += 1;
            self.desired_col = self.cursor.col;
            return;
        }
        if let Some(closer) = closer_of(c) {
            let next_ok = next.is_none_or(|n| n.is_whitespace() || ")]}>,;".contains(n));
            // A quote after a word character is an apostrophe, not an opener.
            let prev = col.checked_sub(1).and_then(|p| char_at(&line, p));
            let apostrophe =
                closer == c && prev.is_some_and(|p| p.is_alphanumeric() || p == '_' || "'\"`".contains(p));
            if next_ok && !apostrophe {
                let mut s = String::new();
                s.push(c);
                s.push(closer);
                self.edit(self.cursor, self.cursor, &s);
                self.cursor.col = col + 1;
                self.desired_col = self.cursor.col;
                return;
            }
        }
        let mut buf = [0u8; 4];
        self.insert_at_cursor(c.encode_utf8(&mut buf));
    }

    fn newline(&mut self) {
        self.delete_selection();
        let line = self.line(self.cursor.line).to_string();
        let col = self.cursor.col;
        let indent = indent_of(&line).to_string();
        let before = slice_chars(&line, 0, col).trim_end();
        let opens = before.ends_with(['(', '[', '{']);
        let extra = if opens { " ".repeat(self.tab_size as usize) } else { String::new() };
        let next = char_at(&line, col);
        let mut text = format!("\n{indent}{extra}");
        let caret = CursorPos::new(self.cursor.line + 1, char_len(&indent) + extra.len());
        if opens && next.is_some_and(|n| ")]}".contains(n)) {
            text.push('\n');
            text.push_str(&indent);
        }
        self.edit(self.cursor, self.cursor, &text);
        self.cursor = caret;
        self.desired_col = caret.col;
    }

    fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        let c = self.cursor;
        if c.col > 0 {
            let line = self.line(c.line);
            let prev = char_at(line, c.col - 1);
            let next = char_at(line, c.col);
            let pair = prev.and_then(closer_of).is_some_and(|cl| Some(cl) == next);
            let end = if pair { CursorPos::new(c.line, c.col + 1) } else { c };
            self.delete_between(CursorPos::new(c.line, c.col - 1), end);
        } else if c.line > 0 {
            let prev = CursorPos::new(c.line - 1, self.line_len(c.line - 1));
            self.delete_between(prev, c);
        }
    }

    fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let c = self.cursor;
        let next = self.step_right(c);
        if next != c {
            self.delete_between(c, next);
        }
    }

    /// Selected line span; a selection ending at column 0 leaves that line out.
    fn selected_lines(&self) -> (usize, usize) {
        match self.selection() {
            Some(sel) => {
                let (s, e) = sel.ordered();
                let end = if e.col == 0 && e.line > s.line { e.line - 1 } else { e.line };
                (s.line, end)
            }
            None => (self.cursor.line, self.cursor.line),
        }
    }

    /// Replace lines `from..=to` by `new`, splicing only what differs.
    fn set_lines_range(&mut self, from: usize, to: usize, new: Vec<String>) {
        let old = &self.lines[from..=to];
        let mut head = 0;
        while head < old.len() && head < new.len() && old[head] == new[head] {
            head += 1;
        }
        if head == old.len() && head == new.len() {
            return;
        }
        let mut tail = 0;
        while tail < old.len() - head && tail < new.len() - head && old[old.len() - 1 - tail] == new[new.len() - 1 - tail]
        {
            tail += 1;
        }
        let old_n = old.len();
        let new_n = new.len();
        // Express as one char-range splice over at least one existing line.
        let (s, e, text) = if head + tail < old_n {
            let first = from + head;
            let last = from + old_n - tail - 1;
            let mid = new[head..new_n - tail].join("\n");
            if head + tail == new_n {
                // Pure deletion of whole lines: take a line break with them.
                if last + 1 < self.lines.len() {
                    (CursorPos::new(first, 0), CursorPos::new(last + 1, 0), String::new())
                } else if first > 0 {
                    (CursorPos::new(first - 1, self.line_len(first - 1)), CursorPos::new(last, self.line_len(last)), String::new())
                } else {
                    (CursorPos::new(first, 0), CursorPos::new(last, self.line_len(last)), String::new())
                }
            } else {
                (CursorPos::new(first, 0), CursorPos::new(last, self.line_len(last)), mid)
            }
        } else {
            // Pure insertion of whole lines before old line `from + head`.
            let at = from + head;
            let mid = new[head..new_n - tail].join("\n");
            if at < self.lines.len() && head < old_n {
                (CursorPos::new(at, 0), CursorPos::new(at, 0), format!("{mid}\n"))
            } else {
                let prev = at - 1;
                let p = CursorPos::new(prev, self.line_len(prev));
                (p, p, format!("\n{mid}"))
            }
        };
        self.edit(s, e, &text);
    }

    fn indent(&mut self) {
        let tab = self.tab_size as usize;
        if self.selection().is_none() {
            let line = self.line(self.cursor.line);
            let cells = cell_column(line, self.cursor.col, tab);
            let spaces = " ".repeat(tab - cells % tab);
            self.insert_at_cursor(&spaces);
            return;
        }
        let (from, to) = self.selected_lines();
        let new: Vec<String> = self.lines[from..=to]
            .iter()
            .map(|l| if is_blank(l) { l.clone() } else { format!("{}{l}", " ".repeat(tab)) })
            .collect();
        let shifted: Vec<bool> = self.lines[from..=to].iter().map(|l| !is_blank(l)).collect();
        self.set_lines_range(from, to, new);
        let shift = |p: CursorPos| {
            if p.line >= from && p.line <= to && shifted[p.line - from] && p.col > 0 {
                CursorPos::new(p.line, p.col + tab)
            } else {
                p
            }
        };
        self.cursor = shift(self.cursor);
        if let Some(a) = self.anchor {
            self.anchor = Some(shift(a));
        }
        self.desired_col = self.cursor.col;
    }

    fn outdent(&mut self) {
        let tab = self.tab_size as usize;
        let (from, to) = self.selected_lines();
        let drops: Vec<usize> = self.lines[from..=to].iter().map(|l| outdent_width(l, tab)).collect();
        if drops.iter().all(|d| *d == 0) {
            return;
        }
        let new: Vec<String> =
            self.lines[from..=to].iter().zip(&drops).map(|(l, d)| slice_chars(l, *d, usize::MAX).to_string()).collect();
        self.set_lines_range(from, to, new);
        let shift = |p: CursorPos| {
            if p.line >= from && p.line <= to {
                CursorPos::new(p.line, p.col.saturating_sub(drops[p.line - from]))
            } else {
                p
            }
        };
        self.cursor = shift(self.cursor);
        if let Some(a) = self.anchor {
            self.anchor = Some(shift(a));
        }
        self.desired_col = self.cursor.col;
    }

    fn toggle_comment(&mut self, prefix: &str) {
        if prefix.is_empty() {
            return;
        }
        let (from, to) = self.selected_lines();
        let picked = &self.lines[from..=to];
        let active: Vec<&String> = picked.iter().filter(|l| !is_blank(l)).collect();
        if active.is_empty() {
            return;
        }
        let commented = active.iter().all(|l| l.trim_start().starts_with(prefix));
        let plen = char_len(prefix);
        // Per line: (char column, chars removed (negative) or added).
        let mut deltas: Vec<Option<(usize, isize)>> = Vec::with_capacity(picked.len());
        let mut new = Vec::with_capacity(picked.len());
        if commented {
            for l in picked {
                let at = first_non_blank(l);
                let rest = slice_chars(l, at, usize::MAX);
                if let Some(after) = rest.strip_prefix(prefix) {
                    let (after, n) = match after.strip_prefix(' ') {
                        Some(a) => (a, plen + 1),
                        None => (after, plen),
                    };
                    new.push(format!("{}{after}", slice_chars(l, 0, at)));
                    deltas.push(Some((at, -(n as isize))));
                } else {
                    new.push(l.clone());
                    deltas.push(None);
                }
            }
        } else {
            let indent = active.iter().map(|l| first_non_blank(l)).min().unwrap_or(0);
            for l in picked {
                if is_blank(l) {
                    new.push(l.clone());
                    deltas.push(None);
                } else {
                    new.push(format!("{}{prefix} {}", slice_chars(l, 0, indent), slice_chars(l, indent, usize::MAX)));
                    deltas.push(Some((indent, plen as isize + 1)));
                }
            }
        }
        self.set_lines_range(from, to, new);
        let shift = |p: CursorPos| {
            if p.line < from || p.line > to {
                return p;
            }
            match deltas[p.line - from] {
                Some((at, d)) if d > 0 && p.col >= at => CursorPos::new(p.line, p.col + d as usize),
                Some((at, d)) if d < 0 && p.col > at => {
                    CursorPos::new(p.line, p.col.saturating_sub((-d) as usize).max(at))
                }
                _ => p,
            }
        };
        self.cursor = shift(self.cursor);
        if let Some(a) = self.anchor {
            self.anchor = Some(shift(a));
        }
        self.desired_col = self.cursor.col;
    }

    /// Last line that line operations may move or delete: the empty string after a
    /// final newline is not a line.
    fn last_real_line(&self) -> usize {
        let n = self.lines.len();
        if n > 1 && self.lines[n - 1].is_empty() { n - 2 } else { n - 1 }
    }

    fn move_lines(&mut self, up: bool) {
        let (from, to) = self.selected_lines();
        let last = self.last_real_line();
        if up && from == 0 || !up && to + 1 > last {
            return;
        }
        let (a, b) = if up { (from - 1, to) } else { (from, to + 1) };
        let mut new: Vec<String> = self.lines[a..=b].to_vec();
        if up {
            new.rotate_left(1);
        } else {
            new.rotate_right(1);
        }
        self.set_lines_range(a, b, new);
        let mv = |p: CursorPos| {
            if up { CursorPos::new(p.line - 1, p.col) } else { CursorPos::new(p.line + 1, p.col) }
        };
        self.cursor = mv(self.cursor);
        if let Some(a) = self.anchor {
            self.anchor = Some(mv(a));
        }
    }

    fn duplicate_lines(&mut self, up: bool) {
        let (from, to) = self.selected_lines();
        let block: Vec<String> = self.lines[from..=to].to_vec();
        let count = block.len();
        let mut new = block.clone();
        new.extend(block);
        self.set_lines_range(from, to, new);
        if !up {
            let mv = |p: CursorPos| CursorPos::new(p.line + count, p.col);
            self.cursor = mv(self.cursor);
            if let Some(a) = self.anchor {
                self.anchor = Some(mv(a));
            }
        }
    }

    fn delete_lines(&mut self) {
        let (from, to) = self.selected_lines();
        let end = to.min(self.last_real_line());
        self.anchor = None;
        if end < from {
            return;
        }
        if from == 0 && end == self.lines.len() - 1 {
            self.set_lines_range(0, end, vec![String::new()]);
        } else {
            let last = self.lines.len() - 1;
            let mut new: Vec<String> = self.lines.clone();
            new.drain(from..=end);
            if new.is_empty() {
                new.push(String::new());
            }
            self.set_lines_range(0, last, new);
        }
        let line = from.min(self.lines.len() - 1);
        self.cursor = CursorPos::new(line, self.desired_col.min(self.line_len(line)));
    }

    fn select_line(&mut self) {
        let last = self.lines.len() - 1;
        if let Some(sel) = self.selection() {
            let (s, e) = sel.ordered();
            let whole = s.col == 0 && e.col == 0 && e.line > s.line && sel.head == e;
            if whole {
                self.cursor = if e.line < last {
                    CursorPos::new(e.line + 1, 0)
                } else {
                    CursorPos::new(e.line, self.line_len(e.line))
                };
                return;
            }
        }
        let l = self.cursor.line;
        self.anchor = Some(CursorPos::new(l, 0));
        self.cursor = if l < last { CursorPos::new(l + 1, 0) } else { CursorPos::new(l, self.line_len(l)) };
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    /// `[start, end)` of the run of same-class chars at the caret (druk `wordRangeAt`).
    fn word_range_at(&self, p: CursorPos) -> Option<(usize, usize)> {
        let chars: Vec<char> = self.line(p.line).chars().collect();
        if chars.is_empty() {
            return None;
        }
        let mut at = if p.col < chars.len() { p.col } else { chars.len() - 1 };
        if class_of(chars[at]) == 0 && at > 0 && is_word_char(chars[at - 1]) {
            at -= 1;
        }
        let kind = class_of(chars[at]);
        let mut s = at;
        while s > 0 && class_of(chars[s - 1]) == kind {
            s -= 1;
        }
        let mut e = at + 1;
        while e < chars.len() && class_of(chars[e]) == kind {
            e += 1;
        }
        Some((s, e))
    }

    /// Ctrl+Left target: back over spaces, then over one run of word or punctuation.
    pub(crate) fn word_left_pos(&self, p: CursorPos) -> CursorPos {
        if p.col == 0 {
            return self.step_left(p);
        }
        let chars: Vec<char> = self.line(p.line).chars().collect();
        let mut c = p.col.min(chars.len());
        while c > 0 && class_of(chars[c - 1]) == 0 {
            c -= 1;
        }
        if c > 0 {
            let kind = class_of(chars[c - 1]);
            while c > 0 && class_of(chars[c - 1]) == kind {
                c -= 1;
            }
        }
        CursorPos::new(p.line, c)
    }

    /// Ctrl+Right target: over spaces, then to the end of one run.
    pub(crate) fn word_right_pos(&self, p: CursorPos) -> CursorPos {
        let chars: Vec<char> = self.line(p.line).chars().collect();
        if p.col >= chars.len() {
            return self.step_right(p);
        }
        let mut c = p.col;
        while c < chars.len() && class_of(chars[c]) == 0 {
            c += 1;
        }
        if c < chars.len() {
            let kind = class_of(chars[c]);
            while c < chars.len() && class_of(chars[c]) == kind {
                c += 1;
            }
        }
        CursorPos::new(p.line, c)
    }

    fn vertical(&mut self, n: usize, up: bool) -> CursorPos {
        let mut line = self.cursor.line;
        let mut moved = 0;
        for _ in 0..n {
            let next = if up { self.prev_visible(line) } else { self.next_visible(line) };
            match next {
                Some(l) => {
                    line = l;
                    moved += 1;
                }
                None => break,
            }
        }
        if moved == 0 {
            // At the edge: go to the start / end of the line.
            return if up { CursorPos::new(line, 0) } else { CursorPos::new(line, self.line_len(line)) };
        }
        CursorPos::new(line, self.desired_col.min(self.line_len(line)))
    }

    fn do_move(&mut self, motion: Motion, extend: bool) {
        let sel = self.selection();
        if !extend
            && let Some(sel) = sel
        {
            let (s, e) = sel.ordered();
            match motion {
                Motion::Left => {
                    self.anchor = None;
                    self.cursor = s;
                    self.desired_col = s.col;
                    return;
                }
                Motion::Right => {
                    self.anchor = None;
                    self.cursor = e;
                    self.desired_col = e.col;
                    return;
                }
                _ => {}
            }
        }
        let c = self.cursor;
        let (target, keep_desired) = match motion {
            Motion::Left => (self.left_visible(c), false),
            Motion::Right => (self.right_visible(c), false),
            Motion::Up => (self.vertical(1, true), true),
            Motion::Down => (self.vertical(1, false), true),
            Motion::PageUp(n) => (self.vertical(n.max(1), true), true),
            Motion::PageDown(n) => (self.vertical(n.max(1), false), true),
            Motion::WordLeft => (self.word_left_pos(c), false),
            Motion::WordRight => (self.word_right_pos(c), false),
            Motion::LineStart => {
                let fnb = first_non_blank(self.line(c.line));
                (CursorPos::new(c.line, if c.col != fnb { fnb } else { 0 }), false)
            }
            Motion::LineEnd => (CursorPos::new(c.line, self.line_len(c.line)), false),
            Motion::DocStart => (CursorPos::new(0, 0), false),
            Motion::DocEnd => {
                let last = self.lines.len() - 1;
                (CursorPos::new(last, self.line_len(last)), false)
            }
        };
        let target = self.clamp(target);
        let target = if self.is_hidden(target.line) {
            let l = self.visible_anchor(target.line);
            CursorPos::new(l, target.col.min(self.line_len(l)))
        } else {
            target
        };
        self.place(target, extend);
        if !keep_desired {
            self.desired_col = self.cursor.col;
        }
    }

    fn left_visible(&self, c: CursorPos) -> CursorPos {
        if c.col > 0 {
            return CursorPos::new(c.line, c.col - 1);
        }
        match self.prev_visible(c.line) {
            Some(l) => CursorPos::new(l, self.line_len(l)),
            None => c,
        }
    }

    fn right_visible(&self, c: CursorPos) -> CursorPos {
        if c.col < self.line_len(c.line) {
            return CursorPos::new(c.line, c.col + 1);
        }
        match self.next_visible(c.line) {
            Some(l) => CursorPos::new(l, 0),
            None => c,
        }
    }

    fn undo(&mut self) -> bool {
        let Some(entry) = self.history.pop_undo() else { return false };
        for sp in entry.splices.iter().rev() {
            let end = pos_after(sp.start, &sp.inserted);
            self.raw_splice(sp.start, end, &sp.removed);
        }
        self.restore(entry.before);
        self.history.push_redo(entry);
        true
    }

    fn redo(&mut self) -> bool {
        let Some(entry) = self.history.pop_redo() else { return false };
        for sp in &entry.splices {
            let end = pos_after(sp.start, &sp.removed);
            self.raw_splice(sp.start, end, &sp.inserted);
        }
        self.restore(entry.after);
        self.history.push_undo_keep_redo(entry);
        true
    }

    fn restore(&mut self, c: CaretState) {
        self.sel_mode = SelMode::Plain;
        self.cursor = self.clamp(c.cursor);
        self.anchor = c.anchor.map(|a| self.clamp(a));
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
        self.reveal(self.cursor.line);
        self.desired_col = self.cursor.col;
    }
}

fn normalize(text: &str) -> String {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    if t.contains('\r') { t.replace("\r\n", "\n").replace('\r', "\n") } else { t.to_string() }
}

fn order(a: CursorPos, b: CursorPos) -> (CursorPos, CursorPos) {
    if a <= b { (a, b) } else { (b, a) }
}

/// End position of `text` inserted at `start`.
fn pos_after(start: CursorPos, text: &str) -> CursorPos {
    match text.rfind('\n') {
        None => CursorPos::new(start.line, start.col + char_len(text)),
        Some(i) => {
            let n = text.matches('\n').count();
            CursorPos::new(start.line + n, char_len(&text[i + 1..]))
        }
    }
}

#[cfg(test)]
mod tests;
