//! `EditMode::Sloppy` — whitespace- and indentation-tolerant anchored block replacement
//! using `@@:open` / `@@:find` / `@@:rep` / `@@:repn` / `@@:before` / `@@:after`.
//!
//! Supports interior block-gap elision (`…`), indentation preservation when replacing
//! whitespace-shifted blocks, and strict ambiguity refusal on multi-match anchors.

use serde::{Deserialize, Serialize};

use super::fuzzy::{
    adjust_block_indentation, build_line_previews, format_ambiguity_error, format_not_found_error,
    leading_whitespace, line_byte_ranges, normalize_unicode_char,
};
use crate::{
    engine::MAX_EDIT_FILE_BYTES,
    error::{EditError, Rejection},
    text::canonical_text,
    types::{line_number, saturating_u32},
};

/// Maximum operations allowed in one sloppy section.
const MAX_SLOPPY_OPERATIONS: usize = 256;

/// Maximum candidate combinations explored when matching elided `…` gap anchors.
const MAX_GAP_COMBINATIONS: usize = 2_048;

/// Action applied to the matched sloppy anchor span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SloppyAction {
    Replace { all: bool },
    InsertBefore,
    InsertAfter,
}

/// One parsed sloppy edit operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SloppyOperation {
    pub find: String,
    pub action: SloppyAction,
    pub body: String,
}

/// One file section parsed from a sloppy script (`@@:open <path>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SloppySection {
    pub path: String,
    pub operations: Vec<SloppyOperation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SloppyDirective<'a> {
    Open(&'a str),
    Find,
    Replace { all: bool },
    InsertBefore,
    InsertAfter,
}

fn parse_directive(line: &str) -> Option<SloppyDirective<'_>> {
    let rest = line.strip_prefix("@@:")?;
    match rest {
        "find" => Some(SloppyDirective::Find),
        "rep" => Some(SloppyDirective::Replace { all: false }),
        "repn" => Some(SloppyDirective::Replace { all: true }),
        "before" => Some(SloppyDirective::InsertBefore),
        "after" => Some(SloppyDirective::InsertAfter),
        "open" => Some(SloppyDirective::Open("")),
        other => other
            .strip_prefix("open ")
            .map(|path| SloppyDirective::Open(path.trim())),
    }
}

fn is_stray_directive(line: &str) -> bool {
    parse_directive(line).is_none()
        && line.strip_prefix("@@:").is_some_and(|rest| {
            rest.trim().is_empty() || rest.starts_with(|ch: char| ch.is_ascii_alphabetic())
        })
}

fn decode_escaped_row(row: &str) -> &str {
    if let Some(rest) = row.strip_prefix('\\') {
        let unslashed = rest.trim_start_matches('\\');
        if parse_directive(unslashed).is_some() || is_stray_directive(unslashed) {
            return rest;
        }
    }
    row
}

fn parse_open_path(raw: &str) -> Result<String, EditError> {
    if raw.is_empty() {
        return Err(EditError::parse(
            "Missing file target: use `@@:open relative/path.rs`.",
        ));
    }
    if raw.starts_with('"') {
        let parsed: String = serde_json::from_str(raw).map_err(|err| {
            EditError::parse(format!(
                "Invalid JSON-quoted path `{raw}` in `@@:open`: {err}"
            ))
        })?;
        if parsed.trim().is_empty() {
            return Err(EditError::parse("Empty path in `@@:open`."));
        }
        return Ok(parsed);
    }
    Ok(raw.to_owned())
}

