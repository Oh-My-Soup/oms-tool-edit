//! Markdown blocks: sections of ATX headings and fenced code blocks.

use super::idx_to_line_no;
use crate::types::BlockSpan;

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

pub(super) fn resolve_markdown_block(
    lines: &[&str],
    start_idx: usize,
) -> Result<BlockSpan, String> {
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
