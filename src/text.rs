//! BOM and per-line ending preservation helpers.
//!
//! Preserves original UTF-8 BOM, mixed per-line endings (`LF`, `CRLF`, lone `CR`),
//! and terminal newline presence for untouched lines while applying the file's
//! dominant line ending to newly inserted or replaced lines.

/// Individual line terminator style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineEnding {
    #[default]
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

/// Result of stripping a leading UTF-8 BOM (`\u{FEFF}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BomStrip<'a> {
    pub had_bom: bool,
    pub text: &'a str,
}

/// Strip a leading UTF-8 BOM if present.
#[must_use]
pub fn strip_bom(content: &str) -> BomStrip<'_> {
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
pub struct LineEndingMap {
    /// Terminator that originally followed each 0-indexed content line (`None` only on a
    /// final line that had no trailing newline).
    pub per_line: Vec<Option<LineEnding>>,
    /// Dominant terminator style used for newly inserted or replaced lines.
    pub dominant: LineEnding,
    /// Whether the original file ended with a newline terminator.
    pub had_trailing_newline: bool,
}

impl Default for LineEndingMap {
    fn default() -> Self {
        Self {
            per_line: Vec::new(),
            dominant: LineEnding::Lf,
            had_trailing_newline: false,
        }
    }
}

/// Detect the first line-ending style in `content` (CRLF, lone CR, or LF default).
#[must_use]
pub fn detect_line_ending(content: &str) -> LineEnding {
    let bytes = content.as_bytes();
    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'\r' {
            if bytes.get(idx + 1) == Some(&b'\n') {
                return LineEnding::CrLf;
            }
            return LineEnding::Cr;
        }
        if byte == b'\n' {
            return LineEnding::Lf;
        }
    }
    LineEnding::Lf
}

/// Normalize CRLF and lone CR line endings to LF while recording each original line's
/// exact terminator in [`LineEndingMap`] so untouched lines keep their original bytes.
#[must_use]
pub fn normalize_to_lf_with_map(content: &str) -> (String, LineEndingMap) {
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

    let had_trailing_newline = if line_start < bytes.len() {
        if let Some(tail) = content.get(line_start..) {
            lf.push_str(tail);
        }
        per_line.push(None);
        false
    } else {
        true
    };

    (
        lf,
        LineEndingMap {
            per_line,
            dominant: dominant.unwrap_or(LineEnding::Lf),
            had_trailing_newline,
        },
    )
}

/// Normalize CRLF and lone CR line endings to LF.
#[must_use]
pub fn normalize_to_lf(content: &str) -> String {
    normalize_to_lf_with_map(content).0
}

/// Restore serialized bytes from rendered lines + per-line original index provenance,
/// preserving exact original terminators on untouched lines, applying `map.dominant` to
/// inserted/replaced lines, and preserving UTF-8 BOM and terminal-newline state.
#[must_use]
pub fn restore_lines_preserving_endings(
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
    for (idx, line) in rendered_lines.iter().enumerate() {
        out.push_str(line);
        let is_last = idx + 1 == count;
        if !is_last || trailing_newline {
            let ending = origins
                .get(idx)
                .copied()
                .flatten()
                .and_then(|orig_i| map.per_line.get(orig_i).copied().flatten())
                .unwrap_or(map.dominant);
            out.push_str(ending.as_str());
        }
    }
    out
}

/// Restore a uniform LF string using a single [`LineEnding`] and optional UTF-8 BOM.
#[must_use]
pub fn restore_text(normalized_lf: &str, ending: LineEnding, had_bom: bool) -> String {
    let mut out = String::with_capacity(normalized_lf.len() + if had_bom { 3 } else { 0 });
    if had_bom {
        out.push('\u{FEFF}');
    }
    if ending == LineEnding::Lf {
        out.push_str(normalized_lf);
    } else {
        let sep = ending.as_str();
        for (idx, part) in normalized_lf.split('\n').enumerate() {
            if idx > 0 {
                out.push_str(sep);
            }
            out.push_str(part);
        }
    }
    out
}
