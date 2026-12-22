//! Concrete verbatim hashline edit applier with explicit terminal-newline tracking,
//! transactional clipboard staging, per-line origin tracking, and boundary-echo detection.

use crate::clipboard::resolve_clipboard_edits;
use crate::error::{EditError, Rejection};
use crate::store::Clipboard;
use crate::types::{ApplyResult, Cursor, Edit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Before,
    Replacement,
    Delete,
    After,
}

/// Split LF-normalized text into `(addressable_lines, had_trailing_newline)` cleanly without
/// sentinel ambiguity between an intentional empty final line and a trailing newline.
pub(crate) fn split_content_and_trailing_nl(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    if let Some(body) = text.strip_suffix('\n') {
        (body.split('\n').collect(), true)
    } else {
        (text.split('\n').collect(), false)
    }
}

/// Rendered output including per-line original index provenance for lossless mixed-EOL restoration.
#[derive(Debug, Clone)]
pub struct DetailedApplyResult {
    pub apply: ApplyResult,
    pub rendered_lines: Vec<String>,
    pub line_origins: Vec<Option<usize>>,
    pub trailing_newline: bool,
}

/// Apply parsed edits (with blocks already resolved) verbatim to LF-normalized `text`.
///
/// Clipboard updates are staged transactionally and published to `clipboard` ONLY if
/// validation, boundary checks, and rendering succeed.
pub fn apply_edits(
    text: &str,
    edits: &[Edit],
    clipboard: Option<&mut Clipboard>,
) -> Result<ApplyResult, EditError> {
    apply_edits_detailed(text, edits, clipboard).map(|d| d.apply)
}

/// Same as [`apply_edits`], additionally returning per-line original indices and explicit
/// trailing-newline state so callers can restore mixed per-line endings losslessly.
pub fn apply_edits_detailed(
    text: &str,
    edits: &[Edit],
    clipboard: Option<&mut Clipboard>,
) -> Result<DetailedApplyResult, EditError> {
    let (content_lines, had_trailing_nl) = split_content_and_trailing_nl(text);

    if edits.is_empty() {
        let rendered_lines: Vec<String> = content_lines.iter().map(|s| (*s).to_owned()).collect();
        let line_origins: Vec<Option<usize>> = (0..content_lines.len()).map(Some).collect();
        return Ok(DetailedApplyResult {
            apply: ApplyResult {
                text: text.to_owned(),
                ..ApplyResult::default()
            },
            rendered_lines,
            line_origins,
            trailing_newline: had_trailing_nl,
        });
    }

    // Stage clipboard mutations on a fork so errors NEVER mutate the caller's clipboard.
    let mut staged_clipboard = clipboard
        .as_deref()
        .map(Clipboard::fork)
        .unwrap_or_default();

    let mut target = resolve_clipboard_edits(edits, &content_lines, &mut staged_clipboard)?;

    let max_line = content_lines.len();
    // Allow legacy phantom-line end-of-range delete if file had a trailing newline (line `max_line + 1`)
    // ONLY on deletes (never on replacement start), matching upstream phantom-line leniency.
    if had_trailing_nl {
        let phantom = (max_line + 1) as u32;
        if target.iter().any(|edit| {
            matches!(
                edit,
                Edit::Insert {
                    cursor: Cursor::BeforeAnchor(anchor),
                    replacement: true,
                    ..
                } if anchor.line == phantom
            )
        }) {
            return Err(EditError::rejected(
                Rejection::OutOfRange,
                format!("Line {phantom} does not exist (file has {max_line} lines)."),
            ));
        }
        target.retain(|edit| !matches!(edit, Edit::Delete { anchor, .. } if anchor.line == phantom));
    }

    for (index, edit) in target.iter_mut().enumerate() {
        match edit {
            Edit::Insert { index: idx, .. } | Edit::Delete { index: idx, .. } => {
                *idx = index as u32;
            }
            _ => {
                return Err(EditError::apply(
                    "Internal error: non-concrete edit reached apply pass.",
                ));
            }
        }
    }

    validate_bounds(&target, max_line)?;
    check_boundary_echoes(&target, &content_lines)?;

    let mut changed_spans = Vec::new();
    let (rendered_lines, line_origins, trailing_newline, first_changed_line) = render(
        &content_lines,
        had_trailing_nl,
        &target,
        &mut changed_spans,
    );

    let mut rendered_lf = rendered_lines.join("\n");
    if trailing_newline && !rendered_lines.is_empty() {
        rendered_lf.push('\n');
    }

    // Commit staged clipboard only after all checks & rendering succeeded.
    if let Some(caller_clip) = clipboard {
        *caller_clip = staged_clipboard;
    }

    Ok(DetailedApplyResult {
        apply: ApplyResult {
            text: rendered_lf,
            first_changed_line,
            changed_spans,
            warnings: Vec::new(),
            block_resolutions: Vec::new(),
        },
        rendered_lines,
        line_origins,
        trailing_newline,
    })
}

