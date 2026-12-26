//! Pure-Rust bounded exact and fuzzy matching primitives shared by `Replace`, `Patch`,
//! `Sloppy`, and `EditAutoRepair`.
//!
//! All dynamic programming work, candidate counts, and preview outputs are explicitly bounded
//! and fail closed on ambiguity.

use crate::{
    error::{EditError, Rejection},
    text::push_fmt,
    types::line_number,
};

/// Default similarity threshold for fuzzy unique matches.
pub const DEFAULT_FUZZY_THRESHOLD: f64 = 0.95;

/// Lowest permissible similarity threshold (prevents dangerously loose fuzzy edits).
pub const MIN_FUZZY_THRESHOLD: f64 = 0.50;

/// Minimum confidence margin required for one fuzzy match to dominate a close runner-up.
pub(crate) const DOMINANT_FUZZY_DELTA: f64 = 0.08;

/// Confidence assigned to trailing-whitespace + Unicode normalized matches.
pub(crate) const TRIM_END_FUZZY_CONFIDENCE: f64 = 0.99;

/// Confidence assigned to full whitespace/indentation + Unicode normalized matches.
pub(crate) const WHITESPACE_FUZZY_CONFIDENCE: f64 = 0.98;

/// Maximum character count accepted for bounded Levenshtein evaluation.
const MAX_FUZZY_CHARS: usize = 16_384;

/// Maximum sliding windows evaluated during fuzzy block search.
const MAX_FUZZY_WINDOWS: usize = 20_000;

/// Cumulative Levenshtein DP cell cap across all sliding windows in a single fuzzy match search.
pub(crate) const MAX_FUZZY_DP_CELLS: usize = 1_500_000;

/// Cumulative Levenshtein DP cell cap for diagnostic closest-window hints on non-matching searches.
const MAX_HINT_DP_CELLS: usize = 300_000;

/// Maximum needle character count eligible for fuzzy closest-window diagnostic hints.
const MAX_HINT_CHARS: usize = 1_024;

/// Maximum ambiguous candidate occurrences previewed in diagnostics.
const MAX_RECORDED_OCCURRENCES: usize = 5;

/// Surrounding context lines included in occurrence previews.
const PREVIEW_CONTEXT_LINES: usize = 2;

/// Maximum displayed characters per preview line.
const MAX_PREVIEW_LINE_CHARS: usize = 100;

/// Located unique text span inside LF-normalized file content.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TextMatch {
    /// Byte start offset in the searched LF content.
    pub(crate) start_byte: usize,
    /// Byte end offset in the searched LF content.
    pub(crate) end_byte: usize,
    /// 1-indexed line number where the match begins.
    pub(crate) start_line: u32,
    /// Exact matched text slice from the source file.
    pub(crate) matched_text: String,
    /// Whether fuzzy/normalized matching was required (false = exact byte match).
    pub(crate) fuzzy: bool,
    /// Similarity confidence in `[0.0, 1.0]`.
    pub(crate) confidence: f64,
}

/// Structured reason why a unique match failed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MatchFailure {
    Ambiguous {
        count: usize,
        lines: Vec<u32>,
        previews: Vec<String>,
        fuzzy: bool,
    },
    NotFound {
        closest_line: Option<u32>,
        closest_similarity: f64,
        closest_preview: Option<String>,
    },
    WindowLimitExceeded {
        windows: usize,
        max_windows: usize,
    },
}

/// Validate and normalize a caller-supplied fuzzy similarity threshold.
pub(crate) fn validate_fuzzy_threshold(threshold: f64) -> Result<f64, EditError> {
    if !threshold.is_finite() || !(MIN_FUZZY_THRESHOLD..=1.0).contains(&threshold) {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Invalid fuzzy_threshold `{threshold}`: expected a finite value in [{MIN_FUZZY_THRESHOLD}, 1.0]."
            ),
        ));
    }
    Ok(threshold)
}

/// Normalize Unicode punctuation and exotic whitespace into ASCII equivalents for tolerant matching.
#[must_use]
pub(crate) fn normalize_unicode_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    }
}

