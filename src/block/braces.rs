//! Blocks that braces or brackets delimit, in Rust, JavaScript, C, Go, Java, CSS, JSON and others.

use super::{
    annotations::skip_leading_annotations,
    code::{CodeByte, CodeBytes, Directives},
    language::Language,
    leading_indent,
};
use crate::types::{BlockSpan, line_number};

/// Lines that a declaration may have before its block opens.
const MAX_HEADER_LINES: usize = 40;

/// What can start a line that goes on with the statement before it, although it is not indented.
const CONTINUATIONS: [&str; 12] = [
    "where",
    "extends",
    "implements",
    "throws",
    "else",
    "&&",
    "||",
    "->",
    "=>",
    ":",
    ")",
    ">",
];

pub(super) fn resolve_brace_block(
    lines: &[&str],
    start_idx: usize,
    language: Language,
) -> Result<BlockSpan, String> {
    let (mut line, mut col) = skip_leading_annotations(lines, start_idx, language)?;
    let mut can_have_catch = false;
    loop {
        let block = scan_block(lines, line, col, language)?;
        let span = BlockSpan {
            start: line_number(start_idx),
            end: line_number(block.close.line),
            kind: block.kind,
        };
        if block.kind != "brace_block" {
            return Ok(span);
        }
        // `catch` and `finally` can also be the names of methods.
        can_have_catch =
            can_have_catch || header_has_word(lines, (line, col), block.open, &["try", "do"]);
        let after = CodeBytes::new(
            lines,
            language,
            block.close.line,
            block.close.col.saturating_add(1),
        );
        if let Some(next) = find_continuation_clause(lines, after.clone(), can_have_catch) {
            line = next.line;
            col = next.col;
            continue;
        }
        if has_clause_after_directive(lines, after.clone(), block.close.line, can_have_catch) {
            return Err(format!(
                "a preprocessor condition after line {} splits it from its next clause",
                line_number(block.close.line)
            ));
        }
        if opens_another_block(after, block.close.line)? {
            return Err(format!(
                "its last line {} opens another block",
                line_number(block.close.line)
            ));
        }
        return Ok(span);
    }
}

struct Block {
    open: CodeByte,
    close: CodeByte,
    kind: &'static str,
}

/// Find the block that the statement at `(start_line, start_col)` opens, and its end.
///
/// A pair of braces or brackets on one line, such as `[u8; 4]` or `{ a: string }`, can belong to
/// the header if more code follows it.
fn scan_block(
    lines: &[&str],
    start_line: usize,
    start_col: usize,
    language: Language,
) -> Result<Block, String> {
    let mut code = CodeBytes::new(lines, language, start_line, start_col);
    let mut paren_depth = 0_usize;
    let mut has_parens = false;
    let mut previous: Option<CodeByte> = None;
    let mut directives = Directives::after(start_line);
    while let Some(found) = code.next()? {
        if found.line.saturating_sub(start_line) > MAX_HEADER_LINES {
            return Err("no opening `{` found within declaration header".to_owned());
        }
        match previous {
            None if found.byte == b'<' => {
                return Err("markup elements are not supported".to_owned());
            }
            Some(previous) if previous.line != found.line && paren_depth == 0 => {
                expect_same_statement(lines, start_line, previous, found, has_parens, language)?;
            }
            _ => {}
        }
        let mut last = found;
        if directives.read(&code, found, paren_depth)? {
            previous = Some(found);
            continue;
        }
        match found.byte {
            b'(' => {
                paren_depth = paren_depth.saturating_add(1);
                has_parens = true;
            }
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                return Err(
                    "statement terminates with `;` before opening a `{ ... }` block".to_owned(),
                );
            }
            b'}' | b']' if paren_depth == 0 => {
                return Err(
                    "encountered closing delimiter before opening a `{ ... }` block".to_owned(),
                );
            }
            b'{' if paren_depth == 0 => {
                last = code.matching(b'{', b'}')?;
                if last.line != found.line || !more_code_on_line(&code, last.line)? {
                    directives.expect_closed(found.line)?;
                    return Ok(Block {
                        open: found,
                        close: last,
                        kind: "brace_block",
                    });
                }
            }
            b'[' if paren_depth == 0 => {
                last = code.matching(b'[', b']')?;
                if last.line != found.line && found.line == start_line {
                    directives.expect_closed(found.line)?;
                    return Ok(Block {
                        open: found,
                        close: last,
                        kind: "bracket_block",
                    });
                }
            }
            _ => {}
        }
        previous = Some(last);
    }
    Err("no opening `{` found for statement".to_owned())
}

