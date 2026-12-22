//! Attributes, decorators and doc comments in front of a declaration.

/// Token-level scanner advancing past leading attributes (`#[...]`, `#![...]`), `@decorator(...)`,
/// `///` doc comments, and `/** ... */` doc comments WITHOUT discarding declarations that appear
/// on the same line (e.g. `#[inline] fn first() {}`).
///
/// Returns `(line_idx, byte_col)` where the actual declaration starts.
pub(super) fn skip_leading_annotations(
    lines: &[&str],
    start_idx: usize,
    is_rust: bool,
) -> Result<(usize, usize), String> {
    let mut line_idx = start_idx;
    let mut col = 0usize;

    loop {
        let Some(&line) = lines.get(line_idx) else {
            return Err("leading attribute/comment has no following block".to_owned());
        };
        let bytes = line.as_bytes();
        while bytes.get(col).is_some_and(u8::is_ascii_whitespace) {
            col += 1;
        }
        if col >= bytes.len() {
            line_idx += 1;
            col = 0;
            continue;
        }
        let rest = line.get(col..).unwrap_or("");

        // Line doc-comment (`///` or `//!`) consumes rest of line.
        if rest.starts_with("///") || (is_rust && rest.starts_with("//!")) {
            line_idx += 1;
            col = 0;
            continue;
        }

        // Block doc-comment `/** ... */` consumes strictly up to its matching `*/`.
        if rest.starts_with("/**") {
            let mut cdepth = 1usize;
            col += 2;
            'doc: loop {
                let Some(&doc_line) = lines.get(line_idx) else {
                    return Err("unterminated doc comment".to_owned());
                };
                let doc_bytes = doc_line.as_bytes();
                while let Some(&cur) = doc_bytes.get(col) {
                    if is_rust && cur == b'/' && doc_bytes.get(col + 1) == Some(&b'*') {
                        cdepth += 1;
                        col += 2;
                    } else if cur == b'*' && doc_bytes.get(col + 1) == Some(&b'/') {
                        cdepth -= 1;
                        col += 2;
                        if cdepth == 0 {
                            break 'doc;
                        }
                    } else {
                        col += 1;
                    }
                }
                line_idx += 1;
                col = 0;
            }
            continue;
        }

        // Rust attribute `#[...]` / `#![...]` consumes strictly through its matching `]`.
        if is_rust && (rest.starts_with("#[") || rest.starts_with("#![")) {
            let bracket_start = if rest.starts_with("#![") {
                col + 2
            } else {
                col + 1
            };
            let mut bdepth = 1i32;
            col = bracket_start + 1;
            let mut in_str = false;
            'attr: loop {
                let Some(&attr_line) = lines.get(line_idx) else {
                    return Err("unterminated Rust attribute".to_owned());
                };
                let attr_bytes = attr_line.as_bytes();
                while let Some(&cur) = attr_bytes.get(col) {
                    if in_str {
                        if cur == b'\\' {
                            col += 2;
                            continue;
                        }
                        if cur == b'"' {
                            in_str = false;
                        }
                        col += 1;
                        continue;
                    }
                    match cur {
                        b'"' => {
                            in_str = true;
                            col += 1;
                        }
                        b'[' => {
                            bdepth += 1;
                            col += 1;
                        }
                        b']' => {
                            bdepth -= 1;
                            col += 1;
                            if bdepth == 0 {
                                break 'attr;
                            }
                        }
                        _ => col += 1,
                    }
                }
                line_idx += 1;
                col = 0;
            }
            continue;
        }

        // JS/TS/Java/Kotlin `@Decorator` or `@Decorator(...)`
        if !is_rust && rest.starts_with('@') {
            col += 1;
            while bytes
                .get(col)
                .is_some_and(|&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
            {
                col += 1;
            }
            if bytes.get(col) == Some(&b'(') {
                let mut pdepth = 1i32;
                col += 1;
                let mut in_str: Option<u8> = None;
                'dec: loop {
                    let Some(&arg_line) = lines.get(line_idx) else {
                        return Err("unterminated decorator arguments".to_owned());
                    };
                    let arg_bytes = arg_line.as_bytes();
                    while let Some(&cur) = arg_bytes.get(col) {
                        if let Some(quote) = in_str {
                            if cur == b'\\' {
                                col += 2;
                                continue;
                            }
                            if cur == quote {
                                in_str = None;
                            }
                            col += 1;
                            continue;
                        }
                        match cur {
                            b'"' | b'\'' | b'`' => {
                                in_str = Some(cur);
                                col += 1;
                            }
                            b'(' => {
                                pdepth += 1;
                                col += 1;
                            }
                            b')' => {
                                pdepth -= 1;
                                col += 1;
                                if pdepth == 0 {
                                    break 'dec;
                                }
                            }
                            _ => col += 1,
                        }
                    }
                    line_idx += 1;
                    col = 0;
                }
            }
            continue;
        }

        return Ok((line_idx, col));
    }
}