/// Normalize a single line for whitespace- and Unicode-tolerant comparison.
#[must_use]
pub(crate) fn normalize_line_fuzzy(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_space = false;
    for raw_ch in line.trim().chars() {
        let mapped = normalize_unicode_char(raw_ch);
        if mapped.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(mapped);
            in_space = false;
        }
    }
    out
}

/// Strip trailing spaces/tabs and normalize Unicode punctuation on a line.
#[must_use]
pub(crate) fn normalize_line_trim_end(line: &str) -> String {
    line.trim_end_matches([' ', '\t', '\r'])
        .chars()
        .map(normalize_unicode_char)
        .collect()
}

/// Banded Levenshtein edit distance over character slices, returning `None` if distance
/// exceeds `max_distance` or either input exceeds the safety bound.
#[must_use]
pub fn levenshtein_within(left: &[char], right: &[char], max_distance: usize) -> Option<usize> {
    let mut unlimited = usize::MAX;
    levenshtein_within_budget(left, right, max_distance, &mut unlimited)
}

fn levenshtein_within_budget(
    left: &[char],
    right: &[char],
    max_distance: usize,
    remaining_cells: &mut usize,
) -> Option<usize> {
    if left == right {
        return Some(0);
    }
    if left.len() > MAX_FUZZY_CHARS || right.len() > MAX_FUZZY_CHARS {
        return None;
    }

    let prefix = left
        .iter()
        .zip(right.iter())
        .take_while(|(lhs, rhs)| lhs == rhs)
        .count();
    let left_tail = left.get(prefix..).unwrap_or(&[]);
    let right_tail = right.get(prefix..).unwrap_or(&[]);
    let suffix = left_tail
        .iter()
        .rev()
        .zip(right_tail.iter().rev())
        .take_while(|(lhs, rhs)| lhs == rhs)
        .count();

    let left_mid = left_tail
        .get(..left_tail.len().saturating_sub(suffix))
        .unwrap_or(&[]);
    let right_mid = right_tail
        .get(..right_tail.len().saturating_sub(suffix))
        .unwrap_or(&[]);

    let (longer, shorter) = if left_mid.len() >= right_mid.len() {
        (left_mid, right_mid)
    } else {
        (right_mid, left_mid)
    };
    let rows = longer.len();
    let cols = shorter.len();
    if rows.saturating_sub(cols) > max_distance {
        return None;
    }
    if cols == 0 {
        return (rows <= max_distance).then_some(rows);
    }

    let bound = max_distance.min(rows);
    let sentinel = bound.saturating_add(1);
    let mut prev: Vec<usize> = (0..=cols).map(|col| col.min(sentinel)).collect();
    let mut curr = vec![sentinel; cols.saturating_add(1)];

    for row in 1..=rows {
        let &longer_ch = longer.get(row.saturating_sub(1))?;
        let low = row.saturating_sub(bound).max(1);
        let high = row.saturating_add(bound).min(cols);
        let row_cells = high.saturating_sub(low).saturating_add(1);
        if *remaining_cells < row_cells {
            *remaining_cells = 0;
            return None;
        }
        *remaining_cells = remaining_cells.saturating_sub(row_cells);
        if let Some(slot) = curr.first_mut() {
            *slot = row.min(sentinel);
        }
        if low > 1 {
            if let Some(slot) = curr.get_mut(low.saturating_sub(1)) {
                *slot = sentinel;
            }
        }
        let mut row_min = curr.first().copied().unwrap_or(sentinel);
        for col in low..=high {
            let &shorter_ch = shorter.get(col.saturating_sub(1))?;
            let diag = prev.get(col.saturating_sub(1)).copied().unwrap_or(sentinel);
            let up = prev.get(col).copied().unwrap_or(sentinel);
            let left_cell = curr.get(col.saturating_sub(1)).copied().unwrap_or(sentinel);
            let subst_cost = diag.saturating_add(usize::from(longer_ch != shorter_ch));
            let val = subst_cost
                .min(up.saturating_add(1))
                .min(left_cell.saturating_add(1))
                .min(sentinel);
            if let Some(slot) = curr.get_mut(col) {
                *slot = val;
            }
            row_min = row_min.min(val);
        }
        if high < cols {
            if let Some(slot) = curr.get_mut(high.saturating_add(1)) {
                *slot = sentinel;
            }
        }
        if row_min > bound {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev.get(cols).copied().unwrap_or(sentinel);
    (dist <= bound).then_some(dist)
}

/// Similarity score in `[0.0, 1.0]` derived from bounded Levenshtein distance.
#[must_use]
pub fn similarity_score(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let max_len = left_chars.len().max(right_chars.len());
    if max_len == 0 || max_len > MAX_FUZZY_CHARS {
        return 0.0;
    }
    let Some(dist) = levenshtein_within(&left_chars, &right_chars, max_len) else {
        return 0.0;
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "max_len is capped at MAX_FUZZY_CHARS (16,384), exact in f64"
    )]
    {
        1.0 - (dist as f64 / max_len as f64)
    }
}

/// Similarity score returning `Some(score)` only when `score >= min_similarity` (uses banded DP),
/// charging DP cells against `remaining_cells` and failing closed (`None`, budget set to `0`)
/// when the cumulative budget is exhausted.
pub(crate) fn similarity_at_least_budgeted(
    left: &str,
    right: &str,
    min_similarity: f64,
    remaining_cells: &mut usize,
) -> Option<f64> {
    if left == right {
        return Some(1.0);
    }
    if left.is_empty() || right.is_empty() || *remaining_cells == 0 {
        return None;
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let max_len = left_chars.len().max(right_chars.len());
    if max_len == 0 || max_len > MAX_FUZZY_CHARS {
        return None;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "max_len is capped at MAX_FUZZY_CHARS (16,384), exact in f64"
    )]
    let max_len_f64 = max_len as f64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "1.0 - min_similarity is bounded in [0.0, 0.55] and max_len <= 16,384"
    )]
    let max_dist = ((1.0 - min_similarity).max(0.0) * max_len_f64).floor() as usize;
    let dist = levenshtein_within_budget(&left_chars, &right_chars, max_dist, remaining_cells)?;
    #[expect(
        clippy::cast_precision_loss,
        reason = "dist <= max_len <= 16,384, exact in f64"
    )]
    let score = 1.0 - (dist as f64 / max_len_f64);
    (score >= min_similarity).then_some(score)
}

