//! A small POSIX-shell word splitter for pasted commands (cURL from browser
//! devtools, docs and terminals).
//!
//! It understands what those commands use: whitespace, `\` escapes and line
//! continuations (`\` before a newline, also `\r\n`), `'single'` and
//! `"double"` quotes, bash's `$'ANSI-C'` quotes (Chrome's "Copy as cURL
//! (bash)" uses them for bodies with quotes or newlines) and `#` comments.
//! Shell variables (`$TOKEN`, `${TOKEN}`) outside single quotes become
//! `{{TOKEN}}` placeholders, so a docs snippet's credentials become
//! Dispatcher variables. Nothing is executed: `$(...)` and backticks stay as
//! literal text, and an unquoted `|`, `;`, `&`, `<` or `>` ends the command.
//!
//! Hand-written rather than a shell-words crate: none handles `$'...'`, and
//! the variable rewrite needs the quoting context.

/// The words of one command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Split {
    /// The words, unquoted.
    pub words: Vec<String>,
    /// Shell variables turned into `{{name}}` placeholders, in order of
    /// first appearance.
    pub variables: Vec<String>,
    /// Things that were not interpreted (command substitution, a pipeline
    /// cut off, ...).
    pub warnings: Vec<String>,
}

/// Why a command can't be split.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShellError {
    /// A quote is never closed.
    #[error("unterminated {0} quote")]
    UnterminatedQuote(&'static str),
}

/// Splits `input` into words.
pub fn split(input: &str) -> Result<Split, ShellError> {
    let mut s = Splitter {
        chars: input.chars().collect(),
        pos: 0,
        out: Split::default(),
        word: String::new(),
        in_word: false,
    };
    s.run()?;
    Ok(s.out)
}

struct Splitter {
    chars: Vec<char>,
    pos: usize,
    out: Split,
    word: String,
    in_word: bool,
}