/// Parse a sloppy edit script containing one or more `@@:open <path>` sections (or a single
/// section body when `default_path` is provided).
pub fn parse_sloppy_sections(
    raw: &str,
    default_path: Option<&str>,
) -> Result<Vec<SloppySection>, EditError> {
    let normalized = canonical_text(raw);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut sections: Vec<SloppySection> = Vec::new();
    let mut current_path: Option<String> = default_path.map(str::to_owned);
    let mut current_ops: Vec<SloppyOperation> = Vec::new();
    let mut cursor = 0usize;

    while let Some(&line) = lines.get(cursor) {
        if line.trim().is_empty() && current_path.is_none() {
            cursor = cursor.saturating_add(1);
            continue;
        }
        if let Some(SloppyDirective::Open(raw_path)) = parse_directive(line) {
            if let Some(prev_path) = current_path.take() {
                if !current_ops.is_empty() {
                    push_section(&mut sections, prev_path, std::mem::take(&mut current_ops));
                }
            }
            current_path = Some(parse_open_path(raw_path)?);
            cursor = cursor.saturating_add(1);
            continue;
        }

        if matches!(parse_directive(line), Some(SloppyDirective::Find)) {
            if current_path.is_none() {
                return Err(EditError::parse(
                    "Missing file target before `@@:find`: start with `@@:open relative/path`.",
                ));
            }
            cursor = cursor.saturating_add(1);
            let mut find_rows = Vec::new();
            while let Some(&inner) = lines.get(cursor) {
                if parse_directive(inner).is_some() {
                    break;
                }
                if is_stray_directive(inner) {
                    return Err(EditError::parse(format!(
                        "Line {}: unknown sloppy directive `{inner}` (prefix with `\\` for literal text).",
                        cursor.saturating_add(1)
                    )));
                }
                find_rows.push(decode_escaped_row(inner));
                cursor = cursor.saturating_add(1);
            }
            if find_rows.is_empty() || find_rows.iter().all(|row| row.trim().is_empty()) {
                return Err(EditError::parse(
                    "`@@:find` requires at least one non-empty anchor row.",
                ));
            }
            let Some(action_directive) = lines.get(cursor).and_then(|row| parse_directive(row))
            else {
                return Err(EditError::parse(
                    "Expected `@@:rep`, `@@:repn`, `@@:before`, or `@@:after` after `@@:find` block.",
                ));
            };
            let action = match action_directive {
                SloppyDirective::Replace { all } => SloppyAction::Replace { all },
                SloppyDirective::InsertBefore => SloppyAction::InsertBefore,
                SloppyDirective::InsertAfter => SloppyAction::InsertAfter,
                SloppyDirective::Open(_) | SloppyDirective::Find => {
                    return Err(EditError::parse(
                        "Expected `@@:rep`, `@@:repn`, `@@:before`, or `@@:after` after `@@:find` block.",
                    ));
                }
            };
            cursor = cursor.saturating_add(1);

            let mut body_rows = Vec::new();
            while let Some(&inner) = lines.get(cursor) {
                if parse_directive(inner).is_some() {
                    break;
                }
                if is_stray_directive(inner) {
                    return Err(EditError::parse(format!(
                        "Line {}: unknown sloppy directive `{inner}` (prefix with `\\` for literal text).",
                        cursor.saturating_add(1)
                    )));
                }
                body_rows.push(decode_escaped_row(inner));
                cursor = cursor.saturating_add(1);
            }
            // Strip a single trailing empty row introduced by final newline of the script.
            if cursor == lines.len() && body_rows.last() == Some(&"") && normalized.ends_with('\n')
            {
                body_rows.pop();
            }

            if matches!(
                action,
                SloppyAction::InsertBefore | SloppyAction::InsertAfter
            ) && body_rows.is_empty()
            {
                return Err(EditError::parse(
                    "`@@:before` and `@@:after` require at least one row of text to insert.",
                ));
            }

            current_ops.push(SloppyOperation {
                find: find_rows.join("\n"),
                action,
                body: body_rows.join("\n"),
            });
            continue;
        }

        if line.trim().is_empty() {
            cursor = cursor.saturating_add(1);
            continue;
        }

        return Err(EditError::parse(format!(
            "Line {}: unexpected row `{line}`. Expected `@@:open <path>` or `@@:find`.",
            cursor.saturating_add(1)
        )));
    }

    if let Some(last_path) = current_path {
        if current_ops.is_empty() {
            return Err(EditError::parse(format!(
                "Section `{last_path}` contains no sloppy operations."
            )));
        }
        push_section(&mut sections, last_path, current_ops);
    }

    if sections.is_empty() {
        return Err(EditError::parse(
            "Missing file target: start sloppy payload with `@@:open relative/path`.",
        ));
    }

    Ok(sections)
}

fn push_section(sections: &mut Vec<SloppySection>, path: String, operations: Vec<SloppyOperation>) {
    if let Some(existing) = sections.iter_mut().find(|sec| sec.path == path) {
        existing.operations.extend(operations);
    } else {
        sections.push(SloppySection { path, operations });
    }
}

