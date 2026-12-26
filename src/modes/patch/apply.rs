//! Bounded unified-diff and `apply_patch` hunk placement and application engine.

use super::{UnifiedDiffHunk, UnifiedHunkLine};
use crate::{
    engine::MAX_EDIT_FILE_BYTES,
    error::{EditError, Rejection},
    modes::fuzzy::{
        DOMINANT_FUZZY_DELTA, MAX_FUZZY_DP_CELLS, TRIM_END_FUZZY_CONFIDENCE,
        WHITESPACE_FUZZY_CONFIDENCE, build_line_previews, format_ambiguity_error,
        leading_whitespace, normalize_line_fuzzy, normalize_line_trim_end,
        similarity_at_least_budgeted, validate_fuzzy_threshold,
    },
    text::split_lines,
    types::{line_number, saturating_u32},
};

/// Maximum sliding windows evaluated during fuzzy hunk placement.
const MAX_HUNK_WINDOWS: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastHunkLineKind {
    Context,
    Remove,
    Add,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewHunkLine<'a> {
    /// Preserve the exact matched line at `old_idx` from `orig_lines` untouched.
    PreserveOld(usize),
    /// Newly added line authored in the patch (`+...`).
    Add(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HunkDpNormalization {
    Whitespace,
    TrimEnd,
    Raw,
}

#[derive(Debug)]
struct PlannedHunk {
    start_row: usize,
    old_len: usize,
    new_lines: Vec<String>,
    override_trailing_nl: Option<bool>,
}

/// Apply parsed [`UnifiedDiffHunk`]s to LF-normalized `lf_text`.
///
/// Places each hunk monotonically using exact -> trailing-trim -> whitespace-normalized ->
/// bounded fuzzy matching, refusing ambiguous or overlapping hunks cleanly.
pub fn apply_unified_hunks(
    path: &str,
    lf_text: &str,
    hunks: &[UnifiedDiffHunk],
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
) -> Result<(String, Vec<(u32, u32)>), EditError> {
    if hunks.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!("No hunks supplied for `{path}`."),
        ));
    }
    let threshold = validate_fuzzy_threshold(fuzzy_threshold)?;
    let (orig_lines, orig_trailing_nl) = split_lines(lf_text);

    let mut planned: Vec<PlannedHunk> = Vec::with_capacity(hunks.len());
    let mut search_floor = 0usize;

    let allow_fuzzy_effective = allow_fuzzy && threshold < 1.0;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let hunk_no = hunk_idx.saturating_add(1);
        let mut old_seq: Vec<&str> = Vec::new();
        let mut new_template: Vec<NewHunkLine<'_>> = Vec::new();
        let mut last_kind: Option<LastHunkLineKind> = None;
        let mut override_trailing_nl: Option<bool> = None;

        for item in &hunk.lines {
            match item {
                UnifiedHunkLine::Context(text) => {
                    let old_idx = old_seq.len();
                    old_seq.push(text.as_str());
                    new_template.push(NewHunkLine::PreserveOld(old_idx));
                    last_kind = Some(LastHunkLineKind::Context);
                }
                UnifiedHunkLine::Remove(text) => {
                    old_seq.push(text.as_str());
                    last_kind = Some(LastHunkLineKind::Remove);
                }
                UnifiedHunkLine::Add(text) => {
                    new_template.push(NewHunkLine::Add(text.as_str()));
                    last_kind = Some(LastHunkLineKind::Add);
                }
                UnifiedHunkLine::NoNewlineAtEof => match last_kind {
                    Some(LastHunkLineKind::Add | LastHunkLineKind::Context) => {
                        override_trailing_nl = Some(false);
                    }
                    Some(LastHunkLineKind::Remove) => {
                        override_trailing_nl = Some(true);
                    }
                    None => {}
                },
            }
        }

        if old_seq.is_empty() && new_template.is_empty() {
            continue;
        }

        // Pure insertion hunk (zero context/removed lines).
        if old_seq.is_empty() {
            let insert_at = resolve_pure_insert_row(
                &orig_lines,
                hunk,
                search_floor,
                allow_fuzzy_effective,
                path,
                hunk_no,
            )?;
            let new_lines = new_template
                .iter()
                .filter_map(|entry| match entry {
                    NewHunkLine::Add(text) => Some((*text).to_owned()),
                    NewHunkLine::PreserveOld(_) => None,
                })
                .collect();
            planned.push(PlannedHunk {
                start_row: insert_at,
                old_len: 0,
                new_lines,
                override_trailing_nl,
            });
            search_floor = insert_at;
            continue;
        }

        // Optional `@@ context header` narrows search start if uniquely located.
        let mut effective_floor = search_floor;
        if let Some(ref header_text) = hunk.header {
            if let Some(header_row) = find_header_anchor(
                &orig_lines,
                header_text,
                search_floor,
                allow_fuzzy_effective,
            ) {
                effective_floor = header_row;
            }
        }

        let (matched_start, adjusted_new) = locate_hunk_sequence(
            &orig_lines,
            lf_text,
            &old_seq,
            &new_template,
            hunk,
            effective_floor,
            allow_fuzzy,
            threshold,
            path,
            hunk_no,
        )?;

        planned.push(PlannedHunk {
            start_row: matched_start,
            old_len: old_seq.len(),
            new_lines: adjusted_new,
            override_trailing_nl,
        });
        search_floor = matched_start.saturating_add(old_seq.len());
    }

    // Sort and refuse overlapping hunks.
    planned.sort_by_key(|item| (item.start_row, item.old_len));
    for pair in planned.windows(2) {
        if let (Some(prev), Some(next)) = (pair.first(), pair.get(1)) {
            let prev_end = prev.start_row.saturating_add(prev.old_len);
            if next.start_row < prev_end {
                return Err(EditError::rejected(
                    Rejection::Overlap,
                    format!(
                        "Overlapping hunks target line {} in `{path}`.",
                        line_number(next.start_row)
                    ),
                ));
            }
        }
    }

    let mut out_lines: Vec<String> = Vec::with_capacity(orig_lines.len());
    let mut out_bytes: usize = 0;
    let mut changed_spans: Vec<(u32, u32)> = Vec::new();
    let mut copied = 0usize;
    let mut trailing_nl = orig_trailing_nl;
    let mut trailing_nl_overridden = false;

    let push_bounded = |out: &mut Vec<String>,
                        bytes: &mut usize,
                        line: String|
     -> Result<(), EditError> {
        let extra = line.len().saturating_add(usize::from(!out.is_empty()));
        *bytes = bytes.saturating_add(extra);
        if *bytes > MAX_EDIT_FILE_BYTES {
            return Err(EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "Patched output for `{path}` exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                ),
            ));
        }
        out.push(line);
        Ok(())
    };

    for item in planned {
        if let Some(unchanged) = orig_lines.get(copied..item.start_row) {
            for &line in unchanged {
                push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
            }
        }
        let before = out_lines.len();
        for line in item.new_lines {
            push_bounded(&mut out_lines, &mut out_bytes, line)?;
        }
        let start_u32 = saturating_u32(before).saturating_add(1);
        let end_u32 = saturating_u32(out_lines.len()).max(start_u32);
        changed_spans.push((start_u32, end_u32));
        copied = item.start_row.saturating_add(item.old_len);
        if copied >= orig_lines.len() {
            if let Some(flag) = item.override_trailing_nl {
                trailing_nl = flag;
                trailing_nl_overridden = true;
            }
        }
    }

    if let Some(tail) = orig_lines.get(copied..) {
        for &line in tail {
            push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
        }
    }

    if orig_lines.is_empty() && !out_lines.is_empty() && !trailing_nl && !trailing_nl_overridden {
        trailing_nl = true;
    }

    let mut rendered = out_lines.join("\n");
    if trailing_nl && !out_lines.is_empty() {
        rendered.push('\n');
    }

    if rendered == lf_text {
        return Err(EditError::rejected(
            Rejection::NoChange,
            format!("Patch for `{path}` produced no change."),
        ));
    }

    Ok((rendered, changed_spans))
}