/// Build byte start/end ranges for every logical line (excluding `\n`) in LF text.
pub(crate) fn line_byte_ranges(content: &str) -> Vec<(usize, usize)> {
    if content.is_empty() {
        return Vec::new();
    }
    let body = content.strip_suffix('\n').unwrap_or(content);
    let mut ranges = Vec::new();
    let mut offset = 0usize;
    for segment in body.split('\n') {
        let end = offset.saturating_add(segment.len());
        ranges.push((offset, end));
        offset = end.saturating_add(1);
    }
    ranges
}

/// 1-indexed line number for a byte offset inside LF text.
#[must_use]
pub(crate) fn line_number_at_byte(content: &str, byte_offset: usize) -> u32 {
    let prefix = content.get(..byte_offset).unwrap_or(content);
    let newlines = prefix.bytes().filter(|&byte| byte == b'\n').count();
    line_number(newlines)
}

/// Find every exact occurrence of `needle` inside `content` (including overlapping occurrences).
pub(crate) fn find_all_exact_bytes(content: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() || needle.len() > content.len() {
        return Vec::new();
    }
    let mut positions = Vec::new();
    let mut cursor = 0usize;
    while let Some(tail) = content.get(cursor..) {
        let Some(rel) = tail.find(needle) else {
            break;
        };
        let found = cursor.saturating_add(rel);
        positions.push(found);
        let step = tail
            .get(rel..)
            .and_then(|slice| slice.chars().next())
            .map_or(1, char::len_utf8);
        cursor = found.saturating_add(step);
    }
    positions
}

struct NormalizedBlockContext {
    ranges: Vec<(usize, usize)>,
    win_len: usize,
    window_count: usize,
    needle_has_trailing_nl: bool,
    needle_for_dp: Vec<String>,
    content_for_dp: Vec<String>,
}

enum NormalizedBlockAttempt {
    Resolved(Result<TextMatch, MatchFailure>),
    Fallthrough(NormalizedBlockContext),
}