#[derive(Debug, Clone)]
struct PlannedSloppyEdit {
    start_row: usize,
    end_row: usize,
    action: SloppyAction,
    replacement_lines: Vec<String>,
}

/// Apply parsed [`SloppyOperation`]s to LF-normalized `lf_text`.
///
/// Matches anchors tolerating whitespace/indentation and Unicode punctuation drift, supports
/// interior `…` block-gap elision, refuses ambiguous matches on single-target actions,
/// refuses overlapping mutations, and refuses no-op results.
pub fn apply_sloppy_operations(
    path: &str,
    lf_text: &str,
    operations: &[SloppyOperation],
) -> Result<(String, Vec<(u32, u32)>), EditError> {
    if operations.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!("No sloppy operations provided for `{path}`."),
        ));
    }
    if operations.len() > MAX_SLOPPY_OPERATIONS {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Sloppy section for `{path}` has {} operations (maximum is {MAX_SLOPPY_OPERATIONS}).",
                operations.len()
            ),
        ));
    }

    if lf_text.len() > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Sloppy input for `{path}` ({} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes).",
                lf_text.len()
            ),
        ));
    }

    let had_trailing_nl = lf_text.ends_with('\n');
    let ranges = line_byte_ranges(lf_text);
    let orig_lines: Vec<&str> = ranges
        .iter()
        .map(|&(start, end)| lf_text.get(start..end).unwrap_or(""))
        .collect();
    let norm_lines: Vec<String> = orig_lines
        .iter()
        .map(|line| normalize_sloppy_line(line))
        .collect();

    let mut planned: Vec<PlannedSloppyEdit> = Vec::new();
    let mut planned_replacement_bytes: usize = 0;
    for (op_idx, op) in operations.iter().enumerate() {
        let op_no = op_idx.saturating_add(1);
        let allow_all = matches!(op.action, SloppyAction::Replace { all: true });
        let candidates =
            locate_sloppy_anchor(&orig_lines, &norm_lines, &op.find, allow_all, path, op_no)?;
        if candidates.is_empty() {
            return Err(format_not_found_error(path, None, 0.0, None));
        }

        let selected: Vec<(usize, usize)> = match op.action {
            SloppyAction::Replace { all: true } => select_non_overlapping(&candidates),
            SloppyAction::Replace { all: false }
            | SloppyAction::InsertBefore
            | SloppyAction::InsertAfter => {
                if candidates.len() > 1 {
                    let line_nos: Vec<u32> = candidates
                        .iter()
                        .map(|&(start, _)| line_number(start))
                        .collect();
                    let previews = build_line_previews(lf_text, &line_nos);
                    return Err(format_ambiguity_error(
                        path,
                        candidates.len(),
                        &line_nos,
                        &previews,
                        true,
                    ));
                }
                candidates
            }
        };

        for (start_row, end_row) in selected {
            let matched_block = orig_lines.get(start_row..end_row).unwrap_or(&[]).join("\n");
            let adjusted = match op.action {
                SloppyAction::Replace { .. } => {
                    if op.body.is_empty() {
                        String::new()
                    } else {
                        adjust_block_indentation(&op.find, &matched_block, &op.body)
                    }
                }
                SloppyAction::InsertBefore | SloppyAction::InsertAfter => {
                    let target_indent = orig_lines
                        .get(start_row)
                        .map_or("", |line| leading_whitespace(line));
                    align_insertion_indent(&op.find, target_indent, &op.body)
                }
            };
            let replacement_lines: Vec<String> = if matches!(
                op.action,
                SloppyAction::Replace { .. }
            ) && adjusted.is_empty()
                && op.body.is_empty()
            {
                Vec::new()
            } else {
                planned_replacement_bytes =
                    planned_replacement_bytes.saturating_add(adjusted.len());
                if planned_replacement_bytes > MAX_EDIT_FILE_BYTES {
                    return Err(EditError::rejected(
                        Rejection::InvalidInput,
                        format!(
                            "Sloppy edits for `{path}` exceed maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                        ),
                    ));
                }
                adjusted.split('\n').map(str::to_owned).collect()
            };
            planned.push(PlannedSloppyEdit {
                start_row,
                end_row,
                action: op.action,
                replacement_lines,
            });
        }
    }

    // Sort planned edits by span start and reject any direct or transitive overlap cleanly
    // (including insertion-vs-insertion overlaps, because every edit emits its anchor span).
    planned.sort_by_key(|edit| (edit.start_row, edit.end_row));
    let mut max_end = 0usize;
    for edit in &planned {
        if edit.start_row < max_end {
            return Err(EditError::rejected(
                Rejection::Overlap,
                format!(
                    "Overlapping sloppy edits target line {} in `{path}`.",
                    line_number(edit.start_row)
                ),
            ));
        }
        max_end = max_end.max(edit.end_row);
    }

    let mut out_lines: Vec<String> = Vec::with_capacity(orig_lines.len());
    let mut out_bytes: usize = 0;
    let mut changed_spans: Vec<(u32, u32)> = Vec::new();
    let mut copied = 0usize;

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
                    "Sloppy output for `{path}` exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                ),
            ));
        }
        out.push(line);
        Ok(())
    };

    for edit in planned {
        if edit.start_row < copied {
            return Err(EditError::apply(format!(
                "internal error: overlapping sloppy edit reached renderer at line {} in `{path}`.",
                line_number(edit.start_row)
            )));
        }
        if let Some(unchanged) = orig_lines.get(copied..edit.start_row) {
            for &line in unchanged {
                push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
            }
        }
        let before_len = out_lines.len();
        match edit.action {
            SloppyAction::Replace { .. } => {
                for line in edit.replacement_lines {
                    push_bounded(&mut out_lines, &mut out_bytes, line)?;
                }
                copied = edit.end_row;
            }
            SloppyAction::InsertBefore => {
                for line in edit.replacement_lines {
                    push_bounded(&mut out_lines, &mut out_bytes, line)?;
                }
                if let Some(anchor_slice) = orig_lines.get(edit.start_row..edit.end_row) {
                    for &line in anchor_slice {
                        push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
                    }
                }
                copied = edit.end_row;
            }
            SloppyAction::InsertAfter => {
                if let Some(anchor_slice) = orig_lines.get(edit.start_row..edit.end_row) {
                    for &line in anchor_slice {
                        push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
                    }
                }
                for line in edit.replacement_lines {
                    push_bounded(&mut out_lines, &mut out_bytes, line)?;
                }
                copied = edit.end_row;
            }
        }
        let start_u32 = saturating_u32(before_len).saturating_add(1);
        let end_u32 = saturating_u32(out_lines.len()).max(start_u32);
        changed_spans.push((start_u32, end_u32));
    }

    if let Some(tail) = orig_lines.get(copied..) {
        for &line in tail {
            push_bounded(&mut out_lines, &mut out_bytes, line.to_owned())?;
        }
    }

    let mut result = out_lines.join("\n");
    if had_trailing_nl && !out_lines.is_empty() {
        result.push('\n');
    }

    if result == lf_text {
        return Err(EditError::rejected(
            Rejection::NoChange,
            format!("Sloppy edits to `{path}` produced no change."),
        ));
    }

    Ok((result, changed_spans))
}

