//! `EditMode::Replace` — exact and bounded fuzzy unique substring replacement with clear
//! ambiguity diagnostics and optional `replace_all`.

use serde::{Deserialize, Serialize};

use super::fuzzy::{
    DEFAULT_FUZZY_THRESHOLD, MatchFailure, adjust_block_indentation, find_all_exact_bytes,
    find_unique_match, format_ambiguity_error, format_not_found_error, format_window_limit_error,
    line_number_at_byte, validate_fuzzy_threshold,
};
use crate::{
    auto_repair::{EditAutoRepair, RepairEditNote},
    engine::MAX_EDIT_FILE_BYTES,
    error::{EditError, Rejection},
    text::canonical_text,
    types::saturating_u32,
};

/// Maximum replacement operations allowed in a single replace request.
const MAX_REPLACE_EDITS: usize = 256;

/// One `old_string` -> `new_string` replacement step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceEdit {
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}

/// Structured replace request targeting a single relative workspace path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplaceRequest {
    pub path: String,
    pub edits: Vec<ReplaceEdit>,
    #[serde(default = "default_allow_fuzzy")]
    pub allow_fuzzy: bool,
    #[serde(default = "default_fuzzy_threshold")]
    pub fuzzy_threshold: f64,
}

const fn default_allow_fuzzy() -> bool {
    true
}

const fn default_fuzzy_threshold() -> f64 {
    DEFAULT_FUZZY_THRESHOLD
}

/// Match provenance recorded for one applied [`ReplaceEdit`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReplaceMatchInfo {
    pub start_line: u32,
    pub match_count: usize,
    pub fuzzy: bool,
    pub confidence: f64,
}

/// Outcome of applying one or more [`ReplaceEdit`] steps to LF-normalized text.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplaceResult {
    pub text: String,
    pub matches: Vec<ReplaceMatchInfo>,
    pub changed_spans: Vec<(u32, u32)>,
}

/// Apply a sequence of exact or bounded-fuzzy replacements to LF-normalized `lf_text`.
///
/// Refuses ambiguous multi-match targets when `replace_all` is false, refuses missing targets
/// with closest-match diagnostics, and refuses net no-op replacements.
pub fn apply_replace_edits(
    path: &str,
    lf_text: &str,
    edits: &[ReplaceEdit],
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
) -> Result<ReplaceResult, EditError> {
    apply_replace_edits_with_repair(path, lf_text, edits, allow_fuzzy, fuzzy_threshold, None)
        .map(|(result, _)| result)
}