fn try_normalized_line_block_passes(
    content: &str,
    needle: &str,
    threshold: f64,
) -> NormalizedBlockAttempt {
    let needle_has_trailing_nl = needle.ends_with('\n');
    let needle_body = needle.strip_suffix('\n').unwrap_or(needle);
    let needle_lines: Vec<&str> = needle_body.split('\n').collect();
    let ranges = line_byte_ranges(content);
    let win_len = needle_lines.len();
    if win_len == 0 || ranges.len() < win_len {
        return NormalizedBlockAttempt::Resolved(Err(MatchFailure::NotFound {
            closest_line: None,
            closest_similarity: 0.0,
            closest_preview: None,
        }));
    }

    let window_count = ranges.len().saturating_sub(win_len).saturating_add(1);
    if window_count > MAX_FUZZY_WINDOWS {
        return NormalizedBlockAttempt::Resolved(Err(MatchFailure::WindowLimitExceeded {
            windows: window_count,
            max_windows: MAX_FUZZY_WINDOWS,
        }));
    }

    let content_lines: Vec<&str> = ranges
        .iter()
        .map(|&(start, end)| content.get(start..end).unwrap_or(""))
        .collect();

    let (needle_for_dp, content_for_dp) = if threshold <= TRIM_END_FUZZY_CONFIDENCE {
        // Pass 2a: trailing-whitespace + Unicode normalized line-block match.
        let needle_trim_end: Vec<String> = needle_lines
            .iter()
            .map(|line| normalize_line_trim_end(line))
            .collect();
        let content_trim_end: Vec<String> = content_lines
            .iter()
            .map(|line| normalize_line_trim_end(line))
            .collect();
        if !needle_body.trim().is_empty() {
            let trim_end_hits: Vec<usize> = (0..window_count)
                .filter(|&start| {
                    content_trim_end.get(start..start.saturating_add(win_len))
                        == Some(needle_trim_end.as_slice())
                })
                .collect();
            if let Some(result) = resolve_window_hits(
                content,
                &ranges,
                &trim_end_hits,
                win_len,
                needle_has_trailing_nl,
                TRIM_END_FUZZY_CONFIDENCE,
            ) {
                return NormalizedBlockAttempt::Resolved(result);
            }
        }

        // Pass 2b: whitespace/indentation + Unicode normalized line-block match.
        if threshold <= WHITESPACE_FUZZY_CONFIDENCE {
            let needle_norm: Vec<String> = needle_lines
                .iter()
                .map(|line| normalize_line_fuzzy(line))
                .collect();
            let content_norm: Vec<String> = content_lines
                .iter()
                .map(|line| normalize_line_fuzzy(line))
                .collect();
            if !needle_body.trim().is_empty() {
                let norm_hits: Vec<usize> = (0..window_count)
                    .filter(|&start| {
                        content_norm.get(start..start.saturating_add(win_len))
                            == Some(needle_norm.as_slice())
                    })
                    .collect();
                if let Some(result) = resolve_window_hits(
                    content,
                    &ranges,
                    &norm_hits,
                    win_len,
                    needle_has_trailing_nl,
                    WHITESPACE_FUZZY_CONFIDENCE,
                ) {
                    return NormalizedBlockAttempt::Resolved(result);
                }
            }
            (needle_norm, content_norm)
        } else {
            // Above WHITESPACE_FUZZY_CONFIDENCE (up to TRIM_END_FUZZY_CONFIDENCE), preserve
            // indentation during Levenshtein scoring so indentation drift cannot bypass the
            // caller's threshold via normalization.
            (needle_trim_end, content_trim_end)
        }
    } else {
        // Above TRIM_END_FUZZY_CONFIDENCE, score raw un-normalized lines in Levenshtein DP so
        // trailing-whitespace or Unicode-punctuation differences cannot score 1.0 and bypass the
        // 0.99 gate.
        (
            needle_lines.iter().map(|&line| line.to_owned()).collect(),
            content_lines.iter().map(|&line| line.to_owned()).collect(),
        )
    };

    NormalizedBlockAttempt::Fallthrough(NormalizedBlockContext {
        ranges,
        win_len,
        window_count,
        needle_has_trailing_nl,
        needle_for_dp,
        content_for_dp,
    })
}

