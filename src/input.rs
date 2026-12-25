//! Multi-file patch envelope parser and section splitter.
//!
//! Preserves exact authored document order across interleaved sections targeting the same
//! file (so cross-file `CUT`/`PUT @reg` register sequences never reorder!), merges only
//! consecutive duplicate `[PATH#TAG]` headers, and enforces balanced `*** Begin Patch` /
//! `*** End Patch` envelopes.

use std::collections::HashMap;

use crate::{
    error::{EditError, Rejection},
    hash::{NEW_FILE_TAG, is_snapshot_tag},
    parser::{ParsedSectionOps, parse_section_tokens},
    text::strip_leading_dot_slashes,
    tokenizer::{BlockTarget, Token, tokenize_all},
};

/// Tag mode parsed from `[PATH#TAG]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SectionTag {
    /// Expected 4-hex uppercase snapshot hash of an existing file.
    Hash(String),
    /// Explicit new-file sentinel `[PATH#NEW]`.
    NewFile,
}

/// One parsed file section in authored document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSection {
    pub(crate) path: String,
    pub(crate) tag: SectionTag,
    pub(crate) header_line: u32,
    pub(crate) extra_header_lines: Vec<u32>,
    pub(crate) tokens: Vec<Token>,
}

impl PatchSection {
    /// Parse this section's token stream into typed `Edit` + `FileOp` operations.
    pub fn parse_body(&self) -> Result<ParsedSectionOps, EditError> {
        parse_section_tokens(&self.tokens)
    }

    /// True if the section contains only a header with zero operations.
    #[must_use]
    pub(crate) fn is_header_only(&self) -> bool {
        self.tokens
            .iter()
            .all(|tok| matches!(tok, Token::Blank { .. }))
    }

    /// Collect all explicit 1-indexed anchor lines referenced in this section.
    #[must_use]
    pub(crate) fn collect_anchor_lines(&self) -> Vec<u32> {
        let mut lines = Vec::new();
        for tok in &self.tokens {
            if let Token::OpBlock { target, .. } = tok {
                match target {
                    BlockTarget::Replace { range, .. } | BlockTarget::Cut { range, .. } => {
                        lines.push(range.start.line);
                        if range.end.line != range.start.line {
                            lines.push(range.end.line);
                        }
                    }
                    BlockTarget::Block { anchor, .. }
                    | BlockTarget::InsertBefore { anchor, .. }
                    | BlockTarget::InsertAfter { anchor, .. }
                    | BlockTarget::InsertAfterBlock { anchor, .. }
                    | BlockTarget::CutBlock { anchor, .. } => {
                        lines.push(anchor.line);
                    }
                    BlockTarget::Bof { .. }
                    | BlockTarget::Eof { .. }
                    | BlockTarget::Rem
                    | BlockTarget::Move { .. } => {}
                }
            }
        }
        lines.sort_unstable();
        lines.dedup();
        lines
    }
}

/// A parsed multi-file hashline patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub sections: Vec<PatchSection>,
}