fn resolve_pure_insert_row(
    orig_lines: &[&str],
    hunk: &UnifiedDiffHunk,
    search_floor: usize,
    allow_fuzzy: bool,
    path: &str,
    hunk_no: usize,
) -> Result<usize, EditError> {
    if hunk.end_of_file {
        return Ok(orig_lines.len());
    }
    if let Some(old_start) = hunk.old_start {
        if orig_lines.is_empty() {
            return Ok(0);
        }
        // Nothing shows whether the line number is still right, and a stale one would put the lines
        // in the wrong place without anyone noticing.
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!(
                "Hunk #{hunk_no} in `{path}` only adds lines after line {old_start}. Add unchanged lines around them, so that the place can be checked."
            ),
        ));
    }
    if let Some(ref header_text) = hunk.header {
        if let Some(row) = find_header_anchor(orig_lines, header_text, search_floor, allow_fuzzy) {
            return Ok(row.saturating_add(1).min(orig_lines.len()));
        }
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!(
                "Hunk #{hunk_no} in `{path}` could not locate insertion anchor `{header_text}`."
            ),
        ));
    }
    Ok(orig_lines.len())
}

fn find_header_anchor(
    orig_lines: &[&str],
    header: &str,
    search_floor: usize,
    allow_fuzzy: bool,
) -> Option<usize> {
    let target_trim = header.trim();
    if target_trim.is_empty() {
        return None;
    }
    let exact: Vec<usize> = orig_lines
        .iter()
        .enumerate()
        .skip(search_floor)
        .filter_map(|(idx, &line)| (line.trim() == target_trim).then_some(idx))
        .collect();
    if exact.len() == 1 {
        return exact.first().copied();
    }
    if !allow_fuzzy {
        return None;
    }
    let norm_target = normalize_line_fuzzy(target_trim);
    let prefix_hits: Vec<usize> = orig_lines
        .iter()
        .enumerate()
        .skip(search_floor)
        .filter_map(|(idx, &line)| {
            normalize_line_fuzzy(line)
                .starts_with(&norm_target)
                .then_some(idx)
        })
        .collect();
    if prefix_hits.len() == 1 {
        return prefix_hits.first().copied();
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "hunk matcher threads explicit bounds, context, and diagnostic labels cleanly"
)]
fn locate_hunk_sequence(
    orig_lines: &[&str],
    lf_text: &str,
    old_seq: &[&str],
    new_template: &[NewHunkLine<'_>],
    hunk: &UnifiedDiffHunk,
    search_floor: usize,
    allow_fuzzy: bool,
    threshold: f64,
    path: &str,
    hunk_no: usize,
) -> Result<(usize, Vec<String>), EditError> {
    let seq_len = old_seq.len();
    if orig_lines.len() < seq_len {
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!(
                "Hunk #{hunk_no} in `{path}` expects {seq_len} lines, but file only has {} lines.",
                orig_lines.len()
            ),
        ));
    }

    let max_start = orig_lines.len().saturating_sub(seq_len);
    let hint_idx = hunk
        .old_start
        .and_then(|line| line.checked_sub(1))
        .map(|zero| zero as usize);

    // Tier 1: exact line sequence match.
    let exact_hits = collect_matches(orig_lines, seq_len, search_floor, max_start, |slice| {
        slice == old_seq
    });
    if let Some(chosen) = pick_hunk_candidate(&exact_hits, hint_idx, hunk.end_of_file, max_start) {
        let actual_slice = orig_lines
            .get(chosen..chosen.saturating_add(seq_len))
            .unwrap_or(&[]);
        return Ok((
            chosen,
            materialize_hunk_lines(old_seq, actual_slice, new_template, false),
        ));
    }
    if exact_hits.len() > 1 {
        let lines: Vec<u32> = exact_hits.iter().map(|&idx| line_number(idx)).collect();
        let previews = build_line_previews(lf_text, &lines);
        return Err(format_ambiguity_error(
            path,
            exact_hits.len(),
            &lines,
            &previews,
            false,
        ));
    }

    // If search_floor skipped an earlier exact match (out-of-order hunks), check entire file.
    if search_floor > 0 {
        let full_exact =
            collect_matches(orig_lines, seq_len, 0, max_start, |slice| slice == old_seq);
        if let Some(chosen) =
            pick_hunk_candidate(&full_exact, hint_idx, hunk.end_of_file, max_start)
        {
            let actual_slice = orig_lines
                .get(chosen..chosen.saturating_add(seq_len))
                .unwrap_or(&[]);
            return Ok((
                chosen,
                materialize_hunk_lines(old_seq, actual_slice, new_template, false),
            ));
        }
        if full_exact.len() > 1 {
            let lines: Vec<u32> = full_exact.iter().map(|&idx| line_number(idx)).collect();
            let previews = build_line_previews(lf_text, &lines);
            return Err(format_ambiguity_error(
                path,
                full_exact.len(),
                &lines,
                &previews,
                false,
            ));
        }
    }

    if !allow_fuzzy || threshold >= 1.0 {
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!(
                "Hunk #{hunk_no} did not match `{path}` exactly (fuzzy matching disabled or threshold == 1.0)."
            ),
        ));
    }

    // Tier 2 (trailing-whitespace & Unicode normalized) and Tier 3 (whitespace/indentation
    // normalized) are gated by their respective confidence ceilings. Tier 4 Levenshtein DP
    // matches the strictest normalization allowed at `threshold`:
    // - threshold <= WHITESPACE_FUZZY_CONFIDENCE: full whitespace/Unicode normalization,
    // - threshold <= TRIM_END_FUZZY_CONFIDENCE: trailing-whitespace/Unicode normalization,
    // - threshold > TRIM_END_FUZZY_CONFIDENCE: raw un-normalized lines so trailing whitespace
    //   or Unicode punctuation cannot score 1.0 and bypass the 0.99 gate.
    let (dp_norm, needle_joined) = if threshold <= TRIM_END_FUZZY_CONFIDENCE {
        let old_trim: Vec<String> = old_seq
            .iter()
            .map(|line| normalize_line_trim_end(line))
            .collect();
        let trim_hits = collect_matches(orig_lines, seq_len, search_floor, max_start, |slice| {
            slice
                .iter()
                .zip(&old_trim)
                .all(|(&actual, expected)| normalize_line_trim_end(actual) == *expected)
        });
        if let Some(chosen) = pick_hunk_candidate(&trim_hits, hint_idx, hunk.end_of_file, max_start)
        {
            let actual_slice = orig_lines
                .get(chosen..chosen.saturating_add(seq_len))
                .unwrap_or(&[]);
            return Ok((
                chosen,
                materialize_hunk_lines(old_seq, actual_slice, new_template, false),
            ));
        }
        if trim_hits.len() > 1 {
            let lines: Vec<u32> = trim_hits.iter().map(|&idx| line_number(idx)).collect();
            let previews = build_line_previews(lf_text, &lines);
            return Err(format_ambiguity_error(
                path,
                trim_hits.len(),
                &lines,
                &previews,
                true,
            ));
        }

        if threshold <= WHITESPACE_FUZZY_CONFIDENCE {
            let old_norm: Vec<String> = old_seq
                .iter()
                .map(|line| normalize_line_fuzzy(line))
                .collect();
            let norm_hits =
                collect_matches(orig_lines, seq_len, search_floor, max_start, |slice| {
                    slice
                        .iter()
                        .zip(&old_norm)
                        .all(|(&actual, expected)| normalize_line_fuzzy(actual) == *expected)
                });
            if let Some(chosen) =
                pick_hunk_candidate(&norm_hits, hint_idx, hunk.end_of_file, max_start)
            {
                let actual_slice = orig_lines
                    .get(chosen..chosen.saturating_add(seq_len))
                    .unwrap_or(&[]);
                let materialized =
                    materialize_hunk_lines(old_seq, actual_slice, new_template, true);
                return Ok((chosen, materialized));
            }
            if norm_hits.len() > 1 {
                let lines: Vec<u32> = norm_hits.iter().map(|&idx| line_number(idx)).collect();
                let previews = build_line_previews(lf_text, &lines);
                return Err(format_ambiguity_error(
                    path,
                    norm_hits.len(),
                    &lines,
                    &previews,
                    true,
                ));
            }
            (HunkDpNormalization::Whitespace, old_norm.join("\n"))
        } else {
            (HunkDpNormalization::TrimEnd, old_trim.join("\n"))
        }
    } else {
        (HunkDpNormalization::Raw, old_seq.join("\n"))
    };

    // Tier 4: bounded Levenshtein fuzzy sequence match (fail closed when window count exceeds limit).
    let window_limit = max_start.saturating_sub(search_floor).saturating_add(1);
    if window_limit > MAX_HUNK_WINDOWS {
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!(
                "Hunk #{hunk_no} in `{path}` requires {window_limit} fuzzy windows (maximum is {MAX_HUNK_WINDOWS}); provide exact context or narrower hunk anchors."
            ),
        ));
    }
    let mut scored: Vec<(usize, f64)> = Vec::new();
    let mut dp_budget = MAX_FUZZY_DP_CELLS;
    for offset in 0..window_limit {
        let start = search_floor.saturating_add(offset);
        let Some(slice) = orig_lines.get(start..start.saturating_add(seq_len)) else {
            continue;
        };
        let candidate = match dp_norm {
            HunkDpNormalization::Whitespace => slice
                .iter()
                .map(|line| normalize_line_fuzzy(line))
                .collect::<Vec<_>>()
                .join("\n"),
            HunkDpNormalization::TrimEnd => slice
                .iter()
                .map(|line| normalize_line_trim_end(line))
                .collect::<Vec<_>>()
                .join("\n"),
            HunkDpNormalization::Raw => slice.join("\n"),
        };
        let score_opt =
            similarity_at_least_budgeted(&needle_joined, &candidate, threshold, &mut dp_budget);
        if dp_budget == 0 {
            return Err(EditError::rejected(
                Rejection::NoMatch,
                format!(
                    "Hunk #{hunk_no} in `{path}` exceeded bounded fuzzy DP search budget; provide exact context or narrower hunk anchors."
                ),
            ));
        }
        if let Some(score) = score_opt {
            scored.push((start, score));
        }
    }

    if scored.is_empty() {
        return Err(EditError::rejected(
            Rejection::NoMatch,
            format!("Hunk #{hunk_no} could not be placed in `{path}`."),
        ));
    }

    scored.sort_by(|lhs, rhs| rhs.1.total_cmp(&lhs.1).then_with(|| lhs.0.cmp(&rhs.0)));
    let mut distinct: Vec<(usize, f64)> = Vec::new();
    for (start, score) in scored {
        let end = start.saturating_add(seq_len);
        if !distinct
            .iter()
            .any(|&(kept, _)| start < kept.saturating_add(seq_len) && end > kept)
        {
            distinct.push((start, score));
        }
    }

    if let Some(&(best_start, best_score)) = distinct.first() {
        if distinct.len() > 1 {
            let runner_up = distinct.get(1).map_or(0.0, |&(_, score)| score);
            if best_score - runner_up < DOMINANT_FUZZY_DELTA {
                let lines: Vec<u32> = distinct.iter().map(|&(idx, _)| line_number(idx)).collect();
                let previews = build_line_previews(lf_text, &lines);
                return Err(format_ambiguity_error(
                    path,
                    distinct.len(),
                    &lines,
                    &previews,
                    true,
                ));
            }
        }
        let actual_slice = orig_lines
            .get(best_start..best_start.saturating_add(seq_len))
            .unwrap_or(&[]);
        let materialized = materialize_hunk_lines(
            old_seq,
            actual_slice,
            new_template,
            dp_norm == HunkDpNormalization::Whitespace,
        );
        return Ok((best_start, materialized));
    }

    Err(EditError::rejected(
        Rejection::NoMatch,
        format!("Hunk #{hunk_no} could not be placed in `{path}`."),
    ))
}