/// Locate a single unique whitespace/Unicode-normalized line-block match for `needle` in
/// LF-normalized `content` **without** ever falling through to Levenshtein edit-distance matching.
///
/// Only accepts Pass 2a (trailing whitespace + Unicode at `TRIM_END_FUZZY_CONFIDENCE`) and
/// Pass 2b (whitespace/indentation + Unicode at `WHITESPACE_FUZZY_CONFIDENCE`) gated by `threshold`.
pub(crate) fn find_unique_normalized_match(
    content: &str,
    needle: &str,
    threshold: f64,
) -> Result<TextMatch, MatchFailure> {
    if threshold > TRIM_END_FUZZY_CONFIDENCE {
        return Err(MatchFailure::NotFound {
            closest_line: None,
            closest_similarity: 0.0,
            closest_preview: None,
        });
    }
    match try_normalized_line_block_passes(content, needle, threshold) {
        NormalizedBlockAttempt::Resolved(result) => result,
        NormalizedBlockAttempt::Fallthrough(_) => Err(MatchFailure::NotFound {
            closest_line: None,
            closest_similarity: 0.0,
            closest_preview: None,
        }),
    }
}

/// Locate a single unique match for `needle` in LF-normalized `content`.
///
/// Pass 1: exact substring match (refuses ambiguity if > 1 occurrence).
/// Pass 2 (when `allow_fuzzy`):
///   - trailing-whitespace & Unicode normalized line-block match (refuses ambiguity if > 1),
///   - whitespace/indentation & Unicode normalized line-block match (refuses ambiguity if > 1),
///   - bounded sliding-window Levenshtein match at `>= threshold` (refuses ambiguity if > 1
///     candidates are within [`DOMINANT_FUZZY_DELTA`]).
pub(crate) fn find_unique_match(
    content: &str,
    needle: &str,
    allow_fuzzy: bool,
    threshold: f64,
) -> Result<TextMatch, MatchFailure> {
    let exact = find_all_exact_bytes(content, needle);
    if exact.len() == 1 {
        if let Some(&start_byte) = exact.first() {
            return Ok(TextMatch {
                start_byte,
                end_byte: start_byte.saturating_add(needle.len()),
                start_line: line_number_at_byte(content, start_byte),
                matched_text: needle.to_owned(),
                fuzzy: false,
                confidence: 1.0,
            });
        }
    }
    if exact.len() > 1 {
        let lines: Vec<u32> = exact
            .iter()
            .map(|&offset| line_number_at_byte(content, offset))
            .collect();
        let previews = build_line_previews(content, &lines);
        return Err(MatchFailure::Ambiguous {
            count: exact.len(),
            lines,
            previews,
            fuzzy: false,
        });
    }

    if !allow_fuzzy || threshold >= 1.0 {
        let (closest_line, closest_similarity, closest_preview) =
            find_closest_window_hint(content, needle);
        return Err(MatchFailure::NotFound {
            closest_line,
            closest_similarity,
            closest_preview,
        });
    }

    let NormalizedBlockContext {
        ranges,
        win_len,
        window_count,
        needle_has_trailing_nl,
        needle_for_dp,
        content_for_dp,
    } = match try_normalized_line_block_passes(content, needle, threshold) {
        NormalizedBlockAttempt::Resolved(result) => return result,
        NormalizedBlockAttempt::Fallthrough(ctx) => ctx,
    };

    // Pass 2c: bounded sliding-window Levenshtein similarity with cumulative DP cell budget.
    let needle_joined = needle_for_dp.join("\n");
    let needle_char_len = needle_joined.chars().count();
    if needle_joined.trim().is_empty() || needle_char_len > MAX_FUZZY_CHARS {
        return Err(MatchFailure::NotFound {
            closest_line: None,
            closest_similarity: 0.0,
            closest_preview: None,
        });
    }

    let mut scored: Vec<(usize, f64)> = Vec::new();
    let mut best_below: Option<(usize, f64)> = None;
    let mut match_budget = MAX_FUZZY_DP_CELLS;
    let mut hint_budget = MAX_HINT_DP_CELLS;
    for start in 0..window_count {
        let Some(slice) = content_for_dp.get(start..start.saturating_add(win_len)) else {
            continue;
        };
        let candidate = slice.join("\n");
        let score_opt =
            similarity_at_least_budgeted(&needle_joined, &candidate, threshold, &mut match_budget);
        if match_budget == 0 {
            // Fail closed on incomplete scan so we never commit a match without checking the rest
            // of the file for duplicates or a stronger candidate.
            let (closest_line, closest_similarity, closest_preview) = match best_below {
                Some((idx, score)) => {
                    let line_no = line_number(idx);
                    let preview = build_line_previews(content, &[line_no]).into_iter().next();
                    (Some(line_no), score, preview)
                }
                None => (None, 0.0, None),
            };
            return Err(MatchFailure::NotFound {
                closest_line,
                closest_similarity,
                closest_preview,
            });
        }
        if let Some(score) = score_opt {
            scored.push((start, score));
        } else if scored.is_empty() && needle_char_len <= MAX_HINT_CHARS && hint_budget > 0 {
            if let Some(hint_score) =
                similarity_at_least_budgeted(&needle_joined, &candidate, 0.45, &mut hint_budget)
            {
                if best_below.is_none_or(|(_, prev)| hint_score > prev) {
                    best_below = Some((start, hint_score));
                }
            }
        }
    }

    if scored.is_empty() {
        let (closest_line, closest_similarity, closest_preview) = match best_below {
            Some((start, score)) => {
                let line_no = line_number(start);
                let preview = build_line_previews(content, &[line_no]).into_iter().next();
                (Some(line_no), score, preview)
            }
            None => (None, 0.0, None),
        };
        return Err(MatchFailure::NotFound {
            closest_line,
            closest_similarity,
            closest_preview,
        });
    }

    // Sort highest score first; collapse overlapping windows by keeping the best per cluster.
    scored.sort_by(|lhs, rhs| rhs.1.total_cmp(&lhs.1).then_with(|| lhs.0.cmp(&rhs.0)));
    let mut distinct: Vec<(usize, f64)> = Vec::new();
    for (start, score) in scored {
        let end = start.saturating_add(win_len);
        let overlaps = distinct.iter().any(|&(kept, _)| {
            let kept_end = kept.saturating_add(win_len);
            start < kept_end && end > kept
        });
        if !overlaps {
            distinct.push((start, score));
        }
    }

    let Some(&(best_start, best_score)) = distinct.first() else {
        return Err(MatchFailure::NotFound {
            closest_line: None,
            closest_similarity: 0.0,
            closest_preview: None,
        });
    };

    if distinct.len() > 1 {
        let runner_up = distinct.get(1).map_or(0.0, |&(_, score)| score);
        if best_score - runner_up < DOMINANT_FUZZY_DELTA {
            let lines: Vec<u32> = distinct.iter().map(|&(idx, _)| line_number(idx)).collect();
            let previews = build_line_previews(content, &lines);
            return Err(MatchFailure::Ambiguous {
                count: distinct.len(),
                lines,
                previews,
                fuzzy: true,
            });
        }
    }

    let (start_byte, end_byte) = window_byte_span(
        content,
        &ranges,
        best_start,
        win_len,
        needle_has_trailing_nl,
    );
    Ok(TextMatch {
        start_byte,
        end_byte,
        start_line: line_number(best_start),
        matched_text: content.get(start_byte..end_byte).unwrap_or("").to_owned(),
        fuzzy: true,
        confidence: best_score,
    })
}

