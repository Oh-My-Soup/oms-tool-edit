//! Pure-Rust, zero-unsafe structural block resolver for `PUT N*:`, `PUT >N*:`, and `CUT N*`.
//!
//! Supports:
//! - Brace-delimited languages (Rust, JS/TS, C/C++, Go, Java, C#, Kotlin, Swift, Zig, CSS, JSON, etc.)
//!   with comment, string, template-literal, Rust raw-string, and Rust lifetime lexing, token-level
//!   attribute/decorator/doc-comment attachment (never skipping declarations on the same line),
//!   parameter-list `{}` exclusion (TypeScript object-type parameters), and compound-statement
//!   continuation (`else`, `catch`, `finally`).
//! - Indentation-delimited languages (Python, YAML, Nim, CoffeeScript) with `@decorator` attachment,
//!   indentation-neutral comment lines, and multi-line parenthesized signature tracking.
//! - Markdown ATX heading sections and fenced code blocks.

use crate::error::{EditError, Rejection};
use crate::hash::split_addressable_file_lines;
use crate::types::{
    Anchor, BlockMode, BlockOpKind, BlockResolution, BlockSpan, Cursor, Edit, PasteTarget,
};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangFamily {
    Markdown,
    Python,
    Yaml,
    Rust,
    BraceGeneric,
}

fn detect_lang(path: &str) -> LangFamily {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md" | "markdown" | "mdx") => LangFamily::Markdown,
        Some("py" | "pyi" | "pyw" | "nim" | "coffee") => LangFamily::Python,
        Some("yml" | "yaml") => LangFamily::Yaml,
        Some("rs") => LangFamily::Rust,
        _ => LangFamily::BraceGeneric,
    }
}

/// Resolve a multi-line structural block starting at 1-indexed `anchor_line`.
pub fn resolve_block_at(path: &str, lf_text: &str, anchor_line: u32) -> Result<BlockSpan, EditError> {
    let lines = split_addressable_file_lines(lf_text);
    let total = lines.len();
    if anchor_line == 0 || (anchor_line as usize) > total {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {anchor_line} does not exist (file has {total} lines)."),
        ));
    }

    let idx = (anchor_line - 1) as usize;
    let trimmed = lines[idx].trim();
    if trimmed.is_empty() {
        return Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {anchor_line} is blank and cannot anchor a `*` block. Anchor the block's opener line or use `PUT N.=M:` / `PUT >N:`."
            ),
        ));
    }

    if is_structural_closer_line(trimmed) {
        let hint = find_enclosing_hint(path, &lines, anchor_line);
        return Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {anchor_line} (`{trimmed}`) is a closing delimiter, not a block opener.{hint}"
            ),
        ));
    }

    let lang = detect_lang(path);
    let resolved = match lang {
        LangFamily::Markdown => resolve_markdown_block(&lines, idx),
        LangFamily::Python => resolve_python_block(&lines, idx),
        LangFamily::Yaml => resolve_yaml_block(&lines, idx),
        LangFamily::Rust => resolve_brace_block(&lines, idx, true),
        LangFamily::BraceGeneric => resolve_brace_block(&lines, idx, false),
    };

    match resolved {
        Ok(span) if span.end > span.start => Ok(span),
        Ok(span) => Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {} is a single-line construct (`{}`); `*` requires a multi-line block. Use `PUT {0}.={0}:` or `CUT {0}.={0}` instead.",
                span.start,
                lines[(span.start - 1) as usize].trim()
            ),
        )),
        Err(reason) => {
            let hint = find_enclosing_hint(path, &lines, anchor_line);
            Err(EditError::rejected(
                Rejection::UnresolvedBlock,
                format!("Line {anchor_line} does not open a multi-line block: {reason}{hint}"),
            ))
        }
    }
}

