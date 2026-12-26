//! Bounded deterministic anchor and whitespace auto-repair engine (`EditAutoRepair`).
//!
//! Suggests or safely applies unambiguous single-match repairs when a stale hashline tag or
//! line anchor drifts by a small bounded offset (or when a `Replace` snippet differs only in
//! whitespace/indentation), while **strictly refusing** any ambiguous multi-match repair so
//! code is never silently corrupted.

use std::collections::BTreeSet;

use oms_contracts::RelativeResourcePath;
use oms_sdk::hashline::{BlockTarget, Token};
use serde::{Deserialize, Serialize};

use crate::{
    block::{resolve_block_at, resolve_block_edits},
    engine::collect_targeted_lines,
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header},
    input::{SectionTag, parse_patch},
    modes::fuzzy::{
        MatchFailure, TextMatch, WHITESPACE_FUZZY_CONFIDENCE, adjust_block_indentation,
        find_unique_match, find_unique_normalized_match, format_window_limit_error,
        normalize_line_fuzzy,
    },
    store::EditStore,
    text::{canonical_text, push_fmt, split_lines, strip_leading_dot_slashes},
    types::{line_number, saturating_u32},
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
    /// - Never guesses when prior snapshot provenance is missing or collided on a 16-bit tag.
    /// - Enforces `seen_lines` provenance against the prior snapshot before rebasing.
    /// - Verifies full block spans (opener + body + boundary resolution) for `*` block ops.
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
        self.repair_hashline_patch_with_seen(raw_patch, path, current_lf, store)
            .0
    }

    pub(crate) fn repair_hashline_patch_with_seen(
        &self,
        raw_patch: &str,
        path: &str,
        current_lf: &str,
        store: &EditStore,
    ) -> (AutoRepairOutcome, Option<BTreeSet<u32>>) {
        let parsed = match parse_patch(raw_patch) {
            Ok(parsed_patch) => parsed_patch,
            Err(err) => {
                return (
                    AutoRepairOutcome::Refused {
                        kind: err.kind,
                        reason: format!("Cannot auto-repair unparseable patch: {}", err.message),
                        suggestions: Vec::new(),
                    },
                    None,
                );
            }
        };

        let canonical_target = canonical_rel_path(path);
        let target_path = canonical_target.as_str();

        let matching_sections: Vec<_> = parsed
            .sections
            .iter()
            .filter(|sec| canonical_rel_path(&sec.path) == target_path)
            .collect();
        if matching_sections.is_empty() {
            return (AutoRepairOutcome::Unchanged, None);
        }
        if matching_sections.len() > 1 {
            return (
                AutoRepairOutcome::Refused {
                    kind: Rejection::AmbiguousMatch,
                    reason: format!(
                        "Auto-repair refused for `{target_path}`: multiple interleaved sections target the same file."
                    ),
                    suggestions: Vec::new(),
                },
                None,
            );
        }
        let Some(section) = matching_sections.first() else {
            return (AutoRepairOutcome::Unchanged, None);
        };
        if section.is_header_only() {
            return (AutoRepairOutcome::Unchanged, None);
        }

        let old_tag = match &section.tag {
            SectionTag::NewFile => return (AutoRepairOutcome::Unchanged, None),
            SectionTag::Hash(tag) => tag.as_str(),
        };
        let has_other_version = |tag: &str, text: &str| {
            store.has_other_version(target_path, tag, text)
                || (target_path != path && store.has_other_version(path, tag, text))
        };
        let lookup_snapshot = |tag: &str| {
            store.by_hash(target_path, tag).or_else(|| {
                (target_path != path)
                    .then(|| store.by_hash(path, tag))
                    .flatten()
            })
        };

        let current_tag = file_hash(current_lf);
        if old_tag == current_tag {
            if has_other_version(old_tag, current_lf) {
                return (
                    AutoRepairOutcome::Refused {
                        kind: Rejection::TagMismatch,
                        reason: format!(
                            "Cannot auto-repair `{target_path}`: multiple versions of `{target_path}` shared 16-bit tag `#{old_tag}`."
                        ),
                        suggestions: vec![format!(
                            "Re-read `{target_path}` before authoring edits against {}",
                            format_hashline_header(target_path, &current_tag)
                        )],
                    },
                    None,
                );
            }
            return (AutoRepairOutcome::Unchanged, None);
        }
        if !self.config.allow_stale_tag_rebase {
            return (
                AutoRepairOutcome::Refused {
                    kind: Rejection::TagMismatch,
                    reason: format!(
                        "Stale tag `#{old_tag}` for `{target_path}` (current `#{current_tag}`), and stale-tag rebasing is disabled."
                    ),
                    suggestions: vec![format!(
                        "Update section header to {}",
                        format_hashline_header(target_path, &current_tag)
                    )],
                },
                None,
            );
        }

        let Some(prev_snap) = lookup_snapshot(old_tag) else {
            return (
                AutoRepairOutcome::Refused {
                    kind: Rejection::TagMismatch,
                    reason: format!(
                        "Cannot auto-repair stale tag `#{old_tag}` for `{target_path}`: prior snapshot is not in session store."
                    ),
                    suggestions: vec![format!(
                        "Re-read `{target_path}` and author edits against {}",
                        format_hashline_header(target_path, &current_tag)
                    )],
                },
                None,
            );
        };

        // Enforce the 16-bit tag collision guard even when `old_tag != current_tag`.
        if has_other_version(old_tag, &prev_snap.text) {
            return (
                AutoRepairOutcome::Refused {
                    kind: Rejection::TagMismatch,
                    reason: format!(
                        "Cannot auto-repair stale tag `#{old_tag}` for `{target_path}`: multiple file versions shared tag `#{old_tag}`."
                    ),
                    suggestions: vec![format!(
                        "Re-read `{target_path}` and author edits against {}",
                        format_hashline_header(target_path, &current_tag)
                    )],
                },
                None,
            );
        }

        let prev_lines = split_lines(&prev_snap.text).0;
        let curr_lines = split_lines(current_lf).0;

        // Enforce `seen_lines` provenance against the prior snapshot BEFORE rebasing so
        // rebasing to an unstored current tag can never bypass unseen-line protection.
        if let Some(ref prev_seen) = prev_snap.seen_lines {
            let ops = match section.parse_body() {
                Ok(parsed_ops) => parsed_ops,
                Err(err) => {
                    return (
                        AutoRepairOutcome::Refused {
                            kind: err.kind,
                            reason: err.message,
                            suggestions: Vec::new(),
                        },
                        None,
                    );
                }
            };
            let (resolved_edits, resolutions) =
                match resolve_block_edits(target_path, &prev_snap.text, ops.edits) {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        return (
                            AutoRepairOutcome::Refused {
                                kind: err.kind,
                                reason: err.message,
                                suggestions: Vec::new(),
                            },
                            None,
                        );
                    }
                };
            let prev_total = saturating_u32(prev_lines.len());
            let targeted = collect_targeted_lines(&resolved_edits, &resolutions, prev_total);
            let unseen: Vec<u32> = targeted
                .into_iter()
                .filter(|line_no| !prev_seen.contains(line_no))
                .collect();
            if !unseen.is_empty() {
                return (
                    AutoRepairOutcome::Refused {
                        kind: Rejection::UnseenLines,
                        reason: format!(
                            "Auto-repair refused for `{target_path}`: targeted line(s) {:?} were not displayed in prior reads of `#{old_tag}`.",
                            unseen.iter().take(12).collect::<Vec<_>>()
                        ),
                        suggestions: vec![format!(
                            "Re-read `{target_path}` around line {} and author edits against {}",
                            unseen.first().copied().unwrap_or(1),
                            format_hashline_header(target_path, &current_tag)
                        )],
                    },
                    None,
                );
            }
        }

        let max_drift = self.config.max_line_drift as usize;

        let mut notes = vec![RepairEditNote {
            path: target_path.to_owned(),
            kind: RepairChangeKind::StaleTagUpdated {
                old_tag: old_tag.to_owned(),
                new_tag: current_tag.clone(),
            },
            detail: format!("rebased stale tag `#{old_tag}` -> `#{current_tag}`"),
        }];

        let mut line_rewrites: Vec<(u32, String)> = Vec::new();
        let mut repaired_anchor_count = 0usize;
        let mut rebased_seen: Option<BTreeSet<u32>> =
            prev_snap.seen_lines.as_ref().map(|_| BTreeSet::new());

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
                return (
                    AutoRepairOutcome::Refused {
                        kind: Rejection::InvalidInput,
                        reason: format!(
                            "Auto-repair refused for `{target_path}`: section exceeds maximum of {MAX_REPAIR_ANCHORS} repairable operations."
                        ),
                        suggestions: Vec::new(),
                    },
                    None,
                );
            }

            let rewritten = match self.rebase_op_target(
                target_path,
                target,
                *had_colon,
                &prev_snap.text,
                current_lf,
                &prev_lines,
                &curr_lines,
                max_drift,
                &mut notes,
                rebased_seen.as_mut(),
            ) {
                Ok(op_line) => op_line,
                Err(refusal) => return (refusal, None),
            };
            if let Some(new_op_line) = rewritten {
                line_rewrites.push((*line_num, new_op_line));
            }
        }

        // Apply header (including any coalesced consecutive duplicate headers) and op-line
        // rewrites to raw_patch lines deterministically.
        let normalized_patch = canonical_text(raw_patch);
        let mut out_lines: Vec<String> = normalized_patch.split('\n').map(str::to_owned).collect();

        let new_header = format_hashline_header(target_path, &current_tag);
        for header_line in
            std::iter::once(section.header_line).chain(section.extra_header_lines.iter().copied())
        {
            let header_idx = header_line.saturating_sub(1) as usize;
            if let Some(slot) = out_lines.get_mut(header_idx) {
                slot.clone_from(&new_header);
            }
        }
        for (line_no, new_text) in line_rewrites {
            let idx = line_no.saturating_sub(1) as usize;
            if let Some(slot) = out_lines.get_mut(idx) {
                *slot = new_text;
            }
        }

        let repaired_patch = out_lines.join("\n");
        if let Err(err) = parse_patch(&repaired_patch) {
            return (
                AutoRepairOutcome::Refused {
                    kind: Rejection::Parse,
                    reason: format!("Repaired patch failed validation: {}", err.message),
                    suggestions: Vec::new(),
                },
                None,
            );
        }

        (
            AutoRepairOutcome::Repaired {
                repaired_patch,
                notes,
            },
            rebased_seen,
        )
    }

    /// Deterministically repair an exact-match miss in `Replace` mode when a single unambiguous
    /// whitespace/indentation/Unicode-normalized match exists (never using Levenshtein edit
    /// distance). Refuses ambiguous matches cleanly.
    pub fn repair_replace_snippet(
        &self,
        path: &str,
        current_lf: &str,
        old_string: &str,
        new_string: &str,
    ) -> Result<Option<RepairedReplacePair>, EditError> {
        self.repair_replace_snippet_with_match(
            path,
            current_lf,
            old_string,
            new_string,
            WHITESPACE_FUZZY_CONFIDENCE,
        )
        .map(|opt| opt.map(|(pair, _)| pair))
    }

    /// Deterministically repair an exact-match miss using only whitespace/Unicode-normalized
    /// matching gated by `min_confidence`, returning both the repaired pair and exact byte span.
    pub(crate) fn repair_replace_snippet_with_match(
        &self,
        path: &str,
        current_lf: &str,
        old_string: &str,
        new_string: &str,
        min_confidence: f64,
    ) -> Result<Option<(RepairedReplacePair, TextMatch)>, EditError> {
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
            Err(MatchFailure::WindowLimitExceeded {
                windows,
                max_windows,
            }) => return Err(format_window_limit_error(path, windows, max_windows)),
        }

        if !self.config.allow_whitespace_repair {
            return Err(EditError::rejected(
                Rejection::NoMatch,
                format!("Whitespace auto-repair disabled for `{path}`."),
            ));
        }

        // Strictly accept only whitespace/Unicode-normalized unique matches — never Levenshtein.
        match find_unique_normalized_match(current_lf, &old_lf, min_confidence) {
            Ok(matched) => {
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
                let pair = RepairedReplacePair {
                    old_string: matched.matched_text.clone(),
                    new_string: adjusted_new,
                    start_line: matched.start_line,
                    notes: vec![note],
                };
                Ok(Some((pair, matched)))
            }
            Err(MatchFailure::NotFound { .. }) => Err(EditError::rejected(
                Rejection::NoMatch,
                format!("Auto-repair found no unambiguous whitespace match in `{path}`."),
            )),
            Err(MatchFailure::WindowLimitExceeded {
                windows,
                max_windows,
            }) => Err(format_window_limit_error(path, windows, max_windows)),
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
        reason = "rebaser requires target metadata, old/new text and line tables, drift bound, audit notes, and seen tracking"
    )]
    fn rebase_op_target(
        &self,
        path: &str,
        target: &BlockTarget,
        had_colon: bool,
        prev_text: &str,
        current_lf: &str,
        prev_lines: &[&str],
        curr_lines: &[&str],
        max_drift: usize,
        notes: &mut Vec<RepairEditNote>,
        rebased_seen: Option<&mut BTreeSet<u32>>,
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
                if let Some(seen) = rebased_seen {
                    seen.extend(new_start..=new_end);
                }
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
                if let Some(seen) = rebased_seen {
                    seen.extend(new_start..=new_end);
                }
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
                let (new_start, new_end, ws_repaired) = self.relocate_block_span(
                    path,
                    anchor.line,
                    prev_text,
                    current_lf,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                if let Some(seen) = rebased_seen {
                    seen.extend(new_start..=new_end);
                }
                record_anchor_notes(path, anchor.line, new_start, ws_repaired, notes);
                Ok((new_start != anchor.line)
                    .then(|| format!("PUT {new_start}*{}{colon}", reg_suffix(register))))
            }
            BlockTarget::InsertAfterBlock { anchor, register } => {
                let (new_start, new_end, ws_repaired) = self.relocate_block_span(
                    path,
                    anchor.line,
                    prev_text,
                    current_lf,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                if let Some(seen) = rebased_seen {
                    seen.extend(new_start..=new_end);
                }
                record_anchor_notes(path, anchor.line, new_start, ws_repaired, notes);
                Ok((new_start != anchor.line)
                    .then(|| format!("PUT >{new_start}*{}{colon}", reg_suffix(register))))
            }
            BlockTarget::CutBlock { anchor, register } => {
                let (new_start, new_end, ws_repaired) = self.relocate_block_span(
                    path,
                    anchor.line,
                    prev_text,
                    current_lf,
                    prev_lines,
                    curr_lines,
                    max_drift,
                )?;
                if let Some(seen) = rebased_seen {
                    seen.extend(new_start..=new_end);
                }
                record_anchor_notes(path, anchor.line, new_start, ws_repaired, notes);
                Ok((new_start != anchor.line)
                    .then(|| format!("CUT {new_start}*{}", reg_suffix(register))))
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
                if let Some(seen) = rebased_seen {
                    seen.insert(new_line);
                }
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
                if let Some(seen) = rebased_seen {
                    seen.insert(new_line);
                }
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

    #[expect(
        clippy::too_many_arguments,
        reason = "block relocation validates full resolved block span in both prior and current snapshots"
    )]
    fn relocate_block_span(
        &self,
        path: &str,
        anchor_line: u32,
        prev_text: &str,
        current_lf: &str,
        prev_lines: &[&str],
        curr_lines: &[&str],
        max_drift: usize,
    ) -> Result<(u32, u32, bool), AutoRepairOutcome> {
        let prev_span = resolve_block_at(path, prev_text, anchor_line).map_err(|err| {
            AutoRepairOutcome::Refused {
                kind: err.kind,
                reason: err.message,
                suggestions: Vec::new(),
            }
        })?;
        let (new_start, new_end, ws_repaired) = self.relocate_span(
            path,
            prev_span.start,
            prev_span.end,
            prev_lines,
            curr_lines,
            max_drift,
        )?;
        let curr_span = resolve_block_at(path, current_lf, new_start).map_err(|err| {
            AutoRepairOutcome::Refused {
                kind: err.kind,
                reason: format!(
                    "Auto-repair refused for `{path}`: relocated block at line {new_start} no longer resolves cleanly ({}).",
                    err.message
                ),
                suggestions: vec![format!("Re-read `{path}` around line {new_start}.")],
            }
        })?;
        if curr_span.start != new_start || curr_span.end != new_end {
            return Err(AutoRepairOutcome::Refused {
                kind: Rejection::AmbiguousMatch,
                reason: format!(
                    "Auto-repair refused for `{path}`: block at line {new_start} changed extent (expected {new_start}.={new_end}, resolved {}.={}).",
                    curr_span.start, curr_span.end
                ),
                suggestions: vec![format!("Re-read `{path}` around line {new_start}.")],
            });
        }
        Ok((new_start, new_end, ws_repaired))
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

fn canonical_rel_path(raw: &str) -> String {
    let trimmed = strip_leading_dot_slashes(raw);
    RelativeResourcePath::parse(trimmed)
        .map_or_else(|_| trimmed.to_owned(), |rel| rel.as_str().to_owned())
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