/// Apply a sequence of replacements against an evolving working buffer, optionally running
/// deterministic whitespace auto-repair per step when `allow_fuzzy && threshold < 1.0`.
pub(crate) fn apply_replace_edits_with_repair(
    path: &str,
    lf_text: &str,
    edits: &[ReplaceEdit],
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
    repairer: Option<&EditAutoRepair>,
) -> Result<(ReplaceResult, Vec<RepairEditNote>), EditError> {
    if edits.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!("Replace request for `{path}` must contain at least one edit."),
        ));
    }
    if edits.len() > MAX_REPLACE_EDITS {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Replace request for `{path}` has {} edits (maximum is {MAX_REPLACE_EDITS}).",
                edits.len()
            ),
        ));
    }
    let threshold = validate_fuzzy_threshold(fuzzy_threshold)?;
    if lf_text.len() > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Replace input for `{path}` ({} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes).",
                lf_text.len()
            ),
        ));
    }

    let mut working = lf_text.to_owned();
    let mut match_records = Vec::with_capacity(edits.len());
    let mut changed_spans = Vec::with_capacity(edits.len());
    let mut repair_notes = Vec::new();

    for (idx, edit) in edits.iter().enumerate() {
        let old_lf = canonical_text(&edit.old_string);
        let new_lf = canonical_text(&edit.new_string);
        if old_lf.is_empty() {
            return Err(EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "Replace edit #{} for `{path}` has an empty `old_string`.",
                    idx.saturating_add(1)
                ),
            ));
        }

        if edit.replace_all {
            let exact = find_all_exact_bytes(&working, &old_lf);
            if exact.is_empty() {
                if allow_fuzzy {
                    let matched = find_unique_match(&working, &old_lf, true, threshold).map_err(
                        |failure| match failure {
                            MatchFailure::Ambiguous {
                                count,
                                lines,
                                previews,
                                fuzzy,
                            } => format_ambiguity_error(path, count, &lines, &previews, fuzzy),
                            MatchFailure::NotFound {
                                closest_line,
                                closest_similarity,
                                closest_preview,
                            } => format_not_found_error(
                                path,
                                closest_line,
                                closest_similarity,
                                closest_preview.as_deref(),
                            ),
                            MatchFailure::WindowLimitExceeded {
                                windows,
                                max_windows,
                            } => format_window_limit_error(path, windows, max_windows),
                        },
                    )?;
                    let adjusted =
                        adjust_block_indentation(&old_lf, &matched.matched_text, &new_lf);
                    let span = span_for_replacement(matched.start_line, &adjusted);
                    working = splice_bytes(
                        path,
                        &working,
                        matched.start_byte,
                        matched.end_byte,
                        &adjusted,
                    )?;
                    match_records.push(ReplaceMatchInfo {
                        start_line: matched.start_line,
                        match_count: 1,
                        fuzzy: matched.fuzzy,
                        confidence: matched.confidence,
                    });
                    changed_spans.push(span);
                } else {
                    return Err(format_not_found_error(path, None, 0.0, None));
                }
            } else {
                let first_line = exact
                    .first()
                    .map_or(1, |&offset| line_number_at_byte(&working, offset));
                let (replaced, count) =
                    replace_all_non_overlapping(path, &working, &old_lf, &new_lf)?;
                working = replaced;
                let span = span_for_replacement(first_line, &new_lf);
                match_records.push(ReplaceMatchInfo {
                    start_line: first_line,
                    match_count: count,
                    fuzzy: false,
                    confidence: 1.0,
                });
                changed_spans.push(span);
            }
            continue;
        }

        if allow_fuzzy && threshold < 1.0 {
            if let Some(repairer_engine) = repairer {
                if let Ok(Some((repaired, matched))) = repairer_engine
                    .repair_replace_snippet_with_match(
                        path,
                        &working,
                        &edit.old_string,
                        &edit.new_string,
                        threshold,
                    )
                {
                    let span = span_for_replacement(matched.start_line, &repaired.new_string);
                    working = splice_bytes(
                        path,
                        &working,
                        matched.start_byte,
                        matched.end_byte,
                        &repaired.new_string,
                    )?;
                    repair_notes.extend(repaired.notes);
                    match_records.push(ReplaceMatchInfo {
                        start_line: matched.start_line,
                        match_count: 1,
                        fuzzy: true,
                        confidence: matched.confidence,
                    });
                    changed_spans.push(span);
                    continue;
                }
            }
        }

        let matched =
            find_unique_match(&working, &old_lf, allow_fuzzy, threshold).map_err(|failure| {
                match failure {
                    MatchFailure::Ambiguous {
                        count,
                        lines,
                        previews,
                        fuzzy,
                    } => format_ambiguity_error(path, count, &lines, &previews, fuzzy),
                    MatchFailure::NotFound {
                        closest_line,
                        closest_similarity,
                        closest_preview,
                    } => format_not_found_error(
                        path,
                        closest_line,
                        closest_similarity,
                        closest_preview.as_deref(),
                    ),
                    MatchFailure::WindowLimitExceeded {
                        windows,
                        max_windows,
                    } => format_window_limit_error(path, windows, max_windows),
                }
            })?;

        let replacement = if matched.fuzzy {
            adjust_block_indentation(&old_lf, &matched.matched_text, &new_lf)
        } else {
            new_lf
        };
        let span = span_for_replacement(matched.start_line, &replacement);
        working = splice_bytes(
            path,
            &working,
            matched.start_byte,
            matched.end_byte,
            &replacement,
        )?;
        match_records.push(ReplaceMatchInfo {
            start_line: matched.start_line,
            match_count: 1,
            fuzzy: matched.fuzzy,
            confidence: matched.confidence,
        });
        changed_spans.push(span);
    }

    if working == lf_text {
        return Err(EditError::rejected(
            Rejection::NoChange,
            format!(
                "Edits to `{path}` produced no change: replacement text is identical to the existing content."
            ),
        ));
    }

    Ok((
        ReplaceResult {
            text: working,
            matches: match_records,
            changed_spans,
        },
        repair_notes,
    ))
}