/// Resolve all `Edit::Block` and `Edit::CutBlock` operations in `edits` into concrete
/// `Insert`/`Delete`/`Cut`/`Paste` edits and record their [`BlockResolution`] metadata.
pub fn resolve_block_edits(
    path: &str,
    lf_text: &str,
    edits: &[Edit],
) -> Result<(Vec<Edit>, Vec<BlockResolution>), EditError> {
    let mut out = Vec::with_capacity(edits.len());
    let mut resolutions = Vec::new();

    for edit in edits {
        match edit {
            Edit::Block {
                anchor,
                mode,
                lines,
                register,
            } => {
                let span = resolve_block_at(path, lf_text, anchor.line)?;
                let is_paste = lines.is_empty();
                let op = if is_paste {
                    BlockOpKind::Paste
                } else {
                    BlockOpKind::Put
                };
                resolutions.push(BlockResolution {
                    anchor_line: anchor.line,
                    start: span.start,
                    end: span.end,
                    kind: span.kind,
                    op,
                    mode: *mode,
                });

                match (*mode, is_paste) {
                    (BlockMode::Replace, true) => {
                        out.push(Edit::Paste {
                            at: PasteTarget::Span {
                                start: Anchor::new(span.start),
                                end: Anchor::new(span.end),
                            },
                            register: register.clone(),
                        });
                    }
                    (BlockMode::InsertAfter, true) => {
                        out.push(Edit::Paste {
                            at: PasteTarget::Gap {
                                cursor: Cursor::AfterAnchor(Anchor::new(span.end)),
                            },
                            register: register.clone(),
                        });
                    }
                    (BlockMode::Replace, false) => {
                        for row in lines {
                            out.push(Edit::Insert {
                                cursor: Cursor::BeforeAnchor(Anchor::new(span.start)),
                                text: row.clone(),
                                replacement: true,
                                index: 0,
                            });
                        }
                        for line_no in span.start..=span.end {
                            out.push(Edit::Delete {
                                anchor: Anchor::new(line_no),
                                index: 0,
                            });
                        }
                    }
                    (BlockMode::InsertAfter, false) => {
                        for row in lines {
                            out.push(Edit::Insert {
                                cursor: Cursor::AfterAnchor(Anchor::new(span.end)),
                                text: row.clone(),
                                replacement: false,
                                index: 0,
                            });
                        }
                    }
                }
            }
            Edit::CutBlock { anchor, register } => {
                let span = resolve_block_at(path, lf_text, anchor.line)?;
                resolutions.push(BlockResolution {
                    anchor_line: anchor.line,
                    start: span.start,
                    end: span.end,
                    kind: span.kind,
                    op: BlockOpKind::Cut,
                    mode: BlockMode::Replace,
                });
                out.push(Edit::Cut {
                    start: Anchor::new(span.start),
                    end: Anchor::new(span.end),
                    register: register.clone(),
                });
            }
            other => out.push(other.clone()),
        }
    }

    let mut consumed = std::collections::BTreeSet::new();
    for edit in &out {
        match edit {
            Edit::Delete { anchor, .. } => {
                if !consumed.insert(anchor.line) {
                    return Err(EditError::rejected(
                        Rejection::Overlap,
                        format!(
                            "Resolved block edits overlap on line {}. Split or tighten overlapping operations.",
                            anchor.line
                        ),
                    ));
                }
            }
            Edit::Cut { start, end, .. }
            | Edit::Paste {
                at: PasteTarget::Span { start, end },
                ..
            } => {
                for line in start.line..=end.line {
                    if !consumed.insert(line) {
                        return Err(EditError::rejected(
                            Rejection::Overlap,
                            format!(
                                "Resolved block edits overlap on line {line}. Split or tighten overlapping operations."
                            ),
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    Ok((out, resolutions))
}

fn is_structural_closer_line(trimmed: &str) -> bool {
    let stripped = trimmed.strip_suffix([';', ',']).unwrap_or(trimmed);
    !stripped.is_empty()
        && stripped
            .bytes()
            .all(|b| matches!(b, b'}' | b']' | b')'))
}

fn find_enclosing_hint(path: &str, lines: &[&str], anchor_line: u32) -> String {
    let lang = detect_lang(path);
    let mut best: Option<BlockSpan> = None;
    for candidate in 1..anchor_line {
        let idx = (candidate - 1) as usize;
        if lines[idx].trim().is_empty() || is_structural_closer_line(lines[idx].trim()) {
            continue;
        }
        let span = match lang {
            LangFamily::Markdown => resolve_markdown_block(lines, idx).ok(),
            LangFamily::Python => resolve_python_block(lines, idx).ok(),
            LangFamily::Yaml => resolve_yaml_block(lines, idx).ok(),
            LangFamily::Rust => resolve_brace_block(lines, idx, true).ok(),
            LangFamily::BraceGeneric => resolve_brace_block(lines, idx, false).ok(),
        };
        if let Some(sp) = span {
            if sp.start < anchor_line && sp.end >= anchor_line && sp.end > sp.start {
                let is_tighter = best.is_none_or(|prev| {
                    (sp.end - sp.start) < (prev.end - prev.start)
                        || ((sp.end - sp.start) == (prev.end - prev.start) && sp.start > prev.start)
                });
                if is_tighter {
                    best = Some(sp);
                }
            }
        }
    }
    if let Some(sp) = best {
        format!(
            " Enclosing {} spans lines {}.={}. Use `PUT {}*:` to replace it or `PUT {}.={}:` for an explicit range.",
            sp.kind, sp.start, sp.end, sp.start, anchor_line, anchor_line
        )
    } else {
        format!(" Use `PUT {anchor_line}.={anchor_line}:` for an explicit line range.")
    }
}

// ============================================================================
// Markdown Blocks (ATX headings + fenced code blocks)
// ============================================================================

fn markdown_heading_level(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
        Some(hashes)
    } else {
        None
    }
}

fn markdown_fence_marker(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    (count >= 3).then_some((first, count))
}

fn resolve_markdown_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let mut active_fence: Option<(u8, usize)> = None;
    for line in lines.iter().take(start_idx) {
        if let Some((ch, min_len)) = active_fence {
            if let Some((c, n)) = markdown_fence_marker(line) {
                if c == ch && n >= min_len && line.trim()[n..].trim().is_empty() {
                    active_fence = None;
                }
            }
        } else if let Some(fence) = markdown_fence_marker(line) {
            active_fence = Some(fence);
        }
    }

    if active_fence.is_some() {
        return Err("line is inside a fenced code block".to_owned());
    }

    if let Some((ch, min_len)) = markdown_fence_marker(lines[start_idx]) {
        for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
            if let Some((c, n)) = markdown_fence_marker(line) {
                if c == ch && n >= min_len && line.trim()[n..].trim().is_empty() {
                    return Ok(BlockSpan {
                        start: (start_idx + 1) as u32,
                        end: (i + 1) as u32,
                        kind: "fenced_code_block",
                    });
                }
            }
        }
        return Err("unterminated fenced code block".to_owned());
    }

    let Some(level) = markdown_heading_level(lines[start_idx]) else {
        return Err("expected a Markdown heading (`# ...`) or fenced code block opener".to_owned());
    };

    let mut fence: Option<(u8, usize)> = None;
    let mut end_idx = lines.len().saturating_sub(1);
    for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
        if let Some((ch, min_len)) = fence {
            if let Some((c, n)) = markdown_fence_marker(line) {
                if c == ch && n >= min_len && line.trim()[n..].trim().is_empty() {
                    fence = None;
                }
            }
            continue;
        }
        if let Some(f) = markdown_fence_marker(line) {
            fence = Some(f);
            continue;
        }
        if let Some(next_level) = markdown_heading_level(line) {
            if next_level <= level {
                end_idx = i.saturating_sub(1);
                break;
            }
        }
    }

    while end_idx > start_idx && lines[end_idx].trim().is_empty() {
        end_idx -= 1;
    }

    Ok(BlockSpan {
        start: (start_idx + 1) as u32,
        end: (end_idx + 1) as u32,
        kind: "markdown_section",
    })
}

// ============================================================================
// Indentation-Scoped Blocks (Python / YAML)
// ============================================================================

fn leading_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn resolve_python_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let base_indent = leading_indent(lines[start_idx]);
    let mut header_idx = start_idx;

    while header_idx < lines.len() && lines[header_idx].trim_start().starts_with('@') {
        if leading_indent(lines[header_idx]) != base_indent {
            break;
        }
        header_idx = advance_past_python_delimiters(lines, header_idx);
        header_idx += 1;
        while header_idx < lines.len() {
            let t = lines[header_idx].trim();
            if t.is_empty() || t.starts_with('#') {
                header_idx += 1;
            } else {
                break;
            }
        }
    }

    if header_idx >= lines.len() {
        return Err("decorator has no following declaration".to_owned());
    }

    let sig_end = advance_past_python_delimiters(lines, header_idx);
    let header_code = strip_python_comment(lines[sig_end]).trim_end();
    if !header_code.ends_with(':') {
        return Err("statement does not open an indented suite (`:`)".to_owned());
    }

    let mut end_idx = sig_end;
    let mut saw_body = false;
    let mut i = sig_end + 1;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        // Blank lines AND comment-only lines are indentation-neutral in Python!
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = leading_indent(lines[i]);
        if indent > base_indent {
            saw_body = true;
            let next_i = advance_past_python_delimiters(lines, i);
            end_idx = next_i;
            i = next_i + 1;
        } else {
            break;
        }
    }

    if !saw_body {
        return Err("suite header has no indented body lines".to_owned());
    }

    Ok(BlockSpan {
        start: (start_idx + 1) as u32,
        end: (end_idx + 1) as u32,
        kind: "indented_block",
    })
}

fn advance_past_python_delimiters(lines: &[&str], start_idx: usize) -> usize {
    let mut depth: i32 = 0;
    let mut triple_quote: Option<[u8; 3]> = None;

    for (idx, line) in lines.iter().enumerate().skip(start_idx) {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if let Some(tq) = triple_quote {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if i + 3 <= bytes.len() && bytes[i..i + 3] == tq {
                    triple_quote = None;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }

            match bytes[i] {
                b'#' => break,
                b'"' | b'\'' => {
                    let q = bytes[i];
                    if i + 3 <= bytes.len() && bytes[i + 1] == q && bytes[i + 2] == q {
                        triple_quote = Some([q, q, q]);
                        i += 3;
                    } else {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\\' {
                                i += 2;
                            } else if bytes[i] == q {
                                i += 1;
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth = (depth - 1).max(0);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        if depth == 0 && triple_quote.is_none() {
            return idx;
        }
    }
    lines.len().saturating_sub(1)
}

fn strip_python_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = in_quote {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                in_quote = Some(bytes[i]);
                i += 1;
            }
            b'#' => return &line[..i],
            _ => i += 1,
        }
    }
    line
}

fn resolve_yaml_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let base_indent = leading_indent(lines[start_idx]);
    let trimmed = lines[start_idx].trim();
    if trimmed.starts_with('#') {
        return Err("comment line does not open a YAML block".to_owned());
    }
    let mut end_idx = start_idx;
    let mut saw_child = false;
    for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if leading_indent(line) > base_indent {
            saw_child = true;
            end_idx = i;
        } else {
            break;
        }
    }
    if !saw_child {
        return Err("YAML entry has no indented child lines".to_owned());
    }
    Ok(BlockSpan {
        start: (start_idx + 1) as u32,
        end: (end_idx + 1) as u32,
        kind: "yaml_block",
    })
}

