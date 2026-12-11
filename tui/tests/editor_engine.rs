//! Comprehensive integration tests for the `druk::editor` subsystem:
//! syntax highlighting across 30+ languages, incremental caching, markdown parsing,
//! and windowed viewport rendering (`build_view`, `screen_to_pos`, `scroll_by`).

use std::path::Path;
use std::time::Instant;

use dq_tui::editor::highlight::{HighlightCache, LanguageRegistry, highlight, highlight_lines};
use dq_tui::editor::markdown::{parse_inline, parse_markdown};
use dq_tui::editor::view::{build_view, screen_to_pos, scroll_by};
use dq_tui::editor::{Document, VimMachine};
use dq_tui::types::{
    CardPart, CardTone, CursorPos, CursorStyle, Decorations, Diagnostic, EditCommand,
    EditorRowKind, EditorScroll, LanguageContribution, MarkdownBlock, NoteKind, PatternRule,
    SearchMatch, Severity, SpanStyle, ViewOptions,
};

fn assert_valid_spans(text: &str, hl: &dq_tui::editor::Highlighted) {
    let lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(lines.len(), hl.lines.len(), "line count mismatch");
    for (i, (line, spans)) in lines.iter().zip(&hl.lines).enumerate() {
        let max_col = line.chars().count();
        let mut prev_end = 0;
        for sp in spans {
            assert!(
                sp.start < sp.end,
                "empty/inverted span on line {i}: {sp:?}"
            );
            assert!(
                sp.end <= max_col,
                "span out of bounds on line {i} (max {max_col}): {sp:?}"
            );
            assert!(
                sp.start >= prev_end,
                "overlapping/unsorted span on line {i}: prev_end={prev_end}, span={sp:?}"
            );
            prev_end = sp.end;
        }
    }
}