/// Parse a script-encoded `Replace` payload: either a JSON [`ReplaceRequest`] (or single-edit
/// JSON object `{path, old_string, new_string, replace_all?}`) OR `<<<<<<< SEARCH` / `=======` /
/// `>>>>>>> REPLACE` blocks (optionally prefixed with `# path` or `FILE: path`).
pub fn parse_replace_script(
    raw: &str,
    default_path: Option<&str>,
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
) -> Result<Vec<ReplaceRequest>, EditError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Empty replace payload.",
        ));
    }

    if trimmed.starts_with('{') {
        return parse_replace_json(trimmed, default_path, allow_fuzzy, fuzzy_threshold);
    }

    parse_search_replace_blocks(raw, default_path, allow_fuzzy, fuzzy_threshold)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReplaceJson {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    old_string: Option<String>,
    #[serde(default)]
    new_string: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default)]
    edits: Option<Vec<ReplaceEdit>>,
    #[serde(default)]
    allow_fuzzy: Option<bool>,
    #[serde(default)]
    fuzzy_threshold: Option<f64>,
}

fn parse_replace_json(
    trimmed: &str,
    default_path: Option<&str>,
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
) -> Result<Vec<ReplaceRequest>, EditError> {
    let parsed: RawReplaceJson = serde_json::from_str(trimmed)
        .map_err(|err| EditError::parse(format!("Invalid replace JSON payload: {err}")))?;
    let path = parsed
        .path
        .or_else(|| default_path.map(str::to_owned))
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| EditError::parse("Replace JSON payload requires a non-empty `path`."))?;

    if parsed.edits.is_some()
        && (parsed.old_string.is_some() || parsed.new_string.is_some() || parsed.replace_all)
    {
        return Err(EditError::parse(
            "Replace JSON payload cannot combine `edits` with `old_string`, `new_string`, or `replace_all`.",
        ));
    }

    let edits = if let Some(batch) = parsed.edits {
        batch
    } else if let (Some(old_string), Some(new_string)) = (parsed.old_string, parsed.new_string) {
        vec![ReplaceEdit {
            old_string,
            new_string,
            replace_all: parsed.replace_all,
        }]
    } else {
        return Err(EditError::parse(
            "Replace JSON payload requires either `edits` or both `old_string` and `new_string`.",
        ));
    };

    Ok(vec![ReplaceRequest {
        path,
        edits,
        allow_fuzzy: parsed.allow_fuzzy.unwrap_or(allow_fuzzy),
        fuzzy_threshold: parsed.fuzzy_threshold.unwrap_or(fuzzy_threshold),
    }])
}

fn parse_search_replace_blocks(
    raw: &str,
    default_path: Option<&str>,
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
) -> Result<Vec<ReplaceRequest>, EditError> {
    let normalized = canonical_text(raw);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut requests: Vec<ReplaceRequest> = Vec::new();
    let mut current_path: Option<String> = default_path.map(str::to_owned);
    let mut cursor = 0usize;

    while let Some(&line) = lines.get(cursor) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            cursor = cursor.saturating_add(1);
            continue;
        }
        if let Some(header_path) = parse_block_file_header(trimmed) {
            current_path = Some(header_path.to_owned());
            cursor = cursor.saturating_add(1);
            continue;
        }
        if trimmed == "<<<<<<< SEARCH" || trimmed == "<<<<<<<" {
            let path = current_path.clone().ok_or_else(|| {
                EditError::parse(
                    "Missing target file path before `<<<<<<< SEARCH` (prefix with `FILE: path` or `# path`).",
                )
            })?;
            cursor = cursor.saturating_add(1);
            let mut old_lines = Vec::new();
            let mut found_sep = false;
            while let Some(&inner) = lines.get(cursor) {
                if inner.trim() == "=======" {
                    found_sep = true;
                    cursor = cursor.saturating_add(1);
                    break;
                }
                old_lines.push(inner);
                cursor = cursor.saturating_add(1);
            }
            if !found_sep {
                return Err(EditError::parse(
                    "Unterminated `<<<<<<< SEARCH` block: missing `=======` separator.",
                ));
            }
            let mut new_lines = Vec::new();
            let mut found_end = false;
            while let Some(&inner) = lines.get(cursor) {
                let end_trimmed = inner.trim();
                if end_trimmed == ">>>>>>> REPLACE" || end_trimmed == ">>>>>>>" {
                    found_end = true;
                    cursor = cursor.saturating_add(1);
                    break;
                }
                new_lines.push(inner);
                cursor = cursor.saturating_add(1);
            }
            if !found_end {
                return Err(EditError::parse(
                    "Unterminated `=======` replacement block: missing `>>>>>>> REPLACE` closer.",
                ));
            }

            let edit = ReplaceEdit {
                old_string: old_lines.join("\n"),
                new_string: new_lines.join("\n"),
                replace_all: false,
            };
            if let Some(last) = requests.last_mut().filter(|req| req.path == path) {
                last.edits.push(edit);
            } else {
                requests.push(ReplaceRequest {
                    path,
                    edits: vec![edit],
                    allow_fuzzy,
                    fuzzy_threshold,
                });
            }
            continue;
        }

        return Err(EditError::parse(format!(
            "Line {}: unexpected line `{trimmed}` in replace script. Expected `FILE: path`, `# path`, or `<<<<<<< SEARCH`.",
            cursor.saturating_add(1)
        )));
    }

    if requests.is_empty() {
        return Err(EditError::parse(
            "Replace script contains no `<<<<<<< SEARCH` / `=======` / `>>>>>>> REPLACE` blocks.",
        ));
    }

    Ok(requests)
}

