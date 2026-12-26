//! Lines, line endings and byte order marks: from the bytes of a file to LF-normalized text and
//! back.
//!
//! Preserves original UTF-8 BOM, mixed per-line endings (`LF`, `CRLF`, lone `CR`),
//! and terminal newline presence for untouched lines while applying the file's
//! dominant line ending to newly inserted or replaced lines.

use std::fmt::{self, Write as _};

/// Individual line terminator style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LineEnding {
    #[default]
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

/// Result of stripping a leading UTF-8 BOM (`\u{FEFF}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BomStrip<'a> {
    pub had_bom: bool,
    pub text: &'a str,
}

/// Strip benign leading `./` prefixes from a relative path spelling without touching interior
/// segments, parent traversals (`..`), leading `/`, or backslashes.
#[must_use]
pub(crate) fn strip_leading_dot_slashes(raw: &str) -> &str {
    let mut rest = raw;
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped;
    }
    rest
}

/// Strip a leading UTF-8 BOM if present.
#[must_use]
pub(crate) fn strip_bom(content: &str) -> BomStrip<'_> {
    match content.strip_prefix('\u{FEFF}') {
        Some(rest) => BomStrip {
            had_bom: true,
            text: rest,
        },
        None => BomStrip {
            had_bom: false,
            text: content,
        },
    }
}

/// Captured per-line terminator metadata for lossless mixed-EOL restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineEndingMap {
    /// Terminator that originally followed each 0-indexed content line (`None` only on a
    /// final line that had no trailing newline).
    pub per_line: Vec<Option<LineEnding>>,
    /// Dominant terminator style used for newly inserted or replaced lines.
    pub dominant: LineEnding,
}

impl Default for LineEndingMap {
    fn default() -> Self {
        Self {
            per_line: Vec::new(),
            dominant: LineEnding::Lf,
        }
    }
}

/// Normalize CRLF and lone CR line endings to LF while recording each original line's
/// exact terminator in [`LineEndingMap`] so untouched lines keep their original bytes.
#[must_use]
pub(crate) fn normalize_to_lf_with_map(content: &str) -> (String, LineEndingMap) {
    if content.is_empty() {
        return (String::new(), LineEndingMap::default());
    }

    let bytes = content.as_bytes();
    let mut lf = String::with_capacity(content.len());
    let mut per_line = Vec::new();
    let mut dominant: Option<LineEnding> = None;
    let mut line_start = 0usize;
    let mut idx = 0usize;

    while let Some(&byte) = bytes.get(idx) {
        if byte == b'\r' {
            if let Some(seg) = content.get(line_start..idx) {
                lf.push_str(seg);
            }
            let ending = if bytes.get(idx + 1) == Some(&b'\n') {
                idx += 2;
                LineEnding::CrLf
            } else {
                idx += 1;
                LineEnding::Cr
            };
            dominant.get_or_insert(ending);
            per_line.push(Some(ending));
            lf.push('\n');
            line_start = idx;
        } else if byte == b'\n' {
            if let Some(seg) = content.get(line_start..idx) {
                lf.push_str(seg);
            }
            dominant.get_or_insert(LineEnding::Lf);
            per_line.push(Some(LineEnding::Lf));
            lf.push('\n');
            idx += 1;
            line_start = idx;
        } else {
            idx += 1;
        }
    }

    if line_start < bytes.len() {
        if let Some(tail) = content.get(line_start..) {
            lf.push_str(tail);
        }
        per_line.push(None);
    }

    (
        lf,
        LineEndingMap {
            per_line,
            dominant: dominant.unwrap_or(LineEnding::Lf),
        },
    )
}

/// The text that a later read of `content` numbers and tags: without a byte order mark, and with
/// every line ending as LF.
#[must_use]
pub(crate) fn canonical_text(content: &str) -> String {
    normalize_to_lf_with_map(strip_bom(content).text).0
}

/// Restore serialized bytes from rendered lines + per-line original index provenance,
/// preserving exact original terminators on untouched lines, applying `map.dominant` to
/// inserted/replaced lines, and preserving UTF-8 BOM and terminal-newline state.
#[must_use]
pub(crate) fn restore_lines_preserving_endings(
    rendered_lines: &[String],
    origins: &[Option<usize>],
    trailing_newline: bool,
    map: &LineEndingMap,
    had_bom: bool,
) -> String {
    let mut out = String::new();
    if had_bom {
        out.push('\u{FEFF}');
    }
    let count = rendered_lines.len();
    let mut after_lone_cr = false;
    for (idx, line) in rendered_lines.iter().enumerate() {
        out.push_str(line);
        let is_last = idx + 1 == count;
        if !is_last || trailing_newline {
            let mut ending = origins
                .get(idx)
                .copied()
                .flatten()
                .and_then(|orig_i| map.per_line.get(orig_i).copied().flatten())
                .unwrap_or(map.dominant);
            if after_lone_cr && line.is_empty() && ending == LineEnding::Lf {
                // The line feed would join the carriage return before it, and the empty line
                // would be gone.
                ending = LineEnding::Cr;
            }
            out.push_str(ending.as_str());
            after_lone_cr = ending == LineEnding::Cr;
        }
    }
    out
}

/// Split LF-normalized text into its lines and whether the last one ends with a newline.
///
/// `"a\n"` and `"a"` both have one line, and `"a\n\n"` has two.
pub(crate) fn split_lines(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    match text.strip_suffix('\n') {
        Some(body) => (body.split('\n').collect(), true),
        None => (text.split('\n').collect(), false),
    }
}

/// Append formatted text to `out`.
pub(crate) fn push_fmt(out: &mut String, args: fmt::Arguments<'_>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String is infallible"
    )]
    let _ = out.write_fmt(args);
}