fn normalize_sloppy_line(line: &str) -> String {
    line.chars()
        .filter(|ch| !ch.is_whitespace())
        .map(normalize_unicode_char)
        .collect()
}

fn has_identifier_char(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

fn is_gap_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "…" || trimmed == "..."
}

fn locate_sloppy_anchor(
    orig_lines: &[&str],
    norm_lines: &[String],
    find_block: &str,
    allow_all: bool,
    path: &str,
    op_no: usize,
) -> Result<Vec<(usize, usize)>, EditError> {
    let raw_rows: Vec<&str> = find_block.split('\n').collect();
    if !raw_rows.iter().any(|row| has_identifier_char(row)) {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Sloppy operation #{op_no} for `{path}` has an overly generic anchor; include a distinctive identifier or statement."
            ),
        ));
    }

    // Split on whole-line `…` or `...` elision markers into contiguous literal segments.
    let mut segments: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut saw_gap = false;
    for row in raw_rows {
        if is_gap_line(row) {
            saw_gap = true;
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else {
            current.push(row);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }

    if segments.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!("Sloppy operation #{op_no} for `{path}` needs visible anchor lines."),
        ));
    }

    // Single contiguous block (no gap): try exact -> trimmed/normalized whitespace match.
    if !saw_gap && segments.len() == 1 {
        if let Some(seg) = segments.first() {
            let exact = match_segment_exact(orig_lines, seg);
            if !exact.is_empty() {
                return Ok(exact);
            }
            return Ok(match_segment_normalized(norm_lines, seg));
        }
    }

    // Multi-segment block with `…` gap(s): locate every segment via normalized matching so an
    // outer exact delimiter (e.g. column-0 `}`) can never shadow an indented closing segment,
    // preferring relative-indentation-consistent chains before falling back to arbitrary normalized
    // indentation, and preferring all-exact chains when present.
    let mut per_segment: Vec<Vec<(usize, usize)>> = Vec::with_capacity(segments.len());
    for seg in &segments {
        let hits = match_segment_normalized(norm_lines, seg);
        if hits.is_empty() {
            return Ok(Vec::new());
        }
        per_segment.push(hits);
    }

    let first_seg = segments.first().map_or(&[][..], Vec::as_slice);
    let authored_base_indent = first_nonblank_segment_indent(first_seg);
    let mut spans: Vec<(usize, usize, bool)> = Vec::new();
    let mut combinations = 0usize;
    let first_hits = per_segment.first().map_or(&[][..], Vec::as_slice);

    for &(open_start, open_end) in first_hits {
        if combinations >= MAX_GAP_COMBINATIONS {
            if !allow_all {
                let finalized = finalize_gap_spans(spans);
                if finalized.len() > 1 {
                    return Ok(finalized);
                }
            }
            return Err(EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "Sloppy operation #{op_no} for `{path}` exceeded bounded gap-matching limit ({MAX_GAP_COMBINATIONS} combinations); provide more specific anchor lines."
                ),
            ));
        }

        let open_exact = orig_lines.get(open_start..open_end) == Some(first_seg);
        let matched_base_indent = orig_lines
            .get(open_start..open_end)
            .map_or("", first_nonblank_segment_indent);

        let indent_ctx = RelativeIndentContext {
            authored_base_indent,
            matched_base_indent,
        };
        let chained = match find_nearest_chain_end(
            orig_lines,
            &segments,
            &per_segment,
            1,
            open_end,
            Some(indent_ctx),
            &mut combinations,
        ) {
            Ok(Some(hit)) => Ok(Some(hit)),
            Ok(None) => find_nearest_chain_end(
                orig_lines,
                &segments,
                &per_segment,
                1,
                open_end,
                None,
                &mut combinations,
            ),
            Err(()) => Err(()),
        };

        match chained {
            Ok(Some((best_end, tail_exact))) => {
                spans.push((open_start, best_end, open_exact && tail_exact));
            }
            Ok(None) => {}
            Err(()) => {
                if !allow_all {
                    let finalized = finalize_gap_spans(spans);
                    if finalized.len() > 1 {
                        return Ok(finalized);
                    }
                }
                return Err(EditError::rejected(
                    Rejection::InvalidInput,
                    format!(
                        "Sloppy operation #{op_no} for `{path}` exceeded bounded gap-matching limit ({MAX_GAP_COMBINATIONS} combinations); provide more specific anchor lines."
                    ),
                ));
            }
        }
    }
    Ok(finalize_gap_spans(spans))
}