#[test]
fn all_builtin_languages_lex_cleanly_with_expected_groups() {
    let reg = LanguageRegistry::builtin();
    let samples: &[(&str, &str, &[&str])] = &[
        ("app.ts", "interface User { id: number }\nconst u: User = { id: 1 }; // ok", &["keyword", "type", "number", "comment"]),
        ("app.js", "function add(a, b) { return a + b; }\nconst s = `v=${add(1, 2)}`;", &["keyword", "function", "string", "embedded"]),
        ("App.tsx", "export const Btn = () => <button disabled>Go</button>;", &["keyword", "tag", "attribute"]),
        ("App.jsx", "export default function C() { return <MyComp x={1} />; }", &["keyword", "constructor", "number"]),
        ("main.rs", "#[derive(Debug)]\npub fn main() { println!(\"hi\"); let x: u64 = 42; }", &["attribute", "keyword", "function", "string", "type", "number"]),
        ("main.go", "package main\nfunc main() { s := `raw\nline`; _ = 99 }", &["keyword", "string", "number"]),
        ("script.py", "@dec\ndef foo(self, x: int = 1):\n    \"\"\"doc\n    line\"\"\"\n    return True # end", &["attribute", "keyword", "variable.builtin", "type", "string", "boolean", "comment"]),
        ("data.json", "{\"key\": \"val\", \"n\": -3.14, \"ok\": true, \"x\": null}", &["property", "string", "number", "boolean", "constant"]),
        ("tsconfig.json", "// comment\n{ /* block */ \"strict\": true }", &["comment", "property", "boolean"]),
        ("config.yaml", "---\nname: druk # app\nenabled: true\ncount: 42\n- &anchor item", &["punctuation.special", "property", "comment", "boolean", "number", "label"]),
        ("Cargo.toml", "[package]\nname = \"druk\"\nedition = '2024'\nflag = true # ok", &["type", "property", "string", "boolean", "comment"]),
        ("README.md", "# Heading\n> quote\n```py\ndef f(): return 1\n```\n- [x] item **bold**", &["markup.heading", "markup.quote", "keyword", "number", "markup.list", "markup.strong"]),
        ("index.html", "<!DOCTYPE html>\n<!-- cmt -->\n<div id=\"app\"><script>\nconst x = 1;\n</script><style>\n.a { color: #ff00aa; }\n</style></div>", &["keyword", "comment", "tag", "attribute", "number", "type", "property", "constant"]),
        ("App.vue", "<template><span class=\"x\">hi</span></template>", &["tag", "attribute", "string"]),
        ("App.svelte", "<script>let n = 1;</script><p>{n}</p>", &["tag"]),
        ("style.css", "@media screen { .btn { padding: 12px; color: #fff; } } /* c */", &["keyword", "type", "property", "number", "constant", "comment"]),
        ("style.scss", "// scss\n$fg: #123456;\n.box { color: $fg; }", &["comment", "variable", "constant", "type"]),
        ("run.sh", "#!/usr/bin/env bash\nif [ \"$HOME\" = \"/\" ]; then echo 1; fi", &["comment", "keyword", "string", "function", "number"]),
        ("main.c", "#include <stdio.h>\nint main(void) { return 0; }", &["keyword", "type", "function", "number"]),
        ("main.cpp", "template<typename T> class Box { public: constexpr int v = 7; };", &["keyword", "type", "number"]),
        ("Prog.cs", "public record User(string Name);\nvar ok = true;", &["keyword", "type", "boolean"]),
        ("Main.java", "@Override\npublic class Main { int x = 5; }", &["attribute", "keyword", "type", "number"]),
        ("Main.kt", "data class Point(val x: Int) /* a /* b */ c */", &["keyword", "type", "comment"]),
        ("Main.swift", "struct App { let name = \"druk\" /* /* nested */ */ }", &["keyword", "type", "string", "comment"]),
        ("main.zig", "const std = @import(\"std\");\npub fn main() void {}", &["keyword", "function", "string", "type"]),
        ("app.rb", "=begin\nblock\n=end\ndef hi; @x = :ok; puts \"hi\"; end", &["comment", "keyword", "variable", "constant", "string"]),
        ("query.sql", "-- fetch\nSELECT id, count(*) FROM users WHERE active = TRUE LIMIT 10;", &["comment", "keyword", "function", "boolean", "number"]),
        ("change.diff", "diff --git a/x b/x\n@@ -1,2 +1,2 @@\n-old\n+new", &["comment", "attribute", "keyword", "tag"]),
        (".env.local", "# secrets\nexport API_KEY=\"abc\"\nPORT=8080\nDEBUG=true", &["comment", "keyword", "property", "string", "number", "boolean"]),
        ("app.ini", "; comment\n[server]\nport = 3000\ndebug = false", &["comment", "type", "property", "number", "boolean"]),
        ("init.lua", "--[[ block\ncomment ]]\nlocal function f() return 1 end", &["comment", "keyword", "function", "number"]),
        ("index.php", "<?php\nfunction hi($name) { return $this->x . \"ok\"; }\n?>", &["punctuation.special", "keyword", "function", "variable", "variable.builtin", "string"]),
        ("Dockerfile.prod", "# build\nFROM rust:1.85 AS builder\nENV RUST_LOG=\"info\"", &["comment", "keyword", "string"]),
        ("Makefile", "# build\nCC = gcc\nall:\n\techo \"hi\"", &["comment", "variable", "function", "string"]),
        ("main.tf", "resource \"aws_s3_bucket\" \"b\" {\n  acl = \"private\"\n  count = 1\n}", &["keyword", "string", "property", "number"]),
        ("mod.ex", "defmodule Demo do\n  @doc \"hi\"\n  def ok, do: :ok\nend", &["keyword", "type", "attribute", "string", "constant"]),
        ("stats.r", "# r\nf <- function(x) { if (TRUE) return(42) }", &["comment", "keyword", "boolean", "number"]),
    ];

    for &(filename, code, expected_groups) in samples {
        let lang = reg.detect(Path::new(filename));
        assert_ne!(lang.id, "plain", "failed to detect language for {filename}");
        let hl = highlight(&reg, &lang, code);
        assert_valid_spans(code, &hl);
        let groups: Vec<&str> = hl
            .lines
            .iter()
            .flat_map(|l| l.iter().map(|s| s.group.as_ref()))
            .collect();
        for &want in expected_groups {
            assert!(
                groups.contains(&want),
                "{filename} ({}) missing expected group '{want}'; got {groups:?}",
                lang.id
            );
        }
    }
}

