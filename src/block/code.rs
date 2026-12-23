//! Reads the bytes of source code that are not in a comment, a string or a regular expression.
//!
//! Where the end of a string is not clear, reading stops with an error. A brace that is taken for
//! code by mistake, or missed, would put the end of a block on the wrong line.

use super::language::Language;

/// The preprocessor directives of C and C#.
const DIRECTIVES: [&str; 18] = [
    "define",
    "elif",
    "elifdef",
    "elifndef",
    "else",
    "endif",
    "endregion",
    "error",
    "if",
    "ifdef",
    "ifndef",
    "include",
    "line",
    "nullable",
    "pragma",
    "region",
    "undef",
    "warning",
];

/// One byte of code. The opening quote of a string stands for the whole string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CodeByte {
    pub(super) line: usize,
    pub(super) col: usize,
    pub(super) byte: u8,
    /// Whether an empty line comes between this byte and the one before it.
    pub(super) after_blank_line: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Code,
    BlockComment {
        depth: usize,
    },
    /// A string that ends on its line, unless the line ends with a backslash.
    Quoted(u8),
    /// A string that can have several lines and escapes, as `"…"` in Rust.
    LongString,
    /// A string without escapes that ends at `end`, as raw strings do.
    Raw {
        end: String,
    },
    TripleQuoted {
        escapes: bool,
    },
    /// A string of C# after `@`, where `""` stands for a quote.
    Verbatim,
    /// A template literal of JavaScript.
    Template,
}

/// Cursor over the code of a file.
#[derive(Debug, Clone)]
pub(super) struct CodeBytes<'a> {
    lines: &'a [&'a str],
    language: Language,
    line: usize,
    col: usize,
    mode: Mode,
    /// Open braces inside each `${…}` of the template literals around the cursor.
    interpolations: Vec<usize>,
    after_blank_line: bool,
    /// The last byte of code, for telling a regular expression from a division.
    previous: Option<u8>,
    /// Line and columns of the last word.
    word: (usize, usize, usize),
    /// For each open `(` in JavaScript, whether it holds the condition of an `if` or a loop.
    conditions: Vec<bool>,
    /// The entry of the last `)`, `None` if its `(` was not read.
    after_condition: Option<bool>,
}