#[derive(Clone, Copy)]
struct RelativeIndentContext<'a> {
    authored_base_indent: &'a str,
    matched_base_indent: &'a str,
}

fn finalize_gap_spans(spans: Vec<(usize, usize, bool)>) -> Vec<(usize, usize)> {
    let has_exact = spans.iter().any(|&(_, _, is_exact)| is_exact);
    if has_exact {
        spans
            .into_iter()
            .filter_map(|(start, end, is_exact)| is_exact.then_some((start, end)))
            .collect()
    } else {
        spans
            .into_iter()
            .map(|(start, end, _)| (start, end))
            .collect()
    }
}

fn first_nonblank_segment_indent<'a>(lines: &[&'a str]) -> &'a str {
    lines
        .iter()
        .copied()
        .find(|line| !line.trim().is_empty())
        .map_or("", leading_whitespace)
}

fn segment_matches_relative_indent(
    orig_lines: &[&str],
    start: usize,
    seg: &[&str],
    ctx: RelativeIndentContext<'_>,
) -> bool {
    let Some(actual_slice) = orig_lines.get(start..start.saturating_add(seg.len())) else {
        return false;
    };
    seg.iter()
        .zip(actual_slice.iter())
        .all(|(&seg_line, &actual_line)| {
            if seg_line.trim().is_empty() {
                return actual_line.trim().is_empty();
            }
            let seg_indent = leading_whitespace(seg_line);
            let actual_indent = leading_whitespace(actual_line);
            if seg_indent == ctx.authored_base_indent {
                actual_indent == ctx.matched_base_indent
            } else if let Some(extra) = seg_indent.strip_prefix(ctx.authored_base_indent) {
                actual_indent.strip_prefix(ctx.matched_base_indent) == Some(extra)
            } else if let Some(dedent) = ctx.authored_base_indent.strip_prefix(seg_indent) {
                ctx.matched_base_indent.strip_suffix(dedent) == Some(actual_indent)
            } else {
                false
            }
        })
}