/// Refuse a line that starts the next statement. Without this check `"name": "x",` would take the
/// block of the entry after it.
fn expect_same_statement(
    lines: &[&str],
    start_line: usize,
    previous: CodeByte,
    found: CodeByte,
    has_parens: bool,
    language: Language,
) -> Result<(), String> {
    let text = |line: usize| lines.get(line).copied().unwrap_or("");
    let ended = || {
        Err(format!(
            "the statement ends on line {} without opening a `{{ ... }}` block",
            line_number(previous.line)
        ))
    };
    if found.after_blank_line {
        return ended();
    }
    if text(start_line).trim_start().starts_with('#')
        && matches!(language, Language::CFamily | Language::CSharp)
    {
        // A preprocessor directive ends with its line.
        return if text(previous.line).ends_with('\\') {
            Ok(())
        } else {
            ended()
        };
    }
    if found.byte == b'{' {
        return Ok(());
    }
    if previous.byte == b':' && !has_parens {
        // A label such as `default:` or `public:`.
        return ended();
    }
    if leading_indent(text(found.line)) > leading_indent(text(start_line)) {
        return Ok(());
    }
    let rest = text(found.line).get(found.col..).unwrap_or("");
    if CONTINUATIONS
        .iter()
        .any(|start| starts_with_token(rest, start))
    {
        return Ok(());
    }
    let goes_on = match previous.byte {
        // `h1,` in a list of selectors, but also the end of an entry or of a match arm.
        b',' => matches!(language, Language::Css | Language::Scss),
        // A macro call such as `MODULE_LICENSE("GPL")` needs no semicolon.
        b')' => false,
        _ => language.ends_statements_with_semicolon(),
    };
    if goes_on { Ok(()) } else { ended() }
}

/// Whether `text` starts with `token`, and not with a longer word.
fn starts_with_token(text: &str, token: &str) -> bool {
    text.strip_prefix(token).is_some_and(|after| {
        !token.ends_with(|ch: char| ch.is_ascii_alphanumeric())
            || !after.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
    })
}

/// Whether the statement goes on after a pair on one line, so that the pair was no block.
fn more_code_on_line(code: &CodeBytes<'_>, line: usize) -> Result<bool, String> {
    let next = code.clone().next()?;
    Ok(next.is_some_and(|next| {
        next.line == line && !matches!(next.byte, b';' | b',' | b')' | b']' | b'}')
    }))
}

/// Whether one of `words` is in the code from `start` to `open`.
fn header_has_word(
    lines: &[&str],
    (start_line, start_col): (usize, usize),
    open: CodeByte,
    words: &[&str],
) -> bool {
    lines
        .iter()
        .enumerate()
        .take(open.line.saturating_add(1))
        .skip(start_line)
        .any(|(index, text)| {
            let end = if index == open.line {
                open.col
            } else {
                text.len()
            };
            let start = if index == start_line { start_col } else { 0 };
            text.get(start..end)
                .unwrap_or("")
                .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .any(|word| words.contains(&word))
        })
}

/// The `else`, `catch` or `finally` that follows a closed block, on its last line or as the next
/// code after it.
fn find_continuation_clause(
    lines: &[&str],
    mut after: CodeBytes<'_>,
    can_have_catch: bool,
) -> Option<CodeByte> {
    // An error in the code after the block does not make the block wrong.
    let next = after.next().ok()??;
    let rest = lines.get(next.line)?.get(next.col..)?;
    starts_with_clause(rest, can_have_catch).then_some(next)
}

fn starts_with_clause(text: &str, can_have_catch: bool) -> bool {
    let keywords: &[&str] = if can_have_catch {
        &["else", "catch", "finally"]
    } else {
        &["else"]
    };
    keywords
        .iter()
        .any(|keyword| starts_with_token(text, keyword))
}

/// Whether only directives are between the block and a clause that belongs to it, so that the
/// clause is not there in every build.
fn has_clause_after_directive(
    lines: &[&str],
    mut after: CodeBytes<'_>,
    close_line: usize,
    can_have_catch: bool,
) -> bool {
    let mut directives = Directives::after(close_line);
    while let Ok(Some(found)) = after.next() {
        // An error says that the block itself is in a branch, which is fine here.
        if !directives.read(&after, found, 0).unwrap_or(true) {
            return directives.has_read_any()
                && lines
                    .get(found.line)
                    .and_then(|text| text.get(found.col..))
                    .is_some_and(|rest| starts_with_clause(rest, can_have_catch));
        }
    }
    false
}

/// Whether the rest of `line` opens a block or list that it does not close. The end of that one
/// would be cut off from its start.
fn opens_another_block(mut code: CodeBytes<'_>, line: usize) -> Result<bool, String> {
    let mut depth = 0_usize;
    while let Some(found) = code.next()?.filter(|found| found.line == line) {
        match found.byte {
            b'(' | b'[' | b'{' => depth = depth.saturating_add(1),
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(depth > 0)
}