impl<'a> CodeBytes<'a> {
    pub(super) fn new(lines: &'a [&'a str], language: Language, line: usize, col: usize) -> Self {
        Self {
            lines,
            language,
            line,
            col,
            mode: Mode::Code,
            interpolations: Vec::new(),
            after_blank_line: false,
            previous: None,
            word: (0, 0, 0),
            conditions: Vec::new(),
            after_condition: None,
        }
    }

    /// The next byte of code that is not white space, `None` at the end of the file.
    pub(super) fn next(&mut self) -> Result<Option<CodeByte>, String> {
        loop {
            let Some(&text) = self.lines.get(self.line) else {
                return if self.mode == Mode::Code && self.interpolations.is_empty() {
                    Ok(None)
                } else {
                    Err("a comment or string has no end".to_owned())
                };
            };
            let bytes = text.as_bytes();
            let Some(&byte) = bytes.get(self.col) else {
                // An escaped line end leaves the cursor behind the end of the line.
                if matches!(self.mode, Mode::Quoted(_)) && self.col == bytes.len() {
                    return Err(format!(
                        "line {} has a quote that is not closed",
                        self.line.saturating_add(1)
                    ));
                }
                self.after_blank_line |= self.mode == Mode::Code && text.trim().is_empty();
                self.next_line();
                continue;
            };
            if self.mode == Mode::Code {
                if let Some(found) = self.read_code(text, byte)? {
                    return Ok(Some(found));
                }
            } else {
                self.skip_text(bytes, byte);
            }
        }
    }

    /// Read until the bracket that closes one of the kind `open`, which was just read. Returns
    /// the closing byte.
    ///
    /// A block that begins or ends in only one branch of an `#if` has no clear end and is refused.
    pub(super) fn matching(&mut self, open: u8, close: u8) -> Result<CodeByte, String> {
        let mut depth = 1_usize;
        let mut directives = Directives::after(self.line);
        while let Some(found) = self.next()? {
            if directives.read(self, found, depth)? {
                continue;
            }
            if found.byte == open {
                depth = depth.saturating_add(1);
            } else if found.byte == close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    directives.expect_closed(found.line)?;
                    return Ok(found);
                }
            }
        }
        Err("unbalanced block delimiter before end of file".to_owned())
    }

    /// The name of the preprocessor directive whose `#` is `found`, and the last line of it.
    fn directive_at(&self, found: CodeByte) -> Option<(&'a str, usize)> {
        if found.byte != b'#' || !self.language.has_preprocessor() {
            return None;
        }
        let after = self
            .lines
            .get(found.line)?
            .get(found.col.saturating_add(1)..)?;
        let name = after
            .trim_start()
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .next()
            .filter(|name| DIRECTIVES.contains(name))?;
        Some((name, directive_end(self.lines, found.line, self.language)))
    }

    /// The last line of the directive whose `#` is `found`, if any text can follow its name, as in
    /// `#region Don't touch`.
    fn free_text_end(&self, text: &str, found: CodeByte) -> Option<usize> {
        let (name, end) = self.directive_at(found)?;
        let is_free_text = matches!(
            name,
            "region" | "endregion" | "error" | "warning" | "pragma"
        ) && text.get(..found.col)?.trim().is_empty();
        // In C, a comment that starts in a directive can end after it.
        let has_comment = self.language == Language::CFamily
            && self
                .lines
                .iter()
                .take(end.saturating_add(1))
                .skip(found.line)
                .any(|line| line.contains("/*"));
        (is_free_text && !has_comment).then_some(end)
    }

    fn next_line(&mut self) {
        self.line = self.line.saturating_add(1);
        self.col = 0;
    }

    fn advance(&mut self, bytes: usize) {
        self.col = self.col.saturating_add(bytes);
    }

    /// Read one token of code. Returns nothing for what the caller does not have to see.
    fn read_code(&mut self, text: &str, byte: u8) -> Result<Option<CodeByte>, String> {
        let rest = text.as_bytes().get(self.col..).unwrap_or_default();
        if byte.is_ascii_whitespace() {
            self.advance(1);
            return Ok(None);
        }
        if self.is_line_comment(text, rest) {
            self.next_line();
            return Ok(None);
        }
        if self.language == Language::JavaScript
            && rest.starts_with(b"//")
            && rest.iter().any(|byte| b"(){}[]\"'`*".contains(byte))
        {
            return Err(format!(
                "`//` on line {} can start a comment or belong to a text",
                self.line.saturating_add(1)
            ));
        }
        if self.language != Language::HashComments && rest.starts_with(b"/*") {
            self.mode = Mode::BlockComment { depth: 1 };
            self.advance(2);
            return Ok(None);
        }
        if self.is_heredoc(rest) {
            return Err(format!(
                "line {} starts a here-document",
                self.line.saturating_add(1)
            ));
        }

        let found = CodeByte {
            line: self.line,
            col: self.col,
            byte,
            after_blank_line: self.after_blank_line,
        };
        if let Some((mode, length)) = self.string_start(text, rest) {
            self.mode = mode;
            self.advance(length);
        } else if let Some(end) = self.free_text_end(text, found) {
            self.line = end;
            self.col = self.lines.get(end).map_or(0, |last| last.len());
        } else {
            let length = self.token_length(text, rest)?;
            self.track_word(byte);
            self.track_condition(byte);
            self.advance(length);
        }
        self.previous = Some(byte);

        if let Some(depth) = self.interpolations.last_mut() {
            match byte {
                b'{' => *depth = depth.saturating_add(1),
                b'}' if *depth == 0 => {
                    self.interpolations.pop();
                    self.mode = Mode::Template;
                }
                b'}' => *depth = depth.saturating_sub(1),
                _ => {}
            }
            return Ok(None);
        }
        self.after_blank_line = false;
        Ok(Some(found))
    }

    fn is_line_comment(&self, text: &str, rest: &[u8]) -> bool {
        let before = self
            .col
            .checked_sub(1)
            .and_then(|col| text.as_bytes().get(col).copied());
        if rest.starts_with(b"//") && self.language.has_slash_comments() {
            return match self.language {
                // `url(https://…)`
                Language::Scss => before != Some(b':'),
                // `<a>https://…</a>` and `<b>// text</b>`
                Language::JavaScript => !matches!(before, Some(b':' | b'>')),
                _ => true,
            };
        }
        if rest.starts_with(b"#") && self.language.has_hash_comments() {
            return before.is_none_or(|before| before.is_ascii_whitespace() || before == b';')
                && !(self.language == Language::Php && rest.starts_with(b"#["));
        }
        self.language == Language::Zig && rest.starts_with(br"\\")
    }

    /// Whether `rest` starts a here-document, whose text can hold any brace.
    fn is_heredoc(&self, rest: &[u8]) -> bool {
        match self.language {
            Language::Php => rest.starts_with(b"<<<"),
            Language::HashComments => {
                let Some(after) = rest.strip_prefix(b"<<") else {
                    return false;
                };
                let after = after
                    .strip_prefix(b"-")
                    .or_else(|| after.strip_prefix(b"~"))
                    .unwrap_or(after);
                let word = after.trim_ascii_start();
                match word {
                    [b'"' | b'\'' | b'_' | b'A'..=b'Z', ..] => true,
                    [first, ..] => word.len() == after.len() && first.is_ascii_lowercase(),
                    [] => false,
                }
            }
            _ => false,
        }
    }

    /// If a string starts here, how it goes on and the length of its start.
    fn string_start(&self, text: &str, rest: &[u8]) -> Option<(Mode, usize)> {
        let word_before = self.word_before(text);
        match (self.language, *rest.first()?) {
            (Language::Rust, b'b' | b'c' | b'r') if word_before.is_empty() => rust_raw_string(rest),
            (Language::Rust, b'"') => Some((Mode::LongString, 1)),
            // Lifetimes and character literals are handled as tokens.
            (Language::Rust, b'\'') => None,
            (Language::CFamily, b'R') if matches!(word_before, "" | "L" | "U" | "u" | "u8") => {
                cpp_raw_string(text.get(self.col..)?)
            }
            // `1'000'000`
            (Language::CFamily, b'\'')
                if word_before.starts_with(|ch: char| ch.is_ascii_digit()) =>
            {
                None
            }
            (Language::CSharp, b'@') if rest.starts_with(b"@\"") => Some((Mode::Verbatim, 2)),
            (Language::CSharp, b'@') if rest.starts_with(b"@$\"") => Some((Mode::Verbatim, 3)),
            (language, b'"') if language.has_triple_quotes() && rest.starts_with(b"\"\"\"") => {
                let escapes = matches!(language, Language::Java | Language::Swift);
                Some((Mode::TripleQuoted { escapes }, 3))
            }
            (Language::Go, b'`') => Some((
                Mode::Raw {
                    end: "`".to_owned(),
                },
                1,
            )),
            (Language::JavaScript, b'`') => Some((Mode::Template, 1)),
            (_, quote @ (b'"' | b'\'' | b'`')) => Some((Mode::Quoted(quote), 1)),
            _ => None,
        }
    }

    /// The length of a token that is no string. It is 1, except for tokens that can hold a brace
    /// or a quote.
    fn token_length(&self, text: &str, rest: &[u8]) -> Result<usize, String> {
        let token = text.get(self.col..).unwrap_or_default();
        Ok(match (self.language, rest) {
            (Language::Rust, [b'\'', ..]) => rust_char_literal(token).unwrap_or(1),
            (Language::HashComments, [b'\\', _, ..]) => 2,
            (Language::JavaScript, [b'/', ..]) => match self.regex_can_start() {
                Some(true) => regex_literal(rest).unwrap_or(1),
                None if changes_as_regex(rest) => {
                    return Err(format!(
                        "`/` on line {} can start a regular expression or be a division",
                        self.line.saturating_add(1)
                    ));
                }
                _ => 1,
            },
            _ => 1,
        })
    }

    /// The word that ends right before the cursor.
    fn word_before<'t>(&self, text: &'t str) -> &'t str {
        let (line, start, end) = self.word;
        if line == self.line && end == self.col {
            text.get(start..end).unwrap_or_default()
        } else {
            ""
        }
    }

    /// The last word, which other code can follow.
    fn last_word(&self) -> &'a str {
        let (line, start, end) = self.word;
        self.lines
            .get(line)
            .and_then(|text| text.get(start..end))
            .unwrap_or_default()
    }

    /// Remember for each pair of parentheses whether a statement comes after it, and not an
    /// operator.
    fn track_condition(&mut self, byte: u8) {
        if self.language != Language::JavaScript {
            return;
        }
        match byte {
            b'(' => {
                let (line, start, _) = self.word;
                let is_member = self
                    .lines
                    .get(line)
                    .and_then(|text| text.get(..start))
                    .is_some_and(|before| before.ends_with('.'));
                let is_condition = self.previous.is_some_and(is_word_byte)
                    && matches!(self.last_word(), "if" | "while" | "for" | "with")
                    && !is_member;
                self.conditions.push(is_condition);
            }
            b')' => self.after_condition = self.conditions.pop(),
            _ => {}
        }
    }

    fn track_word(&mut self, byte: u8) {
        if !is_word_byte(byte) {
            return;
        }
        let (line, start, end) = self.word;
        let next = self.col.saturating_add(1);
        self.word = if line == self.line && end == self.col && start < end {
            (line, start, next)
        } else {
            (self.line, self.col, next)
        };
    }

    /// Whether a `/` at the cursor can start a regular expression: an operator or the start of an
    /// expression comes before it, and not a value. `None` if that is not clear.
    fn regex_can_start(&self) -> Option<bool> {
        let Some(previous) = self.previous else {
            return Some(true);
        };
        if is_word_byte(previous) {
            return Some(matches!(
                self.last_word(),
                "return"
                    | "typeof"
                    | "case"
                    | "in"
                    | "of"
                    | "do"
                    | "else"
                    | "void"
                    | "delete"
                    | "throw"
                    | "new"
                    | "await"
                    | "yield"
                    | "instanceof"
            ));
        }
        match previous {
            // `if (a) /b/.test(c)` or `(a + b) / c`
            b')' => self.after_condition,
            // The end of a block, of an object or of an expression in JSX.
            b'}' => None,
            // `<` is left out for the closing tags of JSX.
            b'(' | b',' | b'=' | b':' | b'[' | b'!' | b'&' | b'|' | b'?' | b'{' | b';' | b'+'
            | b'-' | b'*' | b'%' | b'~' | b'^' | b'>' => Some(true),
            _ => Some(false),
        }
    }

    /// Go on in a comment or string.
    fn skip_text(&mut self, bytes: &[u8], byte: u8) {
        let rest = bytes.get(self.col..).unwrap_or_default();
        let (length, ends) = match &mut self.mode {
            Mode::Code => (0, true),
            Mode::BlockComment { depth } => {
                if self.language.has_nested_comments() && rest.starts_with(b"/*") {
                    *depth = depth.saturating_add(1);
                    (2, false)
                } else if rest.starts_with(b"*/") {
                    *depth = depth.saturating_sub(1);
                    (2, *depth == 0)
                } else {
                    (1, false)
                }
            }
            Mode::Quoted(_)
            | Mode::LongString
            | Mode::Template
            | Mode::TripleQuoted { escapes: true }
                if byte == b'\\' =>
            {
                (2, false)
            }
            Mode::Quoted(quote) => (1, byte == *quote),
            Mode::Raw { end } if rest.starts_with(end.as_bytes()) => (end.len(), true),
            Mode::TripleQuoted { .. } if rest.starts_with(b"\"\"\"") => {
                // Quotes that touch the end belong to the string.
                (rest.iter().take_while(|&&next| next == b'"').count(), true)
            }
            Mode::Verbatim if rest.starts_with(b"\"\"") => (2, false),
            Mode::LongString | Mode::Verbatim => (1, byte == b'"'),
            Mode::Template if rest.starts_with(b"${") => {
                self.interpolations.push(0);
                self.previous = Some(b'{');
                (2, true)
            }
            Mode::Template if byte == b'`' => {
                self.previous = Some(b'`');
                (1, true)
            }
            Mode::Template | Mode::Raw { .. } | Mode::TripleQuoted { .. } => (1, false),
        };
        if ends {
            self.mode = Mode::Code;
        }
        self.advance(length);
    }
}

