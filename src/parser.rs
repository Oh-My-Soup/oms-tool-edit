//! Section body parser: lowers classified tokens into typed `Edit` + `FileOp` operations,
//! keeping `+` payload lines strictly verbatim and enforcing `CUT`-before-`REM` ordering
//! and non-overlapping spans.

use std::collections::BTreeSet;

use crate::{
    error::{EditError, Rejection},
    tokenizer::{BlockTarget, ParsedRange, Token},
    types::{Anchor, BlockMode, Cursor, Edit, FileOp, PasteTarget},
};

/// Parsed operations for a single file section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSectionOps {
    pub edits: Vec<Edit>,
    pub file_ops: Vec<FileOp>,
}

enum PutTarget {
    Replace {
        range: ParsedRange,
        register: Option<String>,
    },
    Block {
        anchor: Anchor,
        register: Option<String>,
    },
    InsertBefore {
        anchor: Anchor,
        register: Option<String>,
    },
    InsertAfter {
        anchor: Anchor,
        register: Option<String>,
    },
    InsertAfterBlock {
        anchor: Anchor,
        register: Option<String>,
    },
    Bof {
        register: Option<String>,
    },
    Eof {
        register: Option<String>,
    },
}

/// Parse all body tokens belonging to one file section.
pub fn parse_section_tokens(tokens: &[Token]) -> Result<ParsedSectionOps, EditError> {
    let mut edits = Vec::new();
    let mut file_ops = Vec::new();
    let mut saw_rem = false;

    let mut idx = 0usize;
    while let Some(token) = tokens.get(idx) {
        match token {
            Token::Blank { .. } => {
                idx += 1;
            }
            Token::OpBlock {
                line_num,
                target,
                had_colon,
            } => {
                let op_line = *line_num;
                let target = target.clone();
                let had_colon = *had_colon;
                idx += 1;

                if saw_rem {
                    return Err(EditError::parse(format!(
                        "Line {op_line}: no operations may follow `REM` in the same section (place `CUT` before `REM`)."
                    )));
                }

                // Collect any immediately following `+` payload lines verbatim.
                let mut payload = Vec::new();
                while let Some(Token::PayloadLiteral { text, .. }) = tokens.get(idx) {
                    payload.push(text.clone());
                    idx += 1;
                }

                let put_target = match target {
                    BlockTarget::Rem => {
                        if !payload.is_empty() {
                            return Err(EditError::parse(format!(
                                "Line {op_line}: `REM` takes no `+` body lines."
                            )));
                        }
                        saw_rem = true;
                        file_ops.push(FileOp::Remove);
                        continue;
                    }
                    BlockTarget::Move { dest } => {
                        if !payload.is_empty() {
                            return Err(EditError::parse(format!(
                                "Line {op_line}: `MV {dest}` takes no `+` body lines."
                            )));
                        }
                        file_ops.push(FileOp::Move { dest });
                        continue;
                    }
                    BlockTarget::Cut { range, register } => {
                        if !payload.is_empty() {
                            return Err(EditError::parse(format!(
                                "Line {op_line}: `CUT` takes no `+` body lines."
                            )));
                        }
                        edits.push(Edit::Cut {
                            start: range.start,
                            end: range.end,
                            register,
                        });
                        continue;
                    }
                    BlockTarget::CutBlock { anchor, register } => {
                        if !payload.is_empty() {
                            return Err(EditError::parse(format!(
                                "Line {op_line}: `CUT {}*` takes no `+` body lines.",
                                anchor.line
                            )));
                        }
                        edits.push(Edit::CutBlock { anchor, register });
                        continue;
                    }
                    BlockTarget::Replace { range, register } => {
                        PutTarget::Replace { range, register }
                    }
                    BlockTarget::Block { anchor, register } => {
                        PutTarget::Block { anchor, register }
                    }
                    BlockTarget::InsertBefore { anchor, register } => {
                        PutTarget::InsertBefore { anchor, register }
                    }
                    BlockTarget::InsertAfter { anchor, register } => {
                        PutTarget::InsertAfter { anchor, register }
                    }
                    BlockTarget::InsertAfterBlock { anchor, register } => {
                        PutTarget::InsertAfterBlock { anchor, register }
                    }
                    BlockTarget::Bof { register } => PutTarget::Bof { register },
                    BlockTarget::Eof { register } => PutTarget::Eof { register },
                };

                let is_paste = !had_colon;
                if is_paste {
                    if !payload.is_empty() {
                        return Err(EditError::parse(format!(
                            "Line {op_line}: `PUT` with `+` body lines must end its header with `:` (e.g. `PUT 1.=2:`)."
                        )));
                    }
                    emit_paste(&put_target, op_line, &mut edits)?;
                } else {
                    if payload.is_empty() {
                        return Err(EditError::parse(format!(
                            "Line {op_line}: empty `PUT` body. To delete lines, use `CUT N.=M` or `CUT N*`; for a blank line use lone `+`."
                        )));
                    }
                    emit_body_put(&put_target, payload, &mut edits);
                }
            }
            Token::PayloadLiteral { line_num, .. } => {
                return Err(EditError::parse(format!(
                    "Line {line_num}: unexpected `+` payload row outside a `PUT ...:` block."
                )));
            }
            Token::Raw { line_num, text } => {
                let trimmed = text.trim_start();
                if trimmed.starts_with('-') {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: bare `-` diff removal lines are not part of hashline syntax. Use `CUT N.=M` to delete lines, or `+- text` inside `PUT` for a literal leading `-`."
                    )));
                }
                if trimmed.starts_with("@@") {
                    return Err(EditError::parse(format!(
                        "Line {line_num}: unified diff `@@` headers are not valid hashline syntax. Use `PUT N.=M:`, `PUT <N:`, `PUT >N:`, or `CUT N.=M`."
                    )));
                }
                return Err(EditError::parse(format!(
                    "Line {line_num}: unexpected line `{text}`. Expected a hashline op (`PUT`, `CUT`, `REM`, `MV`) or `+` payload line inside a `PUT ...:` block."
                )));
            }
            Token::Header { line_num, .. }
            | Token::EnvelopeBegin { line_num }
            | Token::EnvelopeEnd { line_num }
            | Token::Abort { line_num } => {
                return Err(EditError::parse(format!(
                    "Line {line_num}: unexpected structural marker inside section body."
                )));
            }
        }
    }

    validate_section_invariants(&edits, &file_ops)?;

    Ok(ParsedSectionOps { edits, file_ops })
}

