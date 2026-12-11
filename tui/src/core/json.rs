//! Compact (one-line) JSON is edited pretty-printed: [`expand`] runs when a `.json` file is
//! read, [`compact`] when it is written, so the file keeps its compact spelling on disk.
//! A file is expanded only when compacting the result reproduces its exact bytes, so an
//! unedited round trip never changes a byte.

use crate::types::JsonStyle;

/// Pretty-print `text` (2-space indent) when it is a compact JSON object or array that
/// compacts back to exactly `text`. None for anything else, including JSON that already
/// spans lines.
pub fn expand(text: &str) -> Option<(String, JsonStyle)> {
    let (body, final_newline) = match text.strip_suffix('\n') {
        Some(body) => (body, true),
        None => (text, false),
    };
    if !(body.starts_with('{') || body.starts_with('[')) || body.contains('\n') || !is_json(body) {
        return None;
    }
    let style = JsonStyle { comma_space: spaced_after(body, b','), colon_space: spaced_after(body, b':'), final_newline };
    let mut pretty = pretty(body);
    if pretty == body {
        return None;
    }
    if final_newline {
        pretty.push('\n');
    }
    (compact_tokens(&pretty, style) == text).then_some((pretty, style))
}

/// `text` (usually from [`expand`], possibly edited) re-spelled compactly in `style`.
/// None when it is not valid JSON: removing line breaks could then change its meaning.
pub fn compact(text: &str, style: JsonStyle) -> Option<String> {
    is_json(text).then(|| compact_tokens(text, style))
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// End (exclusive) of the string literal opening at `b[i] == '"'`.
fn string_end(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return j + 1,
            _ => j += 1,
        }
    }
    b.len()
}

/// Whether the first `sep` outside a string is followed by a space.
fn spaced_after(text: &str, sep: u8) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => i = string_end(b, i),
            c if c == sep => return b.get(i + 1) == Some(&b' '),
            _ => i += 1,
        }
    }
    false
}

fn newline_indent(out: &mut String, depth: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n(' ', depth * 2));
}

/// Re-indent valid JSON: one member or element per line, `{}` / `[]` kept inline.
fn pretty(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let end = string_end(b, i);
                out.push_str(&text[i..end]);
                i = end;
                continue;
            }
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if b.get(j) == Some(&close) {
                    out.push(open as char);
                    out.push(close as char);
                    i = j + 1;
                    continue;
                }
                out.push(open as char);
                depth += 1;
                newline_indent(&mut out, depth);
            }
            close @ (b'}' | b']') => {
                depth = depth.saturating_sub(1);
                newline_indent(&mut out, depth);
                out.push(close as char);
            }
            b',' => {
                out.push(',');
                newline_indent(&mut out, depth);
            }
            b':' => out.push_str(": "),
            b' ' | b'\t' | b'\n' | b'\r' => {}
            // Outside strings valid JSON is ASCII: numbers, `true`, `false`, `null`.
            c => out.push(c as char),
        }
        i += 1;
    }
    out
}

/// Drop whitespace outside strings, spell separators per `style`, end per `final_newline`.
fn compact_tokens(text: &str, style: JsonStyle) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let end = string_end(b, i);
                out.push_str(&text[i..end]);
                i = end;
                continue;
            }
            b' ' | b'\t' | b'\n' | b'\r' => {}
            b',' => out.push_str(if style.comma_space { ", " } else { "," }),
            b':' => out.push_str(if style.colon_space { ": " } else { ":" }),
            c => out.push(c as char),
        }
        i += 1;
    }
    if style.final_newline {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_compact_json_and_compacts_back_exactly() {
        for original in [
            // JSON.stringify
            r#"{"a":1,"b":[true,null,{}],"c":{"d":"x, y: \"z\"","e":[]},"é":"Grüße 🚀\\"}"#,
            // Python json.dumps defaults, with a final newline
            "[{\"id\": 1, \"tags\": [\"a\", \"b\"]}, {\"id\": 2, \"n\": -1.5e3}]\n",
        ] {
            let (pretty, style) = expand(original).expect("expanded");
            assert!(pretty.lines().count() > 3, "{pretty}");
            assert_eq!(compact(&pretty, style).as_deref(), Some(original));
        }
        let (pretty, _) = expand(r#"{"a":[1,{"b":{}}],"c":"[,]"}"#).unwrap();
        assert_eq!(pretty, "{\n  \"a\": [\n    1,\n    {\n      \"b\": {}\n    }\n  ],\n  \"c\": \"[,]\"\n}");
    }

    #[test]
    fn leaves_other_text_alone() {
        for text in [
            "{\n  \"a\": 1\n}\n",       // already spans lines
            r#"{"a": 1,"b":2}"#,         // mixed separators: compacting would change bytes
            r#"{"a":1} // note"#,        // not JSON
            r#"{"a":1}{"b":2}"#,         // two values (JSON Lines)
            "42",                        // scalar
            "{}",                        // nothing to break up
        ] {
            assert!(expand(text).is_none(), "{text}");
        }
    }

    #[test]
    fn edited_text_compacts_in_the_original_style() {
        let (pretty, style) = expand("{\"a\": 1, \"b\": [2, 3]}\n").unwrap();
        let edited = pretty.replace("\"a\": 1", "\"a\": 10,\n  \"new\": \"v\"");
        assert_eq!(compact(&edited, style).as_deref(), Some("{\"a\": 10, \"new\": \"v\", \"b\": [2, 3]}\n"));
        // An edit that breaks the JSON is not compacted (a `//` comment would swallow the rest).
        assert_eq!(compact(&pretty.replace("\"a\": 1", "// x\n\"a\": 1"), style), None);
    }
}
