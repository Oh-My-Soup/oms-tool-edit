//! Typed errors and rejection classes for `oms-tool-edit`.
//!
//! Extends canonical [`oms_sdk::hashline::Rejection`] with multi-mode (`NoMatch`,
//! `AmbiguousMatch`) and notebook (`InvalidNotebook`) diagnostics while converting directly
//! from [`oms_sdk::hashline::EditError`].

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

impl From<oms_sdk::hashline::Rejection> for Rejection {
    fn from(kind: oms_sdk::hashline::Rejection) -> Self {
        match kind {
            oms_sdk::hashline::Rejection::InvalidInput => Self::InvalidInput,
            oms_sdk::hashline::Rejection::Parse => Self::Parse,
            oms_sdk::hashline::Rejection::HeaderOnly => Self::HeaderOnly,
            oms_sdk::hashline::Rejection::TagMismatch => Self::TagMismatch,
            oms_sdk::hashline::Rejection::FileNotFound => Self::FileNotFound,
            oms_sdk::hashline::Rejection::AlreadyExists => Self::AlreadyExists,
            oms_sdk::hashline::Rejection::OutOfRange => Self::OutOfRange,
            oms_sdk::hashline::Rejection::Overlap => Self::Overlap,
            oms_sdk::hashline::Rejection::UnresolvedBlock => Self::UnresolvedBlock,
            oms_sdk::hashline::Rejection::Clipboard => Self::Clipboard,
            oms_sdk::hashline::Rejection::AmbiguousBoundary => Self::AmbiguousBoundary,
            oms_sdk::hashline::Rejection::UnseenLines => Self::UnseenLines,
            oms_sdk::hashline::Rejection::NoChange => Self::NoChange,
            oms_sdk::hashline::Rejection::NoChangeLoop => Self::NoChangeLoop,
            oms_sdk::hashline::Rejection::DestinationCollision => Self::DestinationCollision,
            oms_sdk::hashline::Rejection::Apply => Self::Apply,
            oms_sdk::hashline::Rejection::Io => Self::Io,
        }
    }
}

/// Unified error produced during hashline parsing, resolution, staging, or commit.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct EditError {
    pub kind: Rejection,
    pub message: String,
}

impl From<oms_sdk::hashline::EditError> for EditError {
    fn from(err: oms_sdk::hashline::EditError) -> Self {
        Self {
            kind: err.kind.into(),
            message: err.message,
        }
    }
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
