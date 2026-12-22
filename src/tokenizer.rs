//! Line tokenizer for hashline edit scripts.

use crate::{
    error::EditError,
    hash::{NEW_FILE_TAG, is_snapshot_tag},
    types::Anchor,
};

pub const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub const END_PATCH_MARKER: &str = "*** End Patch";
pub const ABORT_MARKER: &str = "*** Abort";

/// Inclusive 1-indexed line range parsed from `N.=M`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedRange {
    pub start: Anchor,
    pub end: Anchor,
}

/// Parsed locator + optional `@register` from a single hunk operation header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockTarget {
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
    Cut {
        range: ParsedRange,
        register: Option<String>,
    },
    CutBlock {
        anchor: Anchor,
        register: Option<String>,
    },
    Bof {
        register: Option<String>,
    },
    Eof {
        register: Option<String>,
    },
    Rem,
    Move {
        dest: String,
    },
}

impl BlockTarget {
    #[must_use]
    pub fn register(&self) -> Option<&str> {
        match self {
            Self::Replace { register, .. }
            | Self::Block { register, .. }
            | Self::InsertBefore { register, .. }
            | Self::InsertAfter { register, .. }
            | Self::InsertAfterBlock { register, .. }
            | Self::Cut { register, .. }
            | Self::CutBlock { register, .. }
            | Self::Bof { register }
            | Self::Eof { register } => register.as_deref(),
            Self::Rem | Self::Move { .. } => None,
        }
    }

    #[must_use]
    pub fn is_gap(&self) -> bool {
        matches!(
            self,
            Self::InsertBefore { .. }
                | Self::InsertAfter { .. }
                | Self::InsertAfterBlock { .. }
                | Self::Bof { .. }
                | Self::Eof { .. }
        )
    }
}

/// One classified input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Blank {
        line_num: u32,
    },
    EnvelopeBegin {
        line_num: u32,
    },
    EnvelopeEnd {
        line_num: u32,
    },
    Abort {
        line_num: u32,
    },
    Header {
        line_num: u32,
        path: String,
        file_hash: Option<String>,
    },
    OpBlock {
        line_num: u32,
        target: BlockTarget,
        had_colon: bool,
    },
    PayloadLiteral {
        line_num: u32,
        text: String,
    },
    Raw {
        line_num: u32,
        text: String,
    },
}

impl Token {
    #[must_use]
    pub const fn line_num(&self) -> u32 {
        match self {
            Self::Blank { line_num }
            | Self::EnvelopeBegin { line_num }
            | Self::EnvelopeEnd { line_num }
            | Self::Abort { line_num }
            | Self::Header { line_num, .. }
            | Self::OpBlock { line_num, .. }
            | Self::PayloadLiteral { line_num, .. }
            | Self::Raw { line_num, .. } => *line_num,
        }
    }
}

/// Tokenize an entire hashline patch string into classified line tokens.
pub fn tokenize_all(text: &str) -> Result<Vec<Token>, EditError> {
    let mut tokens = Vec::new();
    for (idx, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_num = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        tokens.push(classify_line(line, line_num)?);
    }
    Ok(tokens)
}

/// Classify a single line (without trailing `\r` or `\n`).
pub fn classify_line(line: &str, line_num: u32) -> Result<Token, EditError> {
    // 1. Payload rows start directly with `+` at column 0 (verbatim text after `+`).
    if let Some(rest) = line.strip_prefix('+') {
        return Ok(Token::PayloadLiteral {
            line_num,
            text: rest.to_owned(),
        });
    }

    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(Token::Blank { line_num });
    }

    // 2. Patch envelope markers.
    if trimmed == BEGIN_PATCH_MARKER {
        return Ok(Token::EnvelopeBegin { line_num });
    }
    if trimmed == END_PATCH_MARKER {
        return Ok(Token::EnvelopeEnd { line_num });
    }
    if trimmed == ABORT_MARKER {
        return Ok(Token::Abort { line_num });
    }

    // 3. File section header `[PATH#TAG]` or `[PATH]`.
    if let Some(header) = try_parse_section_header(trimmed, line_num)? {
        return Ok(header);
    }

    // 4. Hashline operation headers (`PUT ...`, `CUT ...`, `REM`, `MV ...`).
    if let Some((target, had_colon)) = try_parse_op_header(trimmed, line_num)? {
        return Ok(Token::OpBlock {
            line_num,
            target,
            had_colon,
        });
    }

    Ok(Token::Raw {
        line_num,
        text: line.to_owned(),
    })
}

