//! Compact unified diff generator (terminal-newline aware, clean `/dev/null` headers),
//! structured [`EditDiffPreview`] builder with bounded truncation, and post-edit hashline
//! context hunk formatter.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    block::EnclosingHeaderResolver,
    hash::format_hashline_header,
    listing::push_numbered_lines,
    text::{push_fmt, split_lines},
    types::saturating_u32,
};

const CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 2_000_000;

/// Default maximum rendered bytes in an [`EditDiffPreview`] before truncation.
pub const DEFAULT_MAX_PREVIEW_BYTES: usize = 16 * 1024;

/// Default maximum hunks included in an [`EditDiffPreview`] before truncation.
pub const DEFAULT_MAX_PREVIEW_HUNKS: usize = 64;

/// Default maximum diff lines included across all hunks in an [`EditDiffPreview`].
pub const DEFAULT_MAX_PREVIEW_LINES: usize = 256;

/// Kind of a single row inside a [`DiffPreviewHunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// One line inside a structured [`DiffPreviewHunk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPreviewLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

/// One unified diff hunk emitted inside an [`EditDiffPreview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPreviewHunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub enclosing_header: Option<String>,
    pub lines: Vec<DiffPreviewLine>,
}

/// Configuration bounds controlling [`build_edit_diff_preview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditDiffPreviewOptions {
    pub context_lines: usize,
    pub max_bytes: usize,
    pub max_hunks: usize,
    pub max_lines: usize,
    pub include_enclosing_header: bool,
}

impl Default for EditDiffPreviewOptions {
    fn default() -> Self {
        Self {
            context_lines: CONTEXT_LINES,
            max_bytes: DEFAULT_MAX_PREVIEW_BYTES,
            max_hunks: DEFAULT_MAX_PREVIEW_HUNKS,
            max_lines: DEFAULT_MAX_PREVIEW_LINES,
            include_enclosing_header: true,
        }
    }
}

/// Structured, bounded diff preview emitted before or alongside edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditDiffPreview {
    pub old_path: String,
    pub new_path: String,
    pub hunks: Vec<DiffPreviewHunk>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub first_changed_line: Option<u32>,
    pub truncated: bool,
    pub omitted_hunks: usize,
    pub omitted_lines: usize,
    pub rendered_unified: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Generate a concise unified diff between `old_lf` and `new_lf`, preserving terminal-newline