// ============================================================================
// Brace-Delimited Languages (Rust, JS/TS, C/C++, Go, Java, CSS, JSON, ...)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexState {
    Normal,
    BlockComment { depth: usize },
    DoubleQuote,
    SingleQuote,
    Backtick,
    RustRawString { hashes: usize },
}

/// Token-level scanner advancing past leading attributes (`#[...]`, `#![...]`), `@decorator(...)`,
/// `///` doc comments, and `/** ... */` doc comments WITHOUT discarding declarations that appear
/// on the same line (e.g. `#[inline] fn first() {}`).
///
/// Returns `(line_idx, byte_col)` where the actual declaration starts.
fn skip_leading_annotations(
    lines: &[&str],
    start_idx: usize,
    is_rust: bool,
) -> Result<(usize, usize), String> {
    let mut line_idx = start_idx;
    let mut col = 0usize;

    loop {
        if line_idx >= lines.len() {
            return Err("leading attribute/comment has no following block".to_owned());
        }
        let line = lines[line_idx];
        let bytes = line.as_bytes();
        while col < bytes.len() && bytes[col].is_ascii_whitespace() {
            col += 1;
        }
        if col >= bytes.len() {
            line_idx += 1;
            col = 0;
            continue;
        }
        let rest = &line[col..];

        // Line doc-comment (`///` or `//!`) consumes rest of line.
        if rest.starts_with("///") || (is_rust && rest.starts_with("//!")) {
            line_idx += 1;
            col = 0;
            continue;
        }

        // Block doc-comment `/** ... */` consumes strictly up to its matching `*/`.
        if rest.starts_with("/**") {
            let mut cdepth = 1usize;
            col += 2;
            'doc: loop {
                let b = lines[line_idx].as_bytes();
                while col < b.len() {
                    if is_rust && col + 1 < b.len() && b[col] == b'/' && b[col + 1] == b'*' {
                        cdepth += 1;
                        col += 2;
                    } else if col + 1 < b.len() && b[col] == b'*' && b[col + 1] == b'/' {
                        cdepth -= 1;
                        col += 2;
                        if cdepth == 0 {
                            break 'doc;
                        }
                    } else {
                        col += 1;
                    }
                }
                line_idx += 1;
                col = 0;
                if line_idx >= lines.len() {
                    return Err("unterminated doc comment".to_owned());
                }
            }
            continue;
        }

        // Rust attribute `#[...]` / `#![...]` consumes strictly through its matching `]`.
        if is_rust && (rest.starts_with("#[") || rest.starts_with("#![")) {
            let bracket_start = if rest.starts_with("#![") { col + 2 } else { col + 1 };
            let mut bdepth = 1i32;
            col = bracket_start + 1;
            let mut in_str = false;
            'attr: loop {
                let b = lines[line_idx].as_bytes();
                while col < b.len() {
                    if in_str {
                        if b[col] == b'\\' {
                            col += 2;
                            continue;
                        }
                        if b[col] == b'"' {
                            in_str = false;
                        }
                        col += 1;
                        continue;
                    }
                    match b[col] {
                        b'"' => {
                            in_str = true;
                            col += 1;
                        }
                        b'[' => {
                            bdepth += 1;
                            col += 1;
                        }
                        b']' => {
                            bdepth -= 1;
                            col += 1;
                            if bdepth == 0 {
                                break 'attr;
                            }
                        }
                        _ => col += 1,
                    }
                }
                line_idx += 1;
                col = 0;
                if line_idx >= lines.len() {
                    return Err("unterminated Rust attribute".to_owned());
                }
            }
            continue;
        }

        // JS/TS/Java/Kotlin `@Decorator` or `@Decorator(...)`
        if !is_rust && rest.starts_with('@') {
            col += 1;
            let b = lines[line_idx].as_bytes();
            while col < b.len()
                && (b[col].is_ascii_alphanumeric() || b[col] == b'_' || b[col] == b'.')
            {
                col += 1;
            }
            if col < b.len() && b[col] == b'(' {
                let mut pdepth = 1i32;
                col += 1;
                let mut in_str: Option<u8> = None;
                'dec: loop {
                    let lb = lines[line_idx].as_bytes();
                    while col < lb.len() {
                        if let Some(q) = in_str {
                            if lb[col] == b'\\' {
                                col += 2;
                                continue;
                            }
                            if lb[col] == q {
                                in_str = None;
                            }
                            col += 1;
                            continue;
                        }
                        match lb[col] {
                            b'"' | b'\'' | b'`' => {
                                in_str = Some(lb[col]);
                                col += 1;
                            }
                            b'(' => {
                                pdepth += 1;
                                col += 1;
                            }
                            b')' => {
                                pdepth -= 1;
                                col += 1;
                                if pdepth == 0 {
                                    break 'dec;
                                }
                            }
                            _ => col += 1,
                        }
                    }
                    line_idx += 1;
                    col = 0;
                    if line_idx >= lines.len() {
                        return Err("unterminated decorator arguments".to_owned());
                    }
                }
            }
            continue;
        }

        return Ok((line_idx, col));
    }
}