fn validate_bounds(edits: &[Edit], max_line: usize) -> Result<(), EditError> {
    for edit in edits {
        let anchor_line = match edit {
            Edit::Delete { anchor, .. } => Some(anchor.line),
            Edit::Insert {
                cursor: Cursor::BeforeAnchor(anchor) | Cursor::AfterAnchor(anchor),
                ..
            } => Some(anchor.line),
            _ => None,
        };
        if let Some(line) = anchor_line {
            if line == 0 || (line as usize) > max_line {
                return Err(EditError::rejected(
                    Rejection::OutOfRange,
                    format!("Line {line} does not exist (file has {max_line} lines)."),
                ));
            }
        }
    }
    Ok(())
}

/// Detect and reject ambiguous boundary echoes on multi-line `PUT N.=M:` replacements where
/// the author accidentally included adjacent untouched context line(s) `N-1` at the top or
/// `M+1` at the bottom of the replacement body.
fn check_boundary_echoes(edits: &[Edit], lines: &[&str]) -> Result<(), EditError> {
    let max_line = lines.len();
    let mut i = 0usize;
    while i < edits.len() {
        let Edit::Insert {
            cursor: Cursor::BeforeAnchor(start_anchor),
            replacement: true,
            ..
        } = edits[i]
        else {
            i += 1;
            continue;
        };

        let mut payload = Vec::new();
        while i < edits.len() {
            if let Edit::Insert {
                cursor: Cursor::BeforeAnchor(a),
                text,
                replacement: true,
                ..
            } = &edits[i]
            {
                if a.line == start_anchor.line {
                    payload.push(text.as_str());
                    i += 1;
                    continue;
                }
            }
            break;
        }

        let mut del_start = start_anchor.line;
        let mut del_end = start_anchor.line;
        let mut del_count = 0usize;
        while i < edits.len() {
            if let Edit::Delete { anchor, .. } = edits[i] {
                if del_count == 0 {
                    del_start = anchor.line;
                    del_end = anchor.line;
                    del_count = 1;
                    i += 1;
                    continue;
                } else if anchor.line == del_end + 1 {
                    del_end = anchor.line;
                    del_count += 1;
                    i += 1;
                    continue;
                }
            }
            break;
        }

        if del_count <= 1 || payload.len() <= 1 {
            continue;
        }

        // Single-line adjacent boundary echoes.
        let one_line_leading = del_start > 1
            && !is_line_deleted(edits, del_start - 1)
            && is_significant_echo_line(lines[(del_start - 2) as usize])
            && payload[0] == lines[(del_start - 2) as usize]
            && lines[(del_start - 1) as usize] != lines[(del_start - 2) as usize];

        let one_line_trailing = (del_end as usize) < max_line
            && !is_line_deleted(edits, del_end + 1)
            && is_significant_echo_line(lines[del_end as usize])
            && *payload.last().expect("non-empty") == lines[del_end as usize]
            && lines[(del_end - 1) as usize] != lines[del_end as usize];

        // Independent two-line ordered adjacent boundary echoes (evaluated independently of
        // one-line matches so `payload[0..2] == lines[del_start-3..del_start-1]` fires properly!).
        let two_line_leading = del_start > 2
            && payload.len() >= 2
            && !is_line_deleted(edits, del_start - 2)
            && !is_line_deleted(edits, del_start - 1)
            && (is_significant_echo_line(lines[(del_start - 3) as usize])
                || is_significant_echo_line(lines[(del_start - 2) as usize]))
            && payload[0] == lines[(del_start - 3) as usize]
            && payload[1] == lines[(del_start - 2) as usize];

        let two_line_trailing = ((del_end + 2) as usize) <= max_line
            && payload.len() >= 2
            && !is_line_deleted(edits, del_end + 1)
            && !is_line_deleted(edits, del_end + 2)
            && (is_significant_echo_line(lines[del_end as usize])
                || is_significant_echo_line(lines[(del_end + 1) as usize]))
            && payload[payload.len() - 2] == lines[del_end as usize]
            && payload[payload.len() - 1] == lines[(del_end + 1) as usize];

        if (one_line_leading || two_line_leading) && (one_line_trailing || two_line_trailing) {
            return Err(EditError::rejected(
                Rejection::AmbiguousBoundary,
                format!(
                    "Ambiguous boundary echo in `PUT {del_start}.={del_end}:`: payload duplicates untouched neighbor lines around `{del_start}.={del_end}`. Remove those boundary context lines from the body (or widen the range)."
                ),
            ));
        }

        if two_line_leading || (one_line_leading && payload.len() <= del_count) {
            let ctx_line = if two_line_leading {
                del_start - 2
            } else {
                del_start - 1
            };
            return Err(EditError::rejected(
                Rejection::AmbiguousBoundary,
                format!(
                    "Ambiguous leading boundary echo in `PUT {del_start}.={del_end}:`: payload starts with untouched context starting at line {ctx_line} (`{}`). Drop those context lines from the body or widen the range to start at line {ctx_line}.",
                    lines[(ctx_line - 1) as usize].trim(),
                ),
            ));
        }

        if two_line_trailing || (one_line_trailing && payload.len() <= del_count) {
            let ctx_end = if two_line_trailing {
                del_end + 2
            } else {
                del_end + 1
            };
            return Err(EditError::rejected(
                Rejection::AmbiguousBoundary,
                format!(
                    "Ambiguous trailing boundary echo in `PUT {del_start}.={del_end}:`: payload ends with untouched context through line {ctx_end} (`{}`). Drop those context lines from the body or widen the range to end at line {ctx_end}.",
                    lines[del_end as usize].trim(),
                ),
            ));
        }
    }
    Ok(())
}

