//! Compact unified diff generator (terminal-newline aware, clean `/dev/null` headers)
//! and post-edit hashline context hunk formatter.

use std::{collections::BTreeSet, fmt::Write as _};

use crate::{
    apply::split_content_and_trailing_nl,
    hash::{format_hashline_header, split_addressable_file_lines},
};

const CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 2_000_000;

fn push_fmt(out: &mut String, args: std::fmt::Arguments<'_>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String is infallible"
    )]
    let _ = out.write_fmt(args);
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

    let (old_lines, old_has_nl) = split_content_and_trailing_nl(old_lf);
    let (new_lines, new_has_nl) = split_content_and_trailing_nl(new_lf);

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

/// Format fresh `[path#NEW_TAG]` + numbered lines around `changed_spans` so follow-up
/// edits can chain immediately without re-reading the file.
#[must_use]
pub fn format_updated_hunks(
    path: &str,
    new_tag: &str,
    new_lf: &str,
    changed_spans: &[(u32, u32)],
) -> (String, BTreeSet<u32>) {
    let lines = split_addressable_file_lines(new_lf);
    let total = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    let mut shown = BTreeSet::new();

    if total == 0 {
        return (format_hashline_header(path, new_tag), shown);
    }

    if changed_spans.is_empty() {
        for line_no in 1..=total.min(20) {
            shown.insert(line_no);
        }
    } else {
        for &(start, end) in changed_spans {
            let lo = start.saturating_sub(2).max(1);
            let hi = end.saturating_add(2).min(total);
            for line_no in lo..=hi {
                shown.insert(line_no);
            }
        }
    }

    let mut out = format_hashline_header(path, new_tag);
    let mut prev: Option<u32> = None;
    for &line_no in &shown {
        if let Some(prev_no) = prev {
            if line_no > prev_no + 1 {
                out.push_str("\n…");
            }
        } else if line_no > 1 {
            out.push_str("\n…");
        }
        let text = lines.get((line_no - 1) as usize).copied().unwrap_or("");
        push_fmt(&mut out, format_args!("\n{line_no}:{text}"));
        prev = Some(line_no);
    }
    if let Some(last) = prev {
        if last < total {
            out.push_str("\n…");
        }
    }

    (out, shown)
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
