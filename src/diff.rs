//! Compact unified diff generator (terminal-newline aware, clean `/dev/null` headers)
//! and post-edit hashline context hunk formatter.

use crate::apply::split_content_and_trailing_nl;
use crate::hash::{format_hashline_header, split_addressable_file_lines};
use std::collections::BTreeSet;
use std::fmt::Write as _;

const CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 2_000_000;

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
        let _ = writeln!(out, "--- /dev/null");
    } else {
        let _ = writeln!(out, "--- a/{old_path}");
    }
    if new_path == "/dev/null" {
        let _ = writeln!(out, "+++ /dev/null");
    } else {
        let _ = writeln!(out, "+++ b/{new_path}");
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
        let old_start = if old_lines.is_empty() { 0 } else { old_coords[start] };
        let new_start = if new_lines.is_empty() { 0 } else { new_coords[start] };
        let old_count = old_coords[end] - old_coords[start];
        let new_count = new_coords[end] - new_coords[start];
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for (offset, op) in ops[start..end].iter().enumerate() {
            let op_idx = start + offset;
            match op {
                DiffOp::Equal(line) => {
                    let _ = writeln!(out, " {line}");
                    if !old_has_nl && old_coords[op_idx] == last_old_line && !new_has_nl && new_coords[op_idx] == last_new_line {
                        let _ = writeln!(out, "\\ No newline at end of file");
                    }
                }
                DiffOp::Delete(line) => {
                    let _ = writeln!(out, "-{line}");
                    if !old_has_nl && old_coords[op_idx] == last_old_line {
                        let _ = writeln!(out, "\\ No newline at end of file");
                    }
                }
                DiffOp::Insert(line) => {
                    let _ = writeln!(out, "+{line}");
                    if !new_has_nl && new_coords[op_idx] == last_new_line {
                        let _ = writeln!(out, "\\ No newline at end of file");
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
    let total = lines.len() as u32;
    let mut shown = BTreeSet::new();

    if total == 0 {
        return (format_hashline_header(path, new_tag), shown);
    }

    if changed_spans.is_empty() {
        for l in 1..=total.min(20) {
            shown.insert(l);
        }
    } else {
        for &(start, end) in changed_spans {
            let lo = start.saturating_sub(2).max(1);
            let hi = end.saturating_add(2).min(total);
            for l in lo..=hi {
                shown.insert(l);
            }
        }
    }

    let mut out = format_hashline_header(path, new_tag);
    let mut prev: Option<u32> = None;
    for &line_no in &shown {
        if let Some(p) = prev {
            if line_no > p + 1 {
                let _ = write!(out, "\n…");
            }
        } else if line_no > 1 {
            let _ = write!(out, "\n…");
        }
        let text = lines[(line_no - 1) as usize];
        let _ = write!(out, "\n{line_no}:{text}");
        prev = Some(line_no);
    }
    if let Some(last) = prev {
        if last < total {
            let _ = write!(out, "\n…");
        }
    }

    (out, shown)
}

fn compute_diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old.len() - prefix)
        && suffix < (new.len() - prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for &line in &old[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    if old_mid.len().saturating_mul(new_mid.len()) <= MAX_LCS_CELLS {
        let m = old_mid.len();
        let n = new_mid.len();
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                ops.push(DiffOp::Equal(old_mid[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(old_mid[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(new_mid[j]));
                j += 1;
            }
        }
        while i < m {
            ops.push(DiffOp::Delete(old_mid[i]));
            i += 1;
        }
        while j < n {
            ops.push(DiffOp::Insert(new_mid[j]));
            j += 1;
        }
    } else {
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    }

    for &line in &old[old.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }
    ops
}