#[test]
fn highlight_lines_and_extension_overlay_outside_prose() {
    let mut reg = LanguageRegistry::builtin();
    reg.register(&LanguageContribution {
        id: "rust".into(),
        patterns: vec![PatternRule {
            group: "label".into(),
            re: r"\bTODO\b".into(),
            flags: Some("g".into()),
        }],
        ..LanguageContribution::default()
    });
    let lang = reg.detect(Path::new("lib.rs"));
    let styled = highlight_lines(&reg, &lang, &["let TODO = 1;", "// TODO inside comment"]);
    assert_eq!(styled.len(), 2);
    // Outside prose: TODO gets overlaid as `label`
    assert!(styled[0].spans.iter().any(|s| s.group == "label"));
    // Inside comment: comment wins (overlay does not clobber prose)
    assert!(!styled[1].spans.iter().any(|s| s.group == "label"));
    assert_eq!(styled[1].spans[0].group, "comment");
}

#[test]
fn markdown_comprehensive_blocks_and_inline_edge_cases() {
    let reg = LanguageRegistry::builtin();
    let doc = concat!(
        "# Main Title ##\n",
        "\n",
        "A paragraph with ***bold italic***, \\*escaped\\*, ``a `b` c``,\n",
        "and a [wiki](https://en.wikipedia.org/wiki/Rust_(lang)) plus <https://example.com>.\n",
        "\n",
        "~~~ts\n",
        "const x: number = 1;\n",
        "~~~\n",
        "\n",
        "- [ ] first item\n",
        "  continued on next line\n",
        "  - [x] nested done\n",
        "10. tenth item\n",
        "\n",
        "| Col A | Col B |\n",
        "| :--- | ---: |\n",
        "| a\\|b | 123 |\n",
        "\n",
        "> Quote line 1\n",
        "> Quote line 2\n",
        "\n",
        "***\n",
    );
    let blocks = parse_markdown(doc, &reg);
    assert!(matches!(&blocks[0], MarkdownBlock::Heading { level: 1, spans } if spans[0].text == "Main Title"));
    // Verify fenced code block highlighted as TS
    let code = blocks.iter().find(|b| matches!(b, MarkdownBlock::Code { .. })).unwrap();
    match code {
        MarkdownBlock::Code { lang, lines } => {
            assert_eq!(lang.as_deref(), Some("ts"));
            assert_eq!(lines.len(), 1);
            assert!(lines[0].spans.iter().any(|s| s.group == "keyword"));
            assert!(lines[0].spans.iter().any(|s| s.group == "type"));
        }
        _ => unreachable!(),
    }
    // Verify escaped pipe in table
    let table = blocks.iter().find(|b| matches!(b, MarkdownBlock::Table { .. })).unwrap();
    match table {
        MarkdownBlock::Table { header, rows } => {
            assert_eq!(header, &["Col A", "Col B"]);
            assert_eq!(rows[0], vec!["a|b", "123"]);
        }
        _ => unreachable!(),
    }
    // Verify inline parsing details
    let spans = parse_inline("***both*** \\*lit\\* ``a `b` c`` [w](https://x.com/a_(b)) <mailto:a@b.c>");
    assert!(spans.iter().any(|s| s.text == "both" && s.style.bold && s.style.italic));
    assert!(spans.iter().any(|s| s.text.contains("*lit*") && !s.style.italic));
    assert!(spans.iter().any(|s| s.text == "a `b` c" && s.style.code));
    assert!(spans.iter().any(|s| s.text == "w" && s.url.as_deref() == Some("https://x.com/a_(b)")));
    assert!(spans.iter().any(|s| s.text == "mailto:a@b.c" && s.style.link));
}

