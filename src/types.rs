//! Core AST and result types for hashline edits.

/// 1-indexed line anchor within a file snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Anchor {
    pub line: u32,
}

impl Anchor {
    #[must_use]
    pub const fn new(line: u32) -> Self {
        Self { line }
    }
}

/// Gap insertion target relative to lines or file boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor {
    /// Before line 1 (`<1`).
    Bof,
    /// After the final line (`>$`).
    Eof,
    /// Immediately before an anchored line (`<N`).
    BeforeAnchor(Anchor),
    /// Immediately after an anchored line (`>N`).
    AfterAnchor(Anchor),
}

/// Target location for a register paste operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteTarget {
    /// Replace an inclusive line span (`PUT N.=M @reg`).
    Span { start: Anchor, end: Anchor },
    /// Insert into a gap (`PUT <N @reg`, `PUT >N @reg`, `PUT <1 @reg`, `PUT >$ @reg`).
    Gap { cursor: Cursor },
}

/// Whether a block operation replaces the resolved block or inserts after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockMode {
    Replace,
    InsertAfter,
}

/// How a resolved block is used (for diagnostics and reporting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOpKind {
    Put,
    Cut,
    Paste,
}

/// Inclusive 1-indexed line span of a resolved syntactic/structural block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSpan {
    pub start: u32,
    pub end: u32,
    pub kind: &'static str,
}

/// Recorded resolution of a block anchor (`N*` / `>N*`) for summary reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockResolution {
    pub anchor_line: u32,
    pub start: u32,
    pub end: u32,
    pub kind: &'static str,
    pub op: BlockOpKind,
    pub mode: BlockMode,
}

/// Atomic edit operation lowered from hashline hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Insert a single line at `cursor` (`replacement == true` when part of `PUT N.=M:`).
    Insert {
        cursor: Cursor,
        text: String,
        replacement: bool,
        index: u32,
    },
    /// Delete a single line at `anchor`.
    Delete { anchor: Anchor, index: u32 },
    /// Unresolved block edit (`PUT N*:`, `PUT >N*:`, `PUT N* @reg`, `PUT >N* @reg`).
    Block {
        anchor: Anchor,
        mode: BlockMode,
        lines: Vec<String>,
        register: Option<String>,
    },
    /// Cut an inclusive span (`CUT N.=M [@reg]`) into anonymous or named register.
    Cut {
        start: Anchor,
        end: Anchor,
        register: Option<String>,
    },
    /// Cut a structural block (`CUT N* [@reg]`) into anonymous or named register.
    CutBlock {
        anchor: Anchor,
        register: Option<String>,
    },
    /// Paste from anonymous (`None`) or named (`Some(name)`) register.
    Paste {
        at: PasteTarget,
        register: Option<String>,
    },
}

/// Whole-file directive within a section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOp {
    /// Delete the file (`REM`).
    Remove,
    /// Move/rename the file (`MV DEST`).
    Move { dest: String },
}

/// Result of applying concrete edits to a single file's LF-normalized text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyResult {
    pub text: String,
    pub first_changed_line: Option<u32>,
    pub changed_spans: Vec<(u32, u32)>,
    pub warnings: Vec<String>,
    pub block_resolutions: Vec<BlockResolution>,
}