fn resolve_window_hits(
    content: &str,
    ranges: &[(usize, usize)],
    hits: &[usize],
    win_len: usize,
    include_trailing_nl: bool,
    confidence: f64,
) -> Option<Result<TextMatch, MatchFailure>> {
    if hits.is_empty() {
        return None;
    }
    if hits.len() == 1 {
        let &start = hits.first()?;
        let (start_byte, end_byte) =
            window_byte_span(content, ranges, start, win_len, include_trailing_nl);
        return Some(Ok(TextMatch {
            start_byte,
            end_byte,
            start_line: line_number(start),
            matched_text: content.get(start_byte..end_byte).unwrap_or("").to_owned(),
            fuzzy: true,
            confidence,
        }));
    }
    let lines: Vec<u32> = hits.iter().map(|&idx| line_number(idx)).collect();
    let previews = build_line_previews(content, &lines);
    Some(Err(MatchFailure::Ambiguous {
        count: hits.len(),
        lines,
        previews,
        fuzzy: true,
    }))
}

fn window_byte_span(
    content: &str,
    ranges: &[(usize, usize)],
    start_row: usize,
    win_len: usize,
    include_trailing_nl: bool,
) -> (usize, usize) {
    let start_byte = ranges.get(start_row).map_or(0, |&(start, _)| start);
    let last_row = start_row.saturating_add(win_len).saturating_sub(1);
    let mut end_byte = ranges.get(last_row).map_or(content.len(), |&(_, end)| end);
    if include_trailing_nl && content.as_bytes().get(end_byte) == Some(&b'\n') {
        end_byte = end_byte.saturating_add(1);
    }
    (start_byte, end_byte)
}