fn is_line_deleted(edits: &[Edit], line: u32) -> bool {
    edits
        .iter()
        .any(|e| matches!(e, Edit::Delete { anchor, .. } if anchor.line == line))
}

fn is_significant_echo_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 4 {
        return false;
    }
    !trimmed
        .bytes()
        .all(|b| matches!(b, b'{' | b'}' | b'(' | b')' | b'[' | b']' | b';' | b','))
}

/// Ascending single-pass verbatim renderer preserving explicit terminal-newline state and
/// original 0-based line provenance for every untouched line.
fn render<'a>(
    original: &[&'a str],
    had_trailing_nl: bool,
    edits: &'a [Edit],
    spans: &mut Vec<(u32, u32)>,
) -> (Vec<String>, Vec<Option<usize>>, bool, Option<u32>) {
    let touched = |before: usize, after: usize| {
        if after > before {
            (before as u32 + 1, after as u32)
        } else {
            ((before as u32).max(1), (before as u32 + 1).max(1))
        }
    };

    let mut first = None;
    let mut bof: Vec<&'a str> = Vec::new();
    let mut eof: Vec<&'a str> = Vec::new();
    let mut anchored: Vec<(u32, Slot, &'a str)> = Vec::new();

    for edit in edits {
        match edit {
            Edit::Insert {
                cursor: Cursor::Bof,
                text,
                ..
            } => bof.push(text.as_str()),
            Edit::Insert {
                cursor: Cursor::Eof,
                text,
                ..
            } => eof.push(text.as_str()),
            Edit::Insert {
                cursor: Cursor::AfterAnchor(anchor),
                text,
                ..
            } => anchored.push((anchor.line, Slot::After, text.as_str())),
            Edit::Insert {
                cursor: Cursor::BeforeAnchor(anchor),
                text,
                replacement,
                ..
            } => {
                let slot = if *replacement {
                    Slot::Replacement
                } else {
                    Slot::Before
                };
                anchored.push((anchor.line, slot, text.as_str()));
            }
            Edit::Delete { anchor, .. } => anchored.push((anchor.line, Slot::Delete, "")),
            _ => {}
        }
    }

    anchored.sort_by_key(|&(line, ..)| line);

    let mut out_lines: Vec<String> =
        Vec::with_capacity(original.len() + anchored.len() + bof.len() + eof.len());
    let mut out_origins: Vec<Option<usize>> = Vec::with_capacity(out_lines.capacity());
    let mut copied = 0usize;

    for group in anchored.chunk_by(|left, right| left.0 == right.0) {
        let line = group[0].0;
        let index = (line - 1) as usize;
        let end = index.min(original.len());
        for orig_i in copied.min(end)..end {
            out_lines.push(original[orig_i].to_owned());
            out_origins.push(Some(orig_i));
        }

        let before = out_lines.len();
        for entry in group.iter().filter(|e| e.1 == Slot::Before) {
            out_lines.push(entry.2.to_owned());
            out_origins.push(None);
        }
        for entry in group.iter().filter(|e| e.1 == Slot::Replacement) {
            out_lines.push(entry.2.to_owned());
            out_origins.push(None);
        }
        if !group.iter().any(|e| e.1 == Slot::Delete) {
            if let Some(&orig_text) = original.get(index) {
                out_lines.push(orig_text.to_owned());
                out_origins.push(Some(index));
            }
        }
        for entry in group.iter().filter(|e| e.1 == Slot::After) {
            out_lines.push(entry.2.to_owned());
            out_origins.push(None);
        }
        spans.push(touched(before, out_lines.len()));
        copied = index + 1;
        first.get_or_insert(line);
    }

    for (offset, &orig_text) in original.get(copied..).unwrap_or(&[]).iter().enumerate() {
        out_lines.push(orig_text.to_owned());
        out_origins.push(Some(copied + offset));
    }

    let was_empty = original.is_empty();

    if !bof.is_empty() {
        let count = bof.len() as u32;
        let mut new_lines: Vec<String> = bof.iter().map(|s| (*s).to_owned()).collect();
        let mut new_origins: Vec<Option<usize>> = vec![None; bof.len()];
        new_lines.extend(out_lines);
        new_origins.extend(out_origins);
        out_lines = new_lines;
        out_origins = new_origins;

        for span in spans.iter_mut() {
            *span = (span.0 + count, span.1 + count);
        }
        spans.push((1, count));
        first = Some(1);
    }

    if !eof.is_empty() {
        let at = out_lines.len() + 1;
        let count = eof.len();
        for &row in &eof {
            out_lines.push(row.to_owned());
            out_origins.push(None);
        }
        spans.push((at as u32, (at + count - 1) as u32));
        first = Some(first.map_or(at as u32, |old| old.min(at as u32)));
    }

    // Preserve the original terminal newline state explicitly:
    // - An empty file populated via BOF/EOF gets a standard trailing newline.
    // - A non-empty file keeps `had_trailing_nl` verbatim (so editing a no-trailing-NL file
    //   never silently adds one, and an intentional blank final line is never confused with one!).
    // - If all lines were deleted, `out_lines` is empty so no trailing newline is emitted.
    let trailing_newline = if out_lines.is_empty() {
        false
    } else if was_empty {
        true
    } else {
        had_trailing_nl
    };

    (out_lines, out_origins, trailing_newline, first)
}