/// Parse `[PATH#TAG]` (or `["PATH WITH SPACES"#TAG]` or `[PATH]`).
/// Returns `Ok(None)` if `trimmed` is not bracket-delimited like a section header.
pub fn try_parse_section_header(trimmed: &str, line_num: u32) -> Result<Option<Token>, EditError> {
    let Some(raw_inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return Ok(None);
    };
    let inner = raw_inner.trim();
    if inner.is_empty() {
        return Err(EditError::parse(format!(
            "Line {line_num}: empty section header `[]`. Expected `[path#TAG]`."
        )));
    }

    let (path, tag) = if inner.starts_with('"') {
        let (unescaped, rest) = parse_quoted_string(inner, line_num)?;
        let rest = rest.trim();
        if rest.is_empty() {
            (unescaped, None)
        } else if let Some(raw_tag) = rest.strip_prefix('#') {
            (unescaped, Some(raw_tag.trim().to_owned()))
        } else {
            return Err(EditError::parse(format!(
                "Line {line_num}: unexpected trailing text `{rest}` in section header `{trimmed}`."
            )));
        }
    } else if let Some((raw_path, raw_tag)) = inner.rsplit_once('#') {
        let candidate_tag = raw_tag.trim();
        let candidate_path = raw_path.trim();
        if !candidate_path.is_empty()
            && (is_snapshot_tag(candidate_tag)
                || candidate_tag.eq_ignore_ascii_case(NEW_FILE_TAG)
                || (!candidate_tag.is_empty()
                    && !candidate_tag.contains('/')
                    && !candidate_tag.contains(' ')))
        {
            (candidate_path.to_owned(), Some(candidate_tag.to_owned()))
        } else {
            (inner.to_owned(), None)
        }
    } else {
        (inner.to_owned(), None)
    };

    if path.is_empty() {
        return Err(EditError::parse(format!(
            "Line {line_num}: section header `{trimmed}` has an empty file path."
        )));
    }

    Ok(Some(Token::Header {
        line_num,
        path,
        file_hash: tag,
    }))
}

fn try_parse_op_header(
    trimmed: &str,
    line_num: u32,
) -> Result<Option<(BlockTarget, bool)>, EditError> {
    if trimmed == "REM" {
        return Ok(Some((BlockTarget::Rem, false)));
    }
    if trimmed.starts_with("REM ") || trimmed.starts_with("REM:") || trimmed.starts_with("REM\t") {
        return Err(EditError::parse(format!(
            "Line {line_num}: `REM` takes no arguments or colon (got `{trimmed}`)."
        )));
    }

    if trimmed == "MV" {
        return Err(EditError::parse(format!(
            "Line {line_num}: `MV` requires a destination path (e.g. `MV src/new_name.rs`)."
        )));
    }
    if let Some(rest) = trimmed
        .strip_prefix("MV ")
        .or_else(|| trimmed.strip_prefix("MV\t"))
    {
        let dest = parse_mv_destination(rest.trim(), line_num)?;
        return Ok(Some((BlockTarget::Move { dest }, false)));
    }

    if let Some(rest) = trimmed
        .strip_prefix("PUT ")
        .or_else(|| trimmed.strip_prefix("PUT\t"))
    {
        return Ok(Some(parse_put_op(rest.trim(), line_num)?));
    }
    if trimmed == "PUT" || trimmed == "PUT:" {
        return Err(EditError::parse(format!(
            "Line {line_num}: incomplete `PUT` operation. Expected `PUT N.=M:`, `PUT N*:`, `PUT <N:`, `PUT >N:`, `PUT >$:`, or a register paste."
        )));
    }

    if let Some(rest) = trimmed
        .strip_prefix("CUT ")
        .or_else(|| trimmed.strip_prefix("CUT\t"))
    {
        return Ok(Some(parse_cut_op(rest.trim(), line_num)?));
    }
    if trimmed == "CUT" || trimmed == "CUT:" {
        return Err(EditError::parse(format!(
            "Line {line_num}: incomplete `CUT` operation. Expected `CUT N.=M [@name]` or `CUT N* [@name]`."
        )));
    }

    Ok(None)
}