impl Splitter {
    fn peek(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn finish_word(&mut self) {
        if self.in_word {
            self.out.words.push(std::mem::take(&mut self.word));
            self.in_word = false;
        }
    }

    fn warn(&mut self, message: String) {
        if !self.out.warnings.contains(&message) {
            self.out.warnings.push(message);
        }
    }

    fn run(&mut self) -> Result<(), ShellError> {
        while let Some(c) = self.peek(0) {
            match c {
                ' ' | '\t' | '\n' | '\r' => {
                    self.finish_word();
                    self.pos += 1;
                }
                '\\' => self.backslash(),
                '\'' => {
                    self.pos += 1;
                    self.single_quoted()?;
                }
                '"' => {
                    self.pos += 1;
                    self.double_quoted()?;
                }
                '$' if self.peek(1) == Some('\'') => {
                    self.pos += 2;
                    self.ansi_c_quoted()?;
                }
                '$' => self.dollar(),
                '#' if !self.in_word => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                '|' | ';' | '&' | '<' | '>' => {
                    self.finish_word();
                    let rest: String = self.chars[self.pos..].iter().collect();
                    let rest = rest.trim();
                    if !rest.is_empty() {
                        let shown: String = rest.chars().take(40).collect();
                        self.warn(format!(
                            "only the first command is imported; ignored `{shown}`{}",
                            if rest.chars().count() > 40 { "…" } else { "" }
                        ));
                    }
                    self.pos = self.chars.len();
                }
                '`' => {
                    self.warn("command substitution (`...`) is not run; kept as text".into());
                    self.push(c);
                    self.pos += 1;
                }
                _ => {
                    self.push(c);
                    self.pos += 1;
                }
            }
        }
        self.finish_word();
        Ok(())
    }

    fn push(&mut self, c: char) {
        self.word.push(c);
        self.in_word = true;
    }

    /// An unquoted backslash: a line continuation or an escaped character.
    fn backslash(&mut self) {
        match (self.peek(1), self.peek(2)) {
            (Some('\n'), _) => self.pos += 2,
            (Some('\r'), Some('\n')) => self.pos += 3,
            (Some(next), _) => {
                self.push(next);
                self.pos += 2;
            }
            (None, _) => self.pos += 1,
        }
    }

    fn single_quoted(&mut self) -> Result<(), ShellError> {
        self.in_word = true;
        loop {
            match self.peek(0) {
                None => return Err(ShellError::UnterminatedQuote("single")),
                Some('\'') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(c) => {
                    self.word.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn double_quoted(&mut self) -> Result<(), ShellError> {
        self.in_word = true;
        loop {
            match self.peek(0) {
                None => return Err(ShellError::UnterminatedQuote("double")),
                Some('"') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some('\\') => match self.peek(1) {
                    Some('\n') => self.pos += 2,
                    Some('\r') if self.peek(2) == Some('\n') => self.pos += 3,
                    Some(c @ ('$' | '`' | '"' | '\\')) => {
                        self.word.push(c);
                        self.pos += 2;
                    }
                    _ => {
                        self.word.push('\\');
                        self.pos += 1;
                    }
                },
                Some('$') => self.dollar(),
                Some('`') => {
                    self.warn("command substitution (`...`) is not run; kept as text".into());
                    self.word.push('`');
                    self.pos += 1;
                }
                Some(c) => {
                    self.word.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// `$'...'`, with the escapes bash's ANSI-C quoting supports.
    fn ansi_c_quoted(&mut self) -> Result<(), ShellError> {
        self.in_word = true;
        loop {
            match self.peek(0) {
                None => return Err(ShellError::UnterminatedQuote("$'...'")),
                Some('\'') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some('\\') => {
                    self.pos += 1;
                    self.ansi_c_escape();
                }
                Some(c) => {
                    self.word.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// One escape after the backslash (already consumed).
    fn ansi_c_escape(&mut self) {
        let Some(c) = self.peek(0) else {
            self.word.push('\\');
            return;
        };
        self.pos += 1;
        let simple = match c {
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            'e' | 'E' => Some('\u{1b}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\u{b}'),
            '\\' | '\'' | '"' | '?' => Some(c),
            _ => None,
        };
        if let Some(simple) = simple {
            self.word.push(simple);
            return;
        }
        let (radix, max) = match c {
            '0'..='7' => {
                // The first digit is already consumed: back up and read up to three.
                self.pos -= 1;
                (8, 3)
            }
            'x' => (16, 2),
            'u' => (16, 4),
            'U' => (16, 8),
            _ => {
                self.word.push('\\');
                self.word.push(c);
                return;
            }
        };
        let mut value = 0u32;
        let mut digits = 0;
        while digits < max
            && let Some(d) = self.peek(0).and_then(|d| d.to_digit(radix))
        {
            value = value * radix + d;
            digits += 1;
            self.pos += 1;
        }
        if digits == 0 {
            // `\x` with no digits: bash keeps it.
            self.word.push('\\');
            self.word.push(c);
            return;
        }
        // Octal and `\x` escapes are bytes; bash emits them raw, which in a
        // UTF-8 word only makes sense for ASCII, so map them as code points.
        match char::from_u32(value) {
            Some(ch) => self.word.push(ch),
            None => self.word.push(char::REPLACEMENT_CHARACTER),
        }
    }

    /// `$NAME`, `${NAME}` or a literal `$` (unquoted or in double quotes).
    fn dollar(&mut self) {
        self.in_word = true;
        match self.peek(1) {
            Some('{') => {
                let start = self.pos + 2;
                let end = self.chars[start..].iter().position(|c| *c == '}');
                if let Some(len) = end {
                    let name: String = self.chars[start..start + len].iter().collect();
                    if is_shell_name(&name) {
                        self.variable(&name);
                        self.pos = start + len + 1;
                        return;
                    }
                }
                self.word.push('$');
                self.pos += 1;
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let start = self.pos + 1;
                let len = self.chars[start..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                    .count();
                let name: String = self.chars[start..start + len].iter().collect();
                self.variable(&name);
                self.pos = start + len;
            }
            Some('(') => {
                self.warn("command substitution ($(...)) is not run; kept as text".into());
                self.word.push('$');
                self.pos += 1;
            }
            _ => {
                self.word.push('$');
                self.pos += 1;
            }
        }
    }

    fn variable(&mut self, name: &str) {
        self.word.push_str("{{");
        self.word.push_str(name);
        self.word.push_str("}}");
        if !self.out.variables.iter().any(|v| v == name) {
            self.out.variables.push(name.to_owned());
        }
    }
}

fn is_shell_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Quotes `word` for a POSIX shell: as is when it only has safe characters,
/// else in single quotes (a `'` inside becomes `'\''`).
pub fn quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.,/:@%+=^".contains(c));
    if safe {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(input: &str) -> Vec<String> {
        split(input).unwrap().words
    }

    #[test]
    fn splits_on_whitespace_and_joins_continuations() {
        assert_eq!(words("curl  -X\tPOST\n url"), ["curl", "-X", "POST", "url"]);
        assert_eq!(words("curl \\\n  -s \\\r\n  url"), ["curl", "-s", "url"]);
        assert_eq!(words("a\\ b c"), ["a b", "c"]);
        assert_eq!(words(""), Vec::<String>::new());
    }

    #[test]
    fn quotes() {
        assert_eq!(
            words(r#"'a "b"' "c 'd'" e'f'"g""#),
            [r#"a "b""#, "c 'd'", "efg"]
        );
        assert_eq!(words(r#""a\"b\\c\n""#), [r#"a"b\c\n"#]);
        assert_eq!(words("''"), [""]);
        assert_eq!(words(r"'it'\''s'"), ["it's"]);
        assert_eq!(
            split("'open").unwrap_err(),
            ShellError::UnterminatedQuote("single")
        );
        assert_eq!(
            split("\"open").unwrap_err(),
            ShellError::UnterminatedQuote("double")
        );
    }

    #[test]
    fn ansi_c_quotes() {
        assert_eq!(
            words(r#"$'{\"a\":\'b\'}\n\t\x41\101é\U0001F600'"#),
            ["{\"a\":'b'}\n\tAA\u{e9}\u{1F600}"]
        );
        assert_eq!(words(r"$'\q'"), [r"\q"]);
        assert_eq!(
            split("$'open").unwrap_err(),
            ShellError::UnterminatedQuote("$'...'")
        );
    }

    #[test]
    fn variables_become_placeholders_outside_single_quotes() {
        let s = split(r#"-H "Authorization: Bearer $TOKEN" ${BASE}/x '$KEEP' $ 5$"#).unwrap();
        assert_eq!(
            s.words,
            [
                "-H",
                "Authorization: Bearer {{TOKEN}}",
                "{{BASE}}/x",
                "$KEEP",
                "$",
                "5$"
            ]
        );
        assert_eq!(s.variables, ["TOKEN", "BASE"]);
    }

    #[test]
    fn stops_at_shell_operators_and_skips_comments() {
        let s = split("curl url | jq . && echo done").unwrap();
        assert_eq!(s.words, ["curl", "url"]);
        assert_eq!(s.warnings.len(), 1);
        assert!(s.warnings[0].contains("jq"), "{:?}", s.warnings);
        assert_eq!(words("curl url # comment\n -s"), ["curl", "url", "-s"]);
        assert_eq!(words("a#b"), ["a#b"]);
        assert_eq!(words("'a|b'"), ["a|b"]);
    }

    #[test]
    fn command_substitution_is_kept_with_a_warning() {
        let s = split("curl \"$(cat t)\"").unwrap();
        assert_eq!(s.words, ["curl", "$(cat t)"]);
        assert_eq!(s.warnings.len(), 1);
    }

    #[test]
    fn quoting_round_trips() {
        for word in ["plain", "", "a b", "it's", "{{x}}", "a\nb", "$HOME", "\\"] {
            assert_eq!(words(&quote(word)), [word], "{word:?}");
        }
        assert_eq!(quote("https://x.io/a?b=1"), "'https://x.io/a?b=1'");
        assert_eq!(quote("-H"), "-H");
    }
}
