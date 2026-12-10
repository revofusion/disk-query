//! Syntax highlighting: a language registry (built-in lexers + extension pattern rules),
//! fast hand-written multi-line lexers for 30+ languages, and an incremental
//! [`HighlightCache`] producing per-line spans with druk's capture groups (`keyword`,
//! `string`, `comment`, `function`, `type`, `number`, `constant`, `variable`,
//! `property`, `operator`, `punctuation`, `tag`, `attribute`, `markup.heading`, …).

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use regex::Regex;

use crate::types::{HighlightSpan, LanguageContribution, LanguageInfo, PatternRule, StyledLine};

// ═══════════════════════════════════════════════════════════════════════════
// Language registry
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
struct CompiledPattern {
    group: String,
    re: Arc<Regex>,
    /// True when leading `(?<=...)` / trailing `(?=...)` were rewritten so capture group 1
    /// holds the actual match span.
    capture_body: bool,
}

#[derive(Debug, Clone)]
struct RegisteredLanguage {
    contrib: LanguageContribution,
    lexer: LexerKind,
    filename_re: Option<Arc<Regex>>,
    patterns: Vec<CompiledPattern>,
    builtin: bool,
}

/// Language detection + per-language rules. Built once at startup, extended by
/// extension manifests (`register`).
#[derive(Debug, Clone, Default)]
pub struct LanguageRegistry {
    languages: Vec<RegisteredLanguage>,
}

/// Canonical `plain` fallback info.
pub fn plain_language() -> LanguageInfo {
    LanguageInfo {
        id: "plain".into(),
        label: "plain".into(),
        line_comment: None,
        block_comment: None,
    }
}

impl LanguageRegistry {
    /// The built-in languages (30+ languages with hand-written lexers).
    pub fn builtin() -> Self {
        let specs = builtin_specs();
        let mut reg = LanguageRegistry { languages: Vec::with_capacity(specs.len()) };
        for (contrib, lexer) in specs {
            let filename_re = contrib
                .filename_pattern
                .as_deref()
                .and_then(|p| Regex::new(p).ok())
                .map(Arc::new);
            let patterns = compile_patterns(&contrib.patterns);
            reg.languages.push(RegisteredLanguage {
                contrib,
                lexer,
                filename_re,
                patterns,
                builtin: true,
            });
        }
        reg
    }

    /// Add or replace (same id) a language from an extension; its `patterns` become
    /// regex rules (later rules win overlaps).
    pub fn register(&mut self, contribution: &LanguageContribution) {
        let id_lower = contribution.id.to_ascii_lowercase();
        let compiled_patterns = compile_patterns(&contribution.patterns);
        let compiled_fname = contribution
            .filename_pattern
            .as_deref()
            .and_then(|p| Regex::new(p).ok())
            .map(Arc::new);

        if let Some(existing) = self
            .languages
            .iter_mut()
            .find(|l| l.contrib.id.eq_ignore_ascii_case(&id_lower))
        {
            if contribution.label.is_some() {
                existing.contrib.label = contribution.label.clone();
            }
            if contribution.line_comment.is_some() {
                existing.contrib.line_comment = contribution.line_comment.clone();
            }
            if contribution.block_comment.is_some() {
                existing.contrib.block_comment = contribution.block_comment.clone();
            }
            for ext in &contribution.extensions {
                if !existing.contrib.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
                    existing.contrib.extensions.push(ext.clone());
                }
            }
            for f in &contribution.filenames {
                if !existing.contrib.filenames.iter().any(|x| x.eq_ignore_ascii_case(f)) {
                    existing.contrib.filenames.push(f.clone());
                }
            }
            if contribution.filename_pattern.is_some() {
                existing.contrib.filename_pattern = contribution.filename_pattern.clone();
                existing.filename_re = compiled_fname;
            }
            if contribution.grammar.is_some() {
                existing.contrib.grammar = contribution.grammar.clone();
                if let Some(k) = lexer_from_grammar(contribution.grammar.as_ref()) {
                    existing.lexer = k;
                }
            }
            if !contribution.patterns.is_empty() {
                existing.contrib.patterns = contribution.patterns.clone();
                existing.patterns = compiled_patterns;
            }
            existing.builtin = false;
            return;
        }

        let lexer = lexer_from_grammar(contribution.grammar.as_ref())
            .or_else(|| lexer_for_id(&id_lower))
            .unwrap_or(LexerKind::Plain);
        self.languages.push(RegisteredLanguage {
            contrib: contribution.clone(),
            lexer,
            filename_re: compiled_fname,
            patterns: compiled_patterns,
            builtin: false,
        });
    }

    /// By filename, then extension, then filename pattern; `plain` when unknown.
    pub fn detect(&self, path: &Path) -> LanguageInfo {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return plain_language();
        };
        let lower = name.to_ascii_lowercase();

        // 1. Exact filename match (custom extensions take precedence over built-ins).
        for pass_custom in [true, false] {
            for lang in &self.languages {
                if lang.builtin == pass_custom {
                    continue;
                }
                if lang.contrib.filenames.iter().any(|f| f.eq_ignore_ascii_case(&lower)) {
                    return to_info(&lang.contrib);
                }
            }
        }

        // 2. Extension match (longest matching extension wins, custom over built-in).
        let mut best_ext: Option<(usize, bool, &RegisteredLanguage)> = None;
        for lang in &self.languages {
            for ext in &lang.contrib.extensions {
                let ext_lower = ext.to_ascii_lowercase();
                if lower.ends_with(&ext_lower) && lower.len() > ext_lower.len() {
                    let key = (ext_lower.len(), !lang.builtin);
                    let replace = match best_ext {
                        None => true,
                        Some((bl, bc, _)) => key > (bl, bc),
                    };
                    if replace {
                        best_ext = Some((ext_lower.len(), !lang.builtin, lang));
                    }
                }
            }
        }
        if let Some((_, _, lang)) = best_ext {
            return to_info(&lang.contrib);
        }

        // 3. Filename pattern match (e.g. `.env.local`, `Dockerfile.prod`).
        for pass_custom in [true, false] {
            for lang in &self.languages {
                if lang.builtin == pass_custom {
                    continue;
                }
                if let Some(re) = &lang.filename_re
                    && re.is_match(name)
                {
                    return to_info(&lang.contrib);
                }
            }
        }

        plain_language()
    }

    /// By id or common alias (`ts`, `js`, `rs`, `py`, `sh`) — markdown code fences.
    pub fn by_name(&self, name: &str) -> Option<LanguageInfo> {
        let raw = name.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return None;
        }
        let canonical = resolve_alias(&raw).unwrap_or(raw.as_str());
        for lang in &self.languages {
            if lang.contrib.id.eq_ignore_ascii_case(canonical)
                || lang.contrib.id.eq_ignore_ascii_case(&raw)
                || lang
                    .contrib
                    .label
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(&raw))
            {
                return Some(to_info(&lang.contrib));
            }
        }
        // Fallback: match by extension (`.rs` or `rs`).
        let dot = format!(".{raw}");
        for lang in &self.languages {
            if lang.contrib.extensions.iter().any(|e| e.eq_ignore_ascii_case(&dot)) {
                return Some(to_info(&lang.contrib));
            }
        }
        None
    }

    fn find(&self, id: &str) -> Option<&RegisteredLanguage> {
        self.languages.iter().find(|l| l.contrib.id.eq_ignore_ascii_case(id))
    }

    fn lexer_for(&self, id: &str) -> LexerKind {
        self.find(id)
            .map(|l| l.lexer)
            .or_else(|| lexer_for_id(id))
            .unwrap_or(LexerKind::Plain)
    }
}

fn to_info(c: &LanguageContribution) -> LanguageInfo {
    let block_comment = c.block_comment.as_ref().and_then(|v| {
        if v.len() >= 2 {
            Some((v[0].clone(), v[1].clone()))
        } else {
            None
        }
    });
    LanguageInfo {
        id: c.id.clone(),
        label: c.label.clone().unwrap_or_else(|| c.id.clone()),
        line_comment: c.line_comment.clone(),
        block_comment,
    }
}

fn compile_patterns(rules: &[PatternRule]) -> Vec<CompiledPattern> {
    let mut out = Vec::new();
    for rule in rules {
        let mut prefix = String::new();
        if let Some(flags) = &rule.flags {
            let mut f = String::new();
            for ch in flags.chars() {
                if matches!(ch, 'i' | 'm' | 's') && !f.contains(ch) {
                    f.push(ch);
                }
            }
            if !f.is_empty() {
                prefix = format!("(?{f})");
            }
        }
        let pat = format!("{prefix}{}", rule.re);
        if let Ok(re) = Regex::new(&pat) {
            out.push(CompiledPattern { group: rule.group.clone(), re: Arc::new(re), capture_body: false });
        } else if let Some(rewritten) = translate_lookaround(&rule.re)
            && let Ok(re) = Regex::new(&format!("{prefix}{rewritten}"))
        {
            out.push(CompiledPattern { group: rule.group.clone(), re: Arc::new(re), capture_body: true });
        }
    }
    out
}

