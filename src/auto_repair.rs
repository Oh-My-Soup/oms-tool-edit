//! Bounded deterministic anchor and whitespace auto-repair engine (`EditAutoRepair`).
//!
//! Suggests or safely applies unambiguous single-match repairs when a stale hashline tag or
//! line anchor drifts by a small bounded offset (or when a `Replace` snippet differs only in
//! whitespace/indentation), while **strictly refusing** any ambiguous multi-match repair so
//! code is never silently corrupted.

use serde::{Deserialize, Serialize};

use crate::{
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header},
    input::{SectionTag, parse_patch},
    modes::fuzzy::{
        MatchFailure, adjust_block_indentation, find_unique_match, normalize_line_fuzzy,
    },
    store::EditStore,
    text::{canonical_text, push_fmt, split_lines},
    tokenizer::{BlockTarget, Token},
    types::line_number,
};

/// Default maximum line drift tolerated when deterministically rebasing stale anchors.
pub const DEFAULT_MAX_LINE_DRIFT: u32 = 25;

/// Hard upper ceiling on allowed anchor drift to guarantee bounded search work.
pub const MAX_ALLOWED_LINE_DRIFT: u32 = 100;

/// Maximum distinct anchors repaired inside one section.
pub const MAX_REPAIR_ANCHORS: usize = 64;

/// Configuration bounds for [`EditAutoRepair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRepairConfig {
    pub max_line_drift: u32,
    pub allow_whitespace_repair: bool,
    pub allow_stale_tag_rebase: bool,
}

impl Default for AutoRepairConfig {
    fn default() -> Self {
        Self {
            max_line_drift: DEFAULT_MAX_LINE_DRIFT,
            allow_whitespace_repair: true,
            allow_stale_tag_rebase: true,
        }
    }
}

/// Specific deterministic repair applied to a patch or snippet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepairChangeKind {
    StaleTagUpdated {
        old_tag: String,
        new_tag: String,
    },
    LineAnchorShifted {
        old_line: u32,
        new_line: u32,
        delta: i64,
    },
    WhitespaceNormalized {
        line: u32,
    },
}

/// Audit record emitted for each deterministic repair applied by [`EditAutoRepair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairEditNote {
    pub path: String,
    pub kind: RepairChangeKind,
    pub detail: String,
}

/// Repaired `(old_string, new_string)` pair for `Replace` mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairedReplacePair {
    pub old_string: String,
    pub new_string: String,
    pub start_line: u32,
    pub notes: Vec<RepairEditNote>,
}

/// Result of inspecting or repairing a stale hashline patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRepairOutcome {
    /// Patch tag and anchors already match the current file cleanly.
    Unchanged,
    /// Unambiguous deterministic repair produced a valid updated patch.
    Repaired {
        repaired_patch: String,
        notes: Vec<RepairEditNote>,
    },
    /// Repair could not be proven unambiguous; caller must NOT apply silently.
    Refused {
        kind: Rejection,
        reason: String,
        suggestions: Vec<String>,
    },
}

/// Bounded deterministic anchor and whitespace auto-repair engine.
#[derive(Debug, Clone, Default)]
pub struct EditAutoRepair {
    config: AutoRepairConfig,
}

impl EditAutoRepair {
    /// Construct an [`EditAutoRepair`] engine with explicit bounds (clamping `max_line_drift`
    /// into `1..=MAX_ALLOWED_LINE_DRIFT`).
    #[must_use]
    pub fn new(mut config: AutoRepairConfig) -> Self {
        config.max_line_drift = config.max_line_drift.clamp(1, MAX_ALLOWED_LINE_DRIFT);
        Self { config }
    }

    /// Borrow the effective repair configuration.
    #[must_use]
    pub const fn config(&self) -> &AutoRepairConfig {
        &self.config
    }

