//! Transactional clipboard register resolution for `CUT` and `PUT ... @register`.

use crate::{
    error::{EditError, Rejection},
    store::Clipboard,
    types::{Anchor, Cursor, Edit, PasteTarget},
};

/// Resolve all `Edit::Cut` and `Edit::Paste` operations against addressable `lines` and
/// `clipboard`, returning strictly concrete `Edit::Insert` and `Edit::Delete` operations.
pub fn resolve_clipboard_edits(
    edits: &[Edit],
    lines: &[&str],
    clipboard: &mut Clipboard,
) -> Result<Vec<Edit>, EditError> {
    let addressable_count = lines.len();
    let mut out = Vec::with_capacity(edits.len());

    for edit in edits {
        match edit {
            Edit::Cut {
                start,
                end,
                register,
            } => {
                if start.line == 0
                    || end.line < start.line
                    || (end.line as usize) > addressable_count
                {
                    return Err(EditError::rejected(
                        Rejection::OutOfRange,
                        format!(
                            "CUT {}.={} is out of range (file has {addressable_count} lines).",
                            start.line, end.line
                        ),
                    ));
                }

                let Some(slice) = lines.get((start.line - 1) as usize..=(end.line - 1) as usize)
                else {
                    return Err(EditError::rejected(
                        Rejection::OutOfRange,
                        format!(
                            "CUT {}.={} is out of range (file has {addressable_count} lines).",
                            start.line, end.line
                        ),
                    ));
                };
                let captured: Vec<String> = slice.iter().map(|line| (*line).to_owned()).collect();

                if let Some(name) = register {
                    clipboard.named.insert(name.clone(), captured);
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

                for line_no in start.line..=end.line {
                    out.push(Edit::Delete {
                        anchor: Anchor::new(line_no),
                        index: 0,
                    });
                }
            }
            Edit::Paste { at, register } => {
                let pasted = if let Some(name) = register {
                    clipboard.named.get(name).cloned().ok_or_else(|| {
                        let available = if clipboard.named.is_empty() {
                            "none".to_owned()
                        } else {
                            let mut keys: Vec<&str> =
                                clipboard.named.keys().map(String::as_str).collect();
                            keys.sort_unstable();
                            keys.iter()
                                .map(|key| format!("@{key}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        EditError::rejected(
                            Rejection::Clipboard,
                            format!(
                                "Unknown clipboard register `@{name}`. Available named registers: {available}."
                            ),
                        )
                    })?
                } else {
                    let Some(anon) = clipboard.lines.clone() else {
                        return Err(EditError::rejected(
                            Rejection::Clipboard,
                            "Anonymous register paste has no prior `CUT` in this patch batch. Issue `CUT N.=M` first or paste a named `@register`.",
                        ));
                    };
                    clipboard.pending_anon_cuts.clear();
                    anon
                };

                match at {
                    PasteTarget::Gap { cursor } => {
                        for row in pasted {
                            out.push(Edit::Insert {
                                cursor: *cursor,
                                text: row,
                                replacement: false,
                                index: 0,
                            });
                        }
                    }
                    PasteTarget::Span { start, end } => {
                        for row in pasted {
                            out.push(Edit::Insert {
                                cursor: Cursor::BeforeAnchor(*start),
                                text: row,
                                replacement: true,
                                index: 0,
                            });
                        }
                        for line_no in start.line..=end.line {
                            out.push(Edit::Delete {
                                anchor: Anchor::new(line_no),
                                index: 0,
                            });
                        }
                    }
                }
            }
            Edit::Block { .. } | Edit::CutBlock { .. } => {
                return Err(EditError::apply(
                    "Internal error: unresolved block edit reached clipboard pass.",
                ));
            }
            other => out.push(other.clone()),
        }
    }

    Ok(out)
}