/// Check if a continuation keyword (`else`, `catch`, `finally`) follows a closed `}` block,
/// either later on the same closing line or at the start of the next non-blank line.
fn find_continuation_clause(lines: &[&str], close_line: usize, after_col: usize) -> Option<(usize, usize)> {
    // 1. Check remainder of the closing line first.
    let tail = &lines[close_line][after_col..];
    let trimmed_tail = tail.trim_start();
    if !trimmed_tail.is_empty() && !trimmed_tail.starts_with("//") {
        let offset = tail.len() - trimmed_tail.len();
        if starts_with_continuation_keyword(trimmed_tail) {
            return Some((close_line, after_col + offset));
        }
        return None;
    }

    // 2. Peek next non-blank line (for Allman-style `}\nelse {` or `}\ncatch (e) {`).
    let mut next_idx = close_line + 1;
    while next_idx < lines.len() {
        let t = lines[next_idx].trim_start();
        if t.is_empty() {
            next_idx += 1;
            continue;
        }
        if starts_with_continuation_keyword(t) {
            let offset = lines[next_idx].len() - t.len();
            return Some((next_idx, offset));
        }
        break;
    }
    None
}

fn starts_with_continuation_keyword(s: &str) -> bool {
    for kw in ["else", "catch", "finally"] {
        if let Some(after) = s.strip_prefix(kw) {
            if after.is_empty()
                || !(after.as_bytes()[0].is_ascii_alphanumeric() || after.as_bytes()[0] == b'_')
            {
                return true;
            }
        }
    }
    false
}