    /// Deterministically rebase a stale hashline patch for `path` against `current_lf` using
    /// the prior snapshot stored in `store`.
    ///
    /// Guarantees:
    /// - Never guesses when prior snapshot provenance is missing.
    /// - Never silently picks when >1 match exists within `max_line_drift` (even after 1-line
    ///   surrounding context disambiguation).
    /// - Verifies the rewritten patch re-parses cleanly via [`parse_patch`].
    #[must_use]
    pub fn repair_hashline_patch(
        &self,
        raw_patch: &str,
        path: &str,
        current_lf: &str,
        store: &EditStore,
    ) -> AutoRepairOutcome {
        let parsed = match parse_patch(raw_patch) {
            Ok(parsed_patch) => parsed_patch,
            Err(err) => {
                return AutoRepairOutcome::Refused {
                    kind: err.kind,
                    reason: format!("Cannot auto-repair unparseable patch: {}", err.message),
                    suggestions: Vec::new(),
                };
            }
        };

        let matching_sections: Vec<_> = parsed
            .sections
            .iter()
            .filter(|sec| sec.path == path)
            .collect();
        if matching_sections.is_empty() {
            return AutoRepairOutcome::Unchanged;
        }
        if matching_sections.len() > 1 {
            return AutoRepairOutcome::Refused {
                kind: Rejection::AmbiguousMatch,
                reason: format!(
                    "Auto-repair refused for `{path}`: multiple interleaved sections target the same file."
                ),
                suggestions: Vec::new(),
            };
        }
        let Some(section) = matching_sections.first() else {
            return AutoRepairOutcome::Unchanged;
        };

        let old_tag = match &section.tag {
            SectionTag::NewFile => return AutoRepairOutcome::Unchanged,
            SectionTag::Hash(tag) => tag.as_str(),
        };
        let current_tag = file_hash(current_lf);
        if old_tag == current_tag && !store.has_other_version(path, old_tag, current_lf) {
            return AutoRepairOutcome::Unchanged;
        }
        if !self.config.allow_stale_tag_rebase {
            return AutoRepairOutcome::Refused {
                kind: Rejection::TagMismatch,
                reason: format!(
                    "Stale tag `#{old_tag}` for `{path}` (current `#{current_tag}`), and stale-tag rebasing is disabled."
                ),
                suggestions: vec![format!(
                    "Update section header to {}",
                    format_hashline_header(path, &current_tag)
                )],
            };
        }

        let Some(prev_snap) = store.by_hash(path, old_tag) else {
            return AutoRepairOutcome::Refused {
                kind: Rejection::TagMismatch,
                reason: format!(
                    "Cannot auto-repair stale tag `#{old_tag}` for `{path}`: prior snapshot is not in session store."
                ),
                suggestions: vec![format!(
                    "Re-read `{path}` and author edits against {}",
                    format_hashline_header(path, &current_tag)
                )],
            };
        };

        let prev_lines = split_lines(&prev_snap.text).0;
        let curr_lines = split_lines(current_lf).0;
        let max_drift = self.config.max_line_drift as usize;

        let mut notes = vec![RepairEditNote {
            path: path.to_owned(),
            kind: RepairChangeKind::StaleTagUpdated {
                old_tag: old_tag.to_owned(),
                new_tag: current_tag.clone(),
            },
            detail: format!("rebased stale tag `#{old_tag}` -> `#{current_tag}`"),
        }];

        let mut line_rewrites: Vec<(u32, String)> = Vec::new();
        let mut repaired_anchor_count = 0usize;

        for token in &section.tokens {
            let Token::OpBlock {
                line_num,
                target,
                had_colon,
            } = token
            else {
                continue;
            };
            repaired_anchor_count = repaired_anchor_count.saturating_add(1);
            if repaired_anchor_count > MAX_REPAIR_ANCHORS {
                return AutoRepairOutcome::Refused {
                    kind: Rejection::InvalidInput,
                    reason: format!(
                        "Auto-repair refused for `{path}`: section exceeds maximum of {MAX_REPAIR_ANCHORS} repairable operations."
                    ),
                    suggestions: Vec::new(),
                };
            }

            let rewritten = match self.rebase_op_target(
                path,
                target,
                *had_colon,
                &prev_lines,
                &curr_lines,
                max_drift,
                &mut notes,
            ) {
                Ok(op_line) => op_line,
                Err(refusal) => return refusal,
            };
            if let Some(new_op_line) = rewritten {
                line_rewrites.push((*line_num, new_op_line));
            }
        }

        // Apply header and op-line rewrites to raw_patch lines deterministically.
        let normalized_patch = canonical_text(raw_patch);
        let mut out_lines: Vec<String> = normalized_patch.split('\n').map(str::to_owned).collect();

        let header_idx = section.header_line.saturating_sub(1) as usize;
        if let Some(slot) = out_lines.get_mut(header_idx) {
            *slot = format_hashline_header(path, &current_tag);
        }
        for (line_no, new_text) in line_rewrites {
            let idx = line_no.saturating_sub(1) as usize;
            if let Some(slot) = out_lines.get_mut(idx) {
                *slot = new_text;
            }
        }

        let repaired_patch = out_lines.join("\n");
        if let Err(err) = parse_patch(&repaired_patch) {
            return AutoRepairOutcome::Refused {
                kind: Rejection::Parse,
                reason: format!("Repaired patch failed validation: {}", err.message),
                suggestions: Vec::new(),
            };
        }

        AutoRepairOutcome::Repaired {
            repaired_patch,
            notes,
        }
    }

