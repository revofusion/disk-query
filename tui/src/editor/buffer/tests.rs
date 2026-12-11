use super::*;
use crate::types::{CursorPos, EditCommand, Motion};

#[test]
fn new_normalizes_crlf_and_bom() {
    let d = Document::new("\u{feff}a\r\nb\rc");
    assert_eq!(d.text(), "a\nb\nc");
    assert_eq!(d.line_count(), 3);
    assert_eq!(d.version(), 0);
}

#[test]
fn typing_autopairs_and_overtype_and_backspace_pair() {
    let mut d = Document::new("");
    d.apply(EditCommand::InsertChar('('));
    assert_eq!(d.text(), "()");
    assert_eq!(d.cursor(), CursorPos::new(0, 1));
    // Overtype closer
    d.apply(EditCommand::InsertChar(')'));
    assert_eq!(d.text(), "()");
    assert_eq!(d.cursor(), CursorPos::new(0, 2));
    // Move back inside and backspace deletes both
    d.apply(EditCommand::Move { motion: Motion::Left, extend: false });
    d.apply(EditCommand::Backspace);
    assert_eq!(d.text(), "");
    assert_eq!(d.cursor(), CursorPos::new(0, 0));

    // Apostrophe after word does not auto-close
    d.apply(EditCommand::InsertText("don".into()));
    d.apply(EditCommand::InsertChar('\''));
    assert_eq!(d.text(), "don'");
}

#[test]
fn newline_auto_indent_and_brace_split() {
    let mut d = Document::new("  if (x) {}");
    d.set_tab_size(2);
    d.apply(EditCommand::SetCursor { pos: CursorPos::new(0, 10), extend: false });
    d.apply(EditCommand::Newline);
    assert_eq!(d.text(), "  if (x) {\n    \n  }");
    assert_eq!(d.cursor(), CursorPos::new(1, 4));
}

#[test]
fn undo_redo_coalescing_and_break() {
    let mut d = Document::new("");
    d.apply(EditCommand::InsertChar('a'));
    d.apply(EditCommand::InsertChar('b'));
    d.apply(EditCommand::InsertChar('c'));
    assert_eq!(d.text(), "abc");
    assert!(d.can_undo());
    // Single undo reverts the coalesced typing burst
    d.apply(EditCommand::Undo);
    assert_eq!(d.text(), "");
    assert!(!d.can_undo());
    assert!(d.can_redo());
    d.apply(EditCommand::Redo);
    assert_eq!(d.text(), "abc");

    // Cursor jump breaks coalescing
    d.apply(EditCommand::Move { motion: Motion::Left, extend: false });
    d.apply(EditCommand::Move { motion: Motion::Right, extend: false });
    d.apply(EditCommand::InsertChar('d'));
    assert_eq!(d.text(), "abcd");
    d.apply(EditCommand::Undo);
    assert_eq!(d.text(), "abc");
}

#[test]
fn line_operations_comment_indent_move_dup_delete() {
    let mut d = Document::new("  foo\n  bar\nbaz");
    d.apply(EditCommand::SetCursor { pos: CursorPos::new(0, 2), extend: false });
    d.apply(EditCommand::SetCursor { pos: CursorPos::new(1, 5), extend: true });
    d.apply(EditCommand::ToggleComment { line_comment: "//".into() });
    assert_eq!(d.text(), "  // foo\n  // bar\nbaz");
    // Toggle off
    d.apply(EditCommand::ToggleComment { line_comment: "//".into() });
    assert_eq!(d.text(), "  foo\n  bar\nbaz");

    // Outdent then indent
    d.apply(EditCommand::Outdent);
    assert_eq!(d.text(), "foo\nbar\nbaz");
    d.apply(EditCommand::Indent);
    assert_eq!(d.text(), "  foo\n  bar\nbaz");

    // Move lines down
    d.apply(EditCommand::MoveLines { up: false });
    assert_eq!(d.text(), "baz\n  foo\n  bar");
    d.apply(EditCommand::MoveLines { up: true });
    assert_eq!(d.text(), "  foo\n  bar\nbaz");

    // Duplicate single line
    d.apply(EditCommand::SetCursor { pos: CursorPos::new(2, 0), extend: false });
    d.apply(EditCommand::DuplicateLines { up: false });
    assert_eq!(d.text(), "  foo\n  bar\nbaz\nbaz");
    assert_eq!(d.cursor().line, 3);

    // Delete line
    d.apply(EditCommand::DeleteLines);
    assert_eq!(d.text(), "  foo\n  bar\nbaz");
}

#[test]
fn motions_and_selection() {
    let mut d = Document::new("  hello_world foo\nsecond");
    d.apply(EditCommand::Move { motion: Motion::LineStart, extend: false });
    assert_eq!(d.cursor(), CursorPos::new(0, 2));
    d.apply(EditCommand::Move { motion: Motion::LineStart, extend: false });
    assert_eq!(d.cursor(), CursorPos::new(0, 0));
    d.apply(EditCommand::Move { motion: Motion::WordRight, extend: false });
    assert_eq!(d.cursor(), CursorPos::new(0, 13));
    d.apply(EditCommand::SelectWord);
    assert_eq!(d.selected_text().as_deref(), Some("hello_world"));
    d.apply(EditCommand::SelectAll);
    assert_eq!(d.selected_text().as_deref(), Some("  hello_world foo\nsecond"));
}

#[test]
fn folds_and_unfold_on_edit() {
    let mut d = Document::new("fn a() {\n  let x = 1;\n  let y = 2;\n}\nfn b() {}");
    assert!(d.fold_at_cursor(2));
    assert!(d.is_hidden(1));
    assert!(d.is_hidden(2));
    assert!(!d.is_hidden(0));
    assert!(!d.is_hidden(3));
    assert_eq!(d.next_visible(0), Some(3));
    assert_eq!(d.prev_visible(3), Some(0));
    assert_eq!(d.visible_line_count(), 3);

    // Editing line 0 unfolds its fold.
    d.apply(EditCommand::InsertChar('x'));
    assert!(!d.is_hidden(1));
}

#[test]
fn trim_for_save_is_undoable() {
    let mut d = Document::new("hello   \nworld\t");
    assert!(d.trim_for_save());
    assert_eq!(d.text(), "hello\nworld\n");
    assert!(!d.trim_for_save());
    d.apply(EditCommand::Undo);
    assert_eq!(d.text(), "hello   \nworld\t");
}
