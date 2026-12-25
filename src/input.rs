//! Multi-file patch envelope parser and section splitter delegating to canonical
//! [`oms_sdk::hashline::parse_patch`] (`CS-85`).
//!
//! Preserves exact authored document order across interleaved sections targeting the same
//! file, enforces tag consistency across `./`-equivalent relative path spellings, and tracks
//! coalesced duplicate header lines so deterministic auto-repair can rewrite every header line.

use std::{collections::HashMap, ops::Deref};

pub(crate) use oms_sdk::hashline::SectionTag;
use oms_sdk::hashline::{ParsedSectionOps, Token};

use crate::{error::EditError, text::strip_leading_dot_slashes};

/// One parsed file section in authored document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSection {
    pub(crate) inner: oms_sdk::hashline::PatchSection,
    pub(crate) extra_header_lines: Vec<u32>,
}

impl Deref for PatchSection {
    type Target = oms_sdk::hashline::PatchSection;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl PatchSection {
    /// Parse this section's token stream into typed `Edit` + `FileOp` operations.
    pub fn parse_body(&self) -> Result<ParsedSectionOps, EditError> {
        self.inner.parse_body().map_err(EditError::from)
    }
}

/// Ordered sequence of file sections parsed from one hashline patch input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub sections: Vec<PatchSection>,
}

/// Parse a raw hashline patch string into ordered, validated [`PatchSection`]s.
///
/// Delegates tokenization, envelope validation, header parsing, and initial section splitting
/// to [`oms_sdk::hashline::parse_patch`], then applies `./`-normalized tag consistency and
/// adjacent header coalescing while recording coalesced header line numbers.
pub fn parse_patch(raw_patch: &str) -> Result<Patch, EditError> {
    let sdk_patch = oms_sdk::hashline::parse_patch(raw_patch)?;
    let raw_lines: Vec<&str> = raw_patch.split('\n').collect();

    let mut tag_by_path: HashMap<String, SectionTag> = HashMap::new();
    let mut coalesced: Vec<PatchSection> = Vec::with_capacity(sdk_patch.sections.len());

    for sdk_sec in sdk_patch.sections {
        let extra_header_lines = collect_coalesced_header_lines(&sdk_sec.tokens, &raw_lines);
        let canonical_key = strip_leading_dot_slashes(&sdk_sec.path);

        if let Some(prev_tag) = tag_by_path.get(canonical_key) {
            if prev_tag != &sdk_sec.tag {
                return Err(EditError::parse(format!(
                    "Line {}: conflicting tags for repeated section `{}`.",
                    sdk_sec.header_line, sdk_sec.path
                )));
            }
        } else {
            tag_by_path.insert(canonical_key.to_owned(), sdk_sec.tag.clone());
        }

        if let Some(last) = coalesced.last_mut() {
            if strip_leading_dot_slashes(&last.inner.path) == canonical_key {
                last.extra_header_lines.push(sdk_sec.header_line);
                last.extra_header_lines.extend(extra_header_lines);
                last.inner.tokens.push(Token::Blank {
                    line_num: sdk_sec.header_line,
                });
                last.inner.tokens.extend(sdk_sec.tokens);
                continue;
            }
        }

        coalesced.push(PatchSection {
            inner: sdk_sec,
            extra_header_lines,
        });
    }

    Ok(Patch {
        sections: coalesced,
    })
}

/// Identify header lines that `oms_sdk::hashline::parse_patch` replaced with synthetic
/// [`Token::Blank`] entries while coalescing consecutive identical `[PATH#TAG]` headers.
fn collect_coalesced_header_lines(tokens: &[Token], raw_lines: &[&str]) -> Vec<u32> {
    let mut lines = Vec::new();
    for tok in tokens {
        if let Token::Blank { line_num } = tok {
            let idx = line_num.saturating_sub(1) as usize;
            if raw_lines
                .get(idx)
                .is_some_and(|line| !line.trim().is_empty())
            {
                lines.push(*line_num);
            }
        }
    }
    lines
}