    /// Deterministically repair an exact-match miss in `Replace` mode when a single unambiguous
    /// whitespace/indentation/Unicode-normalized match exists. Refuses ambiguous matches cleanly.
    pub fn repair_replace_snippet(
        &self,
        path: &str,
        current_lf: &str,
        old_string: &str,
        new_string: &str,
    ) -> Result<Option<RepairedReplacePair>, EditError> {
        let old_lf = canonical_text(old_string);
        let new_lf = canonical_text(new_string);
        if old_lf.is_empty() {
            return Err(EditError::rejected(
                Rejection::InvalidInput,
                format!("Cannot auto-repair empty `old_string` for `{path}`."),
            ));
        }

        // First check strict exact matching: if exact already matches uniquely, no repair needed!
        match find_unique_match(current_lf, &old_lf, false, 1.0) {
            Ok(_) => return Ok(None),
            Err(MatchFailure::Ambiguous { count, lines, .. }) => {
                return Err(EditError::rejected(
                    Rejection::AmbiguousMatch,
                    format!(
                        "Auto-repair refused for `{path}`: `old_string` has {count} exact matches (lines {lines:?})."
                    ),
                ));
            }
            Err(MatchFailure::NotFound { .. }) => {}
        }

        if !self.config.allow_whitespace_repair {
            return Err(EditError::rejected(
                Rejection::NoMatch,
                format!("Whitespace auto-repair disabled for `{path}`."),
            ));
        }

        // Only accept strict whitespace/Unicode normalized unique matches (threshold 0.98+).
        match find_unique_match(current_lf, &old_lf, true, 0.98) {
            Ok(matched) if matched.confidence >= 0.98 => {
                let adjusted_new =
                    adjust_block_indentation(&old_lf, &matched.matched_text, &new_lf);
                let note = RepairEditNote {
                    path: path.to_owned(),
                    kind: RepairChangeKind::WhitespaceNormalized {
                        line: matched.start_line,
                    },
                    detail: format!(
                        "normalized whitespace/indentation drift at line {}",
                        matched.start_line
                    ),
                };
                Ok(Some(RepairedReplacePair {
                    old_string: matched.matched_text,
                    new_string: adjusted_new,
                    start_line: matched.start_line,
                    notes: vec![note],
                }))
            }
            Ok(_) | Err(MatchFailure::NotFound { .. }) => Err(EditError::rejected(
                Rejection::NoMatch,
                format!("Auto-repair found no unambiguous whitespace match in `{path}`."),
            )),
            Err(MatchFailure::Ambiguous { count, lines, .. }) => Err(EditError::rejected(
                Rejection::AmbiguousMatch,
                format!(
                    "Auto-repair refused for `{path}`: {count} ambiguous normalized candidates at lines {lines:?}."
                ),
            )),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "rebaser requires target metadata, old/new line tables, drift bound, and audit notes"
    )]
    fn rebase_op_target(
        &self,
        path: &str,
        target: &BlockTarget,
        had_colon: bool,
        prev_lines: &[&str],
        curr_lines: &[&str],
        max_drift: usize,
        notes: &mut Vec<RepairEditNote>,
    ) -> Result<Option<String>, AutoRepairOutcome> {
        let colon = if had_colon { ":" } else { "" };
        let reg_suffix = |reg: &Option<String>| match reg {
            Some(name) => format!(" @{name}"),
            None => String::new(),
        };

        match target {
            BlockTarget::Replace { range, register } => {
                let (new_start, new_end, ws_repaired) = self.relocate_span(
                    path,
                    range.start.line,
                    range.end.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, range.start.line, new_start, ws_repaired, notes);
                if new_start != range.start.line || new_end != range.end.line {
                    Ok(Some(format!(
                        "PUT {new_start}.={new_end}{}{colon}",
                        reg_suffix(register)
                    )))
                } else {
                    Ok(None)
                }
            }
            BlockTarget::Cut { range, register } => {
                let (new_start, new_end, ws_repaired) = self.relocate_span(
                    path,
                    range.start.line,
                    range.end.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, range.start.line, new_start, ws_repaired, notes);
                if new_start != range.start.line || new_end != range.end.line {
                    Ok(Some(format!(
                        "CUT {new_start}.={new_end}{}",
                        reg_suffix(register)
                    )))
                } else {
                    Ok(None)
                }
            }
            BlockTarget::Block { anchor, register } => {
                let (new_line, _, ws_repaired) = self.relocate_span(
                    path,
                    anchor.line,
                    anchor.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, anchor.line, new_line, ws_repaired, notes);
                Ok((new_line != anchor.line)
                    .then(|| format!("PUT {new_line}*{}{colon}", reg_suffix(register))))
            }
            BlockTarget::InsertAfterBlock { anchor, register } => {
                let (new_line, _, ws_repaired) = self.relocate_span(
                    path,
                    anchor.line,
                    anchor.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, anchor.line, new_line, ws_repaired, notes);
                Ok((new_line != anchor.line)
                    .then(|| format!("PUT >{new_line}*{}{colon}", reg_suffix(register))))
            }
            BlockTarget::CutBlock { anchor, register } => {
                let (new_line, _, ws_repaired) = self.relocate_span(
                    path,
                    anchor.line,
                    anchor.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, anchor.line, new_line, ws_repaired, notes);
                Ok((new_line != anchor.line)
                    .then(|| format!("CUT {new_line}*{}", reg_suffix(register))))
            }
            BlockTarget::InsertBefore { anchor, register } => {
                let (new_line, _, ws_repaired) = self.relocate_span(
                    path,
                    anchor.line,
                    anchor.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, anchor.line, new_line, ws_repaired, notes);
                Ok((new_line != anchor.line)
                    .then(|| format!("PUT <{new_line}{}{colon}", reg_suffix(register))))
            }
            BlockTarget::InsertAfter { anchor, register } => {
                let (new_line, _, ws_repaired) = self.relocate_span(
                    path,
                    anchor.line,
                    anchor.line,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                record_anchor_notes(path, anchor.line, new_line, ws_repaired, notes);
                Ok((new_line != anchor.line)
                    .then(|| format!("PUT >{new_line}{}{colon}", reg_suffix(register))))
            }
            BlockTarget::Bof { .. }
            | BlockTarget::Eof { .. }
            | BlockTarget::Rem
            | BlockTarget::Move { .. } => Ok(None),
        }
    }

    fn relocate_span(
        &self,
        path: &str,
        old_start: u32,
        old_end: u32,
        prev_lines: &[&str],
        curr_lines: &[&str],
        max_drift: usize,
    ) -> Result<(u32, u32, bool), AutoRepairOutcome> {
        let Some(start_idx) = old_start.checked_sub(1).map(|zero| zero as usize) else {
            return Err(AutoRepairOutcome::Refused {
                kind: Rejection::OutOfRange,
                reason: format!("Invalid 0-indexed anchor line in `{path}`."),
                suggestions: Vec::new(),
            });
        };
        let end_idx = old_end as usize;
        let Some(needle) = prev_lines.get(start_idx..end_idx) else {
            return Err(AutoRepairOutcome::Refused {
                kind: Rejection::OutOfRange,
                reason: format!(
                    "Anchor span {old_start}.={old_end} exceeds prior snapshot length ({}) for `{path}`.",
                    prev_lines.len()
                ),
                suggestions: Vec::new(),
            });
        };
        let span_len = needle.len();
        if span_len == 0 || curr_lines.len() < span_len {
            return Err(AutoRepairOutcome::Refused {
                kind: Rejection::NoMatch,
                reason: format!(
                    "Anchor span {old_start}.={old_end} cannot fit inside current `{path}` ({} lines).",
                    curr_lines.len()
                ),
                suggestions: Vec::new(),
            });
        }

        let lo = start_idx.saturating_sub(max_drift);
        let max_valid_start = curr_lines.len().saturating_sub(span_len);
        let hi = start_idx.saturating_add(max_drift).min(max_valid_start);

        let exact_hits: Vec<usize> = (lo..=hi)
            .filter(|&pos| curr_lines.get(pos..pos.saturating_add(span_len)) == Some(needle))
            .collect();

        let (candidates, ws_repaired) = if !exact_hits.is_empty() {
            (exact_hits, false)
        } else if self.config.allow_whitespace_repair {
            let needle_norm: Vec<String> = needle
                .iter()
                .map(|line| normalize_line_fuzzy(line))
                .collect();
            let ws_hits: Vec<usize> = (lo..=hi)
                .filter(|&pos| {
                    curr_lines
                        .get(pos..pos.saturating_add(span_len))
                        .is_some_and(|slice| {
                            slice.iter().zip(&needle_norm).all(|(&actual, expected)| {
                                normalize_line_fuzzy(actual) == *expected
                            })
                        })
                })
                .collect();
            (ws_hits, true)
        } else {
            (Vec::new(), false)
        };

        if candidates.is_empty() {
            return Err(AutoRepairOutcome::Refused {
                kind: Rejection::NoMatch,
                reason: format!(
                    "Auto-repair could not locate original lines {old_start}.={old_end} within ±{max_drift} lines of `{path}`."
                ),
                suggestions: vec![format!("Re-read `{path}` around line {old_start}.")],
            });
        }

        if candidates.len() == 1 {
            if let Some(&pos) = candidates.first() {
                let new_start = line_number(pos);
                let new_end = line_number(pos.saturating_add(span_len).saturating_sub(1));
                return Ok((new_start, new_end, ws_repaired));
            }
        }

        // Try 1-line immediate neighbor context disambiguation before refusing ambiguity.
        let prev_before = start_idx
            .checked_sub(1)
            .and_then(|idx| prev_lines.get(idx).copied());
        let prev_after = prev_lines.get(end_idx).copied();
        let disambiguated: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&pos| {
                let curr_before = pos
                    .checked_sub(1)
                    .and_then(|idx| curr_lines.get(idx).copied());
                let curr_after = curr_lines.get(pos.saturating_add(span_len)).copied();
                let before_ok = prev_before.is_none_or(|expected| curr_before == Some(expected));
                let after_ok = prev_after.is_none_or(|expected| curr_after == Some(expected));
                before_ok && after_ok && (prev_before.is_some() || prev_after.is_some())
            })
            .collect();

        if disambiguated.len() == 1 {
            if let Some(&pos) = disambiguated.first() {
                let new_start = line_number(pos);
                let new_end = line_number(pos.saturating_add(span_len).saturating_sub(1));
                return Ok((new_start, new_end, ws_repaired));
            }
        }

        let suggestions: Vec<String> = candidates
            .iter()
            .take(5)
            .map(|&pos| {
                let cand_start = line_number(pos);
                let cand_end = line_number(pos.saturating_add(span_len).saturating_sub(1));
                format!("candidate lines {cand_start}.={cand_end}")
            })
            .collect();
        let mut reason = String::new();
        push_fmt(
            &mut reason,
            format_args!(
                "Auto-repair refused for `{path}`: anchor {old_start}.={old_end} matched {} ambiguous locations within ±{max_drift} lines.",
                candidates.len()
            ),
        );
        Err(AutoRepairOutcome::Refused {
            kind: Rejection::AmbiguousMatch,
            reason,
            suggestions,
        })
    }
}

fn record_anchor_notes(
    path: &str,
    old_line: u32,
    new_line: u32,
    ws_repaired: bool,
    notes: &mut Vec<RepairEditNote>,
) {
    if new_line != old_line {
        let delta = i64::from(new_line).saturating_sub(i64::from(old_line));
        notes.push(RepairEditNote {
            path: path.to_owned(),
            kind: RepairChangeKind::LineAnchorShifted {
                old_line,
                new_line,
                delta,
            },
            detail: format!("relocated anchor line {old_line} -> {new_line} (delta {delta:+})"),
        });
    }
    if ws_repaired {
        notes.push(RepairEditNote {
            path: path.to_owned(),
            kind: RepairChangeKind::WhitespaceNormalized { line: new_line },
            detail: format!("matched anchor at line {new_line} via whitespace normalization"),
        });
    }
}
