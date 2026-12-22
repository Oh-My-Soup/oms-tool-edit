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

use std::path::Path;

use crate::{
    error::{EditError, Rejection},
    hash::split_addressable_file_lines,
    types::{
        Anchor, BlockMode, BlockOpKind, BlockResolution, BlockSpan, Cursor, Edit, PasteTarget,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangFamily {
    Markdown,
    Python,
    Yaml,
    Rust,
    BraceGeneric,
}

fn idx_to_line_no(idx: usize) -> u32 {
    u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX)
}

fn detect_lang(path: &str) -> LangFamily {
    let ext = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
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
pub fn resolve_block_at(
    path: &str,
    lf_text: &str,
    anchor_line: u32,
) -> Result<BlockSpan, EditError> {
    let lines = split_addressable_file_lines(lf_text);
    let total = lines.len();
    let Some(idx) = anchor_line.checked_sub(1).map(|zero| zero as usize) else {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {anchor_line} does not exist (file has {total} lines)."),
        ));
    };
    let Some(&anchor_text) = lines.get(idx) else {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {anchor_line} does not exist (file has {total} lines)."),
        ));
    };

    let trimmed = anchor_text.trim();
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
                span.start
                    .checked_sub(1)
                    .and_then(|zero| lines.get(zero as usize))
                    .copied()
                    .unwrap_or("")
                    .trim()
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
            .all(|byte| matches!(byte, b'}' | b']' | b')'))
}

