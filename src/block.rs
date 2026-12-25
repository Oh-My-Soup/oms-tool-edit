//! Structural block resolver for `PUT N*:`, `PUT >N*:`, and `CUT N*`.
//!
//! It reads the text and does not parse the language, so it refuses an anchor whenever the end of
//! its block is not clear. A refusal costs another request, and a wrong end destroys code.
//!
//! Supports:
//! - Brace-delimited languages (`braces`), with their comments and strings (`code`) and the
//!   attributes, decorators and doc comments in front of a declaration (`annotations`).
//! - Indentation-delimited languages (`indentation`): Python and YAML.
//! - Markdown sections and fenced code blocks (`markdown`).

mod annotations;
mod braces;
mod code;
mod indentation;
mod language;
mod markdown;
mod structural;

pub(crate) use self::structural::enclosing_header_for_line;
pub use self::structural::{
    EnclosingBlock, StructuralBlockKind, classify_block_kind, resolve_enclosing_block_at,
};
use self::{
    braces::resolve_brace_block,
    indentation::{resolve_python_block, resolve_yaml_block},
    language::Language,
    markdown::resolve_markdown_block,
    structural::classify_lines_kind,
};
use crate::{
    error::{EditError, Rejection},
    text::split_lines,
    types::{Anchor, BlockMode, BlockResolution, BlockSpan, Cursor, Edit, PasteTarget},
};

/// Lines before a closing delimiter in which the block around it is looked for.
const MAX_HINT_LINES: usize = 400;

/// The width of the white space at the start of a line.
fn leading_indent(line: &str) -> usize {
    line.bytes()
        .map_while(|byte| match byte {
            b' ' => Some(1),
            b'\t' => Some(4),
            _ => None,
        })
        .sum()
}

fn resolve_from(lines: &[&str], index: usize, language: Language) -> Result<BlockSpan, String> {
    match language {
        Language::Markdown => resolve_markdown_block(lines, index),
        Language::Python => resolve_python_block(lines, index),
        Language::Yaml => resolve_yaml_block(lines, index),
        _ => resolve_brace_block(lines, index, language),
    }
}

/// Resolve a multi-line structural block starting at 1-indexed `anchor_line`.
pub fn resolve_block_at(
    path: &str,
    lf_text: &str,
    anchor_line: u32,
) -> Result<BlockSpan, EditError> {
    let lines = split_lines(lf_text).0;
    let total = lines.len();
    let Some(idx) = anchor_line.checked_sub(1).map(|zero| zero as usize) else {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {anchor_line} does not exist (file has {total} lines)."),
        ));
    };
    let Some(&anchor_text) = lines.get(idx) else {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {anchor_line} does not exist (file has {total} lines)."),
        ));
    };

    let trimmed = anchor_text.trim();
    if trimmed.is_empty() {
        return Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {anchor_line} is blank and cannot anchor a `*` block. Anchor the block's opener line or use `PUT N.=M:` / `PUT >N:`."
            ),
        ));
    }

    if is_structural_closer_line(trimmed) {
        let hint = find_enclosing_hint(path, &lines, anchor_line);
        return Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {anchor_line} (`{trimmed}`) is a closing delimiter, not a block opener.{hint}"
            ),
        ));
    }

    let language = Language::of_path(path);
    match resolve_from(&lines, idx, language) {
        Ok(mut span) if span.end > span.start => {
            span.kind = classify_lines_kind(&lines, span, language).as_str();
            Ok(span)
        }
        Ok(span) => Err(EditError::rejected(
            Rejection::UnresolvedBlock,
            format!(
                "Line {} is a single-line construct (`{}`); `*` requires a multi-line block. Use `PUT {0}.={0}:` or `CUT {0}.={0}` instead.",
                span.start,
                span.start
                    .checked_sub(1)
                    .and_then(|zero| lines.get(zero as usize))
                    .copied()
                    .unwrap_or("")
                    .trim()
            ),
        )),
        Err(reason) => {
            let hint = find_enclosing_hint(path, &lines, anchor_line);
            Err(EditError::rejected(
                Rejection::UnresolvedBlock,
                format!("Line {anchor_line} does not open a multi-line block: {reason}{hint}"),
            ))
        }
    }
}

/// Replace the block edits in `edits` by edits of the lines that the blocks have, and return
/// what each of them was resolved to.
pub(crate) fn resolve_block_edits(
    path: &str,
    lf_text: &str,
    edits: Vec<Edit>,
) -> Result<(Vec<Edit>, Vec<BlockResolution>), EditError> {
    let mut resolutions = Vec::new();
    let mut resolve = |anchor: Anchor| {
        let span = resolve_block_at(path, lf_text, anchor.line)?;
        resolutions.push(BlockResolution {
            anchor_line: anchor.line,
            start: span.start,
            end: span.end,
            kind: span.kind,
        });
        Ok::<_, EditError>((Anchor::new(span.start), Anchor::new(span.end)))
    };

    let mut out = Vec::with_capacity(edits.len());
    for edit in edits {
        match edit {
            Edit::Block {
                anchor,
                mode,
                lines,
                register,
            } => {
                let (start, end) = resolve(anchor)?;
                // Without a body the block edit pastes a register.
                let is_paste = lines.is_empty();
                match mode {
                    BlockMode::Replace if is_paste => out.push(Edit::Paste {
                        at: PasteTarget::Span { start, end },
                        register,
                    }),
                    BlockMode::Replace => out.push(Edit::Replace { start, end, lines }),
                    BlockMode::InsertAfter if is_paste => out.push(Edit::Paste {
                        at: PasteTarget::Gap {
                            cursor: Cursor::AfterAnchor(end),
                        },
                        register,
                    }),
                    BlockMode::InsertAfter => {
                        out.extend(lines.into_iter().map(|text| Edit::Insert {
                            cursor: Cursor::AfterAnchor(end),
                            text,
                            replacement: false,
                        }));
                    }
                }
            }
            Edit::CutBlock { anchor, register } => {
                let (start, end) = resolve(anchor)?;
                out.push(Edit::Cut {
                    start,
                    end,
                    register,
                });
            }
            other => out.push(other),
        }
    }
    Ok((out, resolutions))
}

fn is_structural_closer_line(trimmed: &str) -> bool {
    let stripped = trimmed.strip_suffix([';', ',']).unwrap_or(trimmed);
    !stripped.is_empty()
        && stripped
            .bytes()
            .all(|byte| matches!(byte, b'}' | b']' | b')'))
}

fn find_enclosing_hint(path: &str, lines: &[&str], anchor_line: u32) -> String {
    let language = Language::of_path(path);
    let anchor_idx = anchor_line.saturating_sub(1) as usize;
    // Blocks are nested, so the nearest one that reaches the line is the tightest.
    let enclosing = (anchor_idx.saturating_sub(MAX_HINT_LINES)..anchor_idx)
        .rev()
        .filter(|&index| {
            lines.get(index).is_some_and(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !is_structural_closer_line(trimmed)
            })
        })
        .filter_map(|index| resolve_from(lines, index, language).ok())
        .find(|span| span.end >= anchor_line);
    if let Some(sp) = enclosing {
        format!(
            " Enclosing {} spans lines {}.={}. Use `PUT {}*:` to replace it or `PUT {}.={}:` for an explicit range.",
            sp.kind, sp.start, sp.end, sp.start, anchor_line, anchor_line
        )
    } else {
        format!(" Use `PUT {anchor_line}.={anchor_line}:` for an explicit line range.")
    }
}