fn collect_matches(
    orig_lines: &[&str],
    seq_len: usize,
    floor: usize,
    max_start: usize,
    mut predicate: impl FnMut(&[&str]) -> bool,
) -> Vec<usize> {
    if floor > max_start {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in floor..=max_start {
        if let Some(slice) = orig_lines.get(start..start.saturating_add(seq_len)) {
            if predicate(slice) {
                hits.push(start);
            }
        }
    }
    hits
}

fn pick_hunk_candidate(
    hits: &[usize],
    hint_idx: Option<usize>,
    end_of_file: bool,
    max_start: usize,
) -> Option<usize> {
    if hits.len() == 1 {
        return hits.first().copied();
    }
    if hits.is_empty() {
        return None;
    }
    if end_of_file && hits.contains(&max_start) {
        return Some(max_start);
    }
    if let Some(hint) = hint_idx {
        if hits.contains(&hint) {
            return Some(hint);
        }
    }
    None
}

fn materialize_hunk_lines(
    old_seq: &[&str],
    actual_slice: &[&str],
    new_template: &[NewHunkLine<'_>],
    align_added_indent: bool,
) -> Vec<String> {
    let indent_shift = if align_added_indent {
        let old_indent = old_seq
            .iter()
            .find(|line| !line.trim().is_empty())
            .map_or("", |line| leading_whitespace(line));
        let actual_indent = actual_slice
            .iter()
            .find(|line| !line.trim().is_empty())
            .map_or("", |line| leading_whitespace(line));
        (old_indent != actual_indent).then_some((old_indent, actual_indent))
    } else {
        None
    };

    new_template
        .iter()
        .map(|entry| match *entry {
            NewHunkLine::PreserveOld(old_idx) => actual_slice
                .get(old_idx)
                .copied()
                .or_else(|| old_seq.get(old_idx).copied())
                .unwrap_or("")
                .to_owned(),
            NewHunkLine::Add(line) => {
                if let Some((old_indent, actual_indent)) = indent_shift {
                    if !line.trim().is_empty() {
                        if let Some(rest) = line.strip_prefix(old_indent) {
                            return format!("{actual_indent}{rest}");
                        }
                    }
                }
                line.to_owned()
            }
        })
        .collect()
}