fn parse_mv_destination(raw: &str, line_num: u32) -> Result<String, EditError> {
    if raw.is_empty() {
        return Err(EditError::parse(format!(
            "Line {line_num}: `MV` requires a destination path."
        )));
    }
    if raw.starts_with('"') {
        let (dest, rest) = parse_quoted_string(raw, line_num)?;
        if !rest.trim().is_empty() {
            return Err(EditError::parse(format!(
                "Line {line_num}: unexpected tokens after quoted `MV` destination: `{}`.",
                rest.trim()
            )));
        }
        if dest.is_empty() {
            return Err(EditError::parse(format!(
                "Line {line_num}: `MV` destination must not be empty."
            )));
        }
        return Ok(dest);
    }
    if raw.ends_with(':') {
        return Err(EditError::parse(format!(
            "Line {line_num}: `MV` does not take a trailing colon (`{raw}`)."
        )));
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(EditError::parse(format!(
            "Line {line_num}: `MV` destination with spaces must be quoted: `MV \"{raw}\"`."
        )));
    }
    Ok(raw.to_owned())
}

fn parse_put_op(raw: &str, line_num: u32) -> Result<(BlockTarget, bool), EditError> {
    let (body, had_colon) = match raw.strip_suffix(':') {
        Some(before) => (before.trim_end(), true),
        None => (raw, false),
    };
    if body.is_empty() {
        return Err(EditError::parse(format!(
            "Line {line_num}: missing locator in `PUT {raw}`."
        )));
    }

    let parts: Vec<&str> = body.split_whitespace().collect();
    let (locator, register) = match parts.as_slice() {
        [loc] => (*loc, None),
        [loc, reg] => (*loc, Some(parse_register_name(reg, line_num)?)),
        _ => {
            return Err(EditError::parse(format!(
                "Line {line_num}: unexpected extra tokens in `PUT {raw}`."
            )));
        }
    };

    if register.is_some() && had_colon {
        return Err(EditError::parse(format!(
            "Line {line_num}: register paste `PUT {body}` must NOT end with `:` and takes no `+` body."
        )));
    }

    let target = parse_put_locator(locator, register, line_num)?;
    Ok((target, had_colon))
}

fn parse_cut_op(raw: &str, line_num: u32) -> Result<(BlockTarget, bool), EditError> {
    if raw.ends_with(':') {
        return Err(EditError::parse(format!(
            "Line {line_num}: `CUT` does not take a trailing colon or body rows (`CUT {raw}`)."
        )));
    }

    let parts: Vec<&str> = raw.split_whitespace().collect();
    let (locator, register) = match parts.as_slice() {
        [loc] => (*loc, None),
        [loc, reg] => (*loc, Some(parse_register_name(reg, line_num)?)),
        _ => {
            return Err(EditError::parse(format!(
                "Line {line_num}: unexpected extra tokens in `CUT {raw}`."
            )));
        }
    };

    if let Some(num_str) = locator.strip_suffix('*') {
        let line = parse_positive_line(num_str, line_num, locator)?;
        return Ok((
            BlockTarget::CutBlock {
                anchor: Anchor::new(line),
                register,
            },
            false,
        ));
    }

    let range = parse_inclusive_range(locator, line_num, "CUT")?;
    Ok((BlockTarget::Cut { range, register }, false))
}

fn parse_put_locator(
    locator: &str,
    register: Option<String>,
    line_num: u32,
) -> Result<BlockTarget, EditError> {
    // Gap before: `<1` (BOF) or `<N`
    if let Some(rest) = locator.strip_prefix('<') {
        if rest == "$" {
            return Err(EditError::parse(format!(
                "Line {line_num}: invalid locator `<$`; use `>$` to append at end of file."
            )));
        }
        let line = parse_positive_line(rest, line_num, locator)?;
        return if line == 1 {
            Ok(BlockTarget::Bof { register })
        } else {
            Ok(BlockTarget::InsertBefore {
                anchor: Anchor::new(line),
                register,
            })
        };
    }

    // Gap after: `>$` (EOF), `>N*` (after block), or `>N`
    if let Some(rest) = locator.strip_prefix('>') {
        if rest == "$" {
            return Ok(BlockTarget::Eof { register });
        }
        if let Some(num_str) = rest.strip_suffix('*') {
            let line = parse_positive_line(num_str, line_num, locator)?;
            return Ok(BlockTarget::InsertAfterBlock {
                anchor: Anchor::new(line),
                register,
            });
        }
        let line = parse_positive_line(rest, line_num, locator)?;
        return Ok(BlockTarget::InsertAfter {
            anchor: Anchor::new(line),
            register,
        });
    }

    // Block replace: `N*`
    if let Some(num_str) = locator.strip_suffix('*') {
        let line = parse_positive_line(num_str, line_num, locator)?;
        return Ok(BlockTarget::Block {
            anchor: Anchor::new(line),
            register,
        });
    }

    // Inclusive range replace: `N.=M`
    let range = parse_inclusive_range(locator, line_num, "PUT")?;
    Ok(BlockTarget::Replace { range, register })
}

