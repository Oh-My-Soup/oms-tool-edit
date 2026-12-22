//! Blocks that braces or brackets delimit, in Rust, JavaScript, C, Go, Java, CSS, JSON and others.

use super::{annotations::skip_leading_annotations, idx_to_line_no};
use crate::types::BlockSpan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexState {
    Normal,
    BlockComment { depth: usize },
    DoubleQuote,
    SingleQuote,
    Backtick,
    RustRawString { hashes: usize },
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

pub(super) fn resolve_brace_block(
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
