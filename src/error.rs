//! Typed errors and rejection classes for `oms-tool-edit`.

use thiserror::Error;

/// Semantic rejection categories matching upstream hashline and multi-mode diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    InvalidInput,
    Parse,
    HeaderOnly,
    TagMismatch,
    FileNotFound,
    AlreadyExists,
    OutOfRange,
    Overlap,
    UnresolvedBlock,
    Clipboard,
    AmbiguousBoundary,
    UnseenLines,
    NoChange,
    NoChangeLoop,
    DestinationCollision,
    NoMatch,
    AmbiguousMatch,
    InvalidNotebook,
    Apply,
    Io,
}

/// Unified error produced during hashline parsing, resolution, staging, or commit.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct EditError {
    pub kind: Rejection,
    pub message: String,
}

impl EditError {
    #[must_use]
    pub(crate) fn rejected(kind: Rejection, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    #[must_use]
    pub(crate) fn parse(message: impl Into<String>) -> Self {
        Self::rejected(Rejection::Parse, message)
    }

    #[must_use]
    pub(crate) fn apply(message: impl Into<String>) -> Self {
        Self::rejected(Rejection::Apply, message)
    }

    #[must_use]
    pub(crate) fn io(message: impl Into<String>) -> Self {
        Self::rejected(Rejection::Io, message)
    }
}