fn emit_paste(target: &PutTarget, line_num: u32, edits: &mut Vec<Edit>) -> Result<(), EditError> {
    match target {
        PutTarget::Replace { range, register } => {
            let Some(reg) = register.clone() else {
                return Err(EditError::parse(format!(
                    "Line {line_num}: `PUT {}.={}` over a range requires a named register `@name` (or trailing `:` with `+` body lines).",
                    range.start.line, range.end.line
                )));
            };
            edits.push(Edit::Paste {
                at: PasteTarget::Span {
                    start: range.start,
                    end: range.end,
                },
                register: Some(reg),
            });
            Ok(())
        }
        PutTarget::Block { anchor, register } => {
            let Some(reg) = register.clone() else {
                return Err(EditError::parse(format!(
                    "Line {line_num}: `PUT {}*` over a block requires a named register `@name` (or trailing `:` with `+` body lines).",
                    anchor.line
                )));
            };
            edits.push(Edit::Block {
                anchor: *anchor,
                mode: BlockMode::Replace,
                lines: Vec::new(),
                register: Some(reg),
            });
            Ok(())
        }
        PutTarget::InsertAfterBlock { anchor, register } => {
            edits.push(Edit::Block {
                anchor: *anchor,
                mode: BlockMode::InsertAfter,
                lines: Vec::new(),
                register: register.clone(),
            });
            Ok(())
        }
        PutTarget::Bof { register } => {
            edits.push(Edit::Paste {
                at: PasteTarget::Gap {
                    cursor: Cursor::Bof,
                },
                register: register.clone(),
            });
            Ok(())
        }
        PutTarget::Eof { register } => {
            edits.push(Edit::Paste {
                at: PasteTarget::Gap {
                    cursor: Cursor::Eof,
                },
                register: register.clone(),
            });
            Ok(())
        }
        PutTarget::InsertBefore { anchor, register } => {
            edits.push(Edit::Paste {
                at: PasteTarget::Gap {
                    cursor: Cursor::BeforeAnchor(*anchor),
                },
                register: register.clone(),
            });
            Ok(())
        }
        PutTarget::InsertAfter { anchor, register } => {
            edits.push(Edit::Paste {
                at: PasteTarget::Gap {
                    cursor: Cursor::AfterAnchor(*anchor),
                },
                register: register.clone(),
            });
            Ok(())
        }
    }
}

