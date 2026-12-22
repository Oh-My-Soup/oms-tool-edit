//! Section body parser: lowers classified tokens into typed `Edit` + `FileOp` operations,
//! keeping `+` payload lines strictly verbatim and enforcing `CUT`-before-`REM` ordering.

use crate::{
    error::EditError,
    tokenizer::{BlockTarget, ParsedRange, Token},
    types::{Anchor, BlockMode, Cursor, Edit, FileOp, PasteTarget},
};

/// Parsed operations for a single file section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSectionOps {
    pub(crate) edits: Vec<Edit>,
    pub(crate) file_ops: Vec<FileOp>,
}

/// Where a `PUT` places its lines.
#[derive(Clone, Copy)]
enum PutPlace {
    Range(ParsedRange),
    Block(Anchor, BlockMode),
    Gap(Cursor),
}

/// Parse all body tokens belonging to one file section.
pub(crate) fn parse_section_tokens(tokens: &[Token]) -> Result<ParsedSectionOps, EditError> {
    let mut edits = Vec::new();
    let mut file_ops = Vec::new();
    let mut saw_rem = false;

    let mut tokens = tokens.iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            Token::Blank { .. } => {}
            Token::OpBlock {
                line_num: op_line,
                target,
                had_colon,
            } => {
                if saw_rem {
                    return Err(EditError::parse(format!(
                        "Line {op_line}: no operations may follow `REM` in the same section (place `CUT` before `REM`)."
                    )));
                }

                // Collect any immediately following `+` payload lines verbatim.
                let mut payload = Vec::new();
                while let Some(Token::PayloadLiteral { text, .. }) =
                    tokens.next_if(|next| matches!(next, Token::PayloadLiteral { .. }))
                {
                    payload.push(text.clone());
                }
                let refuse_body = |operation: String| {
                    if payload.is_empty() {
                        Ok(())
                    } else {
                        Err(EditError::parse(format!(
                            "Line {op_line}: {operation} takes no `+` body lines."
                        )))
                    }
                };

                let (place, register) = match target.clone() {
                    BlockTarget::Rem => {
                        refuse_body("`REM`".to_owned())?;
                        saw_rem = true;
                        file_ops.push(FileOp::Remove);
                        continue;
                    }
                    BlockTarget::Move { dest } => {
                        refuse_body(format!("`MV {dest}`"))?;
                        file_ops.push(FileOp::Move { dest });
                        continue;
                    }
                    BlockTarget::Cut { range, register } => {
                        refuse_body("`CUT`".to_owned())?;
                        edits.push(Edit::Cut {
                            start: range.start,
                            end: range.end,
                            register,
                        });
                        continue;
                    }
                    BlockTarget::CutBlock { anchor, register } => {
                        refuse_body(format!("`CUT {}*`", anchor.line))?;
                        edits.push(Edit::CutBlock { anchor, register });
                        continue;
                    }
                    BlockTarget::Replace { range, register } => (PutPlace::Range(range), register),
                    BlockTarget::Block { anchor, register } => {
                        (PutPlace::Block(anchor, BlockMode::Replace), register)
                    }
                    BlockTarget::InsertAfterBlock { anchor, register } => {
                        (PutPlace::Block(anchor, BlockMode::InsertAfter), register)
                    }
                    BlockTarget::InsertBefore { anchor, register } => {
                        (PutPlace::Gap(Cursor::BeforeAnchor(anchor)), register)
                    }
                    BlockTarget::InsertAfter { anchor, register } => {
                        (PutPlace::Gap(Cursor::AfterAnchor(anchor)), register)
                    }
                    BlockTarget::Bof { register } => (PutPlace::Gap(Cursor::Bof), register),
                    BlockTarget::Eof { register } => (PutPlace::Gap(Cursor::Eof), register),
                };

                if *had_colon {
                    if payload.is_empty() {
                        return Err(EditError::parse(format!(
                            "Line {op_line}: empty `PUT` body. To delete lines, use `CUT N.=M` or `CUT N*`; for a blank line use lone `+`."
                        )));
                    }
                    push_body_put(place, payload, &mut edits);
                } else {
                    if !payload.is_empty() {
                        return Err(EditError::parse(format!(
                            "Line {op_line}: `PUT` with `+` body lines must end its header with `:` (e.g. `PUT 1.=2:`)."
                        )));
                    }
                    edits.push(paste_edit(place, register, *op_line)?);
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

    validate_file_ops(&file_ops, edits.iter().any(is_not_cut))?;

    Ok(ParsedSectionOps { edits, file_ops })
}

/// A `PUT` that pastes a register. Only a gap can take the anonymous one.
fn paste_edit(place: PutPlace, register: Option<String>, line_num: u32) -> Result<Edit, EditError> {
    let needs_name = |place: &str, over: &str| {
        EditError::parse(format!(
            "Line {line_num}: `PUT {place}` over a {over} requires a named register `@name` (or trailing `:` with `+` body lines)."
        ))
    };
    match place {
        PutPlace::Range(ParsedRange { start, end }) => {
            if register.is_none() {
                return Err(needs_name(
                    &format!("{}.={}", start.line, end.line),
                    "range",
                ));
            }
            Ok(Edit::Paste {
                at: PasteTarget::Span { start, end },
                register,
            })
        }
        PutPlace::Block(anchor, mode) => {
            if mode == BlockMode::Replace && register.is_none() {
                return Err(needs_name(&format!("{}*", anchor.line), "block"));
            }
            Ok(Edit::Block {
                anchor,
                mode,
                lines: Vec::new(),
                register,
            })
        }
        PutPlace::Gap(cursor) => Ok(Edit::Paste {
            at: PasteTarget::Gap { cursor },
            register,
        }),
    }
}

fn push_body_put(place: PutPlace, payload: Vec<String>, edits: &mut Vec<Edit>) {
    match place {
        PutPlace::Range(ParsedRange { start, end }) => edits.push(Edit::Replace {
            start,
            end,
            lines: payload,
        }),
        PutPlace::Block(anchor, mode) => edits.push(Edit::Block {
            anchor,
            mode,
            lines: payload,
            register: None,
        }),
        PutPlace::Gap(cursor) => edits.extend(payload.into_iter().map(|text| Edit::Insert {
            cursor,
            text,
            replacement: false,
        })),
    }
}

/// Whether `edit` does more than take lines out, which is all that may come before a `REM`.
pub(crate) fn is_not_cut(edit: &Edit) -> bool {
    !matches!(edit, Edit::Cut { .. } | Edit::CutBlock { .. })
}

/// Refuse file operations that contradict each other or the edits of the same file.
pub(crate) fn validate_file_ops(file_ops: &[FileOp], has_put_edits: bool) -> Result<(), EditError> {
    let removals = file_ops
        .iter()
        .filter(|op| matches!(op, FileOp::Remove))
        .count();
    let moves = file_ops.len().saturating_sub(removals);

    if removals > 1 {
        return Err(EditError::parse(
            "Multiple `REM` directives in the same file section.",
        ));
    }
    if moves > 1 {
        return Err(EditError::parse(
            "Multiple `MV` directives in the same file section.",
        ));
    }
    if removals > 0 && moves > 0 {
        return Err(EditError::parse(
            "Cannot combine `REM` and `MV` in the same file section.",
        ));
    }
    if removals > 0 && has_put_edits {
        return Err(EditError::parse(
            "Cannot combine `REM` with `PUT` edits in the same file section (only `CUT` before `REM` is permitted).",
        ));
    }
    Ok(())
}