/// differences via `\ No newline at end of file` and emitting bare `/dev/null` for creation/deletion.
#[must_use]
pub fn unified_diff(old_path: &str, new_path: &str, old_lf: &str, new_lf: &str) -> String {
    if old_lf == new_lf {
        return String::new();
    }

    let (old_lines, old_has_nl) = split_lines(old_lf);
    let (new_lines, new_has_nl) = split_lines(new_lf);

    let mut ops = compute_diff_ops(&old_lines, &new_lines);
    let nl_differs = !old_lines.is_empty() && !new_lines.is_empty() && old_has_nl != new_has_nl;

    // If ONLY the terminal newline changed on the final line, convert the final Equal op
    // into a Delete + Insert pair so the hunk includes `\ No newline at end of file` clearly.
    if nl_differs && ops.last().is_some_and(|op| matches!(op, DiffOp::Equal(_))) {
        if let Some(DiffOp::Equal(last_line)) = ops.pop() {
            ops.push(DiffOp::Delete(last_line));
            ops.push(DiffOp::Insert(last_line));
        }
    }

    let mut out = String::new();
    if old_path == "/dev/null" {
        out.push_str("--- /dev/null\n");
    } else {
        push_fmt(&mut out, format_args!("--- a/{old_path}\n"));
    }
    if new_path == "/dev/null" {
        out.push_str("+++ /dev/null\n");
    } else {
        push_fmt(&mut out, format_args!("+++ b/{new_path}\n"));
    }

    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, op)| (!matches!(op, DiffOp::Equal(_))).then_some(i))
        .collect();

    if change_indices.is_empty() {
        return String::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(CONTEXT_LINES);
        let end = (idx + CONTEXT_LINES + 1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    let mut old_coords = Vec::with_capacity(ops.len() + 1);
    let mut new_coords = Vec::with_capacity(ops.len() + 1);
    let (mut oc, mut nc) = (1usize, 1usize);
    for op in &ops {
        old_coords.push(oc);
        new_coords.push(nc);
        match op {
            DiffOp::Equal(_) => {
                oc += 1;
                nc += 1;
            }
            DiffOp::Delete(_) => oc += 1,
            DiffOp::Insert(_) => nc += 1,
        }
    }
    old_coords.push(oc);
    new_coords.push(nc);

    let last_old_line = old_lines.len();
    let last_new_line = new_lines.len();

    for (start, end) in ranges {
        let old_s = old_coords.get(start).copied().unwrap_or(0);
        let new_s = new_coords.get(start).copied().unwrap_or(0);
        let old_e = old_coords.get(end).copied().unwrap_or(old_s);
        let new_e = new_coords.get(end).copied().unwrap_or(new_s);
        let old_start = if old_lines.is_empty() { 0 } else { old_s };
        let new_start = if new_lines.is_empty() { 0 } else { new_s };
        let old_count = old_e.saturating_sub(old_s);
        let new_count = new_e.saturating_sub(new_s);
        push_fmt(
            &mut out,
            format_args!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"),
        );
        for (offset, op) in ops.get(start..end).unwrap_or(&[]).iter().enumerate() {
            let op_idx = start + offset;
            let cur_old = old_coords.get(op_idx).copied().unwrap_or(0);
            let cur_new = new_coords.get(op_idx).copied().unwrap_or(0);
            match op {
                DiffOp::Equal(line) => {
                    push_fmt(&mut out, format_args!(" {line}\n"));
                    if !old_has_nl
                        && cur_old == last_old_line
                        && !new_has_nl
                        && cur_new == last_new_line
                    {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
                DiffOp::Delete(line) => {
                    push_fmt(&mut out, format_args!("-{line}\n"));
                    if !old_has_nl && cur_old == last_old_line {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
                DiffOp::Insert(line) => {
                    push_fmt(&mut out, format_args!("+{line}\n"));
                    if !new_has_nl && cur_new == last_new_line {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
            }
        }
    }

    out
}

/// Build a structured [`EditDiffPreview`] with unified diff hunks, exact total added/removed
/// line counts, optional enclosing structural header context, and bounded truncation.
#[must_use]
pub fn build_edit_diff_preview(
    old_path: &str,
    new_path: &str,
    old_lf: &str,
    new_lf: &str,
    options: &EditDiffPreviewOptions,
) -> EditDiffPreview {
    if old_lf == new_lf {
        return EditDiffPreview {
            old_path: old_path.to_owned(),
            new_path: new_path.to_owned(),
            hunks: Vec::new(),
            added_lines: 0,
            removed_lines: 0,
            first_changed_line: None,
            truncated: false,
            omitted_hunks: 0,
            omitted_lines: 0,
            rendered_unified: String::new(),
        };
    }

    let (old_lines, old_has_nl) = split_lines(old_lf);
    let (new_lines, new_has_nl) = split_lines(new_lf);
    let mut ops = compute_diff_ops(&old_lines, &new_lines);
    let nl_differs = !old_lines.is_empty() && !new_lines.is_empty() && old_has_nl != new_has_nl;
    if nl_differs && ops.last().is_some_and(|op| matches!(op, DiffOp::Equal(_))) {
        if let Some(DiffOp::Equal(last_line)) = ops.pop() {
            ops.push(DiffOp::Delete(last_line));
            ops.push(DiffOp::Insert(last_line));
        }
    }

    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut first_changed_line: Option<u32> = None;
    let mut old_coords = Vec::with_capacity(ops.len().saturating_add(1));
    let mut new_coords = Vec::with_capacity(ops.len().saturating_add(1));
    let (mut old_cur, mut new_cur) = (1usize, 1usize);
    let mut change_indices = Vec::new();

    for (idx, op) in ops.iter().enumerate() {
        old_coords.push(old_cur);
        new_coords.push(new_cur);
        match op {
            DiffOp::Equal(_) => {
                old_cur = old_cur.saturating_add(1);
                new_cur = new_cur.saturating_add(1);
            }
            DiffOp::Delete(_) => {
                removed_lines = removed_lines.saturating_add(1);
                first_changed_line.get_or_insert_with(|| saturating_u32(new_cur));
                change_indices.push(idx);
                old_cur = old_cur.saturating_add(1);
            }
            DiffOp::Insert(_) => {
                added_lines = added_lines.saturating_add(1);
                first_changed_line.get_or_insert_with(|| saturating_u32(new_cur));
                change_indices.push(idx);
                new_cur = new_cur.saturating_add(1);
            }
        }
    }
    old_coords.push(old_cur);
    new_coords.push(new_cur);

    let ctx = options.context_lines;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(ctx);
        let end = idx.saturating_add(ctx).saturating_add(1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    let max_hunks = options.max_hunks.max(1);
    let max_lines = options.max_lines.max(1);
    let max_bytes = options.max_bytes;
    let header_path = if new_path == "/dev/null" {
        old_path
    } else {
        new_path
    };
    let header_lines = if new_path == "/dev/null" {
        &old_lines
    } else {
        &new_lines
    };
    let mut header_resolver = options
        .include_enclosing_header
        .then(|| EnclosingHeaderResolver::new(header_path, header_lines));

    let mut rendered = String::new();
    if old_path == "/dev/null" {
        rendered.push_str("--- /dev/null\n");
    } else {
        push_fmt(&mut rendered, format_args!("--- a/{old_path}\n"));
    }
    if new_path == "/dev/null" {
        rendered.push_str("+++ /dev/null\n");
    } else {
        push_fmt(&mut rendered, format_args!("+++ b/{new_path}\n"));
    }

    let last_old_line = old_lines.len();
    let last_new_line = new_lines.len();
    let mut hunks = Vec::new();
    let mut emitted_lines = 0usize;
    let mut omitted_hunks = 0usize;
    let mut omitted_lines = 0usize;
    let mut truncated = false;

    for (range_idx, &(start, end)) in ranges.iter().enumerate() {
        let range_line_count = end.saturating_sub(start);
        if truncated || hunks.len() >= max_hunks || emitted_lines >= max_lines {
            truncated = true;
            omitted_hunks = ranges.len().saturating_sub(range_idx);
            for &(rem_start, rem_end) in ranges.get(range_idx..).unwrap_or(&[]) {
                omitted_lines = omitted_lines.saturating_add(rem_end.saturating_sub(rem_start));
            }
            break;
        }

        let old_s = old_coords.get(start).copied().unwrap_or(0);
        let new_s = new_coords.get(start).copied().unwrap_or(0);
        let old_e = old_coords.get(end).copied().unwrap_or(old_s);
        let new_e = new_coords.get(end).copied().unwrap_or(new_s);
        let old_start = if old_lines.is_empty() {
            0
        } else {
            saturating_u32(old_s)
        };
        let new_start = if new_lines.is_empty() {
            0
        } else {
            saturating_u32(new_s)
        };
        let old_count = saturating_u32(old_e.saturating_sub(old_s));
        let new_count = saturating_u32(new_e.saturating_sub(new_s));

        let first_hunk_change = ops
            .get(start..end)
            .unwrap_or(&[])
            .iter()
            .enumerate()
            .find(|(_, op)| !matches!(op, DiffOp::Equal(_)))
            .map(|(offset, _)| {
                let op_idx = start.saturating_add(offset);
                let coord = if new_path == "/dev/null" {
                    old_coords.get(op_idx).copied().unwrap_or(1)
                } else {
                    new_coords.get(op_idx).copied().unwrap_or(1)
                };
                saturating_u32(coord).max(1)
            });
        let anchor_line = first_hunk_change.unwrap_or_else(|| {
            if new_path == "/dev/null" {
                old_start.max(1)
            } else {
                new_start.max(1)
            }
        });
        let enclosing_header = header_resolver
            .as_mut()
            .and_then(|resolver| resolver.header_for_line(anchor_line));

        let mut hunk_rendered = String::new();
        if let Some(ref header) = enclosing_header {
            push_fmt(
                &mut hunk_rendered,
                format_args!("@@ -{old_start},{old_count} +{new_start},{new_count} @@ {header}\n"),
            );
        } else {
            push_fmt(
                &mut hunk_rendered,
                format_args!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"),
            );
        }

        let mut preview_lines = Vec::with_capacity(range_line_count);
        for (offset, op) in ops.get(start..end).unwrap_or(&[]).iter().enumerate() {
            if emitted_lines >= max_lines
                || (max_bytes > 0
                    && rendered.len().saturating_add(hunk_rendered.len()) >= max_bytes)
            {
                truncated = true;
                omitted_lines =
                    omitted_lines.saturating_add(range_line_count.saturating_sub(offset));
                break;
            }
            let op_idx = start.saturating_add(offset);
            let cur_old = old_coords.get(op_idx).copied().unwrap_or(0);
            let cur_new = new_coords.get(op_idx).copied().unwrap_or(0);
            let row_start = hunk_rendered.len();
            let preview_line = match op {
                DiffOp::Equal(line) => {
                    push_fmt(&mut hunk_rendered, format_args!(" {line}\n"));
                    if !old_has_nl
                        && cur_old == last_old_line
                        && !new_has_nl
                        && cur_new == last_new_line
                    {
                        hunk_rendered.push_str("\\ No newline at end of file\n");
                    }
                    DiffPreviewLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(saturating_u32(cur_old)),
                        new_line: Some(saturating_u32(cur_new)),
                        text: (*line).to_owned(),
                    }
                }
                DiffOp::Delete(line) => {
                    push_fmt(&mut hunk_rendered, format_args!("-{line}\n"));
                    if !old_has_nl && cur_old == last_old_line {
                        hunk_rendered.push_str("\\ No newline at end of file\n");
                    }
                    DiffPreviewLine {
                        kind: DiffLineKind::Removed,
                        old_line: Some(saturating_u32(cur_old)),
                        new_line: None,
                        text: (*line).to_owned(),
                    }
                }
                DiffOp::Insert(line) => {
                    push_fmt(&mut hunk_rendered, format_args!("+{line}\n"));
                    if !new_has_nl && cur_new == last_new_line {
                        hunk_rendered.push_str("\\ No newline at end of file\n");
                    }
                    DiffPreviewLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(saturating_u32(cur_new)),
                        text: (*line).to_owned(),
                    }
                }
            };

            if max_bytes > 0
                && rendered.len().saturating_add(hunk_rendered.len()) > max_bytes
                && (!preview_lines.is_empty() || !hunks.is_empty())
            {
                hunk_rendered.truncate(row_start);
                truncated = true;
                omitted_lines =
                    omitted_lines.saturating_add(range_line_count.saturating_sub(offset));
                break;
            }
            preview_lines.push(preview_line);
            emitted_lines = emitted_lines.saturating_add(1);
        }

        let hunk_emitted = !preview_lines.is_empty();
        if hunk_emitted {
            rendered.push_str(&hunk_rendered);
            hunks.push(DiffPreviewHunk {
                old_start,
                old_count,
                new_start,
                new_count,
                enclosing_header,
                lines: preview_lines,
            });
        }

        if truncated {
            let remaining_start = range_idx.saturating_add(1);
            let omitted_from = if hunk_emitted {
                remaining_start
            } else {
                range_idx
            };
            omitted_hunks = ranges.len().saturating_sub(omitted_from);
            for &(rem_start, rem_end) in ranges.get(remaining_start..).unwrap_or(&[]) {
                omitted_lines = omitted_lines.saturating_add(rem_end.saturating_sub(rem_start));
            }
            break;
        }
    }

    if truncated {
        push_fmt(
            &mut rendered,
            format_args!(
                "… (preview truncated: omitted {omitted_hunks} hunk(s), {omitted_lines} line(s); +{added_lines}/-{removed_lines} total)\n"
            ),
        );
    }

    EditDiffPreview {
        old_path: old_path.to_owned(),
        new_path: new_path.to_owned(),
        hunks,
        added_lines,
        removed_lines,
        first_changed_line,
        truncated,
        omitted_hunks,
        omitted_lines,
        rendered_unified: rendered,
    }
}

/// Format fresh `[path#NEW_TAG]` + numbered lines around `changed_spans` so follow-up
/// edits can chain immediately without re-reading the file.
///
/// Returns the lines that the text shows, which `budget` limits.
#[must_use]
pub(crate) fn format_updated_hunks(
    path: &str,
    new_tag: &str,
    new_lf: &str,
    changed_spans: &[(u32, u32)],
    budget: &mut usize,
) -> (String, BTreeSet<u32>) {
    let (lines, _) = split_lines(new_lf);
    let total = saturating_u32(lines.len());
    let mut out = format_hashline_header(path, new_tag);
    if total == 0 {
        return (out, BTreeSet::new());
    }

    let wanted: BTreeSet<u32> = if changed_spans.is_empty() {
        (1..=total.min(20)).collect()
    } else {
        changed_spans
            .iter()
            .flat_map(|&(start, end)| {
                start.saturating_sub(2).max(1)..=end.saturating_add(2).min(total)
            })
            .collect()
    };

    if wanted.first().is_some_and(|&first| first > 1) {
        out.push_str("\n…");
    }
    let shown = push_numbered_lines(&mut out, &lines, &wanted, |_| "", budget);
    if shown.len() == wanted.len() && wanted.last().is_some_and(|&last| last < total) {
        out.push_str("\n…");
    }
    (out, shown)
}

/// Map each 0-indexed line of `new_lf` to its originating 0-indexed line in `old_lf`
/// (`None` for newly inserted/modified lines or lines beyond the bounded LCS budget).
#[must_use]
pub(crate) fn compute_line_origins(old_lf: &str, new_lf: &str) -> Vec<Option<usize>> {
    let (old_lines, _) = split_lines(old_lf);
    let (new_lines, _) = split_lines(new_lf);
    if old_lf == new_lf {
        return (0..new_lines.len()).map(Some).collect();
    }
    let ops = compute_diff_ops(&old_lines, &new_lines);
    let mut origins = Vec::with_capacity(new_lines.len());
    let mut old_idx = 0usize;
    for op in ops {
        match op {
            DiffOp::Equal(_) => {
                origins.push(Some(old_idx));
                old_idx = old_idx.saturating_add(1);
            }
            DiffOp::Delete(_) => {
                old_idx = old_idx.saturating_add(1);
            }
            DiffOp::Insert(_) => {
                origins.push(None);
            }
        }
    }
    origins
}

fn compute_diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let prefix = old
        .iter()
        .zip(new.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let old_rem = old.get(prefix..).unwrap_or(&[]);
    let new_rem = new.get(prefix..).unwrap_or(&[]);
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();

    let old_mid = old_rem
        .get(..old_rem.len().saturating_sub(suffix))
        .unwrap_or(&[]);
    let new_mid = new_rem
        .get(..new_rem.len().saturating_sub(suffix))
        .unwrap_or(&[]);

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for &line in old.get(..prefix).unwrap_or(&[]) {
        ops.push(DiffOp::Equal(line));
    }

    if old_mid.len().saturating_mul(new_mid.len()) <= MAX_LCS_CELLS {
        let old_len = old_mid.len();
        let new_len = new_mid.len();
        let cols = new_len + 1;
        let mut dp = vec![0u32; (old_len + 1) * cols];
        for row in (0..old_len).rev() {
            for col in (0..new_len).rev() {
                let val = if old_mid.get(row) == new_mid.get(col) {
                    dp.get((row + 1) * cols + (col + 1)).copied().unwrap_or(0) + 1
                } else {
                    let down = dp.get((row + 1) * cols + col).copied().unwrap_or(0);
                    let right = dp.get(row * cols + (col + 1)).copied().unwrap_or(0);
                    down.max(right)
                };
                if let Some(slot) = dp.get_mut(row * cols + col) {
                    *slot = val;
                }
            }
        }
        let (mut row, mut col) = (0usize, 0usize);
        while let (Some(&old_line), Some(&new_line)) = (old_mid.get(row), new_mid.get(col)) {
            if old_line == new_line {
                ops.push(DiffOp::Equal(old_line));
                row += 1;
                col += 1;
            } else {
                let down = dp.get((row + 1) * cols + col).copied().unwrap_or(0);
                let right = dp.get(row * cols + (col + 1)).copied().unwrap_or(0);
                if down >= right {
                    ops.push(DiffOp::Delete(old_line));
                    row += 1;
                } else {
                    ops.push(DiffOp::Insert(new_line));
                    col += 1;
                }
            }
        }
        for &line in old_mid.get(row..).unwrap_or(&[]) {
            ops.push(DiffOp::Delete(line));
        }
        for &line in new_mid.get(col..).unwrap_or(&[]) {
            ops.push(DiffOp::Insert(line));
        }
    } else {
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    }

    for &line in old.get(old.len().saturating_sub(suffix)..).unwrap_or(&[]) {
        ops.push(DiffOp::Equal(line));
    }
    ops
}