fn parse_block_file_header(trimmed: &str) -> Option<&str> {
    let raw = trimmed
        .strip_prefix("FILE:")
        .or_else(|| trimmed.strip_prefix("# "))?;
    let path = raw.trim();
    (!path.is_empty()).then_some(path)
}

fn splice_bytes(
    path: &str,
    source: &str,
    start_byte: usize,
    end_byte: usize,
    replacement: &str,
) -> Result<String, EditError> {
    let Some(head) = source.get(..start_byte) else {
        return Err(EditError::apply(
            "internal error: invalid match start boundary",
        ));
    };
    let Some(tail) = source.get(end_byte..) else {
        return Err(EditError::apply(
            "internal error: invalid match end boundary",
        ));
    };
    let total_len = head
        .len()
        .checked_add(replacement.len())
        .and_then(|n| n.checked_add(tail.len()))
        .ok_or_else(|| {
            EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "Intermediate edited content for `{path}` exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                ),
            )
        })?;
    if total_len > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Intermediate edited content for `{path}` ({total_len} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
            ),
        ));
    }
    let mut out = String::with_capacity(total_len);
    out.push_str(head);
    out.push_str(replacement);
    out.push_str(tail);
    Ok(out)
}

fn replace_all_non_overlapping(
    path: &str,
    content: &str,
    needle: &str,
    replacement: &str,
) -> Result<(String, usize), EditError> {
    let mut out = String::with_capacity(content.len().min(MAX_EDIT_FILE_BYTES));
    let mut count = 0usize;
    let mut cursor = 0usize;
    while let Some(tail) = content.get(cursor..) {
        let Some(rel) = tail.find(needle) else {
            if out
                .len()
                .checked_add(tail.len())
                .is_none_or(|n| n > MAX_EDIT_FILE_BYTES)
            {
                return Err(EditError::rejected(
                    Rejection::InvalidInput,
                    format!(
                        "Intermediate edited content for `{path}` exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                    ),
                ));
            }
            out.push_str(tail);
            break;
        };
        let before = tail.get(..rel).unwrap_or("");
        let next_len = out
            .len()
            .checked_add(before.len())
            .and_then(|n| n.checked_add(replacement.len()));
        if next_len.is_none_or(|n| n > MAX_EDIT_FILE_BYTES) {
            return Err(EditError::rejected(
                Rejection::InvalidInput,
                format!(
                    "Intermediate edited content for `{path}` exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
                ),
            ));
        }
        out.push_str(before);
        out.push_str(replacement);
        count = count.saturating_add(1);
        cursor = cursor.saturating_add(rel).saturating_add(needle.len());
    }
    Ok((out, count))
}

fn span_for_replacement(start_line: u32, replacement: &str) -> (u32, u32) {
    let line_count = replacement
        .strip_suffix('\n')
        .unwrap_or(replacement)
        .split('\n')
        .count()
        .max(1);
    let end_line = start_line
        .saturating_add(saturating_u32(line_count))
        .saturating_sub(1);
    (start_line, end_line.max(start_line))
}