fn find_enclosing_hint(path: &str, lines: &[&str], anchor_line: u32) -> String {
    let lang = detect_lang(path);
    let mut best: Option<BlockSpan> = None;
    for candidate in 1..anchor_line {
        let idx = (candidate - 1) as usize;
        let Some(&cand_line) = lines.get(idx) else {
            continue;
        };
        let cand_trimmed = cand_line.trim();
        if cand_trimmed.is_empty() || is_structural_closer_line(cand_trimmed) {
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
    let hashes = trimmed.bytes().take_while(|&byte| byte == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed.get(hashes..).unwrap_or("");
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
    let count = trimmed.bytes().take_while(|&byte| byte == first).count();
    (count >= 3).then_some((first, count))
}

fn is_closing_fence(line: &str, fence_ch: u8, min_len: usize) -> bool {
    let Some((marker_ch, count)) = markdown_fence_marker(line) else {
        return false;
    };
    marker_ch == fence_ch
        && count >= min_len
        && line
            .trim()
            .get(count..)
            .is_some_and(|tail| tail.trim().is_empty())
}

fn resolve_markdown_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let &start_line = lines
        .get(start_idx)
        .ok_or_else(|| "line out of range".to_owned())?;

    let mut active_fence: Option<(u8, usize)> = None;
    for line in lines.iter().take(start_idx) {
        if let Some((ch, min_len)) = active_fence {
            if is_closing_fence(line, ch, min_len) {
                active_fence = None;
            }
        } else if let Some(fence) = markdown_fence_marker(line) {
            active_fence = Some(fence);
        }
    }

    if active_fence.is_some() {
        return Err("line is inside a fenced code block".to_owned());
    }

    if let Some((ch, min_len)) = markdown_fence_marker(start_line) {
        for (row_idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
            if is_closing_fence(line, ch, min_len) {
                return Ok(BlockSpan {
                    start: idx_to_line_no(start_idx),
                    end: idx_to_line_no(row_idx),
                    kind: "fenced_code_block",
                });
            }
        }
        return Err("unterminated fenced code block".to_owned());
    }

    let Some(level) = markdown_heading_level(start_line) else {
        return Err("expected a Markdown heading (`# ...`) or fenced code block opener".to_owned());
    };

    let mut fence: Option<(u8, usize)> = None;
    let mut end_idx = lines.len().saturating_sub(1);
    for (row_idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
        if let Some((ch, min_len)) = fence {
            if is_closing_fence(line, ch, min_len) {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = markdown_fence_marker(line) {
            fence = Some(marker);
            continue;
        }
        if let Some(next_level) = markdown_heading_level(line) {
            if next_level <= level {
                end_idx = row_idx.saturating_sub(1);
                break;
            }
        }
    }

    while end_idx > start_idx
        && lines
            .get(end_idx)
            .is_some_and(|line| line.trim().is_empty())
    {
        end_idx -= 1;
    }

    Ok(BlockSpan {
        start: idx_to_line_no(start_idx),
        end: idx_to_line_no(end_idx),
        kind: "markdown_section",
    })
}

// ============================================================================
// Indentation-Scoped Blocks (Python / YAML)
// ============================================================================

fn leading_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for byte in line.bytes() {
        match byte {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn resolve_python_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let &start_line = lines
        .get(start_idx)
        .ok_or_else(|| "line out of range".to_owned())?;
    let base_indent = leading_indent(start_line);
    let mut header_idx = start_idx;

    while let Some(&hline) = lines.get(header_idx) {
        if !hline.trim_start().starts_with('@') || leading_indent(hline) != base_indent {
            break;
        }
        header_idx = advance_past_python_delimiters(lines, header_idx);
        header_idx += 1;
        while let Some(&next_line) = lines.get(header_idx) {
            let trimmed = next_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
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
    let &sig_line = lines
        .get(sig_end)
        .ok_or_else(|| "decorator has no following declaration".to_owned())?;
    let header_code = strip_python_comment(sig_line).trim_end();
    if !header_code.ends_with(':') {
        return Err("statement does not open an indented suite (`:`)".to_owned());
    }

    let mut end_idx = sig_end;
    let mut saw_body = false;
    let mut row_idx = sig_end + 1;
    while let Some(&body_line) = lines.get(row_idx) {
        let trimmed = body_line.trim();
        // Blank lines AND comment-only lines are indentation-neutral in Python!
        if trimmed.is_empty() || trimmed.starts_with('#') {
            row_idx += 1;
            continue;
        }
        let indent = leading_indent(body_line);
        if indent > base_indent {
            saw_body = true;
            let next_i = advance_past_python_delimiters(lines, row_idx);
            end_idx = next_i;
            row_idx = next_i + 1;
        } else {
            break;
        }
    }

    if !saw_body {
        return Err("suite header has no indented body lines".to_owned());
    }

    Ok(BlockSpan {
        start: idx_to_line_no(start_idx),
        end: idx_to_line_no(end_idx),
        kind: "indented_block",
    })
}

fn advance_past_python_delimiters(lines: &[&str], start_idx: usize) -> usize {
    let mut depth: i32 = 0;
    let mut triple_quote: Option<[u8; 3]> = None;

    for (idx, line) in lines.iter().enumerate().skip(start_idx) {
        let bytes = line.as_bytes();
        let mut pos = 0usize;
        while let Some(&byte) = bytes.get(pos) {
            if let Some(tq) = triple_quote {
                if byte == b'\\' {
                    pos += 2;
                    continue;
                }
                if bytes.get(pos..pos + 3) == Some(&tq[..]) {
                    triple_quote = None;
                    pos += 3;
                    continue;
                }
                pos += 1;
                continue;
            }

            match byte {
                b'#' => break,
                b'"' | b'\'' => {
                    let quote = byte;
                    if bytes.get(pos + 1) == Some(&quote) && bytes.get(pos + 2) == Some(&quote) {
                        triple_quote = Some([quote, quote, quote]);
                        pos += 3;
                    } else {
                        pos += 1;
                        while let Some(&inner) = bytes.get(pos) {
                            if inner == b'\\' {
                                pos += 2;
                            } else if inner == quote {
                                pos += 1;
                                break;
                            } else {
                                pos += 1;
                            }
                        }
                    }
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    pos += 1;
                }
                b')' | b']' | b'}' => {
                    depth = (depth - 1).max(0);
                    pos += 1;
                }
                _ => pos += 1,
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
    let mut pos = 0usize;
    let mut in_quote: Option<u8> = None;
    while let Some(&byte) = bytes.get(pos) {
        if let Some(quote) = in_quote {
            if byte == b'\\' {
                pos += 2;
                continue;
            }
            if byte == quote {
                in_quote = None;
            }
            pos += 1;
            continue;
        }
        match byte {
            b'"' | b'\'' => {
                in_quote = Some(byte);
                pos += 1;
            }
            b'#' => return line.get(..pos).unwrap_or(line),
            _ => pos += 1,
        }
    }
    line
}

fn resolve_yaml_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
    let &start_line = lines
        .get(start_idx)
        .ok_or_else(|| "line out of range".to_owned())?;
    let base_indent = leading_indent(start_line);
    let trimmed = start_line.trim();
    if trimmed.starts_with('#') {
        return Err("comment line does not open a YAML block".to_owned());
    }
    let mut end_idx = start_idx;
    let mut saw_child = false;
    for (row_idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
        let row_trimmed = line.trim();
        if row_trimmed.is_empty() || row_trimmed.starts_with('#') {
            continue;
        }
        if leading_indent(line) > base_indent {
            saw_child = true;
            end_idx = row_idx;
        } else {
            break;
        }
    }
    if !saw_child {
        return Err("YAML entry has no indented child lines".to_owned());
    }
    Ok(BlockSpan {
        start: idx_to_line_no(start_idx),
        end: idx_to_line_no(end_idx),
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
        let Some(&line) = lines.get(line_idx) else {
            return Err("leading attribute/comment has no following block".to_owned());
        };
        let bytes = line.as_bytes();
        while bytes.get(col).is_some_and(u8::is_ascii_whitespace) {
            col += 1;
        }
        if col >= bytes.len() {
            line_idx += 1;
            col = 0;
            continue;
        }
        let rest = line.get(col..).unwrap_or("");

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
                let Some(&doc_line) = lines.get(line_idx) else {
                    return Err("unterminated doc comment".to_owned());
                };
                let doc_bytes = doc_line.as_bytes();
                while let Some(&cur) = doc_bytes.get(col) {
                    if is_rust && cur == b'/' && doc_bytes.get(col + 1) == Some(&b'*') {
                        cdepth += 1;
                        col += 2;
                    } else if cur == b'*' && doc_bytes.get(col + 1) == Some(&b'/') {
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
            }
            continue;
        }

        // Rust attribute `#[...]` / `#![...]` consumes strictly through its matching `]`.
        if is_rust && (rest.starts_with("#[") || rest.starts_with("#![")) {
            let bracket_start = if rest.starts_with("#![") {
                col + 2
            } else {
                col + 1
            };
            let mut bdepth = 1i32;
            col = bracket_start + 1;
            let mut in_str = false;
            'attr: loop {
                let Some(&attr_line) = lines.get(line_idx) else {
                    return Err("unterminated Rust attribute".to_owned());
                };
                let attr_bytes = attr_line.as_bytes();
                while let Some(&cur) = attr_bytes.get(col) {
                    if in_str {
                        if cur == b'\\' {
                            col += 2;
                            continue;
                        }
                        if cur == b'"' {
                            in_str = false;
                        }
                        col += 1;
                        continue;
                    }
                    match cur {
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
            }
            continue;
        }

        // JS/TS/Java/Kotlin `@Decorator` or `@Decorator(...)`
        if !is_rust && rest.starts_with('@') {
            col += 1;
            while bytes
                .get(col)
                .is_some_and(|&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
            {
                col += 1;
            }
            if bytes.get(col) == Some(&b'(') {
                let mut pdepth = 1i32;
                col += 1;
                let mut in_str: Option<u8> = None;
                'dec: loop {
                    let Some(&arg_line) = lines.get(line_idx) else {
                        return Err("unterminated decorator arguments".to_owned());
                    };
                    let arg_bytes = arg_line.as_bytes();
                    while let Some(&cur) = arg_bytes.get(col) {
                        if let Some(quote) = in_str {
                            if cur == b'\\' {
                                col += 2;
                                continue;
                            }
                            if cur == quote {
                                in_str = None;
                            }
                            col += 1;
                            continue;
                        }
                        match cur {
                            b'"' | b'\'' | b'`' => {
                                in_str = Some(cur);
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
                }
            }
            continue;
        }

        return Ok((line_idx, col));
    }
}

/// Check if a continuation keyword (`else`, `catch`, `finally`) follows a closed `}` block,
/// either later on the same closing line or at the start of the next non-blank line.
fn find_continuation_clause(
    lines: &[&str],
    close_line: usize,
    after_col: usize,
) -> Option<(usize, usize)> {
    // 1. Check remainder of the closing line first.
    let tail = lines
        .get(close_line)
        .and_then(|line| line.get(after_col..))
        .unwrap_or("");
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
    while let Some(&next_line) = lines.get(next_idx) {
        let trimmed = next_line.trim_start();
        if trimmed.is_empty() {
            next_idx += 1;
            continue;
        }
        if starts_with_continuation_keyword(trimmed) {
            let offset = next_line.len() - trimmed.len();
            return Some((next_idx, offset));
        }
        break;
    }
    None
}

fn starts_with_continuation_keyword(text: &str) -> bool {
    for kw in ["else", "catch", "finally"] {
        if let Some(after) = text.strip_prefix(kw) {
            if after
                .as_bytes()
                .first()
                .is_none_or(|&byte| !(byte.is_ascii_alphanumeric() || byte == b'_'))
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
            if let Some((cont_line, cont_col)) =
                find_continuation_clause(lines, end_line, after_col)
            {
                scan_line = cont_line;
                scan_col = cont_col;
                continue;
            }
        }
        return Ok(BlockSpan {
            start: idx_to_line_no(start_idx),
            end: idx_to_line_no(end_line),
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
        let mut pos = if line_idx == scan_idx { initial_col } else { 0 };
        while let Some(&byte) = bytes.get(pos) {
            match lex {
                LexState::Normal => {
                    if byte == b'/' && bytes.get(pos + 1) == Some(&b'/') {
                        break;
                    }
                    if byte == b'/' && bytes.get(pos + 1) == Some(&b'*') {
                        lex = LexState::BlockComment { depth: 1 };
                        pos += 2;
                        continue;
                    }
                    if is_rust {
                        if let Some((adv, hashes)) = try_start_rust_raw_string(bytes, pos) {
                            lex = LexState::RustRawString { hashes };
                            pos += adv;
                            continue;
                        }
                    }
                    if byte == b'"' {
                        lex = LexState::DoubleQuote;
                        pos += 1;
                        continue;
                    }
                    if !is_rust && byte == b'`' {
                        lex = LexState::Backtick;
                        pos += 1;
                        continue;
                    }
                    if byte == b'\'' {
                        if is_rust {
                            if let Some(end_char) = try_skip_rust_char_literal(bytes, pos) {
                                pos = end_char;
                            } else {
                                pos += 1;
                            }
                            continue;
                        }
                        lex = LexState::SingleQuote;
                        pos += 1;
                        continue;
                    }

                    if open_delim.is_none() {
                        if byte == b'(' {
                            paren_depth += 1;
                        } else if byte == b')' {
                            paren_depth = (paren_depth - 1).max(0);
                        } else if byte == b';' && paren_depth == 0 {
                            return Err(
                                "statement terminates with `;` before opening a `{ ... }` block"
                                    .to_owned(),
                            );
                        } else if (byte == b'}' || byte == b']') && paren_depth == 0 {
                            return Err(
                                "encountered closing delimiter before opening a `{ ... }` block"
                                    .to_owned(),
                            );
                        } else if byte == b'{' && paren_depth == 0 {
                            // Ignore `{ ... }` object-type annotations inside `(...)` parameter lists!
                            open_delim = Some((b'{', b'}'));
                            depth = 1;
                        } else if byte == b'[' && paren_depth == 0 && line_idx == scan_idx {
                            open_delim = Some((b'[', b']'));
                            depth = 1;
                        }
                    } else if let Some((open_b, close_b)) = open_delim {
                        if byte == open_b {
                            depth += 1;
                        } else if byte == close_b {
                            depth -= 1;
                            if depth == 0 {
                                let kind = if open_b == b'{' {
                                    "brace_block"
                                } else {
                                    "bracket_block"
                                };
                                return Ok((line_idx, pos + 1, kind));
                            }
                        }
                    }
                    pos += 1;
                }
                LexState::BlockComment { depth: cdepth } => {
                    if is_rust && byte == b'/' && bytes.get(pos + 1) == Some(&b'*') {
                        lex = LexState::BlockComment { depth: cdepth + 1 };
                        pos += 2;
                    } else if byte == b'*' && bytes.get(pos + 1) == Some(&b'/') {
                        if cdepth <= 1 {
                            lex = LexState::Normal;
                        } else {
                            lex = LexState::BlockComment { depth: cdepth - 1 };
                        }
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                }
                LexState::DoubleQuote => {
                    if byte == b'\\' {
                        pos += 2;
                    } else if byte == b'"' {
                        lex = LexState::Normal;
                        pos += 1;
                    } else {
                        pos += 1;
                    }
                }
                LexState::SingleQuote => {
                    if byte == b'\\' {
                        pos += 2;
                    } else if byte == b'\'' {
                        lex = LexState::Normal;
                        pos += 1;
                    } else {
                        pos += 1;
                    }
                }
                LexState::Backtick => {
                    if byte == b'\\' {
                        pos += 2;
                    } else if byte == b'`' {
                        lex = LexState::Normal;
                        pos += 1;
                    } else {
                        pos += 1;
                    }
                }
                LexState::RustRawString { hashes } => {
                    if byte == b'"' {
                        let mut matched = 0usize;
                        while matched < hashes && bytes.get(pos + 1 + matched) == Some(&b'#') {
                            matched += 1;
                        }
                        if matched == hashes {
                            lex = LexState::Normal;
                            pos += 1 + hashes;
                            continue;
                        }
                    }
                    pos += 1;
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

fn try_start_rust_raw_string(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if start > 0
        && bytes
            .get(start - 1)
            .is_some_and(|&prev| prev.is_ascii_alphanumeric() || prev == b'_')
    {
        return None;
    }
    let mut pos = start;
    if matches!(bytes.get(pos), Some(b'b' | b'c')) {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'r') {
        return None;
    }
    pos += 1;
    let mut hashes = 0usize;
    while bytes.get(pos) == Some(&b'#') {
        hashes += 1;
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'"') {
        Some((pos + 1 - start, hashes))
    } else {
        None
    }
}

fn try_skip_rust_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 2 >= bytes.len() || bytes.get(start) != Some(&b'\'') {
        return None;
    }
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut pos = start + 2;
        if pos >= bytes.len() {
            return None;
        }
        pos += 1;
        while bytes.get(pos).is_some_and(|&byte| byte != b'\'') && (pos - start) <= 12 {
            pos += 1;
        }
        if bytes.get(pos) == Some(&b'\'') {
            return Some(pos + 1);
        }
        return None;
    }
    let rest = std::str::from_utf8(bytes.get(start + 1..)?).ok()?;
    let ch = rest.chars().next()?;
    let next_pos = start + 1 + ch.len_utf8();
    if bytes.get(next_pos) == Some(&b'\'') {
        Some(next_pos + 1)
    } else {
        None
    }
}