fn find_closest_window_hint(content: &str, needle: &str) -> (Option<u32>, f64, Option<String>) {
    let needle_body = needle.strip_suffix('\n').unwrap_or(needle);
    let needle_lines: Vec<String> = needle_body.split('\n').map(normalize_line_fuzzy).collect();
    let needle_joined = needle_lines.join("\n");
    if needle_joined.trim().is_empty() || needle_joined.chars().count() > MAX_HINT_CHARS {
        return (None, 0.0, None);
    }
    let ranges = line_byte_ranges(content);
    let win_len = needle_lines.len();
    if win_len == 0 || ranges.len() < win_len {
        return (None, 0.0, None);
    }
    let content_norm: Vec<String> = ranges
        .iter()
        .map(|&(start, end)| normalize_line_fuzzy(content.get(start..end).unwrap_or("")))
        .collect();
    let window_count = ranges
        .len()
        .saturating_sub(win_len)
        .saturating_add(1)
        .min(MAX_FUZZY_WINDOWS);

    let mut best: Option<(usize, f64)> = None;
    let mut hint_budget = MAX_HINT_DP_CELLS;
    for start in 0..window_count {
        if hint_budget == 0 {
            break;
        }
        let Some(slice) = content_norm.get(start..start.saturating_add(win_len)) else {
            continue;
        };
        let candidate = slice.join("\n");
        if let Some(score) =
            similarity_at_least_budgeted(&needle_joined, &candidate, 0.45, &mut hint_budget)
        {
            if best.is_none_or(|(_, prev)| score > prev) {
                best = Some((start, score));
            }
        }
    }
    match best {
        Some((start, score)) => {
            let line_no = line_number(start);
            let preview = build_line_previews(content, &[line_no]).into_iter().next();
            (Some(line_no), score, preview)
        }
        None => (None, 0.0, None),
    }
}

/// Render numbered context previews around the first [`MAX_RECORDED_OCCURRENCES`] candidate lines.
pub(crate) fn build_line_previews(content: &str, candidate_lines: &[u32]) -> Vec<String> {
    let ranges = line_byte_ranges(content);
    let total = ranges.len();
    let mut seen_starts = Vec::new();
    let mut previews = Vec::new();
    for &line_no in candidate_lines.iter().take(MAX_RECORDED_OCCURRENCES) {
        let Some(zero) = line_no.checked_sub(1).map(|idx| idx as usize) else {
            continue;
        };
        if zero >= total || seen_starts.contains(&zero) {
            continue;
        }
        seen_starts.push(zero);
        let lo = zero.saturating_sub(PREVIEW_CONTEXT_LINES);
        let hi = zero
            .saturating_add(PREVIEW_CONTEXT_LINES)
            .saturating_add(1)
            .min(total);
        let mut block = String::new();
        for row in lo..hi {
            if row > lo {
                block.push('\n');
            }
            let marker = if row == zero { '>' } else { ' ' };
            let text = ranges
                .get(row)
                .and_then(|&(start, end)| content.get(start..end))
                .unwrap_or("");
            let clipped = clip_preview_line(text);
            push_fmt(&mut block, format_args!("{marker} {} | {clipped}", row + 1));
        }
        previews.push(block);
    }
    previews
}