#[test]
fn view_conflicts_word_highlight_search_selection_and_zero_size() {
    let mut doc = Document::new(
        "<<<<<<< HEAD\nfoo bar foo\n=======\nfoo baz\n>>>>>>> main",
    );
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(1, 0), extend: false });
    let dec = Decorations {
        conflicts: vec![(0, 2, 4)],
        search: vec![
            SearchMatch { path: None, line: 1, col: 4, end_col: 7, preview: String::new() },
            SearchMatch { path: None, line: 3, col: 4, end_col: 7, preview: String::new() },
        ],
        search_current: Some(0),
        review_card: Some((1, NoteKind::Issue, "ISSUE".into(), vec!["fix conflict".into()])),
        notice: Some("Disk changed".into()),
        ..Decorations::default()
    };
    let opts = ViewOptions {
        width: 40,
        height: 12,
        wrap: true,
        tab_size: 2,
        scroll_past_end: true,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll::default();
    let view = build_view(Path::new("x.rs"), &doc, None, &dec, &opts, &mut scroll);

    assert_eq!(view.notice.as_deref(), Some("Disk changed"));
    assert!(view.rows[0].spans.iter().any(|s| s.style == SpanStyle::ConflictMarker));
    assert!(view.rows[1].spans.iter().any(|s| s.style == SpanStyle::ConflictOurs));
    // Word highlight should mark the SECOND `foo` on line 1 (cols 8..11) and `foo` on line 3,
    // NOT the cursor's own occurrence (cols 0..3).
    let wh_line1: Vec<(usize, usize)> = view.rows[1]
        .spans
        .iter()
        .filter(|s| s.style == SpanStyle::WordHighlight)
        .map(|s| (s.start, s.end))
        .collect();
    assert_eq!(wh_line1, vec![(8, 11)]);
    assert!(view.rows[1].spans.iter().any(|s| s.style == SpanStyle::SearchCurrent));
    // Review card appears directly after line 1
    assert!(matches!(
        view.rows[2].kind,
        EditorRowKind::Card { tone: CardTone::Review(NoteKind::Issue), part: CardPart::Top { .. } }
    ));

    // Selection across multiple lines sets `selected_eol`
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(1, 2), extend: false });
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(3, 2), extend: true });
    let view2 = build_view(Path::new("x.rs"), &doc, None, &Decorations::default(), &opts, &mut scroll);
    assert!(view2.rows[1].selected_eol);
    assert!(view2.rows[2].selected_eol);
    assert!(!view2.rows[3].selected_eol);
    assert!(view2.rows[1].spans.iter().any(|s| s.style == SpanStyle::Selection));

    // Zero width/height never panics
    let zero_opts = ViewOptions { width: 0, height: 0, ..opts };
    let zview = build_view(Path::new("x.rs"), &doc, None, &dec, &zero_opts, &mut scroll);
    assert!(zview.rows.is_empty());
    assert!(zview.track.is_empty());
    assert_eq!(screen_to_pos(&zview, 0, 0), None);
}

