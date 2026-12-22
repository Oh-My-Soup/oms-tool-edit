//! Pure-Rust, zero-unsafe structural block resolver for `PUT N*:`, `PUT >N*:`, and `CUT N*`.
//!
//! Supports:
//! - Brace-delimited languages (Rust, JS/TS, C/C++, Go, Java, C#, Kotlin, Swift, Zig, CSS, JSON, etc.)
//!   with comment, string, template-literal, Rust raw-string, and Rust lifetime lexing, token-level
//!   attribute/decorator/doc-comment attachment (never skipping declarations on the same line),
//!   parameter-list `{}` exclusion (TypeScript object-type parameters), and compound-statement
//!   continuation (`else`, `catch`, `finally`).
//! - Indentation-delimited languages (Python, YAML, Nim, CoffeeScript) with `@decorator` attachment,
//!   indentation-neutral comment lines, and multi-line parenthesized signature tracking.
//! - Markdown ATX heading sections and fenced code blocks.

mod annotations;
mod braces;
mod indentation;
mod markdown;

use std::path::Path;

use self::{
    braces::resolve_brace_block,
    indentation::{resolve_python_block, resolve_yaml_block},
    markdown::resolve_markdown_block,
};
use crate::{
    error::{EditError, Rejection},
    hash::split_addressable_file_lines,
    types::{
        Anchor, BlockMode, BlockOpKind, BlockResolution, BlockSpan, Cursor, Edit, PasteTarget,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LangFamily {
    Markdown,
    Python,
    Yaml,
    Rust,
    BraceGeneric,
}

fn idx_to_line_no(idx: usize) -> u32 {
    u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX)
}

fn detect_lang(path: &str) -> LangFamily {
    let ext = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md" | "markdown" | "mdx") => LangFamily::Markdown,
        Some("py" | "pyi" | "pyw" | "nim" | "coffee") => LangFamily::Python,
        Some("yml" | "yaml") => LangFamily::Yaml,
        Some("rs") => LangFamily::Rust,
        _ => LangFamily::BraceGeneric,
    }
}

