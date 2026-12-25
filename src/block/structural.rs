//! Semantic structural block classification and enclosing block resolution.
//!
//! Pure-Rust, `#![forbid(unsafe_code)]` structural boundary classification complementing
//! `resolve_block_at`: classifies brace, indentation, YAML, and Markdown blocks into
//! semantic kinds (function, struct, enum, trait, impl, class, interface, module, etc.)
//! and expands any interior line anchor to its tightest enclosing structural block.

use serde::{Deserialize, Serialize};

use super::{
    annotations::skip_leading_annotations, is_structural_closer_line, language::Language,
    resolve_block_at, resolve_from,
};
use crate::{
    error::{EditError, Rejection},
    text::split_lines,
    types::{BlockSpan, line_number},
};

/// Maximum lines scanned upward when searching for an enclosing structural block.
const MAX_ENCLOSING_SCAN_LINES: usize = 2_000;

/// Semantic structural classification of a resolved block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuralBlockKind {
    Function,
    Struct,
    Enum,
    Trait,
    Impl,
    Class,
    Interface,
    Module,
    TypeAlias,
    Macro,
    ControlFlow,
    Section,
    CodeFence,
    YamlMapping,
    BracketBlock,
    BraceBlock,
    IndentedBlock,
}

impl StructuralBlockKind {
    /// Canonical lowercase label matching `BlockSpan::kind`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Module => "module",
            Self::TypeAlias => "type_alias",
            Self::Macro => "macro",
            Self::ControlFlow => "control_flow",
            Self::Section => "markdown_section",
            Self::CodeFence => "fenced_code_block",
            Self::YamlMapping => "yaml_block",
            Self::BracketBlock => "bracket_block",
            Self::BraceBlock => "brace_block",
            Self::IndentedBlock => "indented_block",
        }
    }
}

/// A resolved structural block with its semantic kind and concise declaration header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnclosingBlock {
    pub span: BlockSpan,
    pub structural_kind: StructuralBlockKind,
    pub header_line: String,
}

/// Classify a resolved [`BlockSpan`] into a semantic [`StructuralBlockKind`] using the
/// file's language and the declaration lines at the top of the block.
#[must_use]
pub fn classify_block_kind(path: &str, lf_text: &str, span: BlockSpan) -> StructuralBlockKind {
    let lines = split_lines(lf_text).0;
    let language = Language::of_path(path);
    classify_lines_kind(&lines, span, language)
}

pub(super) fn classify_lines_kind(
    lines: &[&str],
    span: BlockSpan,
    language: Language,
) -> StructuralBlockKind {
    match span.kind {
        "markdown_section" => return StructuralBlockKind::Section,
        "fenced_code_block" => return StructuralBlockKind::CodeFence,
        "yaml_block" => return StructuralBlockKind::YamlMapping,
        "bracket_block" => return StructuralBlockKind::BracketBlock,
        _ => {}
    }

    let start_idx = span.start.saturating_sub(1) as usize;
    let decl_idx = declaration_line_index(lines, start_idx, language);
    let header = lines.get(decl_idx).copied().unwrap_or("").trim();

    if let Some(kind) = classify_declaration_header(header, language) {
        return kind;
    }

    match language {
        Language::Python => StructuralBlockKind::IndentedBlock,
        Language::Yaml => StructuralBlockKind::YamlMapping,
        Language::Markdown => StructuralBlockKind::Section,
        _ => StructuralBlockKind::BraceBlock,
    }
}

/// Resolve the tightest structural block enclosing 1-indexed `line`.
///
/// If `line` itself opens a multi-line block (such as a function, struct, impl, class,
/// indented suite, or Markdown section), that block is returned directly. Otherwise this
/// scans upward within a bounded window to find the innermost enclosing block spanning
/// `line`. Refuses cleanly with [`Rejection::UnresolvedBlock`] when no block encloses `line`.
pub fn resolve_enclosing_block_at(
    path: &str,
    lf_text: &str,
    line: u32,
) -> Result<EnclosingBlock, EditError> {
    let lines = split_lines(lf_text).0;
    let total = lines.len();
    let Some(anchor_idx) = line.checked_sub(1).map(|zero| zero as usize) else {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {line} does not exist (file has {total} lines)."),
        ));
    };
    if anchor_idx >= total {
        return Err(EditError::rejected(
            Rejection::OutOfRange,
            format!("Line {line} does not exist (file has {total} lines)."),
        ));
    }

    let language = Language::of_path(path);
    if let Ok(span) = resolve_block_at(path, lf_text, line) {
        let structural_kind = classify_lines_kind(&lines, span, language);
        let decl_idx =
            declaration_line_index(&lines, span.start.saturating_sub(1) as usize, language);
        let header_line = lines.get(decl_idx).copied().unwrap_or("").trim().to_owned();
        return Ok(EnclosingBlock {
            span,
            structural_kind,
            header_line,
        });
    }

    let scan_start = anchor_idx.saturating_sub(MAX_ENCLOSING_SCAN_LINES);
    for idx in (scan_start..anchor_idx).rev() {
        let Some(&candidate) = lines.get(idx) else {
            continue;
        };
        let trimmed = candidate.trim();
        if trimmed.is_empty() || is_structural_closer_line(trimmed) {
            continue;
        }
        let Ok(mut span) = resolve_from(&lines, idx, language) else {
            continue;
        };
        if span.end > span.start && span.start <= line && line <= span.end {
            let structural_kind = classify_lines_kind(&lines, span, language);
            span.kind = structural_kind.as_str();
            let decl_idx = declaration_line_index(&lines, idx, language);
            let header_line = lines.get(decl_idx).copied().unwrap_or("").trim().to_owned();
            return Ok(EnclosingBlock {
                span,
                structural_kind,
                header_line,
            });
        }
    }

    Err(EditError::rejected(
        Rejection::UnresolvedBlock,
        format!(
            "Line {line} in `{path}` is not enclosed by a recognized multi-line structural block."
        ),
    ))
}

