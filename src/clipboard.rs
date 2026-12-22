//! Lowers `CUT`, register pastes and range replacements to edits of single lines.

use crate::{
    budget::ByteBudget,
    error::{EditError, Rejection},
    store::Clipboard,
    types::{Anchor, Cursor, Edit, PasteTarget},
};

/// Resolve every span and register in `edits` against the `lines` of the file, so that only
/// [`Edit::Insert`] and [`Edit::Delete`] remain.
///
/// `trailing_newline` says whether the last line ends with a newline. Pasted lines are taken from
/// `budget` before they are copied.
pub(crate) fn resolve_clipboard_edits(
    edits: Vec<Edit>,
    lines: &[&str],
    trailing_newline: bool,
    clipboard: &mut Clipboard,
    budget: &mut ByteBudget,
) -> Result<Vec<Edit>, EditError> {
    let mut out = Vec::with_capacity(edits.len());

    for edit in edits {
        match edit {
            Edit::Cut {
                start,
                end,
                register,
            } => {
                let captured = cut_lines(lines, start.line, end.line)?;
                if let Some(name) = register {
                    clipboard.named.insert(name, captured);
                } else {
                    if !clipboard.pending_anon_cuts.is_empty() {
                        return Err(EditError::rejected(
                            Rejection::Clipboard,
                            format!(
                                "Ambiguous anonymous CUT: previous anonymous CUT ({}) was never pasted. Paste it before cutting again, or assign named registers (`CUT {}.={} @name`).",
                                clipboard.pending_anon_cuts.join(", "),
                                start.line,
                                end.line
                            ),
                        ));
                    }
                    clipboard.lines = Some(captured);
                    clipboard
                        .pending_anon_cuts
                        .push(format!("CUT {}.={}", start.line, end.line));
                }
                push_deletes(&mut out, start.line, end.line);
            }
            Edit::Replace {
                start,
                end,
                lines: rows,
            } => {
                let last = last_existing_line(start.line, end.line, lines.len(), trailing_newline)?;
                push_inserts(&mut out, Cursor::BeforeAnchor(start), rows, true);
                push_deletes(&mut out, start.line, last);
            }
            Edit::Paste { at, register } => {
                let rows = register_lines(clipboard, register.as_deref())?;
                budget.spend(byte_len(rows))?;
                let rows = rows.to_vec();
                if register.is_none() {
                    clipboard.pending_anon_cuts.clear();
                }
                match at {
                    PasteTarget::Gap { cursor } => push_inserts(&mut out, cursor, rows, false),
                    PasteTarget::Span { start, end } => {
                        let last = last_existing_line(
                            start.line,
                            end.line,
                            lines.len(),
                            trailing_newline,
                        )?;
                        push_inserts(&mut out, Cursor::BeforeAnchor(start), rows, true);
                        push_deletes(&mut out, start.line, last);
                    }
                }
            }
            Edit::Block { .. } | Edit::CutBlock { .. } => {
                return Err(EditError::apply(
                    "Internal error: unresolved block edit reached clipboard pass.",
                ));
            }
            line_edit @ (Edit::Insert { .. } | Edit::Delete { .. }) => out.push(line_edit),
        }
    }

    Ok(out)
}

/// Bytes that `rows` take in a file with LF line endings.
pub(crate) fn byte_len(rows: &[String]) -> usize {
    rows.iter().fold(0, |sum, row| {
        sum.saturating_add(row.len()).saturating_add(1)
    })
}

fn cut_lines(lines: &[&str], start: u32, end: u32) -> Result<Vec<String>, EditError> {
    start
        .checked_sub(1)
        .and_then(|first| lines.get(first as usize..end as usize))
        .map(|cut| cut.iter().map(|line| (*line).to_owned()).collect())
        .ok_or_else(|| {
            EditError::rejected(
                Rejection::OutOfRange,
                format!(
                    "CUT {start}.={end} is out of range (file has {} lines).",
                    lines.len()
                ),
            )
        })
}

/// The last line of the replaced range `start..=end` in a file of `total` lines.
///
/// A range may end one line behind a final newline, where some editors show an empty line.
fn last_existing_line(
    start: u32,
    end: u32,
    total: usize,
    trailing_newline: bool,
) -> Result<u32, EditError> {
    let exists = |line: u32| line >= 1 && line as usize <= total;
    if !exists(start) {
        return Err(line_out_of_range(start, total));
    }
    if exists(end) {
        return Ok(end);
    }
    match end.checked_sub(1) {
        Some(last) if trailing_newline && last as usize == total => Ok(last),
        _ => Err(line_out_of_range(end, total)),
    }
}

pub(crate) fn line_out_of_range(line: u32, total: usize) -> EditError {
    EditError::rejected(
        Rejection::OutOfRange,
        format!("Line {line} does not exist (file has {total} lines)."),
    )
}

fn register_lines<'a>(
    clipboard: &'a Clipboard,
    register: Option<&str>,
) -> Result<&'a [String], EditError> {
    let Some(name) = register else {
        return clipboard.lines.as_deref().ok_or_else(|| {
            EditError::rejected(
                Rejection::Clipboard,
                "Anonymous register paste has no prior `CUT` in this patch batch. Issue `CUT N.=M` first or paste a named `@register`.",
            )
        });
    };
    clipboard.named.get(name).map(Vec::as_slice).ok_or_else(|| {
        let mut names: Vec<String> = clipboard
            .named
            .keys()
            .map(|key| format!("@{key}"))
            .collect();
        names.sort_unstable();
        let available = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        EditError::rejected(
            Rejection::Clipboard,
            format!(
                "Unknown clipboard register `@{name}`. Available named registers: {available}."
            ),
        )
    })
}

fn push_inserts(out: &mut Vec<Edit>, cursor: Cursor, rows: Vec<String>, replacement: bool) {
    out.extend(rows.into_iter().map(|text| Edit::Insert {
        cursor,
        text,
        replacement,
    }));
}

fn push_deletes(out: &mut Vec<Edit>, start: u32, end: u32) {
    out.extend((start..=end).map(|line| Edit::Delete {
        anchor: Anchor::new(line),
    }));
}