/// Resolve a multi-line structural block starting at 1-indexed `anchor_line`.
pub fn resolve_block_at(
    path: &str,
    lf_text: &str,
    anchor_line: u32,
) -> Result<BlockSpan, EditError> {
    let lines = split_addressable_file_lines(lf_text);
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

    let lang = detect_lang(path);
    let resolved = match lang {
        LangFamily::Markdown => resolve_markdown_block(&lines, idx),
        LangFamily::Python => resolve_python_block(&lines, idx),
        LangFamily::Yaml => resolve_yaml_block(&lines, idx),
        LangFamily::Rust => resolve_brace_block(&lines, idx, true),
        LangFamily::BraceGeneric => resolve_brace_block(&lines, idx, false),
    };

    match resolved {
        Ok(span) if span.end > span.start => Ok(span),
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

/// Resolve all `Edit::Block` and `Edit::CutBlock` operations in `edits` into concrete
/// `Insert`/`Delete`/`Cut`/`Paste` edits and record their [`BlockResolution`] metadata.
pub fn resolve_block_edits(
    path: &str,
    lf_text: &str,
    edits: &[Edit],
) -> Result<(Vec<Edit>, Vec<BlockResolution>), EditError> {
    let mut out = Vec::with_capacity(edits.len());
    let mut resolutions = Vec::new();

    for edit in edits {
        match edit {
            Edit::Block {
                anchor,
                mode,
                lines,
                register,
            } => {
                let span = resolve_block_at(path, lf_text, anchor.line)?;
                let is_paste = lines.is_empty();
                let op = if is_paste {
                    BlockOpKind::Paste
                } else {
                    BlockOpKind::Put
                };
                resolutions.push(BlockResolution {
                    anchor_line: anchor.line,
                    start: span.start,
                    end: span.end,
                    kind: span.kind,
                    op,
                    mode: *mode,
                });

                match (*mode, is_paste) {
                    (BlockMode::Replace, true) => {
                        out.push(Edit::Paste {
                            at: PasteTarget::Span {
                                start: Anchor::new(span.start),
                                end: Anchor::new(span.end),
                            },
                            register: register.clone(),
                        });
                    }
                    (BlockMode::InsertAfter, true) => {
                        out.push(Edit::Paste {
                            at: PasteTarget::Gap {
                                cursor: Cursor::AfterAnchor(Anchor::new(span.end)),
                            },
                            register: register.clone(),
                        });
                    }
                    (BlockMode::Replace, false) => {
                        for row in lines {
                            out.push(Edit::Insert {
                                cursor: Cursor::BeforeAnchor(Anchor::new(span.start)),
                                text: row.clone(),
                                replacement: true,
                                index: 0,
                            });
                        }
                        for line_no in span.start..=span.end {
                            out.push(Edit::Delete {
                                anchor: Anchor::new(line_no),
                                index: 0,
                            });
                        }
                    }
                    (BlockMode::InsertAfter, false) => {
                        for row in lines {
                            out.push(Edit::Insert {
                                cursor: Cursor::AfterAnchor(Anchor::new(span.end)),
                                text: row.clone(),
                                replacement: false,
                                index: 0,
                            });
                        }
                    }
                }
            }
            Edit::CutBlock { anchor, register } => {
                let span = resolve_block_at(path, lf_text, anchor.line)?;
                resolutions.push(BlockResolution {
                    anchor_line: anchor.line,
                    start: span.start,
                    end: span.end,
                    kind: span.kind,
                    op: BlockOpKind::Cut,
                    mode: BlockMode::Replace,
                });
                out.push(Edit::Cut {
                    start: Anchor::new(span.start),
                    end: Anchor::new(span.end),
                    register: register.clone(),
                });
            }
            other => out.push(other.clone()),
        }
    }

    let mut consumed = std::collections::BTreeSet::new();
    for edit in &out {
        match edit {
            Edit::Delete { anchor, .. } => {
                if !consumed.insert(anchor.line) {
                    return Err(EditError::rejected(
                        Rejection::Overlap,
                        format!(
                            "Resolved block edits overlap on line {}. Split or tighten overlapping operations.",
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
                    if !consumed.insert(line) {
                        return Err(EditError::rejected(
                            Rejection::Overlap,
                            format!(
                                "Resolved block edits overlap on line {line}. Split or tighten overlapping operations."
                            ),
                        ));
                    }
                }
            }
            _ => {}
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
    let lang = detect_lang(path);
    let mut best: Option<BlockSpan> = None;
    for candidate in 1..anchor_line {
        let idx = (candidate - 1) as usize;
        let Some(&cand_line) = lines.get(idx) else {
            continue;
        };
        let cand_trimmed = cand_line.trim();
        if cand_trimmed.is_empty() || is_structural_closer_line(cand_trimmed) {
            continue;
        }
        let span = match lang {
            LangFamily::Markdown => resolve_markdown_block(lines, idx).ok(),
            LangFamily::Python => resolve_python_block(lines, idx).ok(),
            LangFamily::Yaml => resolve_yaml_block(lines, idx).ok(),
            LangFamily::Rust => resolve_brace_block(lines, idx, true).ok(),
            LangFamily::BraceGeneric => resolve_brace_block(lines, idx, false).ok(),
        };
        if let Some(sp) = span {
            if sp.start < anchor_line && sp.end >= anchor_line && sp.end > sp.start {
                let is_tighter = best.is_none_or(|prev| {
                    (sp.end - sp.start) < (prev.end - prev.start)
                        || ((sp.end - sp.start) == (prev.end - prev.start) && sp.start > prev.start)
                });
                if is_tighter {
                    best = Some(sp);
                }
            }
        }
    }
    if let Some(sp) = best {
        format!(
            " Enclosing {} spans lines {}.={}. Use `PUT {}*:` to replace it or `PUT {}.={}:` for an explicit range.",
            sp.kind, sp.start, sp.end, sp.start, anchor_line, anchor_line
        )
    } else {
        format!(" Use `PUT {anchor_line}.={anchor_line}:` for an explicit line range.")
    }
}