/// Rewrite leading positive lookbehind `(?<=...)` and/or trailing positive lookahead
/// `(?=...)` into non-capturing prefix/suffix groups around capture group 1 `(...)`,
/// so Rust's `regex` engine can execute druk extension rules without dropping them.
fn translate_lookaround(raw: &str) -> Option<String> {
    let mut lb: Option<&str> = None;
    let mut rest = raw;

    // 1. Optional leading `(?<=...)`
    if let Some(after_open) = rest.strip_prefix("(?<=") {
        let close_rel = find_matching_paren(after_open)?;
        let inner = &after_open[..close_rel];
        let tail = &after_open[close_rel + 1..];
        if !tail.is_empty() && !has_top_level_alt(tail) {
            lb = Some(inner);
            rest = tail;
        }
    }

    // 2. Optional trailing `(?=...)`
    let mut la: Option<&str> = None;
    if rest.ends_with(')')
        && let Some(open_idx) = find_trailing_group_open(rest)
        && let Some(inner_with_close) = rest[open_idx..].strip_prefix("(?=")
    {
        let body = &rest[..open_idx];
        let inner = &inner_with_close[..inner_with_close.len() - 1];
        if !body.is_empty() && !has_top_level_alt(body) {
            la = Some(inner);
            rest = body;
        }
    }

    if lb.is_none() && la.is_none() {
        return None;
    }

    let mut out = String::with_capacity(raw.len() + 12);
    if let Some(prefix) = lb {
        out.push_str("(?:");
        out.push_str(prefix);
        out.push(')');
    }
    out.push('(');
    out.push_str(rest);
    out.push(')');
    if let Some(suffix) = la {
        out.push_str("(?:");
        out.push_str(suffix);
        out.push(')');
    }
    Some(out)
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut depth = 1usize;
    let mut in_class = false;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if in_class {
            if b[i] == b']' {
                in_class = false;
            }
        } else {
            match b[i] {
                b'[' => in_class = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn find_trailing_group_open(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut top_open: Option<usize> = None;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if in_class {
            if b[i] == b']' {
                in_class = false;
            }
        } else {
            match b[i] {
                b'[' => in_class = true,
                b'(' => {
                    if depth == 0 {
                        top_open = Some(i);
                    }
                    depth += 1;
                }
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && i + 1 == b.len() {
                        return top_open;
                    }
                    if depth == 0 {
                        top_open = None;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn has_top_level_alt(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_class = false;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if in_class {
            if b[i] == b']' {
                in_class = false;
            }
        } else {
            match b[i] {
                b'[' => in_class = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'|' if depth == 0 => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

fn lexer_from_grammar(grammar: Option<&serde_json::Value>) -> Option<LexerKind> {
    let obj = grammar?.as_object()?;
    if let Some(v) = obj.get("vendored").and_then(|v| v.as_str()) {
        return lexer_for_id(v);
    }
    None
}

fn resolve_alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "ts" | "mts" | "cts" => "typescript",
        "js" | "mjs" | "cjs" | "node" => "javascript",
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        "rs" => "rust",
        "py" | "python3" | "pyi" => "python",
        "golang" => "go",
        "c++" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "h" => "c",
        "cs" | "c#" => "csharp",
        "sh" | "shell" | "zsh" | "shellscript" | "console" => "bash",
        "yml" => "yaml",
        "md" | "markdown" | "mdown" | "mkd" => "markdown",
        "htm" | "xhtml" | "xml" | "svg" => "html",
        "rb" => "ruby",
        "kt" | "kts" => "kotlin",
        "env" => "dotenv",
        "patch" | "rej" => "diff",
        "docker" => "dockerfile",
        "make" | "mk" => "makefile",
        "tf" | "tfvars" => "terraform",
        "ex" | "exs" => "elixir",
        "sol" => "solidity",
        "cfg" | "conf" => "ini",
        "json5" => "jsonc",
        "txt" | "text" | "plaintext" => "plain",
        _ => return None,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// Public Highlighted & HighlightCache
// ═══════════════════════════════════════════════════════════════════════════

/// A highlighted document: spans per line. Cache it keyed on `Document::version()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Highlighted {
    pub lines: Vec<Vec<HighlightSpan>>,
}

/// Incremental highlighter cache. Re-lexes only from the first edited line until
/// line hashes and multi-line lexer states converge.
#[derive(Debug, Clone, Default)]
pub struct HighlightCache {
    language_id: String,
    version: u64,
    line_hashes: Vec<u64>,
    end_states: Vec<LexState>,
    highlighted: Highlighted,
    has_patterns: bool,
}

impl HighlightCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate(&mut self) {
        self.language_id.clear();
        self.line_hashes.clear();
        self.end_states.clear();
        self.highlighted.lines.clear();
    }

    /// Return cached highlights for `(language, version)`, incrementally updating
    /// only the affected lines when possible.
    pub fn highlight(
        &mut self,
        registry: &LanguageRegistry,
        language: &LanguageInfo,
        version: u64,
        lines: &[String],
    ) -> &Highlighted {
        let reg_entry = registry.find(&language.id);
        let has_patterns = reg_entry.is_some_and(|e| !e.patterns.is_empty());

        if self.language_id == language.id
            && self.version == version
            && self.has_patterns == has_patterns
            && self.highlighted.lines.len() == lines.len()
        {
            return &self.highlighted;
        }

        let lexer = registry.lexer_for(&language.id);
        // Extension regex patterns may match across lines, so do a clean pass if present.
        if has_patterns || self.language_id != language.id || self.has_patterns {
            self.language_id = language.id.clone();
            self.version = version;
            self.has_patterns = has_patterns;
            if has_patterns {
                let full = lines.join("\n");
                self.highlighted = highlight(registry, language, &full);
                self.line_hashes = lines.iter().map(|l| hash_line(l)).collect();
                self.end_states.clear();
            } else {
                // Single pass: collect spans, end states, and hashes together.
                let mut out_lines = Vec::with_capacity(lines.len());
                let mut end_states = Vec::with_capacity(lines.len());
                let mut hashes = Vec::with_capacity(lines.len());
                let mut st = LexState::Normal;
                for line in lines {
                    hashes.push(hash_line(line));
                    let (spans, next) = lex_line(lexer, line, st);
                    st = next;
                    out_lines.push(spans);
                    end_states.push(st);
                }
                self.highlighted.lines = out_lines;
                self.end_states = end_states;
                self.line_hashes = hashes;
            }
            return &self.highlighted;
        }

        // Incremental in-place update for built-in line-stateful lexers (zero cloning of
        // untouched lines, zero Vec allocation for hashes).
        let old_len = self.line_hashes.len();
        let new_len = lines.len();

        let mut prefix = 0;
        let min_len = old_len.min(new_len);
        while prefix < min_len && self.line_hashes[prefix] == hash_line(&lines[prefix]) {
            prefix += 1;
        }

        // Common unchanged suffix length (after `prefix`).
        let mut suffix = 0;
        let max_suffix = (old_len - prefix).min(new_len - prefix);
        while suffix < max_suffix
            && self.line_hashes[old_len - 1 - suffix] == hash_line(&lines[new_len - 1 - suffix])
        {
            suffix += 1;
        }

        let old_mid_end = old_len - suffix;
        let new_mid_end = new_len - suffix;

        let mut expected_suffix_in =
            if old_mid_end > 0 { self.end_states[old_mid_end - 1] } else { LexState::Normal };
        let mut st = if prefix > 0 { self.end_states[prefix - 1] } else { LexState::Normal };

        if old_len == new_len {
            // Common single-line / same-line-count edit: update directly in place.
            for (i, line) in lines.iter().enumerate().take(new_mid_end).skip(prefix) {
                let (spans, after) = lex_line(lexer, line, st);
                st = after;
                self.highlighted.lines[i] = spans;
                self.end_states[i] = st;
                self.line_hashes[i] = hash_line(line);
            }
        } else {
            // Line insertion/deletion: lex only the edited range and splice in place.
            let mid_count = new_mid_end - prefix;
            let mut mid_lines = Vec::with_capacity(mid_count);
            let mut mid_states = Vec::with_capacity(mid_count);
            let mut mid_hashes = Vec::with_capacity(mid_count);
            for line in &lines[prefix..new_mid_end] {
                let (spans, after) = lex_line(lexer, line, st);
                st = after;
                mid_lines.push(spans);
                mid_states.push(st);
                mid_hashes.push(hash_line(line));
            }
            self.highlighted.lines.splice(prefix..old_mid_end, mid_lines);
            self.end_states.splice(prefix..old_mid_end, mid_states);
            self.line_hashes.splice(prefix..old_mid_end, mid_hashes);
        }

        // Propagate multi-line state into the unchanged suffix only until it converges.
        let mut idx = new_mid_end;
        while idx < new_len && st != expected_suffix_in {
            expected_suffix_in = self.end_states[idx];
            let (spans, after) = lex_line(lexer, &lines[idx], st);
            st = after;
            self.highlighted.lines[idx] = spans;
            self.end_states[idx] = st;
            idx += 1;
        }

        self.version = version;
        &self.highlighted
    }
}

/// Fast non-cryptographic 64-bit line hash (word-at-a-time FxHash) for incremental
/// change detection.
#[inline]
fn hash_line(s: &str) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let bytes = s.as_bytes();
    let mut h: u64 = (bytes.len() as u64).wrapping_mul(K);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_ne_bytes(chunk.try_into().unwrap());
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= (b as u64) << (i * 8);
        }
        h = (h.rotate_left(5) ^ tail).wrapping_mul(K);
    }
    h
}

/// Highlight a whole text (≤ ~200k lines in well under 100 ms for typical code).
pub fn highlight(registry: &LanguageRegistry, language: &LanguageInfo, text: &str) -> Highlighted {
    let reg_entry = registry.find(&language.id);
    let lexer = registry.lexer_for(&language.id);
    let patterns = reg_entry.map(|e| e.patterns.as_slice()).unwrap_or(&[]);

    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut result_lines = Vec::with_capacity(raw_lines.len());

    if lexer == LexerKind::Plain && patterns.is_empty() {
        result_lines.resize_with(raw_lines.len(), Vec::new);
        return Highlighted { lines: result_lines };
    }

    if lexer != LexerKind::Plain {
        let mut state = LexState::Normal;
        for line in &raw_lines {
            let (spans, next) = lex_line(lexer, line, state);
            state = next;
            result_lines.push(spans);
        }
    } else {
        result_lines.resize_with(raw_lines.len(), Vec::new);
    }

    if !patterns.is_empty() {
        apply_pattern_overlay(text, &raw_lines, patterns, lexer != LexerKind::Plain, &mut result_lines);
    }

    Highlighted { lines: result_lines }
}

/// Highlight a few standalone lines (previews, diff rows, search context).
pub fn highlight_lines(
    registry: &LanguageRegistry,
    language: &LanguageInfo,
    lines: &[&str],
) -> Vec<StyledLine> {
    if lines.is_empty() {
        return Vec::new();
    }
    let joined = lines.join("\n");
    let hl = highlight(registry, language, &joined);
    lines
        .iter()
        .zip(hl.lines)
        .map(|(text, spans)| StyledLine { text: (*text).to_string(), spans })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// Extension regex patterns overlay
// ═══════════════════════════════════════════════════════════════════════════

fn apply_pattern_overlay(
    text: &str,
    raw_lines: &[&str],
    patterns: &[CompiledPattern],
    respect_prose: bool,
    out_lines: &mut [Vec<HighlightSpan>],
) {
    // Line byte starts for O(log N) byte -> line lookup.
    let mut line_starts = Vec::with_capacity(raw_lines.len());
    let mut off = 0usize;
    for line in raw_lines {
        line_starts.push(off);
        off += line.len() + 1;
    }

    // Collect per-line pattern spans: (line, char_start, char_end, group_idx)
    let mut per_line: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new(); raw_lines.len()];
    // One column cursor per line: a pattern's matches arrive left to right.
    let mut cols: Vec<CharCols> = raw_lines.iter().map(|l| CharCols::new(l)).collect();

    let mut push_match = |m_start: usize, m_end: usize, pat_idx: usize, per_line: &mut [Vec<(usize, usize, usize)>]| {
        if m_end <= m_start {
            return;
        }
        let first_line = line_starts.partition_point(|&s| s <= m_start).saturating_sub(1);
        let last_line = line_starts
            .partition_point(|&s| s <= m_end.saturating_sub(1))
            .saturating_sub(1)
            .min(raw_lines.len().saturating_sub(1));
        for line_idx in first_line..=last_line {
            let ls = line_starts[line_idx];
            let le = ls + raw_lines[line_idx].len();
            let b_start = m_start.max(ls) - ls;
            let b_end = m_end.min(le) - ls;
            if b_end <= b_start {
                continue;
            }
            let c_start = cols[line_idx].at(b_start);
            let c_end = cols[line_idx].at(b_end);
            if c_end > c_start {
                per_line[line_idx].push((c_start, c_end, pat_idx));
            }
        }
    };

    for (pat_idx, pat) in patterns.iter().enumerate() {
        if pat.capture_body {
            let mut pos = 0usize;
            while pos <= text.len() {
                let Some(caps) = pat.re.captures_at(text, pos) else {
                    break;
                };
                if let Some(m) = caps.get(1) {
                    push_match(m.start(), m.end(), pat_idx, &mut per_line);
                    if m.end() > pos {
                        pos = m.end();
                        continue;
                    }
                }
                if let Some(full) = caps.get(0)
                    && full.end() > pos
                {
                    pos = full.end();
                    continue;
                }
                if pos >= text.len() {
                    break;
                }
                pos = next_char_boundary(text, pos);
            }
        } else {
            for m in pat.re.find_iter(text) {
                push_match(m.start(), m.end(), pat_idx, &mut per_line);
            }
        }
    }

    for (line_idx, overlays) in per_line.into_iter().enumerate() {
        if overlays.is_empty() {
            continue;
        }
        let line_char_len = char_len(raw_lines[line_idx]);
        if line_char_len == 0 {
            continue;
        }
        // Build a per-char paint array: -1 = empty, >=0 = index into palette.
        // Start with existing lexer spans, then paint patterns (later wins), skipping prose if requested.
        let existing = std::mem::take(&mut out_lines[line_idx]);
        let mut palette: Vec<Cow<'static, str>> = Vec::new();
        let mut cell: Vec<i32> = vec![-1; line_char_len];
        let mut prose: Vec<bool> = if respect_prose { vec![false; line_char_len] } else { Vec::new() };

        for sp in existing {
            let is_prose =
                sp.group.starts_with("comment") || sp.group.starts_with("string");
            let idx = palette.len() as i32;
            palette.push(sp.group);
            for c in sp.start..sp.end.min(line_char_len) {
                cell[c] = idx;
                if respect_prose && is_prose {
                    prose[c] = true;
                }
            }
        }

        let pat_base = palette.len() as i32;
        for pat in patterns {
            palette.push(Cow::Owned(pat.group.clone()));
        }

        for (s, e, pat_idx) in overlays {
            let end = e.min(line_char_len);
            if respect_prose && prose[s..end].iter().any(|&p| p) {
                continue;
            }
            let pid = pat_base + pat_idx as i32;
            for c in &mut cell[s..end] {
                *c = pid;
            }
        }

        // Collapse runs back into sorted, non-overlapping HighlightSpans.
        let mut merged = Vec::new();
        let mut i = 0;
        while i < line_char_len {
            let id = cell[i];
            if id < 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < line_char_len && cell[i] == id {
                i += 1;
            }
            merged.push(HighlightSpan {
                start,
                end: i,
                group: palette[id as usize].clone(),
            });
        }
        out_lines[line_idx] = merged;
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Built-in language catalog (30+ languages)
// ═══════════════════════════════════════════════════════════════════════════

fn make_contrib(
    id: &str,
    label: Option<&str>,
    line_comment: Option<&str>,
    block_comment: Option<(&str, &str)>,
    extensions: &[&str],
    filenames: &[&str],
    filename_pattern: Option<&str>,
) -> LanguageContribution {
    LanguageContribution {
        id: id.into(),
        label: label.map(String::from),
        line_comment: line_comment.map(String::from),
        block_comment: block_comment.map(|(a, b)| vec![a.into(), b.into()]),
        extensions: extensions.iter().map(|s| (*s).into()).collect(),
        filenames: filenames.iter().map(|s| (*s).into()).collect(),
        filename_pattern: filename_pattern.map(String::from),
        grammar: None,
        patterns: Vec::new(),
    }
}

fn builtin_specs() -> Vec<(LanguageContribution, LexerKind)> {
    vec![
        (
            make_contrib("typescript", Some("ts"), Some("//"), Some(("/*", "*/")), &[".ts", ".mts", ".cts", ".d.ts"], &[], None),
            LexerKind::JsTs { jsx: false, ts: true },
        ),
        (
            make_contrib("typescriptreact", Some("tsx"), Some("//"), Some(("/*", "*/")), &[".tsx"], &[], None),
            LexerKind::JsTs { jsx: true, ts: true },
        ),
        (
            make_contrib("javascript", Some("js"), Some("//"), Some(("/*", "*/")), &[".js", ".mjs", ".cjs"], &[], None),
            LexerKind::JsTs { jsx: false, ts: false },
        ),
        (
            make_contrib("javascriptreact", Some("jsx"), Some("//"), Some(("/*", "*/")), &[".jsx"], &[], None),
            LexerKind::JsTs { jsx: true, ts: false },
        ),
        (
            make_contrib("rust", None, Some("//"), Some(("/*", "*/")), &[".rs"], &[], None),
            LexerKind::Rust,
        ),
        (
            make_contrib("go", None, Some("//"), Some(("/*", "*/")), &[".go"], &[], None),
            LexerKind::Go,
        ),
        (
            make_contrib("python", None, Some("#"), None, &[".py", ".pyi", ".pyw"], &["SConstruct", "SConscript"], None),
            LexerKind::Python,
        ),
        (
            make_contrib("json", None, None, None, &[".json"], &[".babelrc", ".eslintrc", ".prettierrc"], None),
            LexerKind::Json { comments: false },
        ),
        (
            make_contrib("jsonc", None, Some("//"), Some(("/*", "*/")), &[".jsonc", ".json5"], &["bun.lock", "tsconfig.json", "jsconfig.json"], None),
            LexerKind::Json { comments: true },
        ),
        (
            make_contrib("yaml", None, Some("#"), None, &[".yaml", ".yml"], &[], None),
            LexerKind::Yaml,
        ),
        (
            make_contrib("toml", None, Some("#"), None, &[".toml"], &["Cargo.lock"], None),
            LexerKind::Toml,
        ),
        (
            make_contrib("markdown", Some("md"), None, Some(("<!--", "-->")), &[".md", ".markdown", ".mdown", ".mkd", ".mdx"], &[], None),
            LexerKind::Markdown,
        ),
        (
            make_contrib("html", None, None, Some(("<!--", "-->")), &[".html", ".htm", ".xhtml", ".xml", ".svg", ".plist"], &[], None),
            LexerKind::Html,
        ),
        (
            make_contrib("vue", None, None, Some(("<!--", "-->")), &[".vue"], &[], None),
            LexerKind::Html,
        ),
        (
            make_contrib("svelte", None, None, Some(("<!--", "-->")), &[".svelte"], &[], None),
            LexerKind::Html,
        ),
        (
            make_contrib("css", None, None, Some(("/*", "*/")), &[".css"], &[], None),
            LexerKind::Css { line_comments: false },
        ),
        (
            make_contrib("scss", None, Some("//"), Some(("/*", "*/")), &[".scss", ".sass", ".less"], &[], None),
            LexerKind::Css { line_comments: true },
        ),
        (
            make_contrib(
                "bash",
                None,
                Some("#"),
                None,
                &[".sh", ".bash", ".zsh", ".fish", ".ksh"],
                &[".bashrc", ".bash_profile", ".zshrc", ".zprofile", ".profile"],
                None,
            ),
            LexerKind::Bash,
        ),
        (
            make_contrib("c", None, Some("//"), Some(("/*", "*/")), &[".c", ".h"], &[], None),
            LexerKind::CStyle(CLang::C),
        ),
        (
            make_contrib("cpp", None, Some("//"), Some(("/*", "*/")), &[".cpp", ".cc", ".cxx", ".hpp", ".hh", ".hxx", ".ipp"], &[], None),
            LexerKind::CStyle(CLang::Cpp),
        ),
        (
            make_contrib("csharp", None, Some("//"), Some(("/*", "*/")), &[".cs"], &[], None),
            LexerKind::CStyle(CLang::CSharp),
        ),
        (
            make_contrib("java", None, Some("//"), Some(("/*", "*/")), &[".java"], &[], None),
            LexerKind::CStyle(CLang::Java),
        ),
        (
            make_contrib("kotlin", None, Some("//"), Some(("/*", "*/")), &[".kt", ".kts"], &[], None),
            LexerKind::CStyle(CLang::Kotlin),
        ),
        (
            make_contrib("swift", None, Some("//"), Some(("/*", "*/")), &[".swift"], &[], None),
            LexerKind::CStyle(CLang::Swift),
        ),
        (
            make_contrib("zig", None, Some("//"), None, &[".zig", ".zon"], &[], None),
            LexerKind::CStyle(CLang::Zig),
        ),
        (
            make_contrib("dart", None, Some("//"), Some(("/*", "*/")), &[".dart"], &[], None),
            LexerKind::CStyle(CLang::Dart),
        ),
        (
            make_contrib("scala", None, Some("//"), Some(("/*", "*/")), &[".scala", ".sc"], &[], None),
            LexerKind::CStyle(CLang::Scala),
        ),
        (
            make_contrib("solidity", None, Some("//"), Some(("/*", "*/")), &[".sol"], &[], None),
            LexerKind::CStyle(CLang::Solidity),
        ),
        (
            make_contrib("php", None, Some("//"), Some(("/*", "*/")), &[".php", ".phtml"], &[], None),
            LexerKind::CStyle(CLang::Php),
        ),
        (
            make_contrib("ruby", None, Some("#"), None, &[".rb", ".rake", ".gemspec"], &["Gemfile", "Rakefile", "Vagrantfile"], None),
            LexerKind::Ruby,
        ),
        (
            make_contrib("sql", None, Some("--"), Some(("/*", "*/")), &[".sql", ".ddl", ".dml"], &[], None),
            LexerKind::Sql,
        ),
        (
            make_contrib("diff", None, None, None, &[".diff", ".patch", ".rej"], &[], None),
            LexerKind::Diff,
        ),
        (
            make_contrib("dotenv", Some("env"), Some("#"), None, &[".env"], &[], Some(r"^\.env(?:\.[\w.-]+)?$|\.env$")),
            LexerKind::Dotenv,
        ),
        (
            make_contrib("ini", None, Some("#"), None, &[".ini", ".cfg", ".conf", ".properties"], &[".gitconfig", ".editorconfig", ".npmrc"], None),
            LexerKind::Ini,
        ),
        (
            make_contrib("lua", None, Some("--"), Some(("--[[", "]]")), &[".lua"], &[], None),
            LexerKind::Lua,
        ),
        (
            make_contrib("dockerfile", None, Some("#"), None, &[".dockerfile"], &["Dockerfile", "Containerfile"], Some(r"^(?:Dockerfile|Containerfile)(?:\..+)?$")),
            LexerKind::Dockerfile,
        ),
        (
            make_contrib("makefile", None, Some("#"), None, &[".mk", ".mak"], &["Makefile", "GNUmakefile", "makefile", "Justfile", "justfile"], None),
            LexerKind::Makefile,
        ),
        (
            make_contrib("terraform", Some("tf"), Some("#"), Some(("/*", "*/")), &[".tf", ".tfvars", ".hcl"], &[], None),
            LexerKind::Hcl,
        ),
        (
            make_contrib("elixir", None, Some("#"), None, &[".ex", ".exs"], &[], None),
            LexerKind::Elixir,
        ),
        (
            make_contrib("r", None, Some("#"), None, &[".r", ".rprofile"], &[], None),
            LexerKind::R,
        ),
    ]
}

fn lexer_for_id(id: &str) -> Option<LexerKind> {
    let lower = id.to_ascii_lowercase();
    let canonical = resolve_alias(&lower).unwrap_or(lower.as_str());
    Some(match canonical {
        "typescript" => LexerKind::JsTs { jsx: false, ts: true },
        "typescriptreact" => LexerKind::JsTs { jsx: true, ts: true },
        "javascript" => LexerKind::JsTs { jsx: false, ts: false },
        "javascriptreact" => LexerKind::JsTs { jsx: true, ts: false },
        "rust" => LexerKind::Rust,
        "go" => LexerKind::Go,
        "python" => LexerKind::Python,
        "json" => LexerKind::Json { comments: false },
        "jsonc" => LexerKind::Json { comments: true },
        "yaml" => LexerKind::Yaml,
        "toml" => LexerKind::Toml,
        "markdown" => LexerKind::Markdown,
        "html" | "xml" | "vue" | "svelte" => LexerKind::Html,
        "css" => LexerKind::Css { line_comments: false },
        "scss" | "sass" | "less" => LexerKind::Css { line_comments: true },
        "bash" => LexerKind::Bash,
        "c" => LexerKind::CStyle(CLang::C),
        "cpp" => LexerKind::CStyle(CLang::Cpp),
        "csharp" => LexerKind::CStyle(CLang::CSharp),
        "java" => LexerKind::CStyle(CLang::Java),
        "kotlin" => LexerKind::CStyle(CLang::Kotlin),
        "swift" => LexerKind::CStyle(CLang::Swift),
        "zig" => LexerKind::CStyle(CLang::Zig),
        "dart" => LexerKind::CStyle(CLang::Dart),
        "scala" => LexerKind::CStyle(CLang::Scala),
        "solidity" => LexerKind::CStyle(CLang::Solidity),
        "php" => LexerKind::CStyle(CLang::Php),
        "ruby" => LexerKind::Ruby,
        "sql" => LexerKind::Sql,
        "diff" => LexerKind::Diff,
        "dotenv" => LexerKind::Dotenv,
        "ini" => LexerKind::Ini,
        "lua" => LexerKind::Lua,
        "dockerfile" => LexerKind::Dockerfile,
        "makefile" => LexerKind::Makefile,
        "terraform" | "hcl" => LexerKind::Hcl,
        "elixir" => LexerKind::Elixir,
        "r" => LexerKind::R,
        "plain" => LexerKind::Plain,
        _ => return None,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// Lexer types & line scanner helpers
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CLang {
    C,
    Cpp,
    CSharp,
    Java,
    Kotlin,
    Swift,
    Zig,
    Dart,
    Scala,
    Solidity,
    Php,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexerKind {
    JsTs { jsx: bool, ts: bool },
    Rust,
    Go,
    Python,
    Json { comments: bool },
    Yaml,
    Toml,
    Markdown,
    Html,
    Css { line_comments: bool },
    Bash,
    CStyle(CLang),
    Ruby,
    Sql,
    Diff,
    Dotenv,
    Ini,
    Lua,
    Dockerfile,
    Makefile,
    Hcl,
    Elixir,
    R,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LexState {
    #[default]
    Normal,
    BlockComment { nested: u8 },
    HtmlComment,
    HtmlScript,
    HtmlStyle,
    TemplateString,
    RawString { hashes: u8 },
    GoRawString,
    TripleString { quote: u8 },
    LuaBlockComment,
    LuaLongString,
    RubyBlockComment,
    MdCodeFence { inner: Option<LexerKind>, fence_char: u8, fence_len: u8, inner_state: InnerFenceState },
}

/// Flattened inner state for markdown fenced code blocks (keeps `LexState` `Copy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InnerFenceState {
    #[default]
    Normal,
    BlockComment { nested: u8 },
    TemplateString,
    TripleString { quote: u8 },
}

impl InnerFenceState {
    fn to_lex(self) -> LexState {
        match self {
            InnerFenceState::Normal => LexState::Normal,
            InnerFenceState::BlockComment { nested } => LexState::BlockComment { nested },
            InnerFenceState::TemplateString => LexState::TemplateString,
            InnerFenceState::TripleString { quote } => LexState::TripleString { quote },
        }
    }

    fn from_lex(st: LexState) -> Self {
        match st {
            LexState::BlockComment { nested } => InnerFenceState::BlockComment { nested },
            LexState::TemplateString => InnerFenceState::TemplateString,
            LexState::TripleString { quote } => InnerFenceState::TripleString { quote },
            _ => InnerFenceState::Normal,
        }
    }
}

/// Fast byte-indexed scanner that converts byte offsets to char indices only when needed.
struct LineBuf<'a> {
    s: &'a str,
    b: &'a [u8],
    cols: CharCols<'a>,
    spans: Vec<HighlightSpan>,
}

impl<'a> LineBuf<'a> {
    fn new(s: &'a str) -> Self {
        LineBuf { s, b: s.as_bytes(), cols: CharCols::new(s), spans: Vec::new() }
    }

    fn push(&mut self, b_start: usize, b_end: usize, group: &'static str) {
        if b_end <= b_start {
            return;
        }
        let start = self.cols.at(b_start);
        let end = self.cols.at(b_end);
        if end <= start {
            return;
        }
        // Coalesce adjacent spans of the same group.
        if let Some(last) = self.spans.last_mut()
            && last.end == start
            && last.group == group
        {
            last.end = end;
            return;
        }
        self.spans.push(HighlightSpan { start, end, group: Cow::Borrowed(group) });
    }

    fn slice(&self, start: usize, end: usize) -> &'a str {
        &self.s[start..end]
    }
}

/// Byte offset → char column within one line. Lexers convert offsets left to right, so each
/// conversion counts only the chars between the previous offset and this one: a whole line
/// costs O(len). Counting from the line start every time made a long non-ASCII line
/// quadratic (a 12 MB one-line JSON froze the editor for minutes).
struct CharCols<'a> {
    s: &'a str,
    ascii: bool,
    byte: usize,
    col: usize,
}

impl<'a> CharCols<'a> {
    fn new(s: &'a str) -> Self {
        CharCols { s, ascii: s.is_ascii(), byte: 0, col: 0 }
    }

    /// Char column of `byte`, clamped to the line and rounded down to a char boundary.
    fn at(&mut self, byte: usize) -> usize {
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

fn char_len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().count() }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_ident(b: &[u8], i: usize, allow_dollar: bool) -> usize {
    let mut j = i;
    while j < b.len() && (is_ident_cont(b[j]) || (allow_dollar && b[j] == b'$')) {
        j += 1;
    }
    j
}

fn scan_number(b: &[u8], i: usize) -> usize {
    let n = b.len();
    let mut j = i;
    if j + 1 < n && b[j] == b'0' && matches!(b[j + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O') {
        j += 2;
        while j < n && (b[j].is_ascii_hexdigit() || b[j] == b'_') {
            j += 1;
        }
    } else {
        while j < n && (b[j].is_ascii_digit() || b[j] == b'_') {
            j += 1;
        }
        if j + 1 < n && b[j] == b'.' && b[j + 1].is_ascii_digit() {
            j += 1;
            while j < n && (b[j].is_ascii_digit() || b[j] == b'_') {
                j += 1;
            }
        }
        if j < n && matches!(b[j], b'e' | b'E') {
            let mut k = j + 1;
            if k < n && matches!(b[k], b'+' | b'-') {
                k += 1;
            }
            if k < n && b[k].is_ascii_digit() {
                j = k;
                while j < n && (b[j].is_ascii_digit() || b[j] == b'_') {
                    j += 1;
                }
            }
        }
    }
    // Optional numeric suffix (e.g. `u32`, `f64`, `n`, `UL`, `i64`).
    while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    j
}

fn scan_quoted_string(buf: &mut LineBuf<'_>, start: usize, quote: u8, escape: bool) -> usize {
    let b = buf.b;
    let n = b.len();
    let mut i = start + 1;
    let mut seg = start;
    while i < n {
        if escape && b[i] == b'\\' && i + 1 < n {
            buf.push(seg, i, "string");
            let esc_end = if b[i + 1] == b'x' && i + 4 <= n {
                i + 4
            } else if b[i + 1] == b'u' && i + 2 < n && b[i + 2] == b'{' {
                let mut k = i + 3;
                while k < n && b[k] != b'}' && k - i < 12 {
                    k += 1;
                }
                (k + 1).min(n)
            } else if b[i + 1] == b'u' && i + 6 <= n {
                i + 6
            } else {
                next_char_boundary(buf.s, i + 1)
            };
            buf.push(i, esc_end, "escape");
            i = esc_end;
            seg = i;
            continue;
        }
        if b[i] == quote {
            i += 1;
            buf.push(seg, i, "string");
            return i;
        }
        i += 1;
    }
    buf.push(seg, n, "string");
    n
}

fn next_char_boundary(s: &str, mut idx: usize) -> usize {
    let n = s.len();
    if idx >= n {
        return n;
    }
    idx += 1;
    while idx < n && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn scan_block_comment_rest(b: &[u8], mut i: usize, nested_support: bool, mut depth: u8) -> (usize, Option<u8>) {
    let n = b.len();
    while i + 1 < n {
        if nested_support && b[i] == b'/' && b[i + 1] == b'*' {
            depth = depth.saturating_add(1);
            i += 2;
        } else if b[i] == b'*' && b[i + 1] == b'/' {
            i += 2;
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (i, None);
            }
        } else {
            i += 1;
        }
    }
    (n, Some(depth))
}

fn next_non_ws(b: &[u8], mut i: usize) -> Option<u8> {
    while i < b.len() {
        if !matches!(b[i], b' ' | b'\t') {
            return Some(b[i]);
        }
        i += 1;
    }
    None
}

fn is_pascal_case(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes.iter().any(|c| c.is_ascii_lowercase())
}

fn is_screaming_const(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && bytes.iter().any(|c| c.is_ascii_uppercase())
}

fn is_c_punct(c: u8) -> bool {
    matches!(c, b'(' | b')' | b'{' | b'}' | b'[' | b']' | b';' | b',' | b'.')
}

fn is_c_op(c: u8) -> bool {
    matches!(c, b'+' | b'-' | b'*' | b'/' | b'%' | b'=' | b'!' | b'<' | b'>' | b'&' | b'|' | b'^' | b'~' | b'?' | b':')
}

// ═══════════════════════════════════════════════════════════════════════════
// Dispatcher
// ═══════════════════════════════════════════════════════════════════════════

fn lex_line(lexer: LexerKind, line: &str, state: LexState) -> (Vec<HighlightSpan>, LexState) {
    match lexer {
        LexerKind::Plain => (Vec::new(), LexState::Normal),
        LexerKind::JsTs { jsx, ts } => lex_js_ts(line, state, jsx, ts),
        LexerKind::Rust => lex_rust(line, state),
        LexerKind::Go => lex_go(line, state),
        LexerKind::Python => lex_python(line, state),
        LexerKind::Json { comments } => lex_json(line, state, comments),
        LexerKind::Yaml => (lex_yaml(line), LexState::Normal),
        LexerKind::Toml => lex_toml(line, state),
        LexerKind::Markdown => lex_markdown(line, state),
        LexerKind::Html => lex_html(line, state),
        LexerKind::Css { line_comments } => lex_css(line, state, line_comments),
        LexerKind::Bash => (lex_bash(line), LexState::Normal),
        LexerKind::CStyle(lang) => lex_c_style(line, state, lang),
        LexerKind::Ruby => lex_ruby(line, state),
        LexerKind::Sql => lex_sql(line, state),
        LexerKind::Diff => (lex_diff(line), LexState::Normal),
        LexerKind::Dotenv => (lex_dotenv(line), LexState::Normal),
        LexerKind::Ini => (lex_ini(line), LexState::Normal),
        LexerKind::Lua => lex_lua(line, state),
        LexerKind::Dockerfile => (lex_dockerfile(line), LexState::Normal),
        LexerKind::Makefile => (lex_makefile(line), LexState::Normal),
        LexerKind::Hcl => lex_hcl(line, state),
        LexerKind::Elixir => lex_elixir(line, state),
        LexerKind::R => (lex_r(line), LexState::Normal),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// JS / TS / JSX / TSX
// ═══════════════════════════════════════════════════════════════════════════

fn lex_js_ts(line: &str, mut state: LexState, jsx: bool, ts: bool) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;
    let mut after_dot = false;

    if let LexState::BlockComment { nested } = state {
        let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
        buf.push(0, end, "comment");
        i = end;
        state = match rem {
            Some(d) => LexState::BlockComment { nested: d },
            None => LexState::Normal,
        };
    } else if state == LexState::TemplateString {
        let (end, closed) = scan_js_template_from(&mut buf, 0, 0);
        i = end;
        if closed {
            state = LexState::Normal;
        }
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments
        if c == b'/' && i + 1 < n {
            if b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' {
                let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        // Strings
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            after_dot = false;
            continue;
        }
        // Template string
        if c == b'`' {
            let (end, closed) = scan_js_template_from(&mut buf, i, i + 1);
            i = end;
            if !closed {
                state = LexState::TemplateString;
            }
            after_dot = false;
            continue;
        }
        // JSX tags: `<Tag attr="v" disabled>` or `</Tag>`
        if jsx && c == b'<' && i + 1 < n {
            let is_close = b[i + 1] == b'/';
            let tag_start = if is_close { i + 2 } else { i + 1 };
            if tag_start < n && (b[tag_start].is_ascii_alphabetic() || b[tag_start] == b'>') {
                buf.push(i, tag_start, "punctuation");
                let mut j = tag_start;
                while j < n && (is_ident_cont(b[j]) || b[j] == b'-' || b[j] == b'.') {
                    j += 1;
                }
                if j > tag_start {
                    let tag = buf.slice(tag_start, j);
                    let group = if tag.as_bytes()[0].is_ascii_uppercase() { "constructor" } else { "tag" };
                    buf.push(tag_start, j, group);
                }
                i = j;
                // Scan JSX attributes inside opening tags until `>` or `/>`
                if !is_close && j > tag_start {
                    while i < n {
                        if b[i].is_ascii_whitespace() {
                            i += 1;
                            continue;
                        }
                        if b[i] == b'>' {
                            buf.push(i, i + 1, "punctuation");
                            i += 1;
                            break;
                        }
                        if b[i] == b'/' && i + 1 < n && b[i + 1] == b'>' {
                            buf.push(i, i + 2, "punctuation");
                            i += 2;
                            break;
                        }
                        if b[i] == b'"' || b[i] == b'\'' {
                            i = scan_quoted_string(&mut buf, i, b[i], true);
                            continue;
                        }
                        if b[i] == b'=' {
                            buf.push(i, i + 1, "operator");
                            i += 1;
                            continue;
                        }
                        if b[i] == b'{' {
                            // Leave JSX expression `{...}` for normal JS/TS lexing by breaking out if nested or lexing inline.
                            let mut depth = 1usize;
                            buf.push(i, i + 1, "punctuation");
                            let expr_start = i + 1;
                            i += 1;
                            while i < n && depth > 0 {
                                if b[i] == b'{' {
                                    depth += 1;
                                } else if b[i] == b'}' {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                }
                                i += 1;
                            }
                            if i > expr_start {
                                let (sub, _) = lex_js_ts(buf.slice(expr_start, i), LexState::Normal, jsx, ts);
                                let off = buf.cols.at(expr_start);
                                for mut sp in sub {
                                    sp.start += off;
                                    sp.end += off;
                                    buf.spans.push(sp);
                                }
                            }
                            if i < n && b[i] == b'}' {
                                buf.push(i, i + 1, "punctuation");
                                i += 1;
                            }
                            continue;
                        }
                        if is_ident_start(b[i]) {
                            let a_start = i;
                            while i < n && (is_ident_cont(b[i]) || b[i] == b'-' || b[i] == b':') {
                                i += 1;
                            }
                            buf.push(a_start, i, "attribute");
                            continue;
                        }
                        break;
                    }
                }
                after_dot = false;
                continue;
            }
        }
        // Decorator `@foo`
        if c == b'@' && i + 1 < n && is_ident_start(b[i + 1]) {
            let end = scan_ident(b, i + 1, false);
            buf.push(i, end, "attribute");
            i = end;
            after_dot = false;
            continue;
        }
        // Numbers
        if c.is_ascii_digit() || (c == b'.' && i + 1 < n && b[i + 1].is_ascii_digit()) {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        // Identifiers & keywords
        if is_ident_start(c) || c == b'$' {
            let end = scan_ident(b, i, true);
            let word = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if is_js_keyword(word, ts) {
                "keyword"
            } else if matches!(word, "true" | "false") {
                "boolean"
            } else if matches!(word, "null" | "undefined" | "NaN" | "Infinity") {
                "constant"
            } else if matches!(word, "this" | "super" | "arguments") {
                "variable.builtin"
            } else if ts && is_ts_builtin_type(word) {
                "type"
            } else if next_ch == Some(b'(') {
                if is_pascal_case(word) { "constructor" } else { "function" }
            } else if is_pascal_case(word) {
                "type"
            } else if is_screaming_const(word) {
                "constant"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            let start = i;
            while i < n && is_c_op(b[i]) && !(b[i] == b'/' && i + 1 < n && matches!(b[i + 1], b'/' | b'*')) {
                i += 1;
            }
            buf.push(start, i, "operator");
            after_dot = false;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

fn scan_js_template_from(buf: &mut LineBuf<'_>, seg_start: usize, scan_start: usize) -> (usize, bool) {
    let b = buf.b;
    let n = b.len();
    let mut i = scan_start;
    let mut seg = seg_start;
    while i < n {
        if b[i] == b'\\' && i + 1 < n {
            buf.push(seg, i, "string");
            let e = next_char_boundary(buf.s, i + 1);
            buf.push(i, e, "escape");
            i = e;
            seg = i;
            continue;
        }
        if b[i] == b'$' && i + 1 < n && b[i + 1] == b'{' {
            buf.push(seg, i, "string");
            buf.push(i, i + 2, "punctuation.special");
            i += 2;
            let mut depth = 1usize;
            let expr_start = i;
            while i < n && depth > 0 {
                if b[i] == b'{' {
                    depth += 1;
                } else if b[i] == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                i += 1;
            }
            if i > expr_start {
                buf.push(expr_start, i, "embedded");
            }
            if i < n && b[i] == b'}' {
                buf.push(i, i + 1, "punctuation.special");
                i += 1;
            }
            seg = i;
            continue;
        }
        if b[i] == b'`' {
            i += 1;
            buf.push(seg, i, "string");
            return (i, true);
        }
        i += 1;
    }
    buf.push(seg, n, "string");
    (n, false)
}

fn is_js_keyword(w: &str, ts: bool) -> bool {
    matches!(
        w,
        "async" | "await" | "break" | "case" | "catch" | "class" | "const" | "continue"
            | "debugger" | "default" | "delete" | "do" | "else" | "export" | "extends"
            | "finally" | "for" | "from" | "function" | "get" | "if" | "import" | "in"
            | "instanceof" | "let" | "new" | "of" | "return" | "set" | "static" | "switch"
            | "throw" | "try" | "typeof" | "var" | "void" | "while" | "with" | "yield"
    ) || (ts
        && matches!(
            w,
            "abstract" | "as" | "asserts" | "declare" | "enum" | "implements" | "infer"
                | "interface" | "is" | "keyof" | "module" | "namespace" | "override"
                | "private" | "protected" | "public" | "readonly" | "satisfies" | "type"
        ))
}

fn is_ts_builtin_type(w: &str) -> bool {
    matches!(
        w,
        "any" | "bigint" | "boolean" | "never" | "number" | "object" | "string" | "symbol"
            | "unknown" | "Array" | "Record" | "Partial" | "Required" | "Readonly" | "Pick"
            | "Omit" | "Promise" | "Map" | "Set" | "Error" | "RegExp" | "Date"
    )
}

// ═══════════════════════════════════════════════════════════════════════════
// Rust
// ═══════════════════════════════════════════════════════════════════════════

fn lex_rust(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    match state {
        LexState::BlockComment { nested } => {
            let (end, rem) = scan_block_comment_rest(b, 0, true, nested.max(1));
            buf.push(0, end, "comment");
            i = end;
            state = match rem {
                Some(d) => LexState::BlockComment { nested: d },
                None => LexState::Normal,
            };
        }
        LexState::RawString { hashes } => {
            let (end, closed) = scan_rust_raw_end(b, 0, hashes);
            buf.push(0, end, "string");
            i = end;
            if closed {
                state = LexState::Normal;
            }
        }
        _ => {}
    }

    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < n {
            if b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' {
                let (end, rem) = scan_block_comment_rest(b, i + 2, true, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        // Attributes `#[...]` / `#![...]`
        if c == b'#' && (i + 1 < n && (b[i + 1] == b'[' || (b[i + 1] == b'!' && i + 2 < n && b[i + 2] == b'['))) {
            let mut j = i + 1;
            let mut depth = 0usize;
            while j < n {
                if b[j] == b'[' {
                    depth += 1;
                } else if b[j] == b']' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        j += 1;
                        break;
                    }
                }
                j += 1;
            }
            buf.push(i, j, "attribute");
            i = j;
            after_dot = false;
            continue;
        }
        // Raw strings `r"..."`, `r#"..."#`, `br#"..."#`
        if (c == b'r' || (c == b'b' && i + 1 < n && b[i + 1] == b'r')) && try_rust_raw_prefix(b, i).is_some() {
            let (hashes, body_start) = try_rust_raw_prefix(b, i).unwrap();
            let (end, closed) = scan_rust_raw_end(b, body_start, hashes);
            buf.push(i, end, "string");
            i = end;
            if !closed {
                state = LexState::RawString { hashes };
            }
            after_dot = false;
            continue;
        }
        // Byte string `b"..."` or normal string `"..."`
        if c == b'"' || (c == b'b' && i + 1 < n && b[i + 1] == b'"') {
            let q = if c == b'b' { i + 1 } else { i };
            if c == b'b' {
                buf.push(i, q, "string");
            }
            i = scan_quoted_string(&mut buf, q, b'"', true);
            after_dot = false;
            continue;
        }
        // Char literal `'a'`, `'\n'` vs lifetime `'a` / `'static`
        if c == b'\'' {
            if i + 2 < n && b[i + 1] == b'\\' {
                if let Some(close) = b[i + 2..].iter().position(|&ch| ch == b'\'') {
                    let end = i + 2 + close + 1;
                    buf.push(i, end, "string");
                    i = end;
                    after_dot = false;
                    continue;
                }
            } else if i + 2 < n && b[i + 2] == b'\'' {
                buf.push(i, i + 3, "string");
                i += 3;
                after_dot = false;
                continue;
            } else if i + 1 < n && is_ident_start(b[i + 1]) {
                let end = scan_ident(b, i + 1, false);
                buf.push(i, end, "label");
                i = end;
                after_dot = false;
                continue;
            }
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        // Numbers
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        // Identifiers
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let word = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            if end < n && b[end] == b'!' && (end + 1 >= n || b[end + 1] != b'=') {
                // Macro invocation `println!`
                buf.push(i, end + 1, "function");
                i = end + 1;
                after_dot = false;
                continue;
            }
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if is_rust_keyword(word) {
                "keyword"
            } else if matches!(word, "true" | "false") {
                "boolean"
            } else if matches!(word, "self" | "Self") {
                "variable.builtin"
            } else if is_rust_primitive_type(word) {
                "type"
            } else if end + 1 < n && b[end] == b':' && b[end + 1] == b':' {
                if is_pascal_case(word) { "type" } else { "namespace" }
            } else if next_ch == Some(b'(') {
                if is_pascal_case(word) { "constructor" } else { "function" }
            } else if is_pascal_case(word) {
                "type"
            } else if is_screaming_const(word) {
                "constant"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            let start = i;
            while i < n && is_c_op(b[i]) && !(b[i] == b'/' && i + 1 < n && matches!(b[i + 1], b'/' | b'*')) {
                i += 1;
            }
            buf.push(start, i, "operator");
            after_dot = false;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

fn try_rust_raw_prefix(b: &[u8], i: usize) -> Option<(u8, usize)> {
    let mut j = i;
    if j < b.len() && b[j] == b'b' {
        j += 1;
    }
    if j >= b.len() || b[j] != b'r' {
        return None;
    }
    j += 1;
    let mut hashes = 0u8;
    while j < b.len() && b[j] == b'#' {
        hashes = hashes.saturating_add(1);
        j += 1;
    }
    if j < b.len() && b[j] == b'"' {
        Some((hashes, j + 1))
    } else {
        None
    }
}

fn scan_rust_raw_end(b: &[u8], mut i: usize, hashes: u8) -> (usize, bool) {
    let n = b.len();
    while i < n {
        if b[i] == b'"' {
            let mut k = i + 1;
            let mut count = 0u8;
            while count < hashes && k < n && b[k] == b'#' {
                count += 1;
                k += 1;
            }
            if count == hashes {
                return (k, true);
            }
        }
        i += 1;
    }
    (n, false)
}

fn is_rust_keyword(w: &str) -> bool {
    matches!(
        w,
        "as" | "async" | "await" | "break" | "const" | "continue" | "crate" | "dyn" | "else"
            | "enum" | "extern" | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop"
            | "match" | "mod" | "move" | "mut" | "pub" | "ref" | "return" | "static"
            | "struct" | "super" | "trait" | "type" | "unsafe" | "use" | "where" | "while"
    )
}

fn is_rust_primitive_type(w: &str) -> bool {
    matches!(
        w,
        "bool" | "char" | "str" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8"
            | "u16" | "u32" | "u64" | "u128" | "usize" | "f32" | "f64" | "Option" | "Result"
            | "Vec" | "String" | "Box" | "Arc" | "Rc" | "Some" | "None" | "Ok" | "Err"
    )
}

// ═══════════════════════════════════════════════════════════════════════════
// Go
// ═══════════════════════════════════════════════════════════════════════════

fn lex_go(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    match state {
        LexState::BlockComment { nested } => {
            let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
            buf.push(0, end, "comment");
            i = end;
            state = match rem {
                Some(d) => LexState::BlockComment { nested: d },
                None => LexState::Normal,
            };
        }
        LexState::GoRawString => {
            if let Some(pos) = b.iter().position(|&c| c == b'`') {
                buf.push(0, pos + 1, "string");
                i = pos + 1;
                state = LexState::Normal;
            } else {
                buf.push(0, n, "string");
                return (buf.spans, LexState::GoRawString);
            }
        }
        _ => {}
    }

    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < n {
            if b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' {
                let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            after_dot = false;
            continue;
        }
        if c == b'`' {
            if let Some(rel) = b[i + 1..].iter().position(|&ch| ch == b'`') {
                buf.push(i, i + 1 + rel + 1, "string");
                i += rel + 2;
            } else {
                buf.push(i, n, "string");
                state = LexState::GoRawString;
                break;
            }
            after_dot = false;
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let word = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if matches!(
                word,
                "break" | "case" | "chan" | "const" | "continue" | "default" | "defer" | "else"
                    | "fallthrough" | "for" | "func" | "go" | "goto" | "if" | "import"
                    | "interface" | "map" | "package" | "range" | "return" | "select" | "struct"
                    | "switch" | "type" | "var"
            ) {
                "keyword"
            } else if matches!(word, "true" | "false") {
                "boolean"
            } else if matches!(word, "nil" | "iota") {
                "constant"
            } else if matches!(
                word,
                "any" | "bool" | "byte" | "comparable" | "complex64" | "complex128" | "error"
                    | "float32" | "float64" | "int" | "int8" | "int16" | "int32" | "int64"
                    | "rune" | "string" | "uint" | "uint8" | "uint16" | "uint32" | "uint64"
                    | "uintptr"
            ) {
                "type"
            } else if next_ch == Some(b'(') {
                "function"
            } else if is_pascal_case(word) {
                "type"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            let start = i;
            while i < n && is_c_op(b[i]) && !(b[i] == b'/' && i + 1 < n && matches!(b[i + 1], b'/' | b'*')) {
                i += 1;
            }
            buf.push(start, i, "operator");
            after_dot = false;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// Python
// ═══════════════════════════════════════════════════════════════════════════

fn lex_python(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::TripleString { quote } = state {
        let (end, closed) = scan_triple_string_rest(b, 0, quote);
        buf.push(0, end, "string");
        i = end;
        if closed {
            state = LexState::Normal;
        }
    }

    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        // Decorator `@foo.bar`
        if c == b'@' && i + 1 < n && is_ident_start(b[i + 1]) {
            let mut j = i + 1;
            while j < n && (is_ident_cont(b[j]) || b[j] == b'.') {
                j += 1;
            }
            buf.push(i, j, "attribute");
            i = j;
            after_dot = false;
            continue;
        }
        // Prefixed strings (`f"..."`, `r'...'`, `rb"""..."""`)
        let prefix_len = py_string_prefix(b, i);
        if prefix_len > 0 || c == b'"' || c == b'\'' {
            let q_pos = i + prefix_len;
            let q = b[q_pos];
            if q_pos + 2 < n && b[q_pos + 1] == q && b[q_pos + 2] == q {
                let (end, closed) = scan_triple_string_rest(b, q_pos + 3, q);
                buf.push(i, end, "string");
                i = end;
                if !closed {
                    state = LexState::TripleString { quote: q };
                }
            } else {
                if prefix_len > 0 {
                    buf.push(i, q_pos, "string");
                }
                let raw = buf.slice(i, q_pos).bytes().any(|ch| matches!(ch, b'r' | b'R'));
                i = scan_quoted_string(&mut buf, q_pos, q, !raw);
            }
            after_dot = false;
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let word = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if matches!(
                word,
                "and" | "as" | "assert" | "async" | "await" | "break" | "case" | "class"
                    | "continue" | "def" | "del" | "elif" | "else" | "except" | "finally"
                    | "for" | "from" | "global" | "if" | "import" | "in" | "is" | "lambda"
                    | "match" | "nonlocal" | "not" | "or" | "pass" | "raise" | "return"
                    | "try" | "while" | "with" | "yield"
            ) {
                "keyword"
            } else if matches!(word, "True" | "False") {
                "boolean"
            } else if matches!(word, "None" | "Ellipsis" | "NotImplemented") {
                "constant"
            } else if matches!(word, "self" | "cls") {
                "variable.builtin"
            } else if matches!(
                word,
                "int" | "float" | "str" | "bool" | "bytes" | "list" | "dict" | "set" | "tuple"
                    | "object" | "type" | "Any" | "Optional" | "Union" | "List" | "Dict"
            ) {
                "type"
            } else if next_ch == Some(b'(') {
                if is_pascal_case(word) { "constructor" } else { "function" }
            } else if is_pascal_case(word) {
                "type"
            } else if is_screaming_const(word) {
                "constant"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            let start = i;
            while i < n && is_c_op(b[i]) {
                i += 1;
            }
            buf.push(start, i, "operator");
            after_dot = false;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

fn py_string_prefix(b: &[u8], i: usize) -> usize {
    let n = b.len();
    let is_p = |c: u8| matches!(c, b'f' | b'F' | b'r' | b'R' | b'b' | b'B' | b'u' | b'U');
    if i + 2 < n && is_p(b[i]) && is_p(b[i + 1]) && matches!(b[i + 2], b'"' | b'\'') {
        2
    } else if i + 1 < n && is_p(b[i]) && matches!(b[i + 1], b'"' | b'\'') {
        1
    } else {
        0
    }
}

fn scan_triple_string_rest(b: &[u8], mut i: usize, quote: u8) -> (usize, bool) {
    let n = b.len();
    while i < n {
        if b[i] == b'\\' && i + 1 < n {
            i += 2;
            continue;
        }
        if i + 2 < n && b[i] == quote && b[i + 1] == quote && b[i + 2] == quote {
            return (i + 3, true);
        }
        i += 1;
    }
    (n, false)
}

// ═══════════════════════════════════════════════════════════════════════════
// JSON / JSONC
// ═══════════════════════════════════════════════════════════════════════════

fn lex_json(line: &str, mut state: LexState, comments: bool) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if comments && let LexState::BlockComment { nested } = state {
        let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
        buf.push(0, end, "comment");
        i = end;
        state = match rem {
            Some(d) => LexState::BlockComment { nested: d },
            None => LexState::Normal,
        };
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if comments && c == b'/' && i + 1 < n {
            if b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' {
                let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        if c == b'"' {
            // Look ahead past string to see if `:` follows → property key!
            let mut j = i + 1;
            while j < n {
                if b[j] == b'\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if b[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            if next_non_ws(b, j) == Some(b':') {
                buf.push(i, j, "property");
                i = j;
            } else {
                i = scan_quoted_string(&mut buf, i, b'"', true);
            }
            continue;
        }
        if c.is_ascii_digit() || (c == b'-' && i + 1 < n && b[i + 1].is_ascii_digit()) {
            let start = i;
            if c == b'-' {
                i += 1;
            }
            let end = scan_number(b, i);
            buf.push(start, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            match w {
                "true" | "false" => buf.push(i, end, "boolean"),
                "null" => buf.push(i, end, "constant"),
                _ => {}
            }
            i = end;
            continue;
        }
        if matches!(c, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// YAML
// ═══════════════════════════════════════════════════════════════════════════

fn lex_yaml(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let trimmed = line.trim();

    if trimmed == "---" || trimmed == "..." {
        buf.push(0, n, "punctuation.special");
        return buf.spans;
    }

    let mut i = 0;
    while i < n && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= n {
        return buf.spans;
    }
    if b[i] == b'#' {
        buf.push(i, n, "comment");
        return buf.spans;
    }
    // List bullet `- `
    if b[i] == b'-' && (i + 1 == n || b[i + 1] == b' ') {
        buf.push(i, i + 1, "punctuation");
        i += 1;
        while i < n && matches!(b[i], b' ' | b'\t') {
            i += 1;
        }
    }

    // Check for `key:` on this line (outside quotes).
    let key_start = i;
    if let Some(colon) = find_yaml_colon(b, key_start) {
        if colon > key_start {
            buf.push(key_start, colon, "property");
        }
        buf.push(colon, colon + 1, "punctuation");
        i = colon + 1;
    }

    // Value part
    lex_yaml_value(&mut buf, i);
    buf.spans
}

fn find_yaml_colon(b: &[u8], start: usize) -> Option<usize> {
    let n = b.len();
    if start >= n {
        return None;
    }
    if matches!(b[start], b'"' | b'\'') {
        let q = b[start];
        let mut j = start + 1;
        while j < n {
            if b[j] == b'\\' && q == b'"' && j + 1 < n {
                j += 2;
                continue;
            }
            if b[j] == q {
                j += 1;
                if j < n && b[j] == b':' && (j + 1 == n || b[j + 1] == b' ' || b[j + 1] == b'\t') {
                    return Some(j);
                }
                return None;
            }
            j += 1;
        }
        return None;
    }
    let mut j = start;
    while j < n {
        if b[j] == b'#' && (j == start || b[j - 1] == b' ') {
            return None;
        }
        if b[j] == b':' && (j + 1 == n || b[j + 1] == b' ' || b[j + 1] == b'\t') {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn lex_yaml_value(buf: &mut LineBuf<'_>, mut i: usize) {
    let b = buf.b;
    let n = b.len();
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(buf, i, c, c == b'"');
            continue;
        }
        if (c == b'&' || c == b'*' || c == b'!') && i + 1 < n && !b[i + 1].is_ascii_whitespace() {
            let mut j = i + 1;
            while j < n && !b[j].is_ascii_whitespace() && !matches!(b[j], b',' | b']' | b'}') {
                j += 1;
            }
            buf.push(i, j, "label");
            i = j;
            continue;
        }
        if matches!(c, b'[' | b']' | b'{' | b'}' | b',' | b'|' | b'>') {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        // Scan unquoted token
        let start = i;
        while i < n && !b[i].is_ascii_whitespace() && !matches!(b[i], b',' | b']' | b'}' | b'[') {
            if b[i] == b'#' && i > start && b[i - 1].is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        let tok = buf.slice(start, i);
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "true" | "false" | "yes" | "no" | "on" | "off") {
            buf.push(start, i, "boolean");
        } else if matches!(lower.as_str(), "null" | "~") {
            buf.push(start, i, "constant");
        } else if looks_like_number(tok) {
            buf.push(start, i, "number");
        } else {
            buf.push(start, i, "string");
        }
    }
}

fn looks_like_number(s: &str) -> bool {
    let s = s.strip_prefix('-').or_else(|| s.strip_prefix('+')).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|c| c.is_ascii_hexdigit() || c == b'_');
    }
    let mut dots = 0;
    let mut digits = 0;
    for ch in s.bytes() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if ch == b'.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
        } else if ch != b'_' {
            return false;
        }
    }
    digits > 0
}

// ═══════════════════════════════════════════════════════════════════════════
// TOML
// ═══════════════════════════════════════════════════════════════════════════

fn lex_toml(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::TripleString { quote } = state {
        let (end, closed) = scan_triple_string_rest(b, 0, quote);
        buf.push(0, end, "string");
        i = end;
        if closed {
            state = LexState::Normal;
        }
    }

    while i < n && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= n {
        return (buf.spans, state);
    }
    if b[i] == b'#' {
        buf.push(i, n, "comment");
        return (buf.spans, state);
    }
    // Table header `[section]` or `[[array]]`
    if i == line.len() - line.trim_start().len() && b[i] == b'[' && state == LexState::Normal {
        let mut end = n;
        if let Some(hash) = b[i..].iter().position(|&c| c == b'#') {
            end = i + hash;
        }
        let header_end = buf.slice(i, end).trim_end().len() + i;
        buf.push(i, header_end, "type");
        if end < n {
            buf.push(end, n, "comment");
        }
        return (buf.spans, state);
    }

    // Key before `=`
    let mut seen_eq = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'=' {
            buf.push(i, i + 1, "operator");
            seen_eq = true;
            i += 1;
            continue;
        }
        if !seen_eq {
            let start = i;
            if c == b'"' || c == b'\'' {
                i = scan_quoted_string(&mut buf, i, c, c == b'"');
                if let Some(last) = buf.spans.last_mut() {
                    last.group = Cow::Borrowed("property");
                }
            } else {
                while i < n && !matches!(b[i], b'=' | b'#' | b' ' | b'\t') {
                    i += 1;
                }
                buf.push(start, i, "property");
            }
            continue;
        }
        if (c == b'"' || c == b'\'') && i + 2 < n && b[i + 1] == c && b[i + 2] == c {
            let (end, closed) = scan_triple_string_rest(b, i + 3, c);
            buf.push(i, end, "string");
            i = end;
            if !closed {
                state = LexState::TripleString { quote: c };
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, c == b'"');
            continue;
        }
        if c.is_ascii_digit() || (matches!(c, b'+' | b'-') && i + 1 < n && b[i + 1].is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < n && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'.' | b'-' | b':' | b'T' | b'Z')) {
                i += 1;
            }
            buf.push(start, i, "number");
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            if matches!(w, "true" | "false") {
                buf.push(i, end, "boolean");
            } else if next_non_ws(b, end) == Some(b'=') {
                buf.push(i, end, "property");
            }
            i = end;
            continue;
        }
        if matches!(c, b'[' | b']' | b'{' | b'}' | b',') {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// Markdown (with fenced code block inner highlighting!)
// ═══════════════════════════════════════════════════════════════════════════

fn lex_markdown(line: &str, state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let trimmed = line.trim_start();
    let lead = n - trimmed.len();

    if let LexState::MdCodeFence { inner, fence_char, fence_len, inner_state } = state {
        // Check closing fence
        let mut count = 0usize;
        while lead + count < n && b[lead + count] == fence_char {
            count += 1;
        }
        if count >= fence_len as usize && b[lead + count..].iter().all(|c| c.is_ascii_whitespace()) {
            buf.push(lead, lead + count, "punctuation.special");
            return (buf.spans, LexState::Normal);
        }
        if let Some(kind) = inner
            && kind != LexerKind::Markdown
            && kind != LexerKind::Plain
        {
            let (spans, next) = lex_line(kind, line, inner_state.to_lex());
            return (
                spans,
                LexState::MdCodeFence {
                    inner,
                    fence_char,
                    fence_len,
                    inner_state: InnerFenceState::from_lex(next),
                },
            );
        }
        if n > 0 {
            buf.push(0, n, "markup.raw");
        }
        return (buf.spans, state);
    }

    // Opening code fence (``` or ~~~)
    if let Some(&fc) = trimmed.as_bytes().first()
        && (fc == b'`' || fc == b'~')
    {
        let count = trimmed.bytes().take_while(|&c| c == fc).count();
        if count >= 3 {
            let info = trimmed[count..].trim();
            let lang_tok = info.split_whitespace().next().unwrap_or("");
            let inner = if lang_tok.is_empty() {
                None
            } else {
                lexer_for_id(lang_tok)
            };
            buf.push(lead, lead + count, "punctuation.special");
            if !info.is_empty() {
                buf.push(lead + count, n, "label");
            }
            return (
                buf.spans,
                LexState::MdCodeFence {
                    inner,
                    fence_char: fc,
                    fence_len: count.min(255) as u8,
                    inner_state: InnerFenceState::Normal,
                },
            );
        }
    }

    // ATX headings `# ...`
    if trimmed.starts_with('#') {
        let hashes = trimmed.bytes().take_while(|&c| c == b'#').count();
        if (1..=6).contains(&hashes) && (trimmed.len() == hashes || trimmed.as_bytes()[hashes] == b' ') {
            buf.push(lead, n, "markup.heading");
            return (buf.spans, LexState::Normal);
        }
    }

    // Horizontal rule `---`, `***`, `___`
    if is_md_rule(trimmed) {
        buf.push(lead, n, "punctuation.special");
        return (buf.spans, LexState::Normal);
    }

    // Blockquote `> ...`
    if trimmed.starts_with('>') {
        buf.push(lead, n, "markup.quote");
        return (buf.spans, LexState::Normal);
    }

    // List markers (`- `, `* `, `+ `, `1. `, checkboxes `- [x] `)
    let mut body_start = lead;
    if let Some(marker_end) = md_list_marker_end(trimmed) {
        buf.push(lead, lead + marker_end, "markup.list");
        body_start = lead + marker_end;
    }

    // Inline markdown syntax: `` `code` ``, `**bold**`, `*italic*`, `[label](url)`
    lex_md_inline(&mut buf, body_start);
    (buf.spans, LexState::Normal)
}

fn is_md_rule(trimmed: &str) -> bool {
    let mut ch = 0u8;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == b' ' || b == b'\t' {
            continue;
        }
        if matches!(b, b'-' | b'*' | b'_') && (ch == 0 || ch == b) {
            ch = b;
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn md_list_marker_end(trimmed: &str) -> Option<usize> {
    let b = trimmed.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'-' | b'*' | b'+') && b[1] == b' ' {
        // Optional task checkbox `- [ ] ` / `- [x] `
        if b.len() >= 6 && b[2] == b'[' && matches!(b[3], b' ' | b'x' | b'X') && b[4] == b']' && b[5] == b' ' {
            return Some(6);
        }
        return Some(2);
    }
    let mut d = 0;
    while d < b.len() && b[d].is_ascii_digit() {
        d += 1;
    }
    if d > 0 && d + 1 < b.len() && matches!(b[d], b'.' | b')') && b[d + 1] == b' ' {
        return Some(d + 2);
    }
    None
}

fn lex_md_inline(buf: &mut LineBuf<'_>, mut i: usize) {
    let b = buf.b;
    let n = b.len();
    while i < n {
        let c = b[i];
        if c == b'`' {
            let ticks = b[i..].iter().take_while(|&&ch| ch == b'`').count();
            let mut j = i + ticks;
            let mut found = None;
            while j + ticks <= n {
                if b[j..j + ticks].iter().all(|&ch| ch == b'`') {
                    found = Some(j + ticks);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                buf.push(i, end, "markup.raw");
                i = end;
                continue;
            }
        }
        if (c == b'*' || c == b'_') && i + 1 < n && b[i + 1] == c {
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < n {
                if b[j] == c && b[j + 1] == c {
                    found = Some(j + 2);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                buf.push(i, end, "markup.strong");
                i = end;
                continue;
            }
        }
        if (c == b'*' || c == b'_') && i + 1 < n && !b[i + 1].is_ascii_whitespace() {
            let mut j = i + 1;
            let mut found = None;
            while j < n {
                if b[j] == c && !b[j - 1].is_ascii_whitespace() {
                    found = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                buf.push(i, end, "markup.italic");
                i = end;
                continue;
            }
        }
        if c == b'[' {
            if let Some(cb_rel) = b[i + 1..].iter().position(|&ch| ch == b']') {
                let cb = i + 1 + cb_rel;
                if cb + 1 < n
                    && b[cb + 1] == b'('
                    && let Some(cp_rel) = b[cb + 2..].iter().position(|&ch| ch == b')')
                {
                    let cp = cb + 2 + cp_rel;
                    buf.push(i, cb + 1, "markup.link.label");
                    buf.push(cb + 1, cb + 2, "punctuation");
                    buf.push(cb + 2, cp, "markup.link.url");
                    buf.push(cp, cp + 1, "punctuation");
                    i = cp + 1;
                    continue;
                }
            }
        }
        i = next_char_boundary(buf.s, i);
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// HTML / XML / Vue / Svelte
// ═══════════════════════════════════════════════════════════════════════════

fn lex_html(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let lower = line.to_ascii_lowercase();
    if state == LexState::HtmlScript {
        if let Some(close_at) = lower.find("</script") {
            let (mut spans, _) = lex_js_ts(&line[..close_at], LexState::Normal, false, true);
            let (tail, next) = lex_html(&line[close_at..], LexState::Normal);
            let offset_chars = char_len(&line[..close_at]);
            for mut sp in tail {
                sp.start += offset_chars;
                sp.end += offset_chars;
                spans.push(sp);
            }
            return (spans, next);
        }
        let (spans, _) = lex_js_ts(line, LexState::Normal, false, true);
        return (spans, LexState::HtmlScript);
    }
    if state == LexState::HtmlStyle {
        if let Some(close_at) = lower.find("</style") {
            let (mut spans, _) = lex_css(&line[..close_at], LexState::Normal, true);
            let (tail, next) = lex_html(&line[close_at..], LexState::Normal);
            let offset_chars = char_len(&line[..close_at]);
            for mut sp in tail {
                sp.start += offset_chars;
                sp.end += offset_chars;
                spans.push(sp);
            }
            return (spans, next);
        }
        let (spans, _) = lex_css(line, LexState::Normal, true);
        return (spans, LexState::HtmlStyle);
    }

    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if state == LexState::HtmlComment {
        if let Some(rel) = line.find("-->") {
            buf.push(0, rel + 3, "comment");
            i = rel + 3;
            state = LexState::Normal;
        } else {
            buf.push(0, n, "comment");
            return (buf.spans, LexState::HtmlComment);
        }
    }

    while i < n {
        if b[i] == b'<' {
            // Comment `<!-- ... -->`
            if i + 4 <= n && &b[i..i + 4] == b"<!--" {
                if let Some(rel) = line[i + 4..].find("-->") {
                    let end = i + 4 + rel + 3;
                    buf.push(i, end, "comment");
                    i = end;
                } else {
                    buf.push(i, n, "comment");
                    return (buf.spans, LexState::HtmlComment);
                }
                continue;
            }
            // Doctype `<!DOCTYPE ...>`
            if i + 2 <= n && b[i + 1] == b'!' {
                let end = b[i..].iter().position(|&c| c == b'>').map(|r| i + r + 1).unwrap_or(n);
                buf.push(i, end, "keyword");
                i = end;
                continue;
            }
            let is_close = i + 1 < n && b[i + 1] == b'/';
            let tag_start = if is_close { i + 2 } else { i + 1 };
            if tag_start < n && (b[tag_start].is_ascii_alphabetic() || b[tag_start] == b'?') {
                buf.push(i, tag_start, "punctuation");
                let mut j = tag_start;
                while j < n && (is_ident_cont(b[j]) || matches!(b[j], b'-' | b':' | b'?')) {
                    j += 1;
                }
                let tag_name = buf.slice(tag_start, j).to_ascii_lowercase();
                buf.push(tag_start, j, "tag");
                i = j;
                // Attributes until `>`
                while i < n {
                    if b[i].is_ascii_whitespace() {
                        i += 1;
                        continue;
                    }
                    if b[i] == b'>' {
                        buf.push(i, i + 1, "punctuation");
                        i += 1;
                        if !is_close && tag_name == "script" && !lower[i..].contains("</script") {
                            state = LexState::HtmlScript;
                        } else if !is_close && tag_name == "style" && !lower[i..].contains("</style") {
                            state = LexState::HtmlStyle;
                        }
                        break;
                    }
                    if b[i] == b'/' && i + 1 < n && b[i + 1] == b'>' {
                        buf.push(i, i + 2, "punctuation");
                        i += 2;
                        break;
                    }
                    if b[i] == b'"' || b[i] == b'\'' {
                        i = scan_quoted_string(&mut buf, i, b[i], false);
                        continue;
                    }
                    if b[i] == b'=' {
                        buf.push(i, i + 1, "operator");
                        i += 1;
                        continue;
                    }
                    let a_start = i;
                    while i < n && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/' | b'"' | b'\'') {
                        i += 1;
                    }
                    if i > a_start {
                        buf.push(a_start, i, "attribute");
                    } else {
                        i = next_char_boundary(line, i);
                    }
                }
                continue;
            }
        }
        // HTML entity `&amp;`
        if b[i] == b'&' {
            let mut j = i + 1;
            while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'#') && j - i < 12 {
                j += 1;
            }
            if j < n && b[j] == b';' && j > i + 1 {
                buf.push(i, j + 1, "constant");
                i = j + 1;
                continue;
            }
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// CSS / SCSS / LESS
// ═══════════════════════════════════════════════════════════════════════════

fn lex_css(line: &str, mut state: LexState, line_comments: bool) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::BlockComment { nested } = state {
        let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
        buf.push(0, end, "comment");
        i = end;
        state = match rem {
            Some(d) => LexState::BlockComment { nested: d },
            None => LexState::Normal,
        };
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < n {
            if line_comments && b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' {
                let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            continue;
        }
        // `@media`, `@import`, `@keyframes`
        if c == b'@' && i + 1 < n && b[i + 1].is_ascii_alphabetic() {
            let mut j = i + 1;
            while j < n && (is_ident_cont(b[j]) || b[j] == b'-') {
                j += 1;
            }
            buf.push(i, j, "keyword");
            i = j;
            continue;
        }
        // Hex color `#ff00aa` or ID selector `#app`
        if c == b'#' && i + 1 < n && (b[i + 1].is_ascii_alphanumeric() || b[i + 1] == b'-' || b[i + 1] == b'_') {
            let mut j = i + 1;
            while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'_') {
                j += 1;
            }
            let hex = &b[i + 1..j];
            let is_color = matches!(hex.len(), 3 | 4 | 6 | 8) && hex.iter().all(u8::is_ascii_hexdigit);
            buf.push(i, j, if is_color { "constant" } else { "attribute" });
            i = j;
            continue;
        }
        // SCSS `$var`
        if c == b'$' && i + 1 < n && is_ident_start(b[i + 1]) {
            let mut j = i + 1;
            while j < n && (is_ident_cont(b[j]) || b[j] == b'-') {
                j += 1;
            }
            buf.push(i, j, "variable");
            i = j;
            continue;
        }
        // Class selector `.foo`
        if c == b'.' && i + 1 < n && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_' || b[i + 1] == b'-') {
            let mut j = i + 1;
            while j < n && (is_ident_cont(b[j]) || b[j] == b'-') {
                j += 1;
            }
            buf.push(i, j, "type");
            i = j;
            continue;
        }
        // Numbers with units (`12px`, `1.5rem`, `100%`)
        if c.is_ascii_digit() || (c == b'.' && i + 1 < n && b[i + 1].is_ascii_digit()) {
            let start = i;
            while i < n && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            while i < n && (b[i].is_ascii_alphabetic() || b[i] == b'%') {
                i += 1;
            }
            buf.push(start, i, "number");
            continue;
        }
        // Property / function / identifier
        if b[i].is_ascii_alphabetic() || b[i] == b'-' || b[i] == b'_' {
            let start = i;
            while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b'_') {
                i += 1;
            }
            let next_ch = next_non_ws(b, i);
            let group = if next_ch == Some(b':') && b.get(i + 1).copied() != Some(b':') {
                "property"
            } else if next_ch == Some(b'(') {
                "function"
            } else if buf.slice(start, i).starts_with("--") {
                "variable"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(start, i, group);
            }
            continue;
        }
        if matches!(c, b'{' | b'}' | b'(' | b')' | b'[' | b']' | b';' | b',' | b':') {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        if c == b'!' && line[i..].starts_with("!important") {
            buf.push(i, i + 10, "keyword");
            i += 10;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// Bash / Shell
// ═══════════════════════════════════════════════════════════════════════════

fn lex_bash(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if line.starts_with("#!") {
        buf.push(0, n, "comment");
        return buf.spans;
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, c == b'"');
            continue;
        }
        // `$VAR`, `${VAR}`, `$1`, `$?`
        if c == b'$' {
            if i + 1 < n && b[i + 1] == b'{' {
                let end = b[i + 2..].iter().position(|&ch| ch == b'}').map(|r| i + 3 + r).unwrap_or(n);
                buf.push(i, end, "variable");
                i = end;
                continue;
            }
            if i + 1 < n && (is_ident_start(b[i + 1]) || b[i + 1].is_ascii_digit() || matches!(b[i + 1], b'?' | b'#' | b'@' | b'*' | b'$' | b'!')) {
                let end = if is_ident_start(b[i + 1]) { scan_ident(b, i + 1, false) } else { i + 2 };
                buf.push(i, end, "variable");
                i = end;
                continue;
            }
        }
        if c.is_ascii_digit() && (i == 0 || !is_ident_cont(b[i - 1])) {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            if end < n && b[end] == b'=' {
                buf.push(i, end, "variable");
            } else if matches!(
                w,
                "if" | "then" | "else" | "elif" | "fi" | "for" | "in" | "do" | "done" | "while"
                    | "until" | "case" | "esac" | "function" | "return" | "local" | "export"
                    | "unset" | "readonly" | "declare" | "select" | "shift" | "break"
                    | "continue" | "exit" | "source" | "trap"
            ) {
                buf.push(i, end, "keyword");
            } else if matches!(w, "true" | "false") {
                buf.push(i, end, "boolean");
            } else if matches!(
                w,
                "echo" | "printf" | "cd" | "pwd" | "set" | "test" | "eval" | "exec" | "read"
                    | "grep" | "sed" | "awk" | "cat" | "ls" | "rm" | "cp" | "mv" | "mkdir" | "git"
            ) {
                buf.push(i, end, "function");
            }
            i = end;
            continue;
        }
        if matches!(c, b'|' | b'&' | b';' | b'>' | b'<' | b'=') {
            let start = i;
            while i < n && matches!(b[i], b'|' | b'&' | b'>' | b'<' | b'=') {
                i += 1;
            }
            if i == start {
                i += 1;
            }
            buf.push(start, i, "operator");
            continue;
        }
        i = next_char_boundary(line, i);
    }

    buf.spans
}

// ═══════════════════════════════════════════════════════════════════════════
// C-family: C, C++, C#, Java, Kotlin, Swift, Zig, Dart, Scala, Solidity, PHP
// ═══════════════════════════════════════════════════════════════════════════

fn lex_c_style(line: &str, mut state: LexState, lang: CLang) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;
    let nested_comments = matches!(lang, CLang::Swift | CLang::Kotlin);

    match state {
        LexState::BlockComment { nested } => {
            let (end, rem) = scan_block_comment_rest(b, 0, nested_comments, nested.max(1));
            buf.push(0, end, "comment");
            i = end;
            state = match rem {
                Some(d) => LexState::BlockComment { nested: d },
                None => LexState::Normal,
            };
        }
        LexState::TripleString { quote } => {
            let (end, closed) = scan_triple_string_rest(b, 0, quote);
            buf.push(0, end, "string");
            i = end;
            if closed {
                state = LexState::Normal;
            }
        }
        _ => {}
    }

    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments
        if c == b'/' && i + 1 < n {
            if b[i + 1] == b'/' {
                buf.push(i, n, "comment");
                break;
            }
            if b[i + 1] == b'*' && lang != CLang::Zig {
                let (end, rem) = scan_block_comment_rest(b, i + 2, nested_comments, 1);
                buf.push(i, end, "comment");
                i = end;
                if let Some(d) = rem {
                    state = LexState::BlockComment { nested: d };
                }
                continue;
            }
        }
        // PHP `#` line comment
        if lang == CLang::Php && c == b'#' && (i + 1 >= n || b[i + 1] != b'[') {
            buf.push(i, n, "comment");
            break;
        }
        // PHP `<?php` / `?>`
        if lang == CLang::Php {
            if line[i..].starts_with("<?php") {
                buf.push(i, i + 5, "punctuation.special");
                i += 5;
                continue;
            }
            if line[i..].starts_with("?>") {
                buf.push(i, i + 2, "punctuation.special");
                i += 2;
                continue;
            }
            if c == b'$' && i + 1 < n && is_ident_start(b[i + 1]) {
                let end = scan_ident(b, i + 1, false);
                let w = buf.slice(i, end);
                buf.push(i, end, if w == "$this" { "variable.builtin" } else { "variable" });
                i = end;
                after_dot = false;
                continue;
            }
        }
        // C/C++/C# preprocessor `#include`, `#define`, `#pragma`
        if matches!(lang, CLang::C | CLang::Cpp | CLang::CSharp) && c == b'#' {
            let mut j = i + 1;
            while j < n && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let kw_end = scan_ident(b, j, false);
            buf.push(i, kw_end, "keyword");
            i = kw_end;
            after_dot = false;
            continue;
        }
        // Annotations `@Override`, `@available`, Zig `@import`
        if c == b'@' && i + 1 < n && is_ident_start(b[i + 1]) {
            let end = scan_ident(b, i + 1, false);
            buf.push(i, end, if lang == CLang::Zig { "function" } else { "attribute" });
            i = end;
            after_dot = false;
            continue;
        }
        // Triple-quoted strings in Java/Kotlin/Swift/Dart/Scala
        if matches!(lang, CLang::Java | CLang::Kotlin | CLang::Swift | CLang::Dart | CLang::Scala)
            && c == b'"'
            && i + 2 < n
            && b[i + 1] == b'"'
            && b[i + 2] == b'"'
        {
            let (end, closed) = scan_triple_string_rest(b, i + 3, b'"');
            buf.push(i, end, "string");
            i = end;
            if !closed {
                state = LexState::TripleString { quote: b'"' };
            }
            after_dot = false;
            continue;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            after_dot = false;
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let word = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if is_clang_keyword(lang, word) {
                "keyword"
            } else if matches!(word, "true" | "false") {
                "boolean"
            } else if matches!(word, "null" | "NULL" | "nullptr" | "nil" | "None") {
                "constant"
            } else if matches!(word, "this" | "super" | "self" | "Self") {
                "variable.builtin"
            } else if is_clang_type(lang, word) {
                "type"
            } else if next_ch == Some(b'(') {
                if is_pascal_case(word) { "constructor" } else { "function" }
            } else if is_pascal_case(word) {
                "type"
            } else if is_screaming_const(word) {
                "constant"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            let start = i;
            while i < n && is_c_op(b[i]) && !(b[i] == b'/' && i + 1 < n && matches!(b[i + 1], b'/' | b'*')) {
                i += 1;
            }
            buf.push(start, i, "operator");
            after_dot = false;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

fn is_clang_keyword(lang: CLang, w: &str) -> bool {
    match lang {
        CLang::C => matches!(
            w,
            "auto" | "break" | "case" | "const" | "continue" | "default" | "do" | "else"
                | "enum" | "extern" | "for" | "goto" | "if" | "inline" | "register" | "restrict"
                | "return" | "sizeof" | "static" | "struct" | "switch" | "typedef" | "union"
                | "volatile" | "while"
        ),
        CLang::Cpp => matches!(
            w,
            "alignas" | "alignof" | "auto" | "break" | "case" | "catch" | "class" | "co_await"
                | "co_return" | "co_yield" | "concept" | "const" | "consteval" | "constexpr"
                | "constinit" | "continue" | "decltype" | "default" | "delete" | "do" | "else"
                | "enum" | "explicit" | "export" | "extern" | "final" | "for" | "friend"
                | "goto" | "if" | "inline" | "mutable" | "namespace" | "new" | "noexcept"
                | "operator" | "override" | "private" | "protected" | "public" | "requires"
                | "return" | "sizeof" | "static" | "struct" | "switch" | "template" | "throw"
                | "try" | "typedef" | "typename" | "union" | "using" | "virtual" | "volatile"
                | "while"
        ),
        CLang::CSharp => matches!(
            w,
            "abstract" | "as" | "async" | "await" | "base" | "break" | "case" | "catch"
                | "class" | "const" | "continue" | "default" | "delegate" | "do" | "else"
                | "enum" | "event" | "explicit" | "extern" | "finally" | "fixed" | "for"
                | "foreach" | "get" | "goto" | "if" | "implicit" | "in" | "init" | "interface"
                | "internal" | "is" | "lock" | "namespace" | "new" | "operator" | "out"
                | "override" | "params" | "partial" | "private" | "protected" | "public"
                | "readonly" | "record" | "ref" | "return" | "sealed" | "set" | "sizeof"
                | "static" | "struct" | "switch" | "throw" | "try" | "typeof" | "unchecked"
                | "unsafe" | "using" | "var" | "virtual" | "where" | "while" | "yield"
        ),
        CLang::Java => matches!(
            w,
            "abstract" | "assert" | "break" | "case" | "catch" | "class" | "continue"
                | "default" | "do" | "else" | "enum" | "extends" | "final" | "finally" | "for"
                | "if" | "implements" | "import" | "instanceof" | "interface" | "native" | "new"
                | "package" | "permits" | "private" | "protected" | "public" | "record"
                | "return" | "sealed" | "static" | "super" | "switch" | "synchronized" | "throw"
                | "throws" | "transient" | "try" | "var" | "volatile" | "while" | "yield"
        ),
        CLang::Kotlin => matches!(
            w,
            "abstract" | "annotation" | "as" | "break" | "by" | "catch" | "class" | "companion"
                | "const" | "constructor" | "continue" | "crossinline" | "data" | "do" | "else"
                | "enum" | "external" | "final" | "finally" | "for" | "fun" | "get" | "if"
                | "import" | "in" | "infix" | "init" | "inline" | "inner" | "interface"
                | "internal" | "is" | "lateinit" | "noinline" | "object" | "open" | "operator"
                | "out" | "override" | "package" | "private" | "protected" | "public" | "reified"
                | "return" | "sealed" | "set" | "suspend" | "tailrec" | "throw" | "try"
                | "typealias" | "val" | "var" | "vararg" | "when" | "where" | "while"
        ),
        CLang::Swift => matches!(
            w,
            "actor" | "as" | "associatedtype" | "async" | "await" | "break" | "case" | "catch"
                | "class" | "continue" | "default" | "defer" | "deinit" | "do" | "else" | "enum"
                | "extension" | "fallthrough" | "fileprivate" | "for" | "func" | "guard" | "if"
                | "import" | "in" | "indirect" | "infix" | "init" | "inout" | "internal" | "is"
                | "lazy" | "let" | "mutating" | "nonmutating" | "open" | "operator" | "override"
                | "private" | "protocol" | "public" | "repeat" | "required" | "rethrows"
                | "return" | "some" | "static" | "struct" | "subscript" | "switch" | "throw"
                | "throws" | "try" | "typealias" | "unowned" | "var" | "weak" | "where" | "while"
        ),
        CLang::Zig => matches!(
            w,
            "addrspace" | "align" | "allowzero" | "and" | "anyframe" | "anytype" | "asm"
                | "async" | "await" | "break" | "callconv" | "catch" | "comptime" | "const"
                | "continue" | "defer" | "else" | "enum" | "errdefer" | "error" | "export"
                | "extern" | "fn" | "for" | "if" | "inline" | "linksection" | "noalias"
                | "noinline" | "nosuspend" | "opaque" | "or" | "orelse" | "packed" | "pub"
                | "resume" | "return" | "struct" | "suspend" | "switch" | "test" | "threadlocal"
                | "try" | "union" | "unreachable" | "var" | "volatile" | "while"
        ),
        CLang::Dart => matches!(
            w,
            "abstract" | "as" | "assert" | "async" | "await" | "base" | "break" | "case"
                | "catch" | "class" | "const" | "continue" | "covariant" | "default" | "deferred"
                | "do" | "else" | "enum" | "export" | "extends" | "extension" | "external"
                | "factory" | "final" | "finally" | "for" | "get" | "hide" | "if" | "implements"
                | "import" | "in" | "interface" | "is" | "late" | "library" | "mixin" | "new"
                | "on" | "operator" | "part" | "required" | "rethrow" | "return" | "sealed"
                | "set" | "show" | "static" | "switch" | "sync" | "throw" | "try" | "typedef"
                | "var" | "when" | "while" | "with" | "yield"
        ),
        CLang::Scala => matches!(
            w,
            "abstract" | "case" | "catch" | "class" | "def" | "do" | "else" | "enum" | "export"
                | "extends" | "final" | "finally" | "for" | "given" | "if" | "implicit"
                | "import" | "lazy" | "match" | "new" | "object" | "override" | "package"
                | "private" | "protected" | "return" | "sealed" | "then" | "throw" | "trait"
                | "try" | "type" | "using" | "val" | "var" | "while" | "with" | "yield"
        ),
        CLang::Solidity => matches!(
            w,
            "abstract" | "anonymous" | "as" | "assembly" | "break" | "calldata" | "catch"
                | "constant" | "constructor" | "continue" | "contract" | "delete" | "do" | "else"
                | "emit" | "enum" | "error" | "event" | "external" | "fallback" | "for"
                | "function" | "if" | "immutable" | "import" | "indexed" | "interface"
                | "internal" | "is" | "library" | "mapping" | "memory" | "modifier" | "new"
                | "override" | "payable" | "pragma" | "private" | "public" | "pure" | "receive"
                | "return" | "returns" | "revert" | "storage" | "struct" | "try" | "type"
                | "unchecked" | "using" | "view" | "virtual" | "while"
        ),
        CLang::Php => matches!(
            w,
            "abstract" | "and" | "array" | "as" | "break" | "callable" | "case" | "catch"
                | "class" | "clone" | "const" | "continue" | "declare" | "default" | "do"
                | "echo" | "else" | "elseif" | "enum" | "extends" | "final" | "finally" | "fn"
                | "for" | "foreach" | "function" | "global" | "goto" | "if" | "implements"
                | "include" | "include_once" | "instanceof" | "interface" | "match" | "namespace"
                | "new" | "or" | "print" | "private" | "protected" | "public" | "readonly"
                | "require" | "require_once" | "return" | "static" | "switch" | "throw" | "trait"
                | "try" | "use" | "var" | "while" | "xor" | "yield"
        ),
    }
}

fn is_clang_type(lang: CLang, w: &str) -> bool {
    match lang {
        CLang::C | CLang::Cpp => matches!(
            w,
            "void" | "bool" | "char" | "short" | "int" | "long" | "float" | "double" | "signed"
                | "unsigned" | "size_t" | "ssize_t" | "ptrdiff_t" | "int8_t" | "int16_t"
                | "int32_t" | "int64_t" | "uint8_t" | "uint16_t" | "uint32_t" | "uint64_t"
                | "wchar_t" | "char8_t" | "char16_t" | "char32_t"
        ),
        CLang::CSharp => matches!(
            w,
            "bool" | "byte" | "sbyte" | "char" | "decimal" | "double" | "float" | "int" | "uint"
                | "long" | "ulong" | "object" | "short" | "ushort" | "string" | "void" | "dynamic"
        ),
        CLang::Java => matches!(
            w,
            "boolean" | "byte" | "char" | "double" | "float" | "int" | "long" | "short" | "void"
        ),
        CLang::Zig => matches!(
            w,
            "void" | "bool" | "noreturn" | "type" | "anyerror" | "comptime_int" | "comptime_float"
                | "usize" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16"
                | "i32" | "i64" | "i128" | "f16" | "f32" | "f64" | "f128"
        ),
        CLang::Solidity => matches!(
            w,
            "address" | "bool" | "string" | "bytes" | "bytes32" | "uint" | "uint8" | "uint16"
                | "uint32" | "uint64" | "uint128" | "uint256" | "int" | "int256"
        ),
        CLang::Dart => matches!(w, "void" | "int" | "double" | "num" | "bool" | "dynamic" | "Never"),
        CLang::Php => matches!(w, "int" | "float" | "string" | "bool" | "void" | "mixed" | "never" | "object"),
        _ => false,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Ruby
// ═══════════════════════════════════════════════════════════════════════════

fn lex_ruby(line: &str, state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();

    if state == LexState::RubyBlockComment {
        buf.push(0, n, "comment");
        if line.starts_with("=end") {
            return (buf.spans, LexState::Normal);
        }
        return (buf.spans, LexState::RubyBlockComment);
    }
    if line.starts_with("=begin") {
        buf.push(0, n, "comment");
        return (buf.spans, LexState::RubyBlockComment);
    }

    let mut i = 0;
    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            after_dot = false;
            continue;
        }
        // Symbol `:foo`
        if c == b':' && i + 1 < n && is_ident_start(b[i + 1]) && (i == 0 || !is_ident_cont(b[i - 1])) {
            let end = scan_ident(b, i + 1, false);
            buf.push(i, end, "constant");
            i = end;
            after_dot = false;
            continue;
        }
        // Instance / class / global var `@foo`, `@@foo`, `$foo`
        if matches!(c, b'@' | b'$') && i + 1 < n {
            let mut j = i + 1;
            if c == b'@' && j < n && b[j] == b'@' {
                j += 1;
            }
            if j < n && is_ident_start(b[j]) {
                let end = scan_ident(b, j, false);
                buf.push(i, end, "variable");
                i = end;
                after_dot = false;
                continue;
            }
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        if is_ident_start(c) {
            let mut end = scan_ident(b, i, false);
            if end < n && matches!(b[end], b'?' | b'!') {
                end += 1;
            }
            let word = buf.slice(i, end);
            let group = if after_dot {
                "function"
            } else if matches!(
                word,
                "alias" | "and" | "begin" | "break" | "case" | "class" | "def" | "defined?"
                    | "do" | "else" | "elsif" | "end" | "ensure" | "for" | "if" | "in" | "module"
                    | "next" | "not" | "or" | "redo" | "rescue" | "retry" | "return" | "super"
                    | "then" | "undef" | "unless" | "until" | "when" | "while" | "yield"
                    | "require" | "require_relative" | "include" | "extend" | "attr_reader"
                    | "attr_writer" | "attr_accessor" | "private" | "protected" | "public"
            ) {
                "keyword"
            } else if matches!(word, "true" | "false") {
                "boolean"
            } else if word == "nil" {
                "constant"
            } else if word == "self" {
                "variable.builtin"
            } else if is_pascal_case(word) {
                "type"
            } else if is_screaming_const(word) {
                "constant"
            } else if next_non_ws(b, end) == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) {
            buf.push(i, i + 1, "operator");
            after_dot = false;
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// SQL
// ═══════════════════════════════════════════════════════════════════════════

fn lex_sql(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::BlockComment { nested } = state {
        let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
        buf.push(0, end, "comment");
        i = end;
        state = match rem {
            Some(d) => LexState::BlockComment { nested: d },
            None => LexState::Normal,
        };
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
            buf.push(i, end, "comment");
            i = end;
            if let Some(d) = rem {
                state = LexState::BlockComment { nested: d };
            }
            continue;
        }
        if c == b'\'' || c == b'"' {
            i = scan_quoted_string(&mut buf, i, c, true);
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let upper = buf.slice(i, end).to_ascii_uppercase();
            let group = if matches!(
                upper.as_str(),
                "SELECT" | "FROM" | "WHERE" | "INSERT" | "INTO" | "VALUES" | "UPDATE" | "SET"
                    | "DELETE" | "CREATE" | "DROP" | "ALTER" | "TABLE" | "INDEX" | "VIEW"
                    | "DATABASE" | "SCHEMA" | "JOIN" | "INNER" | "LEFT" | "RIGHT" | "FULL"
                    | "OUTER" | "CROSS" | "ON" | "AS" | "AND" | "OR" | "NOT" | "IN" | "IS"
                    | "LIKE" | "ILIKE" | "BETWEEN" | "EXISTS" | "CASE" | "WHEN" | "THEN"
                    | "ELSE" | "END" | "GROUP" | "BY" | "ORDER" | "ASC" | "DESC" | "HAVING"
                    | "LIMIT" | "OFFSET" | "UNION" | "ALL" | "DISTINCT" | "PRIMARY" | "KEY"
                    | "FOREIGN" | "REFERENCES" | "UNIQUE" | "DEFAULT" | "CHECK" | "CONSTRAINT"
                    | "WITH" | "RECURSIVE" | "RETURNING" | "BEGIN" | "COMMIT" | "ROLLBACK"
                    | "TRANSACTION" | "IF" | "CASCADE" | "GRANT" | "REVOKE" | "EXPLAIN"
            ) {
                "keyword"
            } else if matches!(upper.as_str(), "TRUE" | "FALSE") {
                "boolean"
            } else if upper == "NULL" {
                "constant"
            } else if matches!(
                upper.as_str(),
                "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "SERIAL" | "BIGSERIAL" | "TEXT"
                    | "VARCHAR" | "CHAR" | "BOOLEAN" | "BOOL" | "FLOAT" | "DOUBLE" | "NUMERIC"
                    | "DECIMAL" | "DATE" | "TIME" | "TIMESTAMP" | "TIMESTAMPTZ" | "JSON"
                    | "JSONB" | "UUID" | "BYTEA" | "BLOB"
            ) {
                "type"
            } else if next_non_ws(b, end) == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        if is_c_op(c) {
            buf.push(i, i + 1, "operator");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

// ═══════════════════════════════════════════════════════════════════════════
// Diff, Dotenv, INI, Lua, Dockerfile, Makefile, HCL, Elixir, R
// ═══════════════════════════════════════════════════════════════════════════

fn lex_diff(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let n = line.len();
    if n == 0 {
        return buf.spans;
    }
    if line.starts_with("@@") {
        buf.push(0, n, "attribute");
    } else if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") || line.starts_with("index ") {
        buf.push(0, n, "comment");
    } else if line.starts_with('+') {
        buf.push(0, n, "tag");
    } else if line.starts_with('-') {
        buf.push(0, n, "keyword");
    }
    buf.spans
}

fn lex_dotenv(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;
    while i < n && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= n {
        return buf.spans;
    }
    if b[i] == b'#' {
        buf.push(i, n, "comment");
        return buf.spans;
    }
    if line[i..].starts_with("export ") {
        buf.push(i, i + 6, "keyword");
        i += 7;
        while i < n && matches!(b[i], b' ' | b'\t') {
            i += 1;
        }
    }
    if let Some(eq_rel) = b[i..].iter().position(|&c| c == b'=') {
        let eq = i + eq_rel;
        buf.push(i, eq, "property");
        buf.push(eq, eq + 1, "operator");
        let val_start = eq + 1;
        if val_start < n {
            if b[val_start] == b'"' || b[val_start] == b'\'' {
                let end = scan_quoted_string(&mut buf, val_start, b[val_start], b[val_start] == b'"');
                if let Some(hash) = b[end..].iter().position(|&c| c == b'#') {
                    buf.push(end + hash, n, "comment");
                }
            } else {
                // Inline comment only after whitespace `#`
                let mut end = n;
                for j in val_start..n {
                    if b[j] == b'#' && j > val_start && b[j - 1].is_ascii_whitespace() {
                        end = j;
                        break;
                    }
                }
                let val_trim_end = buf.slice(val_start, end).trim_end().len() + val_start;
                if val_trim_end > val_start {
                    let v = buf.slice(val_start, val_trim_end);
                    let group = if matches!(v, "true" | "false") {
                        "boolean"
                    } else if looks_like_number(v) {
                        "number"
                    } else {
                        "string"
                    };
                    buf.push(val_start, val_trim_end, group);
                }
                if end < n {
                    buf.push(end, n, "comment");
                }
            }
        }
    }
    buf.spans
}

fn lex_ini(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;
    while i < n && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= n {
        return buf.spans;
    }
    if b[i] == b'#' || b[i] == b';' {
        buf.push(i, n, "comment");
        return buf.spans;
    }
    if b[i] == b'[' {
        let end = b[i..].iter().position(|&c| c == b']').map(|r| i + r + 1).unwrap_or(n);
        buf.push(i, end, "type");
        return buf.spans;
    }
    if let Some(eq_rel) = b[i..].iter().position(|&c| c == b'=' || c == b':') {
        let eq = i + eq_rel;
        let key_end = buf.slice(i, eq).trim_end().len() + i;
        buf.push(i, key_end, "property");
        buf.push(eq, eq + 1, "operator");
        let mut vs = eq + 1;
        while vs < n && matches!(b[vs], b' ' | b'\t') {
            vs += 1;
        }
        if vs < n {
            let v = buf.slice(vs, n).trim_end();
            let group = if matches!(v.to_ascii_lowercase().as_str(), "true" | "false" | "yes" | "no") {
                "boolean"
            } else if looks_like_number(v) {
                "number"
            } else {
                "string"
            };
            buf.push(vs, vs + v.len(), group);
        }
    }
    buf.spans
}

fn lex_lua(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if matches!(state, LexState::LuaBlockComment | LexState::LuaLongString) {
        let group = if state == LexState::LuaBlockComment { "comment" } else { "string" };
        if let Some(pos) = line.find("]]") {
            buf.push(0, pos + 2, group);
            i = pos + 2;
            state = LexState::Normal;
        } else {
            buf.push(0, n, group);
            return (buf.spans, state);
        }
    }

    let mut after_dot = false;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            if i + 3 < n && b[i + 2] == b'[' && b[i + 3] == b'[' {
                if let Some(rel) = line[i + 4..].find("]]") {
                    let end = i + 4 + rel + 2;
                    buf.push(i, end, "comment");
                    i = end;
                    continue;
                }
                buf.push(i, n, "comment");
                return (buf.spans, LexState::LuaBlockComment);
            }
            buf.push(i, n, "comment");
            break;
        }
        if c == b'[' && i + 1 < n && b[i + 1] == b'[' {
            if let Some(rel) = line[i + 2..].find("]]") {
                let end = i + 2 + rel + 2;
                buf.push(i, end, "string");
                i = end;
                continue;
            }
            buf.push(i, n, "string");
            return (buf.spans, LexState::LuaLongString);
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            after_dot = false;
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            after_dot = false;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if after_dot {
                if next_ch == Some(b'(') { "function" } else { "property" }
            } else if matches!(
                w,
                "and" | "break" | "do" | "else" | "elseif" | "end" | "for" | "function" | "goto"
                    | "if" | "in" | "local" | "not" | "or" | "repeat" | "return" | "then"
                    | "until" | "while"
            ) {
                "keyword"
            } else if matches!(w, "true" | "false") {
                "boolean"
            } else if w == "nil" {
                "constant"
            } else if w == "self" {
                "variable.builtin"
            } else if next_ch == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            after_dot = false;
            continue;
        }
        if c == b'.' || c == b':' {
            buf.push(i, i + 1, "punctuation");
            after_dot = true;
            i += 1;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            after_dot = false;
            i += 1;
            continue;
        }
        if is_c_op(c) || c == b'#' {
            buf.push(i, i + 1, "operator");
            after_dot = false;
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
        after_dot = false;
    }

    (buf.spans, state)
}

fn lex_dockerfile(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;
    while i < n && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= n {
        return buf.spans;
    }
    if b[i] == b'#' {
        buf.push(i, n, "comment");
        return buf.spans;
    }
    let kw_end = scan_ident(b, i, false);
    if kw_end > i {
        let upper = buf.slice(i, kw_end).to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "FROM" | "RUN" | "CMD" | "LABEL" | "MAINTAINER" | "EXPOSE" | "ENV" | "ADD" | "COPY"
                | "ENTRYPOINT" | "VOLUME" | "USER" | "WORKDIR" | "ARG" | "ONBUILD" | "STOPSIGNAL"
                | "HEALTHCHECK" | "SHELL"
        ) {
            buf.push(i, kw_end, "keyword");
            i = kw_end;
        }
    }
    while i < n {
        let c = b[i];
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            continue;
        }
        if c == b'$' && i + 1 < n {
            let end = if b[i + 1] == b'{' {
                b[i + 2..].iter().position(|&ch| ch == b'}').map(|r| i + 3 + r).unwrap_or(n)
            } else {
                scan_ident(b, i + 1, false)
            };
            if end > i + 1 {
                buf.push(i, end, "variable");
                i = end;
                continue;
            }
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            if buf.slice(i, end).eq_ignore_ascii_case("AS") {
                buf.push(i, end, "keyword");
            }
            i = end;
            continue;
        }
        i = next_char_boundary(line, i);
    }
    buf.spans
}

fn lex_makefile(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    if n == 0 {
        return buf.spans;
    }
    let trimmed = line.trim_start();
    let lead = n - trimmed.len();
    if trimmed.starts_with('#') {
        buf.push(lead, n, "comment");
        return buf.spans;
    }
    // Recipe line starts with tab -> highlight as bash
    if b[0] == b'\t' {
        return lex_bash(line);
    }
    // Target `foo:`
    if lead == 0
        && let Some(colon) = b.iter().position(|&c| c == b':')
        && (colon + 1 >= n || b[colon + 1] != b'=')
    {
        buf.push(0, colon, "function");
        buf.push(colon, colon + 1, "punctuation");
        let mut i = colon + 1;
        while i < n {
            if b[i] == b'#' {
                buf.push(i, n, "comment");
                break;
            }
            i = next_char_boundary(line, i);
        }
        return buf.spans;
    }
    // Variable assignment or directive
    let mut i = lead;
    while i < n {
        if b[i] == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        if b[i] == b'$' && i + 1 < n && matches!(b[i + 1], b'(' | b'{') {
            let close = if b[i + 1] == b'(' { b')' } else { b'}' };
            let end = b[i + 2..].iter().position(|&c| c == close).map(|r| i + 3 + r).unwrap_or(n);
            buf.push(i, end, "variable");
            i = end;
            continue;
        }
        if is_ident_start(b[i]) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            if matches!(w, "ifeq" | "ifneq" | "ifdef" | "ifndef" | "else" | "endif" | "include" | "export" | "define" | "endef") {
                buf.push(i, end, "keyword");
            } else if next_non_ws(b, end).is_some_and(|c| matches!(c, b'=' | b':' | b'?' | b'+')) {
                buf.push(i, end, "variable");
            }
            i = end;
            continue;
        }
        i = next_char_boundary(line, i);
    }
    buf.spans
}

fn lex_hcl(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::BlockComment { nested } = state {
        let (end, rem) = scan_block_comment_rest(b, 0, false, nested.max(1));
        buf.push(0, end, "comment");
        i = end;
        state = match rem {
            Some(d) => LexState::BlockComment { nested: d },
            None => LexState::Normal,
        };
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' || (c == b'/' && i + 1 < n && b[i + 1] == b'/') {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let (end, rem) = scan_block_comment_rest(b, i + 2, false, 1);
            buf.push(i, end, "comment");
            i = end;
            if let Some(d) = rem {
                state = LexState::BlockComment { nested: d };
            }
            continue;
        }
        if c == b'"' {
            i = scan_quoted_string(&mut buf, i, b'"', true);
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            let next_ch = next_non_ws(b, end);
            let group = if matches!(
                w,
                "resource" | "data" | "variable" | "output" | "locals" | "module" | "provider"
                    | "terraform" | "dynamic" | "for_each" | "for" | "in" | "if" | "lifecycle"
            ) {
                "keyword"
            } else if matches!(w, "true" | "false") {
                "boolean"
            } else if w == "null" {
                "constant"
            } else if next_ch == Some(b'=') {
                "property"
            } else if next_ch == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        if is_c_op(c) {
            buf.push(i, i + 1, "operator");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

fn lex_elixir(line: &str, mut state: LexState) -> (Vec<HighlightSpan>, LexState) {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    if let LexState::TripleString { quote } = state {
        let (end, closed) = scan_triple_string_rest(b, 0, quote);
        buf.push(0, end, "string");
        i = end;
        if closed {
            state = LexState::Normal;
        }
    }

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'"' && i + 2 < n && b[i + 1] == b'"' && b[i + 2] == b'"' {
            let (end, closed) = scan_triple_string_rest(b, i + 3, b'"');
            buf.push(i, end, "string");
            i = end;
            if !closed {
                state = LexState::TripleString { quote: b'"' };
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            continue;
        }
        if c == b':' && i + 1 < n && is_ident_start(b[i + 1]) {
            let end = scan_ident(b, i + 1, false);
            buf.push(i, end, "constant");
            i = end;
            continue;
        }
        if c == b'@' && i + 1 < n && is_ident_start(b[i + 1]) {
            let end = scan_ident(b, i + 1, false);
            buf.push(i, end, "attribute");
            i = end;
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            let group = if matches!(
                w,
                "def" | "defp" | "defmodule" | "defmacro" | "defstruct" | "defimpl" | "defprotocol"
                    | "do" | "end" | "fn" | "if" | "unless" | "else" | "case" | "cond" | "with"
                    | "for" | "try" | "rescue" | "catch" | "after" | "raise" | "alias" | "import"
                    | "require" | "use" | "and" | "or" | "not" | "in" | "when" | "receive"
            ) {
                "keyword"
            } else if matches!(w, "true" | "false") {
                "boolean"
            } else if w == "nil" {
                "constant"
            } else if is_pascal_case(w) {
                "type"
            } else if next_non_ws(b, end) == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        if is_c_op(c) {
            buf.push(i, i + 1, "operator");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }

    (buf.spans, state)
}

fn lex_r(line: &str) -> Vec<HighlightSpan> {
    let mut buf = LineBuf::new(line);
    let b = buf.b;
    let n = b.len();
    let mut i = 0;

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            buf.push(i, n, "comment");
            break;
        }
        if c == b'"' || c == b'\'' {
            i = scan_quoted_string(&mut buf, i, c, true);
            continue;
        }
        if c.is_ascii_digit() {
            let end = scan_number(b, i);
            buf.push(i, end, "number");
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = scan_ident(b, i, false);
            let w = buf.slice(i, end);
            let group = if matches!(
                w,
                "if" | "else" | "repeat" | "while" | "function" | "for" | "in" | "next" | "break"
                    | "return" | "library" | "require"
            ) {
                "keyword"
            } else if matches!(w, "TRUE" | "FALSE") {
                "boolean"
            } else if matches!(w, "NULL" | "NA" | "NaN" | "Inf") {
                "constant"
            } else if next_non_ws(b, end) == Some(b'(') {
                "function"
            } else {
                ""
            };
            if !group.is_empty() {
                buf.push(i, end, group);
            }
            i = end;
            continue;
        }
        if is_c_punct(c) {
            buf.push(i, i + 1, "punctuation");
            i += 1;
            continue;
        }
        if is_c_op(c) {
            buf.push(i, i + 1, "operator");
            i += 1;
            continue;
        }
        i = next_char_boundary(line, i);
    }
    buf.spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span_texts<'a>(line: &'a str, spans: &[HighlightSpan]) -> Vec<(&'a str, String)> {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        spans
            .iter()
            .map(|s| {
                let b0 = chars.get(s.start).map(|(b, _)| *b).unwrap_or(line.len());
                let b1 = chars.get(s.end).map(|(b, _)| *b).unwrap_or(line.len());
                (&line[b0..b1], s.group.to_string())
            })
            .collect()
    }

    #[test]
    fn detect_filenames_extensions_and_patterns() {
        let reg = LanguageRegistry::builtin();
        assert_eq!(reg.detect(Path::new("src/main.rs")).id, "rust");
        assert_eq!(reg.detect(Path::new("app.tsx")).label, "tsx");
        assert_eq!(reg.detect(Path::new("foo.d.ts")).id, "typescript");
        assert_eq!(reg.detect(Path::new("Dockerfile")).id, "dockerfile");
        assert_eq!(reg.detect(Path::new("Dockerfile.prod")).id, "dockerfile");
        assert_eq!(reg.detect(Path::new(".env.local")).id, "dotenv");
        assert_eq!(reg.detect(Path::new(".env.local")).label, "env");
        assert_eq!(reg.detect(Path::new("Makefile")).id, "makefile");
        assert_eq!(reg.detect(Path::new("Cargo.lock")).id, "toml");
        assert_eq!(reg.detect(Path::new("bun.lock")).id, "jsonc");
        assert_eq!(reg.detect(Path::new("unknown.xyz123")).id, "plain");
    }

    #[test]
    fn by_name_aliases() {
        let reg = LanguageRegistry::builtin();
        assert_eq!(reg.by_name("ts").unwrap().id, "typescript");
        assert_eq!(reg.by_name("rs").unwrap().id, "rust");
        assert_eq!(reg.by_name("py").unwrap().id, "python");
        assert_eq!(reg.by_name("sh").unwrap().id, "bash");
        assert_eq!(reg.by_name("yml").unwrap().id, "yaml");
        assert_eq!(reg.by_name("c++").unwrap().id, "cpp");
        assert!(reg.by_name("nonexistent_lang_xyz").is_none());
    }

    #[test]
    fn rust_multiline_comments_and_raw_strings() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("rust").unwrap();
        let src = "/* outer /* nested */\nstill comment */\nlet s = r#\"hello\nworld\"#;\nfn foo() -> usize { 42 }";
        let hl = highlight(&reg, &lang, src);
        assert_eq!(hl.lines.len(), 5);
        assert_eq!(hl.lines[0][0].group, "comment");
        assert_eq!(hl.lines[1][0].group, "comment");
        assert!(hl.lines[2].iter().any(|s| s.group == "keyword"));
        assert!(hl.lines[2].iter().any(|s| s.group == "string"));
        assert_eq!(hl.lines[3][0].group, "string");
        let last = span_texts("fn foo() -> usize { 42 }", &hl.lines[4]);
        assert!(last.contains(&("fn", "keyword".into())));
        assert!(last.contains(&("foo", "function".into())));
        assert!(last.contains(&("usize", "type".into())));
        assert!(last.contains(&("42", "number".into())));
    }

    #[test]
    fn typescript_jsx_and_template_strings() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("tsx").unwrap();
        let src = "const x = `hi ${name}`;\nexport function App() { return <div className=\"a\" />; }";
        let hl = highlight(&reg, &lang, src);
        let l0 = span_texts("const x = `hi ${name}`;", &hl.lines[0]);
        assert!(l0.contains(&("const", "keyword".into())));
        assert!(l0.iter().any(|(_, g)| g == "string"));
        assert!(l0.iter().any(|(_, g)| g == "embedded"));
        let l1 = span_texts("export function App() { return <div className=\"a\" />; }", &hl.lines[1]);
        assert!(l1.contains(&("div", "tag".into())));
        assert!(l1.contains(&("App", "constructor".into())));
    }

    #[test]
    fn markdown_fenced_code_highlights_inner_language() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("md").unwrap();
        let src = "# Title\n```rust\nlet x = 1;\n```\n- item";
        let hl = highlight(&reg, &lang, src);
        assert_eq!(hl.lines[0][0].group, "markup.heading");
        assert!(hl.lines[2].iter().any(|s| s.group == "keyword"));
        assert!(hl.lines[2].iter().any(|s| s.group == "number"));
        assert_eq!(hl.lines[4][0].group, "markup.list");
    }

    #[test]
    fn extension_patterns_overlay_and_later_wins() {
        let mut reg = LanguageRegistry::builtin();
        reg.register(&LanguageContribution {
            id: "mylang".into(),
            extensions: vec![".myl".into()],
            patterns: vec![
                PatternRule { group: "variable".into(), re: r"\b[a-z]+\b".into(), flags: Some("g".into()) },
                PatternRule { group: "keyword".into(), re: r"\bdef\b".into(), flags: Some("g".into()) },
            ],
            ..LanguageContribution::default()
        });
        let lang = reg.detect(Path::new("test.myl"));
        assert_eq!(lang.id, "mylang");
        let hl = highlight(&reg, &lang, "def foo");
        let toks = span_texts("def foo", &hl.lines[0]);
        assert_eq!(toks, vec![("def", "keyword".into()), ("foo", "variable".into())]);
    }

    #[test]
    fn register_merges_without_dropping_builtin_extensions() {
        let mut reg = LanguageRegistry::builtin();
        reg.register(&LanguageContribution {
            id: "rust".into(),
            line_comment: Some("//".into()),
            ..LanguageContribution::default()
        });
        assert_eq!(reg.detect(Path::new("lib.rs")).id, "rust");
    }

    #[test]
    fn incremental_cache_matches_full_highlight() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("rust").unwrap();
        let mut cache = HighlightCache::new();
        let mut lines: Vec<String> = vec![
            "fn a() {".into(),
            "  let x = 1;".into(),
            "  let y = 2;".into(),
            "}".into(),
        ];
        let h1 = cache.highlight(&reg, &lang, 1, &lines).clone();
        assert_eq!(h1, highlight(&reg, &lang, &lines.join("\n")));

        // Open a block comment on line 1, changing lines 2 & 3!
        lines[1] = "  /* start".into();
        let h2 = cache.highlight(&reg, &lang, 2, &lines).clone();
        assert_eq!(h2, highlight(&reg, &lang, &lines.join("\n")));
        assert_eq!(h2.lines[2][0].group, "comment");

        // Close it again
        lines[1] = "  /* closed */".into();
        let h3 = cache.highlight(&reg, &lang, 3, &lines).clone();
        assert_eq!(h3, highlight(&reg, &lang, &lines.join("\n")));
        assert!(h3.lines[2].iter().any(|s| s.group == "keyword"));
    }

    #[test]
    fn unicode_char_indices_accurate() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("python").unwrap();
        let src = "x = \"héllo 🚀\" # cmt";
        let hl = highlight(&reg, &lang, src);
        let toks = span_texts(src, &hl.lines[0]);
        assert!(toks.contains(&("\"héllo 🚀\"", "string".into())));
        assert!(toks.contains(&("# cmt", "comment".into())));
    }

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
    fn json_spans_on_a_non_ascii_line_land_on_char_columns() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("json").unwrap();
        let src = r#"{"név": "Grüße \"🚀\"", "n": -1.5, "ok": true}"#;
        let toks = span_texts(src, &highlight(&reg, &lang, src).lines[0]);
        assert!(toks.contains(&("\"név\"", "property".into())), "{toks:?}");
        assert!(toks.contains(&("\\\"", "escape".into())), "{toks:?}");
        assert!(toks.contains(&("-1.5", "number".into())), "{toks:?}");
        assert!(toks.contains(&("true", "boolean".into())), "{toks:?}");
    }

    /// A one-line minified JSON with any non-ASCII char used to cost O(len) per span.
    #[test]
    fn long_non_ascii_line_lexes_in_linear_time() {
        let reg = LanguageRegistry::builtin();
        let lang = reg.by_name("json").unwrap();
        let record = r#"{"id": 12345, "title": "Grüße", "tags": ["a", "b"], "ok": true},"#;
        let line = format!("[{}]", record.repeat(2 * 1024 * 1024 / record.len()));
        let started = std::time::Instant::now();
        let spans = highlight(&reg, &lang, &line).lines.remove(0);
        assert!(spans.len() > 100_000);
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "took {:?}", started.elapsed());
    }
}
