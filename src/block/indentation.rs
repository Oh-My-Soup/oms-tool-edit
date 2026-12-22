//! Blocks that indentation delimits, in Python and YAML.

use super::idx_to_line_no;
use crate::types::BlockSpan;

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