fn resolve_brace_block(
    lines: &[&str],
    start_idx: usize,
    is_rust: bool,
) -> Result<BlockSpan, String> {
    let (mut scan_line, mut scan_col) = skip_leading_annotations(lines, start_idx, is_rust)?;

    loop {
        let (end_line, after_col, kind) =
            scan_single_delimited_block(lines, scan_line, scan_col, is_rust)?;

        // Only continue compound clauses (`else`, `catch`, `finally`) on `{ ... }` blocks!
        if kind == "brace_block" {
            if let Some((cont_line, cont_col)) = find_continuation_clause(lines, end_line, after_col)
            {
                scan_line = cont_line;
                scan_col = cont_col;
                continue;
            }
        }
        return Ok(BlockSpan {
            start: (start_idx + 1) as u32,
            end: (end_line + 1) as u32,
            kind,
        });
    }
}

/// Scan from `(scan_idx, initial_col)` to find one opening `{` (or `[` at `paren_depth == 0`)
/// and match it to its closing delimiter, returning `(end_line_idx, col_after_closer, kind)`.
fn scan_single_delimited_block(
    lines: &[&str],
    scan_idx: usize,
    initial_col: usize,
    is_rust: bool,
) -> Result<(usize, usize, &'static str), String> {
    let mut lex = LexState::Normal;
    let mut open_delim: Option<(u8, u8)> = None;
    let mut depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let max_header_lines = 40usize;

    for (line_idx, line) in lines.iter().enumerate().skip(scan_idx) {
        if open_delim.is_none()
            && line_idx > scan_idx
            && paren_depth == 0
            && lex == LexState::Normal
            && line.trim().is_empty()
        {
            return Err("statement ended before opening a `{ ... }` block".to_owned());
        }
        let bytes = line.as_bytes();
        let mut i = if line_idx == scan_idx { initial_col } else { 0 };
        while i < bytes.len() {
            match lex {
                LexState::Normal => {
                    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                        break;
                    }
                    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        lex = LexState::BlockComment { depth: 1 };
                        i += 2;
                        continue;
                    }
                    if is_rust {
                        if let Some((adv, hashes)) = try_start_rust_raw_string(bytes, i) {
                            lex = LexState::RustRawString { hashes };
                            i += adv;
                            continue;
                        }
                    }
                    if bytes[i] == b'"' {
                        lex = LexState::DoubleQuote;
                        i += 1;
                        continue;
                    }
                    if !is_rust && bytes[i] == b'`' {
                        lex = LexState::Backtick;
                        i += 1;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        if is_rust {
                            if let Some(end_char) = try_skip_rust_char_literal(bytes, i) {
                                i = end_char;
                                continue;
                            }
                            i += 1;
                            continue;
                        } else {
                            lex = LexState::SingleQuote;
                            i += 1;
                            continue;
                        }
                    }

                    let b = bytes[i];
                    if open_delim.is_none() {
                        if b == b'(' {
                            paren_depth += 1;
                        } else if b == b')' {
                            paren_depth = (paren_depth - 1).max(0);
                        } else if b == b';' && paren_depth == 0 {
                            return Err(
                                "statement terminates with `;` before opening a `{ ... }` block"
                                    .to_owned(),
                            );
                        } else if (b == b'}' || b == b']') && paren_depth == 0 {
                            return Err(
                                "encountered closing delimiter before opening a `{ ... }` block"
                                    .to_owned(),
                            );
                        } else if b == b'{' && paren_depth == 0 {
                            // Ignore `{ ... }` object-type annotations inside `(...)` parameter lists!
                            open_delim = Some((b'{', b'}'));
                            depth = 1;
                        } else if b == b'[' && paren_depth == 0 && line_idx == scan_idx {
                            open_delim = Some((b'[', b']'));
                            depth = 1;
                        }
                    } else if let Some((open_b, close_b)) = open_delim {
                        if b == open_b {
                            depth += 1;
                        } else if b == close_b {
                            depth -= 1;
                            if depth == 0 {
                                let kind = if open_b == b'{' {
                                    "brace_block"
                                } else {
                                    "bracket_block"
                                };
                                return Ok((line_idx, i + 1, kind));
                            }
                        }
                    }
                    i += 1;
                }
                LexState::BlockComment { depth: cdepth } => {
                    if is_rust && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        lex = LexState::BlockComment { depth: cdepth + 1 };
                        i += 2;
                    } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        if cdepth <= 1 {
                            lex = LexState::Normal;
                        } else {
                            lex = LexState::BlockComment { depth: cdepth - 1 };
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                LexState::DoubleQuote => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        lex = LexState::Normal;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::SingleQuote => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'\'' {
                        lex = LexState::Normal;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::Backtick => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'`' {
                        lex = LexState::Normal;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                LexState::RustRawString { hashes } => {
                    if bytes[i] == b'"' {
                        let mut matched = 0usize;
                        while matched < hashes
                            && i + 1 + matched < bytes.len()
                            && bytes[i + 1 + matched] == b'#'
                        {
                            matched += 1;
                        }
                        if matched == hashes {
                            lex = LexState::Normal;
                            i += 1 + hashes;
                            continue;
                        }
                    }
                    i += 1;
                }
            }
        }

        if open_delim.is_none() && (line_idx - scan_idx) >= max_header_lines {
            return Err("no opening `{` found within declaration header".to_owned());
        }
    }

    if open_delim.is_some() {
        Err("unbalanced block delimiter before end of file".to_owned())
    } else {
        Err("no opening `{` found for statement".to_owned())
    }
}

fn try_start_rust_raw_string(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    let mut pos = i;
    if bytes[pos] == b'b' || bytes[pos] == b'c' {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'r' {
        return None;
    }
    pos += 1;
    let mut hashes = 0usize;
    while pos < bytes.len() && bytes[pos] == b'#' {
        hashes += 1;
        pos += 1;
    }
    if pos < bytes.len() && bytes[pos] == b'"' {
        Some((pos + 1 - i, hashes))
    } else {
        None
    }
}

fn try_skip_rust_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 2 >= bytes.len() || bytes[i] != b'\'' {
        return None;
    }
    if bytes[i + 1] == b'\\' {
        let mut p = i + 2;
        if p >= bytes.len() {
            return None;
        }
        p += 1;
        while p < bytes.len() && bytes[p] != b'\'' && (p - i) <= 12 {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'\'' {
            return Some(p + 1);
        }
        return None;
    }
    let rest = std::str::from_utf8(&bytes[i + 1..]).ok()?;
    let ch = rest.chars().next()?;
    let next_pos = i + 1 + ch.len_utf8();
    if next_pos < bytes.len() && bytes[next_pos] == b'\'' {
        Some(next_pos + 1)
    } else {
        None
    }
}
