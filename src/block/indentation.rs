//! Blocks that indentation delimits, in Python and YAML.

use super::leading_indent;
use crate::types::{BlockSpan, line_number};

pub(super) fn resolve_python_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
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
            if is_blank_or_comment(next_line) {
                header_idx += 1;
            } else {
                break;
            }
        }
    }

    if header_idx >= lines.len() {
        return Err("decorator has no following declaration".to_owned());
    }

    let mut end_idx = python_suite_end(lines, header_idx, base_indent)?;
    if header_starts_with(
        lines,
        header_idx,
        &["if", "for", "while", "try", "async for"],
    ) {
        // The clauses that follow belong to the statement, and cannot stand without it.
        while let Some(clause_idx) = next_python_line(lines, end_idx).filter(|&idx| {
            lines
                .get(idx)
                .is_some_and(|line| leading_indent(line) == base_indent)
                && header_starts_with(lines, idx, &["elif", "else", "except", "finally"])
        }) {
            end_idx = python_suite_end(lines, clause_idx, base_indent)?;
        }
    }

    Ok(BlockSpan {
        start: line_number(start_idx),
        end: line_number(end_idx),
        kind: "indented_block",
    })
}

/// The next line after `idx` that is not empty and not a comment.
fn next_python_line(lines: &[&str], idx: usize) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .skip(idx.saturating_add(1))
        .find(|(_, line)| !is_blank_or_comment(line))
        .map(|(next, _)| next)
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// A comment that is indented like the body belongs to the block. One that is not says nothing
/// about where the block ends.
fn is_comment_of_body(line: &str, base_indent: usize) -> bool {
    line.trim_start().starts_with('#') && leading_indent(line) > base_indent
}

fn header_starts_with(lines: &[&str], idx: usize, words: &[&str]) -> bool {
    let line = lines.get(idx).copied().unwrap_or("").trim_start();
    words.iter().any(|word| {
        line.strip_prefix(word)
            .is_some_and(|after| after.starts_with([' ', '\t', ':', '(', '*']))
    })
}

/// The last line of the indented suite that the header at `header_idx` opens.
fn python_suite_end(
    lines: &[&str],
    header_idx: usize,
    base_indent: usize,
) -> Result<usize, String> {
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
        if is_blank_or_comment(body_line) {
            if is_comment_of_body(body_line, base_indent) {
                end_idx = row_idx;
            }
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
    Ok(end_idx)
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

pub(super) fn resolve_yaml_block(lines: &[&str], start_idx: usize) -> Result<BlockSpan, String> {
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
        if is_blank_or_comment(line) {
            if is_comment_of_body(line, base_indent) {
                end_idx = row_idx;
            }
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
        start: line_number(start_idx),
        end: line_number(end_idx),
        kind: "yaml_block",
    })
}