/// The last line of the directive on `line`. In C, a backslash at the end of a line continues it.
pub(super) fn directive_end(lines: &[&str], line: usize, language: Language) -> usize {
    if language == Language::CSharp {
        return line;
    }
    let continued = lines
        .iter()
        .skip(line)
        .take_while(|text| text.ends_with('\\'))
        .count();
    line.saturating_add(continued)
}

/// What a byte belongs to.
pub(super) enum Part<'a> {
    Code,
    /// The `#` of the directive with this name.
    Directive(&'a str),
    /// The rest of a directive.
    DirectiveText,
}

/// The preprocessor directives of a stretch of code. Their text is not code, and what is between
/// them can be missing when the program is built.
pub(super) struct Directives {
    /// Line of the last byte. A directive is the first code on its line.
    previous_line: usize,
    /// Last line of the last directive.
    end: Option<usize>,
    /// Open brackets at each `#if` that has no `#endif` yet.
    depths_at_if: Vec<usize>,
}

impl Directives {
    /// For the code that follows a byte on `line`.
    pub(super) fn after(line: usize) -> Self {
        Self {
            previous_line: line,
            end: None,
            depths_at_if: Vec::new(),
        }
    }

    /// What `found`, the next byte of `code`, belongs to.
    pub(super) fn part<'a>(&mut self, code: &CodeBytes<'a>, found: CodeByte) -> Part<'a> {
        let is_first = found.line != self.previous_line;
        self.previous_line = found.line;
        if self.end.is_some_and(|end| found.line <= end) {
            return Part::DirectiveText;
        }
        let Some((name, end)) = code.directive_at(found).filter(|_| is_first) else {
            return Part::Code;
        };
        self.end = Some(end);
        Part::Directive(name)
    }

    /// Whether `found`, the next byte of `code`, belongs to a directive. `depth` is the number of
    /// open brackets before it.
    ///
    /// Every branch has to leave as many brackets open as there were at its `#if`. Only then are
    /// the brackets the same in every build.
    pub(super) fn read(
        &mut self,
        code: &CodeBytes<'_>,
        found: CodeByte,
        depth: usize,
    ) -> Result<bool, String> {
        let name = match self.part(code, found) {
            Part::Code => return Ok(false),
            Part::DirectiveText => return Ok(true),
            Part::Directive(name) => name,
        };
        let is_clear = match name {
            "if" | "ifdef" | "ifndef" => {
                self.depths_at_if.push(depth);
                true
            }
            "else" | "elif" | "elifdef" | "elifndef" => self.depths_at_if.last() == Some(&depth),
            "endif" => self.depths_at_if.pop() == Some(depth),
            _ => true,
        };
        if is_clear {
            Ok(true)
        } else {
            Err(split_by_directive(found.line))
        }
    }

    /// Refuse a bracket on `line` if it is in a branch that began after the start.
    pub(super) fn expect_closed(&self, line: usize) -> Result<(), String> {
        if self.depths_at_if.is_empty() {
            Ok(())
        } else {
            Err(split_by_directive(line))
        }
    }
}