fn parse_inclusive_range(
    locator: &str,
    line_num: u32,
    keyword: &str,
) -> Result<ParsedRange, EditError> {
    let Some((lhs, rhs)) = locator.split_once(".=") else {
        // Provide helpful diagnostics for common model typos (`N..M`, `N-M`, single `N`).
        if let Some((start_str, end_str)) = locator
            .split_once("..=")
            .or_else(|| locator.split_once(".."))
        {
            if start_str.bytes().all(|byte| byte.is_ascii_digit())
                && end_str.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(EditError::parse(format!(
                    "Line {line_num}: use `.=` for inclusive line ranges: `{keyword} {start_str}.={end_str}` (got `{locator}`)."
                )));
            }
        }
        if let Some((start_str, end_str)) = locator.split_once('-') {
            if !start_str.is_empty()
                && !end_str.is_empty()
                && start_str.bytes().all(|byte| byte.is_ascii_digit())
                && end_str.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(EditError::parse(format!(
                    "Line {line_num}: use `.=` for inclusive line ranges: `{keyword} {start_str}.={end_str}` (got `{locator}`)."
                )));
            }
        }
        if !locator.is_empty() && locator.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(EditError::parse(format!(
                "Line {line_num}: single-line `{keyword}` requires an explicit range: `{keyword} {locator}.={locator}` (or `{keyword} {locator}*` for a block)."
            )));
        }
        return Err(EditError::parse(format!(
            "Line {line_num}: invalid `{keyword}` locator `{locator}`. Expected `N.=M` (inclusive range) or `N*` (block)."
        )));
    };

    let start = parse_positive_line(lhs, line_num, locator)?;
    let end = parse_positive_line(rhs, line_num, locator)?;
    if end < start {
        return Err(EditError::parse(format!(
            "Line {line_num}: reversed range `{start}.={end}` (end line must be >= start line)."
        )));
    }
    Ok(ParsedRange {
        start: Anchor::new(start),
        end: Anchor::new(end),
    })
}

fn parse_positive_line(raw: &str, line_num: u32, full_locator: &str) -> Result<u32, EditError> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(EditError::parse(format!(
            "Line {line_num}: expected 1-indexed line number in locator `{full_locator}`."
        )));
    }
    let val: u32 = raw.parse().map_err(|_| {
        EditError::parse(format!(
            "Line {line_num}: line number `{raw}` overflows u32 in locator `{full_locator}`."
        ))
    })?;
    if val == 0 {
        return Err(EditError::parse(format!(
            "Line {line_num}: line numbers are 1-indexed (line 0 is invalid in `{full_locator}`)."
        )));
    }
    Ok(val)
}

fn parse_register_name(raw: &str, line_num: u32) -> Result<String, EditError> {
    let Some(name) = raw.strip_prefix('@') else {
        return Err(EditError::parse(format!(
            "Line {line_num}: expected `@register` name, got `{raw}`."
        )));
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(EditError::parse(format!(
            "Line {line_num}: invalid clipboard register `{raw}` (use `@name` with letters, digits, `_`, or `-`)."
        )));
    }
    Ok(name.to_owned())
}

fn parse_quoted_string(input: &str, line_num: u32) -> Result<(String, &str), EditError> {
    let Some(after_open) = input.strip_prefix('"') else {
        return Err(EditError::parse(format!(
            "Line {line_num}: expected opening `\"`."
        )));
    };
    let mut chars = after_open.chars();
    let mut out = String::new();
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if escaped {
            match ch {
                '"' | '\\' => out.push(ch),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return Ok((out, chars.as_str()));
        }
        out.push(ch);
    }
    Err(EditError::parse(format!(
        "Line {line_num}: unterminated quoted string `{input}`."
    )))
}
