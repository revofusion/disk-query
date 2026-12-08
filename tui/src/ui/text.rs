//! Cell-width helpers with ASCII fast paths and zero-allocation truncation.
#![allow(dead_code)]

use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

/// Width of one char in cells (control chars 0, tabs handled by callers).
#[inline]
pub(crate) fn char_width(c: char) -> usize {
    if c.is_ascii() {
        let b = c as u8;
        usize::from((0x20..0x7f).contains(&b))
    } else {
        UnicodeWidthChar::width(c).unwrap_or(0)
    }
}

/// Display width in terminal cells (`unicode-width`; tabs count as `tab_size`).
#[inline]
pub fn display_width(s: &str, tab_size: u8) -> usize {
    if s.is_ascii() {
        let bytes = s.as_bytes();
        // Fast path: printable ASCII without tabs/controls (the common case).
        if bytes.iter().all(|&b| (0x20..0x7f).contains(&b)) {
            return bytes.len();
        }
        let ts = usize::from(tab_size);
        let mut total = 0usize;
        for &b in bytes {
            if b == b'\t' {
                total += ts;
            } else if (0x20..0x7f).contains(&b) {
                total += 1;
            }
        }
        return total;
    }
    s.chars().map(|c| if c == '\t' { usize::from(tab_size) } else { char_width(c) }).sum()
}

/// Truncate to `width` cells without allocating when `s` already fits.
#[inline]
pub(crate) fn cut_cow(s: &str, width: usize) -> Cow<'_, str> {
    if width == 0 {
        return Cow::Borrowed("");
    }
    if display_width(s, 1) <= width {
        return Cow::Borrowed(s);
    }
    let room = width - 1;
    let mut out = String::with_capacity(room + 3);
    let mut used = 0;
    for c in s.chars() {
        let w = if c == '\t' { 1 } else { char_width(c) };
        if used + w > room {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    Cow::Owned(out)
}

/// Truncate to `width` cells, ending with `…` when cut (never splits a wide char).
pub fn cut(s: &str, width: usize) -> String {
    cut_cow(s, width).into_owned()
}

/// Pad with spaces to exactly `width` cells (cutting if longer).
pub fn fit(s: &str, width: usize) -> String {
    let mut out = cut(s, width);
    let w = display_width(&out, 1);
    for _ in w..width {
        out.push(' ');
    }
    out
}

/// Cut from the left: keep the tail, prefixed by `…` when cut.
pub(crate) fn cut_left(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(s, 1) <= width {
        return s.to_string();
    }
    let room = width - 1;
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0;
    for c in s.chars().rev() {
        let w = char_width(c);
        if used + w > room {
            break;
        }
        used += w;
        tail.push(c);
    }
    tail.reverse();
    let mut out = String::from("…");
    out.extend(tail);
    out
}

/// Format byte sizes compactly (`14.2G`, `820M`, `4K`, `512B`) into a stack buffer
/// with zero heap allocation (omitting trailing `.0`).
pub(crate) fn format_bytes_compact_buf(bytes: u64, buf: &mut [u8; 16]) -> &str {
    use std::io::Write;
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    if bytes < 1024 {
        let _ = write!(cursor, "{bytes}B");
    } else {
        const UNITS: [char; 5] = ['K', 'M', 'G', 'T', 'P'];
        let mut val = bytes as f64;
        let mut unit = 'K';
        for &u in &UNITS {
            val /= 1024.0;
            unit = u;
            if val < 1024.0 {
                break;
            }
        }
        if val >= 100.0 {
            let _ = write!(cursor, "{val:.0}{unit}");
        } else {
            let tenths = (val * 10.0).round() as u64;
            if tenths % 10 == 0 {
                let _ = write!(cursor, "{}{unit}", tenths / 10);
            } else {
                let _ = write!(cursor, "{}.{}{unit}", tenths / 10, tenths % 10);
            }
        }
    }
    let len = cursor.position() as usize;
    std::str::from_utf8(&buf[..len]).unwrap_or("")
}

/// druk's `wrapText`: greedy word wrap; words longer than `width` are hard-split.
pub(crate) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let ww = display_width(word, 1);
        if !line.is_empty() && display_width(&line, 1) + 1 + ww > width {
            lines.push(std::mem::take(&mut line));
        }
        if ww > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let mut chunk = String::new();
            let mut used = 0;
            for c in word.chars() {
                let w = char_width(c);
                if used + w > width && !chunk.is_empty() {
                    lines.push(std::mem::take(&mut chunk));
                    used = 0;
                }
                chunk.push(c);
                used += w;
            }
            if !chunk.is_empty() {
                lines.push(chunk);
            }
            continue;
        }
        if line.is_empty() {
            line = word.to_string();
        } else {
            line.push(' ');
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(display_width("hello", 4), 5);
        assert_eq!(display_width("a\tb", 4), 6);
        assert_eq!(display_width("日本", 2), 4);
        assert_eq!(cut("hello", 5), "hello");
        assert!(matches!(cut_cow("hello", 5), Cow::Borrowed("hello")));
        assert_eq!(cut("hello world", 6), "hello…");
        assert_eq!(cut("日本語", 4), "日…");
        assert_eq!(cut("abc", 0), "");
        assert_eq!(fit("日本語", 4), "日… ");
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(cut_left("/a/b/c/d", 5), "…/c/d");
        assert_eq!(wrap_text("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap_text("abcdefg", 3), vec!["abc", "def", "g"]);
        let mut b = [0u8; 16];
        assert_eq!(format_bytes_compact_buf(512, &mut b), "512B");
        assert_eq!(format_bytes_compact_buf(4096, &mut b), "4K");
        assert_eq!(format_bytes_compact_buf(820 * 1024 * 1024, &mut b), "820M");
        assert_eq!(format_bytes_compact_buf(15_247_133_900, &mut b), "14.2G");
    }
}
