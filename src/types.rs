//! Core AST and result types for hashline edits, re-exporting canonical AST types from
//! [`oms_sdk::hashline`] (`CS-85`).

pub use oms_sdk::hashline::{Anchor, BlockMode, BlockSpan, Cursor, Edit, FileOp, PasteTarget};

/// Recorded resolution of a block anchor (`N*` / `>N*`) for summary reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockResolution {
    pub anchor_line: u32,
    pub start: u32,
    pub end: u32,
    pub kind: &'static str,
}

/// Result of applying edits to the LF-normalized text of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    pub text: String,
}

/// `value` as a line number or a count of lines. Editable files have far fewer lines than `u32`
/// can count.
pub(crate) fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// The 1-indexed number of the line at `index`.
pub(crate) fn line_number(index: usize) -> u32 {
    saturating_u32(index.saturating_add(1))
}