fn emit_body_put(target: &PutTarget, payload: Vec<String>, edits: &mut Vec<Edit>) {
    match target {
        PutTarget::Replace { range, .. } => {
            for line in payload {
                edits.push(Edit::Insert {
                    cursor: Cursor::BeforeAnchor(range.start),
                    text: line,
                    replacement: true,
                    index: 0,
                });
            }
            for line_no in range.start.line..=range.end.line {
                edits.push(Edit::Delete {
                    anchor: Anchor::new(line_no),
                    index: 0,
                });
            }
        }
        PutTarget::Block { anchor, .. } => {
            edits.push(Edit::Block {
                anchor: *anchor,
                mode: BlockMode::Replace,
                lines: payload,
                register: None,
            });
        }
        PutTarget::InsertAfterBlock { anchor, .. } => {
            edits.push(Edit::Block {
                anchor: *anchor,
                mode: BlockMode::InsertAfter,
                lines: payload,
                register: None,
            });
        }
        PutTarget::Bof { .. } => {
            for line in payload {
                edits.push(Edit::Insert {
                    cursor: Cursor::Bof,
                    text: line,
                    replacement: false,
                    index: 0,
                });
            }
        }
        PutTarget::Eof { .. } => {
            for line in payload {
                edits.push(Edit::Insert {
                    cursor: Cursor::Eof,
                    text: line,
                    replacement: false,
                    index: 0,
                });
            }
        }
        PutTarget::InsertBefore { anchor, .. } => {
            for line in payload {
                edits.push(Edit::Insert {
                    cursor: Cursor::BeforeAnchor(*anchor),
                    text: line,
                    replacement: false,
                    index: 0,
                });
            }
        }
        PutTarget::InsertAfter { anchor, .. } => {
            for line in payload {
                edits.push(Edit::Insert {
                    cursor: Cursor::AfterAnchor(*anchor),
                    text: line,
                    replacement: false,
                    index: 0,
                });
            }
        }
    }
}

pub(crate) fn validate_section_invariants(
    edits: &[Edit],
    file_ops: &[FileOp],
) -> Result<(), EditError> {
    let rem_count = file_ops
        .iter()
        .filter(|op| matches!(op, FileOp::Remove))
        .count();
    let mv_count = file_ops
        .iter()
        .filter(|op| matches!(op, FileOp::Move { .. }))
        .count();

    if rem_count > 1 {
        return Err(EditError::parse(
            "Multiple `REM` directives in the same file section.",
        ));
    }
    if mv_count > 1 {
        return Err(EditError::parse(
            "Multiple `MV` directives in the same file section.",
        ));
    }
    if rem_count > 0 && mv_count > 0 {
        return Err(EditError::parse(
            "Cannot combine `REM` and `MV` in the same file section.",
        ));
    }
    if rem_count > 0 {
        let has_non_cut = edits
            .iter()
            .any(|edit| !matches!(edit, Edit::Cut { .. } | Edit::CutBlock { .. }));
        if has_non_cut {
            return Err(EditError::parse(
                "Cannot combine `REM` with `PUT` edits in the same file section (only `CUT` before `REM` is permitted).",
            ));
        }
    }

    let mut consumed_lines = BTreeSet::new();
    for edit in edits {
        match edit {
            Edit::Delete { anchor, .. } => {
                if !consumed_lines.insert(anchor.line) {
                    return Err(EditError::rejected(
                        Rejection::Overlap,
                        format!(
                            "Overlapping edits target line {} more than once in the same section.",
                            anchor.line
                        ),
                    ));
                }
            }
            Edit::Cut { start, end, .. }
            | Edit::Paste {
                at: PasteTarget::Span { start, end },
                ..
            } => {
                for line in start.line..=end.line {
                    if !consumed_lines.insert(line) {
                        return Err(EditError::rejected(
                            Rejection::Overlap,
                            format!(
                                "Overlapping edits target line {line} more than once in the same section."
                            ),
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}