fn clip_preview_line(line: &str) -> String {
    if line.chars().count() <= MAX_PREVIEW_LINE_CHARS {
        return line.to_owned();
    }
    let mut out: String = line
        .chars()
        .take(MAX_PREVIEW_LINE_CHARS.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

/// Compute leading whitespace slice of a line.
#[must_use]
pub(crate) fn leading_whitespace(line: &str) -> &str {
    let trimmed_len = line.trim_start_matches([' ', '\t']).len();
    let prefix_len = line.len().saturating_sub(trimmed_len);
    line.get(..prefix_len).unwrap_or("")
}

/// Adjust indentation of `replacement` to match the base indentation difference between
/// `authored_old` and `matched_actual` when a fuzzy/sloppy match shifted indentation uniformly.
#[must_use]
pub(crate) fn adjust_block_indentation(
    authored_old: &str,
    matched_actual: &str,
    replacement: &str,
) -> String {
    if authored_old == matched_actual || replacement.is_empty() {
        return replacement.to_owned();
    }
    let old_indent = first_nonblank_indent(authored_old);
    let actual_indent = first_nonblank_indent(matched_actual);
    if old_indent == actual_indent {
        return replacement.to_owned();
    }

    let rep_has_nl = replacement.ends_with('\n');
    let rep_body = replacement.strip_suffix('\n').unwrap_or(replacement);
    let mut out_lines = Vec::new();

    for line in rep_body.split('\n') {
        if line.trim().is_empty() {
            out_lines.push(line.to_owned());
            continue;
        }
        if let Some(rest) = line.strip_prefix(old_indent) {
            let mut adjusted =
                String::with_capacity(actual_indent.len().saturating_add(rest.len()));
            adjusted.push_str(actual_indent);
            adjusted.push_str(rest);
            out_lines.push(adjusted);
        } else {
            out_lines.push(line.to_owned());
        }
    }

    let mut joined = out_lines.join("\n");
    if rep_has_nl {
        joined.push('\n');
    }
    joined
}

fn first_nonblank_indent(text: &str) -> &str {
    text.split('\n')
        .find(|line| !line.trim().is_empty())
        .map_or("", leading_whitespace)
}

/// Format an ambiguity rejection message with occurrence count, line numbers, and context previews.
pub(crate) fn format_ambiguity_error(
    path: &str,
    count: usize,
    lines: &[u32],
    previews: &[String],
    fuzzy: bool,
) -> EditError {
    let kind_label = if fuzzy { "fuzzy" } else { "exact" };
    let line_list: Vec<String> = lines.iter().take(10).map(ToString::to_string).collect();
    let mut msg = format!(
        "Ambiguous match in `{path}`: found {count} {kind_label} occurrences (lines: {}). Provide more surrounding context to make the match unique (or set `replace_all: true`).",
        line_list.join(", ")
    );
    for preview in previews {
        msg.push_str("\n---\n");
        msg.push_str(preview);
    }
    EditError::rejected(Rejection::AmbiguousMatch, msg)
}

/// Format a no-match rejection message with optional closest candidate hint.
pub(crate) fn format_not_found_error(
    path: &str,
    closest_line: Option<u32>,
    closest_similarity: f64,
    closest_preview: Option<&str>,
) -> EditError {
    let mut msg = format!("Target text not found in `{path}`.");
    if let Some(line_no) = closest_line {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "closest_similarity is bounded in [0.0, 1.0]"
        )]
        let pct = (closest_similarity.clamp(0.0, 1.0) * 100.0).round() as u32;
        push_fmt(
            &mut msg,
            format_args!(" Closest match is around line {line_no} ({pct}% similar)."),
        );
    }
    if let Some(preview) = closest_preview {
        msg.push_str("\n---\n");
        msg.push_str(preview);
    }
    EditError::rejected(Rejection::NoMatch, msg)
}

/// Format a fail-closed rejection when a file exceeds the bounded fuzzy sliding-window limit.
pub(crate) fn format_window_limit_error(
    path: &str,
    windows: usize,
    max_windows: usize,
) -> EditError {
    EditError::rejected(
        Rejection::NoMatch,
        format!(
            "Target text not found exactly in `{path}`, and fuzzy matching requires {windows} candidate windows (exceeds bounded limit of {max_windows}). Provide an exact match or use line-anchored hashline edits."
        ),
    )
}
