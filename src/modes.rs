//! Alternate edit modes (`Replace`, `Patch`, `Sloppy`, `Magic`) alongside the default
//! `Hashline` engine.
//!
//! Every mode shares the same brokered transactional staging, TOCTOU verification, rollback,
//! and [`crate::diff::EditDiffPreview`] machinery while preserving 100% backwards compatibility
//! with Wave 1 Hashline scripts.

pub(crate) mod fuzzy;
mod magic;
mod patch;
mod replace;
mod sloppy;

use serde::{Deserialize, Serialize};

pub use self::{
    fuzzy::{DEFAULT_FUZZY_THRESHOLD, MIN_FUZZY_THRESHOLD, levenshtein_within, similarity_score},
    magic::{DetectedEditFormat, MagicDetection, detect_edit_format},
    patch::{
        UnifiedDiffHunk, UnifiedFilePatch, UnifiedHunkLine, UnifiedPatchOp, apply_unified_hunks,
        parse_unified_or_apply_patch,
    },
    replace::{
        ReplaceEdit, ReplaceMatchInfo, ReplaceRequest, ReplaceResult, apply_replace_edits,
        parse_replace_script,
    },
    sloppy::{
        SloppyAction, SloppyOperation, SloppySection, apply_sloppy_operations,
        parse_sloppy_sections,
    },
};
pub(crate) use self::{magic::unwrap_heredoc_body, replace::apply_replace_edits_with_repair};
use crate::diff::EditDiffPreviewOptions;

/// Selectable edit mode supported by `oms-tool-edit`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    /// Default Wave 1 hash-anchored line/block DSL (`[PATH#TAG]` + `PUT`/`CUT`/`REM`/`MV`).
    #[default]
    Hashline,
    /// Exact + bounded fuzzy unique substring replacement (`old_string` -> `new_string`).
    Replace,
    /// Multi-hunk / multi-file unified diff and Codex `apply_patch` envelopes.
    Patch,
    /// Whitespace- and indentation-tolerant anchored block replacement (`@@:open`/`@@:find`/`@@:rep`).
    Sloppy,
    /// Auto-detects `Hashline`, `Patch`, `Sloppy`, or `Replace` format cleanly and fails closed on ambiguity.
    Magic,
    /// Structured Jupyter Notebook (`.ipynb`) cell edit operation (`notebook_edit`).
    Notebook,
}

impl EditMode {
    /// Canonical lowercase name of this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hashline => "hashline",
            Self::Replace => "replace",
            Self::Patch => "patch",
            Self::Sloppy => "sloppy",
            Self::Magic => "magic",
            Self::Notebook => "notebook",
        }
    }
}

/// Execution options shared across multi-mode edit operations.
#[derive(Debug, Clone, PartialEq)]
pub struct EditOptions {
    pub mode: EditMode,
    pub allow_fuzzy: bool,
    pub fuzzy_threshold: f64,
    pub auto_repair: bool,
    pub diff_preview: EditDiffPreviewOptions,
}

impl Default for EditOptions {
    fn default() -> Self {
        Self {
            mode: EditMode::Hashline,
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
            auto_repair: false,
            diff_preview: EditDiffPreviewOptions::default(),
        }
    }
}

impl EditOptions {
    /// Construct options selecting `mode` with safe default bounds.
    #[must_use]
    pub fn with_mode(mode: EditMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }
}
