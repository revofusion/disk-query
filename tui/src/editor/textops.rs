//! Small char-indexed string helpers shared by the document, vim and the view.

/// Char count of `s`.
pub(crate) fn char_len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().count() }
}

/// Byte offset of char index `col` in `s` (clamped to the end).
pub(crate) fn byte_of(s: &str, col: usize) -> usize {
    if s.is_ascii() {
        return col.min(s.len());
    }
    s.char_indices().nth(col).map(|(b, _)| b).unwrap_or(s.len())
}

/// Byte offset → char column within one line. Callers convert offsets left to right, so each
/// conversion counts only the chars between the previous offset and this one: a whole line
/// costs O(len). Counting from the line start every time made a long non-ASCII line
/// quadratic (a 12 MB one-line JSON froze the editor for minutes).
pub(crate) struct CharCols<'a> {
    s: &'a str,
    ascii: bool,
    byte: usize,
    col: usize,
}

impl<'a> CharCols<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        CharCols { s, ascii: s.is_ascii(), byte: 0, col: 0 }
    }

    /// Char column of `byte`, clamped to the line and rounded down to a char boundary.
    pub(crate) fn at(&mut self, byte: usize) -> usize {
        let mut b = byte.min(self.s.len());
        if self.ascii {
            return b;
        }
        while !self.s.is_char_boundary(b) {
            b -= 1;
        }
        if b >= self.byte {
            self.col += self.s[self.byte..b].chars().count();
        } else {
            self.col -= self.s[b..self.byte].chars().count();
        }
        self.byte = b;
        self.col
    }
}

/// Chars `[from, to)` of `s` (clamped).
#[inline]
pub(crate) fn slice_chars(s: &str, from: usize, to: usize) -> &str {
    if s.is_ascii() {
        let len = s.len();
        let a = from.min(len);
        let b = to.max(from).min(len);
        return &s[a..b];
    }
    let a = byte_of(s, from);
    let b = byte_of(s, to.max(from));
    &s[a..b]
}

/// Char at index `col`, if any.
pub(crate) fn char_at(s: &str, col: usize) -> Option<char> {
    if s.is_ascii() {
        return s.as_bytes().get(col).map(|&b| b as char);
    }
    s.chars().nth(col)
}

/// Leading whitespace (spaces/tabs) of `s`.
pub(crate) fn indent_of(s: &str) -> &str {
    let n = s.len() - s.trim_start_matches([' ', '\t']).len();
    &s[..n]
}

/// Char index of the first non-blank char (== len when the line is blank).
pub(crate) fn first_non_blank(s: &str) -> usize {
    char_len(indent_of(s))
}

/// Indent width in cells, tabs advancing to the next stop.
pub(crate) fn indent_width(s: &str, tab_size: usize) -> usize {
    let tab = tab_size.max(1);
    let mut w = 0;
    for c in s.chars() {
        match c {
            ' ' => w += 1,
            '\t' => w += tab - (w % tab),
            _ => break,
        }
    }
    w
}

/// Cell column of char index `col`, tabs advancing to the next stop.
pub(crate) fn cell_column(s: &str, col: usize, tab_size: usize) -> usize {
    let tab = tab_size.max(1);
    let mut cells = 0;
    let mut n = 0;
    for c in s.chars() {
        if n >= col {
            break;
        }
        cells += if c == '\t' { tab - (cells % tab) } else { 1 };
        n += 1;
    }
    cells + col.saturating_sub(n)
}

/// Word class used by word motions/selection: 2 = word (`[A-Za-z0-9_$]` plus
/// Unicode alphanumerics), 0 = whitespace, 1 = other punctuation.
pub(crate) fn class_of(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' || c == '$' {
        2
    } else if c.is_whitespace() {
        0
    } else {
        1
    }
}

pub(crate) fn is_word_char(c: char) -> bool {
    class_of(c) == 2
}

/// One indent stop off the front: a tab, else up to `tab_size` spaces (chars).
pub(crate) fn outdent_width(line: &str, tab_size: usize) -> usize {
    let lead = indent_of(line);
    if lead.starts_with('\t') {
        return 1;
    }
    // Only the leading run of spaces counts.
    let spaces = lead.len() - lead.trim_start_matches(' ').len();
    spaces.min(tab_size)
}

/// Is the line empty or whitespace only?
pub(crate) fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_cols_match_counting_from_the_start() {
        let s = "aé🚀b\"ü\"中文x";
        let naive = |b: usize| {
            let mut b = b.min(s.len());
            while !s.is_char_boundary(b) {
                b -= 1;
            }
            s[..b].chars().count()
        };
        let mut cols = CharCols::new(s);
        // Forward, backward, mid-char and past-the-end offsets, in mixed order.
        for b in [0, 1, 3, 2, 7, 4, 11, 30, 5, 0, 14, 9, s.len(), 6] {
            assert_eq!(cols.at(b), naive(b), "byte {b}");
        }
    }

    #[test]
    fn char_helpers() {
        assert_eq!(char_len("héllo"), 5);
        assert_eq!(byte_of("héllo", 2), 3);
        assert_eq!(byte_of("abc", 10), 3);
        assert_eq!(slice_chars("héllo", 1, 3), "él");
        assert_eq!(char_at("héllo", 1), Some('é'));
        assert_eq!(char_at("abc", 3), None);
    }

    #[test]
    fn indents() {
        assert_eq!(indent_of("  \tfoo"), "  \t");
        assert_eq!(first_non_blank("    x"), 4);
        assert_eq!(indent_width("\t x", 4), 5);
        assert_eq!(cell_column("a\tb", 2, 4), 4);
        assert_eq!(cell_column("ab", 5, 4), 5);
        assert_eq!(outdent_width("\t\tfoo", 2), 1);
        assert_eq!(outdent_width("     foo", 2), 2);
        assert_eq!(outdent_width(" foo", 4), 1);
        assert_eq!(outdent_width("foo", 4), 0);
    }
}