/// Parse a raw hashline patch string into ordered, validated [`PatchSection`]s.
///
/// - Accepts either a completely unenveloped patch OR a strictly balanced
///   `*** Begin Patch` ... `*** End Patch` pair.
/// - Rejects `*** Abort`, unmatched envelope markers, and trailing content after `*** End Patch`.
/// - Merges ONLY adjacent repeated sections targeting the same path; non-adjacent repeated
///   sections remain in authored document order so clipboard operations never reorder.
pub fn parse_patch(raw_patch: &str) -> Result<Patch, EditError> {
    if raw_patch.trim().is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Empty patch input. Start with `[path#TAG]` followed by `PUT`, `CUT`, `REM`, or `MV`.",
        ));
    }

    let tokens = tokenize_all(raw_patch)?;
    let mut raw_sections: Vec<PatchSection> = Vec::new();
    let mut current: Option<PatchSection> = None;
    let mut saw_begin = false;
    let mut saw_end = false;

    for token in tokens {
        match token {
            Token::Abort { line_num } => {
                return Err(EditError::rejected(
                    Rejection::InvalidInput,
                    format!(
                        "Line {line_num}: patch contains `*** Abort` marker; aborted without changes."
                    ),
                ));
            }
            Token::EnvelopeBegin { line_num } => {
                if saw_begin || current.is_some() || !raw_sections.is_empty() {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: unexpected duplicate or misplaced `*** Begin Patch`."
                    )));
                }
                saw_begin = true;
            }
            Token::EnvelopeEnd { line_num } => {
                if !saw_begin {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: unexpected `*** End Patch` without matching `*** Begin Patch`."
                    )));
                }
                if saw_end {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: duplicate `*** End Patch`."
                    )));
                }
                saw_end = true;
                if let Some(sec) = current.take() {
                    raw_sections.push(sec);
                }
            }
            Token::Blank { .. } if current.is_none() => {}
            Token::Header {
                line_num,
                path,
                file_hash,
            } => {
                if saw_end {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: unexpected section header `[{path}]` after `*** End Patch`."
                    )));
                }
                if let Some(sec) = current.take() {
                    raw_sections.push(sec);
                }
                let tag = validate_section_tag(&path, file_hash.as_deref(), line_num)?;
                current = Some(PatchSection {
                    path,
                    tag,
                    header_line: line_num,
                    extra_header_lines: Vec::new(),
                    tokens: Vec::new(),
                });
            }
            other => {
                if saw_end {
                    if matches!(other, Token::Blank { .. }) {
                        continue;
                    }
                    return Err(EditError::parse(format!(
                        "Line {}: unexpected content after `*** End Patch`.",
                        other.line_num()
                    )));
                }
                if let Some(sec) = current.as_mut() {
                    sec.tokens.push(other);
                } else {
                    return Err(EditError::parse(format!(
                        "Line {}: expected `[path#TAG]` file section header before patch operations.",
                        other.line_num()
                    )));
                }
            }
        }
    }

    if let Some(sec) = current.take() {
        raw_sections.push(sec);
    }

    if saw_begin && !saw_end {
        return Err(EditError::parse(
            "Unterminated `*** Begin Patch`: missing matching `*** End Patch`.",
        ));
    }

    if raw_sections.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Patch contains no `[path#TAG]` file sections.",
        ));
    }

    // Verify tag consistency for all sections naming the same path, and merge ONLY adjacent
    // sections for the same path so interleaved cross-file clipboard ops stay in authored order!
    let mut tag_by_path: HashMap<String, SectionTag> = HashMap::new();
    let mut coalesced: Vec<PatchSection> = Vec::with_capacity(raw_sections.len());

    for sec in raw_sections {
        let canonical_key = strip_leading_dot_slashes(&sec.path);
        if let Some(prev_tag) = tag_by_path.get(canonical_key) {
            if prev_tag != &sec.tag {
                return Err(EditError::parse(format!(
                    "Line {}: conflicting tags for repeated section `{}`.",
                    sec.header_line, sec.path
                )));
            }
        } else {
            tag_by_path.insert(canonical_key.to_owned(), sec.tag.clone());
        }

        if let Some(last) = coalesced.last_mut() {
            if strip_leading_dot_slashes(&last.path) == canonical_key {
                last.extra_header_lines.push(sec.header_line);
                last.tokens.push(Token::Blank {
                    line_num: sec.header_line,
                });
                last.tokens.extend(sec.tokens);
                continue;
            }
        }
        coalesced.push(sec);
    }

    Ok(Patch {
        sections: coalesced,
    })
}

fn validate_section_tag(
    path: &str,
    raw_tag: Option<&str>,
    line_num: u32,
) -> Result<SectionTag, EditError> {
    let Some(tag) = raw_tag else {
        return Err(EditError::parse(format!(
            "Line {line_num}: section header `[{path}]` is missing its 4-hex `#TAG` (use `[{path}#1A2B]` from `read_file`, or `[{path}#NEW]` to create a new file)."
        )));
    };
    if tag.eq_ignore_ascii_case(NEW_FILE_TAG) {
        return Ok(SectionTag::NewFile);
    }
    if is_snapshot_tag(tag) {
        return Ok(SectionTag::Hash(tag.to_ascii_uppercase()));
    }
    Err(EditError::parse(format!(
        "Line {line_num}: invalid snapshot tag `#{tag}` in `[{path}#{tag}]`. Expected 4 hexadecimal characters (e.g. `#1A2B`) or `#NEW`."
    )))
}