#[test]
fn large_file_performance_highlight_cache_and_windowed_view() {
    let reg = LanguageRegistry::builtin();
    let lang = reg.by_name("rust").unwrap();
    let mut lines = Vec::with_capacity(20_000);
    for i in 0..20_000 {
        lines.push(format!("    let var_{i}: usize = {i}; // comment {i}"));
    }
    let full_text = lines.join("\n");

    let t0 = Instant::now();
    let mut cache = HighlightCache::new();
    let hl = cache.highlight(&reg, &lang, 1, &lines);
    assert_eq!(hl.lines.len(), 20_000);
    let full_elapsed = t0.elapsed();
    assert!(
        full_elapsed.as_millis() < 2000,
        "20k-line highlight took too long: {full_elapsed:?}"
    );

    // Single-line edit should be incrementally updated in a few ms
    lines[100] = "    let edited: usize = 999; // updated".into();
    let t1 = Instant::now();
    let hl2 = cache.highlight(&reg, &lang, 2, &lines);
    let inc_elapsed = t1.elapsed();
    assert_eq!(hl2.lines.len(), 20_000);
    assert!(
        inc_elapsed.as_millis() < 500,
        "incremental highlight took too long: {inc_elapsed:?}"
    );

    // Windowed build_view on 20k lines is O(height)
    let doc = Document::new(&full_text);
    let opts = ViewOptions {
        width: 80,
        height: 40,
        wrap: true,
        tab_size: 2,
        scroll_past_end: true,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll { top_line: 10_000, ..EditorScroll::default() };
    let t2 = Instant::now();
    let view = build_view(Path::new("big.rs"), &doc, Some(hl2), &Decorations::default(), &opts, &mut scroll);
    let view_elapsed = t2.elapsed();
    assert_eq!(view.rows.len(), 40);
    assert_eq!(view.number_width, 5);
    assert!(
        view_elapsed.as_millis() < 200,
        "windowed build_view took too long: {view_elapsed:?}"
    );

    // Scroll by ±3 on wrapped large file
    scroll_by(&doc, &opts, &mut scroll, 3);
    assert_eq!(scroll.top_line, 3);

    // Ensure VimMachine integrates cleanly with Document + build_view
    let mut doc2 = Document::new("hello world");
    let vim = VimMachine::new();
    let _ = vim.mode();
    doc2.apply(EditCommand::InsertText("!".into()));
    assert_eq!(doc2.text(), "!hello world");
}

#[test]
fn screen_to_pos_resolves_when_scrolled_into_wrapped_line() {
    let doc = Document::new("0123456789abcdefghijABCDEFGHIJ\nnext");
    let opts = ViewOptions {
        width: 10,
        height: 4,
        wrap: true,
        tab_size: 2,
        scroll_past_end: true,
        focused: false,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll { top_line: 0, top_segment: 1, ..EditorScroll::default() };
    let view = build_view(Path::new("w.txt"), &doc, None, &Decorations::default(), &opts, &mut scroll);
    assert_eq!(view.rows[0].text, "abcdefghij");
    assert_eq!(view.rows[0].col_offset, 10);
    assert_eq!(view.rows[1].text, "ABCDEFGHIJ");
    assert_eq!(view.rows[1].col_offset, 20);
    assert_eq!(view.rows[2].text, "next");
    assert_eq!(screen_to_pos(&view, 0, 2), Some(CursorPos::new(0, 12)));
    assert_eq!(screen_to_pos(&view, 1, 5), Some(CursorPos::new(0, 25)));
    assert_eq!(screen_to_pos(&view, 2, 1), Some(CursorPos::new(1, 1)));
}

#[test]
fn ensure_caret_visible_budgets_inline_cards_above_caret() {
    let text = (0..20).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    let mut doc = Document::new(&text);
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(8, 0), extend: false });

    let dec = Decorations {
        problem_card: Some(Diagnostic {
            path: "a.rs".into(),
            line: 5,
            col: 0,
            end_line: 5,
            end_col: 4,
            severity: Severity::Error,
            message: "err line 1\nerr line 2\nerr line 3".into(),
            source: Some("rustc".into()),
            code: None,
        }),
        ..Decorations::default()
    };
    let opts = ViewOptions {
        width: 40,
        height: 10,
        wrap: false,
        tab_size: 2,
        scroll_past_end: false,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll { top_line: 0, ..EditorScroll::default() };
    let view = build_view(Path::new("a.rs"), &doc, None, &dec, &opts, &mut scroll);
    let (crow, ccol) = view.cursor.expect("caret must remain visible despite inline card above it");
    assert!(crow < 10);
    assert_eq!(ccol, 0);
    assert_eq!(view.rows[crow].line, Some(8));

    // Also test a card taller than `height - 1` right above the caret: caret still stays on-screen.
    doc.apply(EditCommand::SetCursor { pos: CursorPos::new(6, 0), extend: false });
    let short_opts = ViewOptions { height: 4, ..opts };
    let mut scroll2 = EditorScroll { top_line: 0, ..EditorScroll::default() };
    let view2 = build_view(Path::new("a.rs"), &doc, None, &dec, &short_opts, &mut scroll2);
    let (crow2, _) = view2.cursor.expect("caret must stay visible even when card > height");
    assert_eq!(view2.rows[crow2].line, Some(6));
}

#[test]
fn extension_patterns_support_lookahead_and_lookbehind() {
    let mut reg = LanguageRegistry::builtin();
    reg.register(&LanguageContribution {
        id: "myini".into(),
        extensions: vec![".myini".into()],
        patterns: vec![
            PatternRule {
                group: "property".into(),
                re: r"^[ \t]*[\w.$-]+(?=[ \t]*=)".into(),
                flags: Some("gm".into()),
            },
            PatternRule {
                group: "function".into(),
                re: r"\b[a-z_]\w*(?=\()".into(),
                flags: Some("g".into()),
            },
            PatternRule {
                group: "variable".into(),
                re: r"(?<=\$)[A-Za-z_]\w*".into(),
                flags: Some("g".into()),
            },
            PatternRule {
                group: "label".into(),
                re: r"(?<=@)\w+(?=:)".into(),
                flags: Some("g".into()),
            },
        ],
        ..LanguageContribution::default()
    });

    let lang = reg.detect(Path::new("cfg.myini"));
    assert_eq!(lang.id, "myini");
    let src = "app.name = foo(bar($x, $y))\n@tag: $a$b";
    let hl = highlight(&reg, &lang, src);
    assert_valid_spans(src, &hl);

    let l0: Vec<(&str, &str)> = hl.lines[0]
        .iter()
        .map(|s| (&src.lines().next().unwrap()[s.start..s.end], s.group.as_ref()))
        .collect();
    assert!(l0.contains(&("app.name", "property")), "got {l0:?}");
    assert!(l0.contains(&("foo", "function")), "got {l0:?}");
    assert!(l0.contains(&("bar", "function")), "got {l0:?}");
    assert!(l0.contains(&("x", "variable")), "got {l0:?}");
    assert!(l0.contains(&("y", "variable")), "got {l0:?}");

    let line1 = src.lines().nth(1).unwrap();
    let l1: Vec<(&str, &str)> = hl.lines[1]
        .iter()
        .map(|s| (&line1[s.start..s.end], s.group.as_ref()))
        .collect();
    assert!(l1.contains(&("tag", "label")), "got {l1:?}");
    assert!(l1.contains(&("a", "variable")), "got {l1:?}");
    assert!(l1.contains(&("b", "variable")), "got {l1:?}");
}

#[test]
fn wrapped_line_clips_earlier_spans_without_underflow() {
    let reg = LanguageRegistry::builtin();
    let lang = reg.by_name("rust").unwrap();
    let src = "pub fn long_wrapped_function_name(first_arg: usize, second_arg: usize) -> usize { 42 }";
    let doc = Document::new(src);
    let hl = highlight(&reg, &lang, src);
    let opts = ViewOptions {
        width: 16,
        height: 8,
        wrap: true,
        tab_size: 2,
        scroll_past_end: true,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };
    let mut scroll = EditorScroll::default();
    let view = build_view(Path::new("wrap.rs"), &doc, Some(&hl), &Decorations::default(), &opts, &mut scroll);
    assert!(view.rows.iter().filter(|r| r.kind == EditorRowKind::Text).count() >= 4);
    // Later wrap segments must still carry their clipped spans (e.g. `42`) with valid relative indices.
    let last_text = view.rows.iter().rev().find(|r| r.kind == EditorRowKind::Text).unwrap();
    assert!(last_text.col_offset > 0);
    for sp in &last_text.spans {
        assert!(sp.start < sp.end && sp.end <= last_text.text.chars().count());
    }
}

#[test]
fn free_scroll_detaches_from_caret_and_reattaches() {
    let text = (0..200).map(|i| format!("line {i:03} with some extra text for hscroll")).collect::<Vec<_>>().join("\n");
    let doc = Document::new(&text);
    assert_eq!(doc.cursor(), CursorPos::new(0, 0));

    let opts = ViewOptions {
        width: 20,
        height: 15,
        wrap: false,
        tab_size: 2,
        scroll_past_end: true,
        focused: true,
        cursor_style: CursorStyle::Block,
        vim_mode: None,
        inline_problems: true,
        inline_reviews: true,
        indent_guides: true,
    };

    let mut scroll = EditorScroll::default();
    scroll_by(&doc, &opts, &mut scroll, 120);
    assert!(scroll.free_scroll);
    assert_eq!(scroll.top_line, 120);

    // Focused `build_view` must NOT snap back to line 0 or reset hscroll while `free_scroll` is true.
    scroll.hscroll = 10;
    let view = build_view(Path::new("long.txt"), &doc, None, &Decorations::default(), &opts, &mut scroll);
    assert_eq!(scroll.top_line, 120);
    assert_eq!(scroll.hscroll, 10);
    assert_eq!(view.rows[0].line, Some(120));
    assert_eq!(view.cursor, None);

    // Re-attaching (`free_scroll = false`) snaps both vertical and horizontal scroll back to the caret.
    scroll.free_scroll = false;
    let view2 = build_view(Path::new("long.txt"), &doc, None, &Decorations::default(), &opts, &mut scroll);
    assert_eq!(scroll.top_line, 0);
    assert_eq!(scroll.hscroll, 0);
    assert_eq!(view2.rows[0].line, Some(0));
    assert_eq!(view2.cursor, Some((0, 0)));
}
