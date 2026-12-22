//! Attributes, decorators and doc comments in front of a declaration.

use super::{code::CodeBytes, language::Language};

/// The line and column where the declaration starts that the annotations from `start_idx` on
/// belong to. It can start on the line of the last annotation, as in `#[inline] fn first() {}`.
pub(super) fn skip_leading_annotations(
    lines: &[&str],
    start_idx: usize,
    language: Language,
) -> Result<(usize, usize), String> {
    let start_line = lines.get(start_idx).copied().unwrap_or("").trim_start();
    if language == Language::Rust
        && ["//!", "/*!", "#!["]
            .iter()
            .any(|inner| start_line.starts_with(inner))
    {
        return Err("it describes the item or file around it, not the next item".to_owned());
    }

    let mut code = CodeBytes::new(lines, language, start_idx, 0);
    loop {
        let Some(found) = code.next()? else {
            return Err("leading attribute/comment has no following block".to_owned());
        };
        if found.after_blank_line {
            return Err("an empty line separates it from the next statement".to_owned());
        }
        let mut after = found.col.saturating_add(1);
        let text = lines.get(found.line).copied().unwrap_or("");
        let rest = text.get(after..).unwrap_or("");
        let (open, close) = match (language, found.byte) {
            (Language::Rust, b'#') if rest.starts_with('[') => (b'[', b']'),
            (Language::Rust, _) => return Ok((found.line, found.col)),
            (_, b'@') => {
                let name = rest
                    .bytes()
                    .take_while(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
                    .count();
                after = after.saturating_add(name);
                if !text.get(after..).unwrap_or("").starts_with('(') {
                    code = CodeBytes::new(lines, language, found.line, after);
                    continue;
                }
                (b'(', b')')
            }
            _ => return Ok((found.line, found.col)),
        };
        code = CodeBytes::new(lines, language, found.line, after.saturating_add(1));
        let end = code.matching(open, close)?;
        code = CodeBytes::new(lines, language, end.line, end.col.saturating_add(1));
    }
}