/// Concise enclosing structural header line (e.g. `pub fn greet(...)`) for diff hunk context.
pub(crate) fn enclosing_header_for_line(path: &str, lf_text: &str, line: u32) -> Option<String> {
    let lines = split_lines(lf_text).0;
    let total = lines.len();
    let anchor_idx = line.checked_sub(1).map(|zero| zero as usize)?;
    if anchor_idx >= total {
        return None;
    }
    let language = Language::of_path(path);
    let scan_start = anchor_idx.saturating_sub(MAX_ENCLOSING_SCAN_LINES);
    for idx in (scan_start..=anchor_idx).rev() {
        let trimmed = lines.get(idx).copied().unwrap_or("").trim();
        if trimmed.is_empty() || is_structural_closer_line(trimmed) {
            continue;
        }
        let Ok(span) = resolve_from(&lines, idx, language) else {
            continue;
        };
        if span.end > span.start && span.start <= line && line <= span.end {
            let kind = classify_lines_kind(&lines, span, language);
            if matches!(
                kind,
                StructuralBlockKind::Function
                    | StructuralBlockKind::Struct
                    | StructuralBlockKind::Enum
                    | StructuralBlockKind::Trait
                    | StructuralBlockKind::Impl
                    | StructuralBlockKind::Class
                    | StructuralBlockKind::Interface
                    | StructuralBlockKind::Module
                    | StructuralBlockKind::Section
            ) {
                let decl_idx = declaration_line_index(&lines, idx, language);
                let header = lines.get(decl_idx).copied().unwrap_or("").trim();
                if !header.is_empty() && line_number(decl_idx) <= line {
                    return Some(header.to_owned());
                }
            }
        }
    }
    None
}

fn declaration_line_index(lines: &[&str], start_idx: usize, language: Language) -> usize {
    if language == Language::Python {
        let mut cursor = start_idx;
        while let Some(&line) = lines.get(cursor) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('@') {
                cursor = cursor.saturating_add(1);
            } else {
                break;
            }
        }
        return cursor.min(lines.len().saturating_sub(1));
    }
    if matches!(language, Language::Markdown | Language::Yaml) {
        return start_idx;
    }
    skip_leading_annotations(lines, start_idx, language)
        .map_or(start_idx, |(decl_line, _)| decl_line)
}

fn classify_declaration_header(header: &str, language: Language) -> Option<StructuralBlockKind> {
    if header.is_empty() {
        return None;
    }
    if language == Language::Rust && header.starts_with("macro_rules!") {
        return Some(StructuralBlockKind::Macro);
    }

    let words: Vec<&str> = header
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .filter(|word| !word.is_empty())
        .collect();
    let first = words.first().copied()?;

    // Control-flow statements take precedence when they open the line directly.
    if matches!(
        first,
        "if" | "else" | "match" | "switch" | "for" | "while" | "loop" | "try" | "do" | "with"
    ) {
        return Some(StructuralBlockKind::ControlFlow);
    }

    // Walk leading visibility/storage qualifiers to locate the declaration keyword.
    for &word in words.iter().take(6) {
        match word {
            "fn" | "def" | "func" | "function" => return Some(StructuralBlockKind::Function),
            "struct" => return Some(StructuralBlockKind::Struct),
            "enum" => return Some(StructuralBlockKind::Enum),
            "trait" => return Some(StructuralBlockKind::Trait),
            "impl" => return Some(StructuralBlockKind::Impl),
            "class" => return Some(StructuralBlockKind::Class),
            "interface" | "protocol" => return Some(StructuralBlockKind::Interface),
            "mod" | "namespace" | "module" => return Some(StructuralBlockKind::Module),
            "type" => return Some(StructuralBlockKind::TypeAlias),
            _ => {}
        }
    }

    // C-family / Java / C# / TS method declarations without a `fn`/`def`/`function` keyword:
    // header contains `(` followed by `)` before `{` and doesn't start with control-flow.
    if matches!(
        language,
        Language::CFamily
            | Language::Java
            | Language::CSharp
            | Language::JavaScript
            | Language::Kotlin
            | Language::Swift
    ) && header.contains('(')
        && !header.starts_with("const ")
        && !header.starts_with("let ")
        && !header.starts_with("var ")
    {
        return Some(StructuralBlockKind::Function);
    }

    None
}