fn split_by_directive(line: usize) -> String {
    format!(
        "a preprocessor condition splits the block at line {}",
        line.saturating_add(1)
    )
}

const fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

/// `r"…"`, `r#"…"#` and the same with the prefix `b` or `c`.
fn rust_raw_string(rest: &[u8]) -> Option<(Mode, usize)> {
    let after_prefix = match rest {
        [b'b' | b'c', after @ ..] => after,
        _ => rest,
    };
    let after_r = after_prefix.strip_prefix(b"r")?;
    let hashes = after_r.iter().take_while(|&&byte| byte == b'#').count();
    let start = rest.iter().position(|&byte| byte == b'"')?;
    (after_r.get(hashes) == Some(&b'"')).then(|| {
        (
            Mode::Raw {
                end: format!("\"{}", "#".repeat(hashes)),
            },
            start.saturating_add(1),
        )
    })
}

/// `R"name(…)name"`
fn cpp_raw_string(token: &str) -> Option<(Mode, usize)> {
    let after = token.strip_prefix("R\"")?;
    let name = after.get(..after.find('(')?)?;
    if name.len() > 16
        || name.contains(|ch: char| matches!(ch, '"' | '\\' | ')') || ch.is_whitespace())
    {
        return None;
    }
    Some((
        Mode::Raw {
            end: format!("){name}\""),
        },
        name.len().saturating_add(3),
    ))
}