fn find_nearest_chain_end(
    orig_lines: &[&str],
    segments: &[Vec<&str>],
    per_segment: &[Vec<(usize, usize)>],
    seg_idx: usize,
    prev_end: usize,
    indent_ctx: Option<RelativeIndentContext<'_>>,
    combinations: &mut usize,
) -> Result<Option<(usize, bool)>, ()> {
    let Some(hits) = per_segment.get(seg_idx) else {
        return Ok(Some((prev_end, true)));
    };
    let seg = segments.get(seg_idx).map_or(&[][..], Vec::as_slice);
    let first_idx = hits.partition_point(|&(start, _)| start < prev_end);
    for &(start, end) in hits.get(first_idx..).unwrap_or(&[]) {
        if *combinations >= MAX_GAP_COMBINATIONS {
            return Err(());
        }
        *combinations = combinations.saturating_add(1);
        if let Some(ctx) = indent_ctx {
            if !segment_matches_relative_indent(orig_lines, start, seg, ctx) {
                continue;
            }
        }
        let seg_exact = orig_lines.get(start..end) == Some(seg);
        if seg_idx.saturating_add(1) == per_segment.len() {
            return Ok(Some((end, seg_exact)));
        }
        if let Some((final_end, rest_exact)) = find_nearest_chain_end(
            orig_lines,
            segments,
            per_segment,
            seg_idx.saturating_add(1),
            end,
            indent_ctx,
            combinations,
        )? {
            return Ok(Some((final_end, seg_exact && rest_exact)));
        }
    }
    Ok(None)
}

fn match_segment_exact(orig_lines: &[&str], seg: &[&str]) -> Vec<(usize, usize)> {
    let seg_len = seg.len();
    if seg_len == 0 || orig_lines.len() < seg_len {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in 0..=orig_lines.len().saturating_sub(seg_len) {
        if orig_lines.get(start..start.saturating_add(seg_len)) == Some(seg) {
            hits.push((start, start.saturating_add(seg_len)));
        }
    }
    hits
}

fn match_segment_normalized(norm_lines: &[String], seg: &[&str]) -> Vec<(usize, usize)> {
    let seg_norm: Vec<String> = seg.iter().map(|line| normalize_sloppy_line(line)).collect();
    let seg_len = seg_norm.len();
    if seg_len == 0 || norm_lines.len() < seg_len {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in 0..=norm_lines.len().saturating_sub(seg_len) {
        if norm_lines.get(start..start.saturating_add(seg_len)) == Some(seg_norm.as_slice()) {
            hits.push((start, start.saturating_add(seg_len)));
        }
    }
    hits
}

fn select_non_overlapping(candidates: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for &(start, end) in candidates {
        if out.last().is_some_and(|&(_, prev_end)| start < prev_end) {
            continue;
        }
        out.push((start, end));
    }
    out
}

fn align_insertion_indent(find_block: &str, target_indent: &str, body: &str) -> String {
    let authored_indent = find_block
        .split('\n')
        .find(|line| !line.trim().is_empty())
        .map_or("", leading_whitespace);
    if authored_indent == target_indent {
        return body.to_owned();
    }
    let mut out = Vec::new();
    for line in body.split('\n') {
        if line.trim().is_empty() {
            out.push(line.to_owned());
        } else if let Some(rest) = line.strip_prefix(authored_indent) {
            let mut adjusted =
                String::with_capacity(target_indent.len().saturating_add(rest.len()));
            adjusted.push_str(target_indent);
            adjusted.push_str(rest);
            out.push(adjusted);
        } else {
            out.push(line.to_owned());
        }
    }
    out.join("\n")
}