/// The length of a character literal such as `'{'` or `'\u{7d}'`, `None` for a lifetime.
fn rust_char_literal(token: &str) -> Option<usize> {
    let after = token.strip_prefix('\'')?;
    let mut chars = after.char_indices();
    let (_, first) = chars.next()?;
    let close = if first == '\\' {
        chars.next()?;
        // The longest escape is `\u{10FFFF}`.
        chars.take(12).find(|&(_, ch)| ch == '\'')?.0
    } else {
        chars.next().filter(|&(_, ch)| ch == '\'')?.0
    };
    // The opening quote is not in `after`, and the closing one belongs to the literal.
    Some(close.saturating_add(2))
}

/// Whether the `/` at the start of `rest` would hide a bracket or quote from the code around it if
/// it started a regular expression.
fn changes_as_regex(rest: &[u8]) -> bool {
    let Some(length) = regex_literal(rest) else {
        return false;
    };
    let text = rest.get(1..length.saturating_sub(1)).unwrap_or_default();
    // `/>` ends a tag, and a second `/` that starts a comment ends no regular expression.
    !text.starts_with(b">") && !matches!(rest.get(length), Some(b'/' | b'*')) && !is_balanced(text)
}

/// Whether all brackets and strings that `text` opens or closes are complete in it.
fn is_balanced(text: &[u8]) -> bool {
    let mut depth = 0_usize;
    let mut quote = None;
    let mut bytes = text.iter();
    while let Some(&byte) = bytes.next() {
        match (byte, quote) {
            (b'\\', Some(_)) => {
                bytes.next();
            }
            (_, Some(open)) if byte == open => quote = None,
            (b'"' | b'\'' | b'`', None) => quote = Some(byte),
            (b'(' | b'[' | b'{', None) => depth = depth.saturating_add(1),
            (b')' | b']' | b'}', None) => {
                let Some(outer) = depth.checked_sub(1) else {
                    return false;
                };
                depth = outer;
            }
            _ => {}
        }
    }
    depth == 0 && quote.is_none()
}

/// The length of a regular expression without its flags, `None` if it does not end on the line.
fn regex_literal(rest: &[u8]) -> Option<usize> {
    let mut in_class = false;
    let mut escaped = false;
    for (index, &byte) in rest.iter().enumerate().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => return Some(index.saturating_add(1)),
            _ => {}
        }
    }
    None
}
