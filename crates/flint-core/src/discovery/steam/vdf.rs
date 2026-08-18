//! Valve's key-values text format.
//!
//! Steam stores its library index and per-app manifests in it. The grammar is small enough that
//! a parser is cheaper than a dependency: quoted strings, nested braces, `//` comments, and
//! nothing else.
//!
//! ```text
//! "AppState"
//! {
//!     "appid"    "730"
//!     "name"     "Counter-Strike 2"
//!     "UserConfig"
//!     {
//!         "language"   "english"
//!     }
//! }
//! ```
//!
//! Keys are compared case-insensitively. Steam is not consistent about casing across versions —
//! `installdir` and `InstallDir` both appear in the wild — and a case-sensitive lookup would
//! turn a cosmetic change in Steam into a silently empty library.

use std::collections::BTreeMap;

/// A value in a key-values document: either a string or a nested block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Block(Block),
}

/// A nested block, keyed by lowercased key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    entries: BTreeMap<String, Value>,
}

impl Block {
    /// The string at `key`, or `None` if it is missing or is a nested block.
    #[must_use]
    pub fn string(&self, key: &str) -> Option<&str> {
        match self.entries.get(&key.to_ascii_lowercase())? {
            Value::String(value) => Some(value),
            Value::Block(_) => None,
        }
    }

    /// The block at `key`, or `None` if it is missing or is a string.
    #[must_use]
    pub fn block(&self, key: &str) -> Option<&Block> {
        match self.entries.get(&key.to_ascii_lowercase())? {
            Value::Block(block) => Some(block),
            Value::String(_) => None,
        }
    }

    /// Every entry, in key order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("unexpected end of input")]
    UnexpectedEnd,

    #[error("unexpected '}}' with no open block")]
    UnbalancedClose,

    #[error("a block was opened but never closed")]
    UnclosedBlock,

    #[error("a value was expected but '{found}' was found")]
    UnexpectedToken { found: String },
}

/// Parses a whole document.
///
/// The result is a synthetic root block holding the document's top-level keys — Steam's files
/// each have exactly one (`"libraryfolders"`, `"AppState"`), but nothing here depends on that.
pub fn parse(text: &str) -> Result<Block, ParseError> {
    let mut tokens = Tokenizer::new(text);
    let mut root = Block::default();

    while let Some(token) = tokens.next_token()? {
        match token {
            Token::String(key) => {
                let value = parse_value(&mut tokens)?;
                root.entries.insert(key.to_ascii_lowercase(), value);
            }
            Token::Close => return Err(ParseError::UnbalancedClose),
            Token::Open => {
                return Err(ParseError::UnexpectedToken {
                    found: "{".to_owned(),
                });
            }
        }
    }

    Ok(root)
}

fn parse_value(tokens: &mut Tokenizer<'_>) -> Result<Value, ParseError> {
    match tokens.next_token()?.ok_or(ParseError::UnexpectedEnd)? {
        Token::String(value) => Ok(Value::String(value)),
        Token::Open => Ok(Value::Block(parse_block(tokens)?)),
        Token::Close => Err(ParseError::UnexpectedToken {
            found: "}".to_owned(),
        }),
    }
}

fn parse_block(tokens: &mut Tokenizer<'_>) -> Result<Block, ParseError> {
    let mut block = Block::default();

    loop {
        match tokens.next_token()?.ok_or(ParseError::UnclosedBlock)? {
            Token::Close => return Ok(block),
            Token::String(key) => {
                let value = parse_value(tokens)?;
                block.entries.insert(key.to_ascii_lowercase(), value);
            }
            Token::Open => {
                return Err(ParseError::UnexpectedToken {
                    found: "{".to_owned(),
                });
            }
        }
    }
}

enum Token {
    String(String),
    Open,
    Close,
}

struct Tokenizer<'a> {
    rest: &'a str,
}

impl<'a> Tokenizer<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: text }
    }

    fn next_token(&mut self) -> Result<Option<Token>, ParseError> {
        loop {
            self.rest = self.rest.trim_start();

            // Steam writes `//` comments into some files by hand.
            if let Some(after) = self.rest.strip_prefix("//") {
                self.rest = after.find('\n').map_or("", |end| &after[end..]);
                continue;
            }

            let mut chars = self.rest.chars();
            return match chars.next() {
                None => Ok(None),
                Some('{') => {
                    self.rest = chars.as_str();
                    Ok(Some(Token::Open))
                }
                Some('}') => {
                    self.rest = chars.as_str();
                    Ok(Some(Token::Close))
                }
                Some('"') => self.quoted_string(chars.as_str()).map(Some),
                // Unquoted tokens are legal in the format and appear in older files.
                Some(_) => {
                    let end = self
                        .rest
                        .find(|c: char| c.is_whitespace() || c == '{' || c == '}')
                        .unwrap_or(self.rest.len());
                    let (token, rest) = self.rest.split_at(end);
                    self.rest = rest;
                    Ok(Some(Token::String(token.to_owned())))
                }
            };
        }
    }

    fn quoted_string(&mut self, body: &'a str) -> Result<Token, ParseError> {
        let mut value = String::new();
        let mut chars = body.chars();

        while let Some(current) = chars.next() {
            match current {
                '"' => {
                    self.rest = chars.as_str();
                    return Ok(Token::String(value));
                }
                '\\' => {
                    // Paths are the reason this matters: every value in `libraryfolders.vdf` is
                    // a Windows path with doubled backslashes.
                    match chars.next().ok_or(ParseError::UnexpectedEnd)? {
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        escaped => value.push(escaped),
                    }
                }
                other => value.push(other),
            }
        }

        Err(ParseError::UnexpectedEnd)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn parses_a_nested_document() {
        let block = parse(
            r#"
            "AppState"
            {
                "appid"     "730"
                "name"      "Counter-Strike 2"
                "UserConfig"
                {
                    "language"  "english"
                }
            }
            "#,
        )
        .expect("should parse");

        let state = block.block("appstate").expect("AppState should be a block");
        assert_eq!(state.string("appid"), Some("730"));
        assert_eq!(state.string("name"), Some("Counter-Strike 2"));
        assert_eq!(
            state
                .block("userconfig")
                .and_then(|config| config.string("language")),
            Some("english")
        );
    }

    /// Steam has changed the casing of these keys between versions; a case-sensitive lookup
    /// would turn that into an empty library rather than a visible failure.
    #[test]
    fn keys_are_matched_without_regard_to_case() {
        let block = parse(r#""AppState" { "InstallDir" "Half-Life" }"#).expect("should parse");
        let state = block.block("APPSTATE").expect("should find the block");

        assert_eq!(state.string("installdir"), Some("Half-Life"));
        assert_eq!(state.string("InstallDir"), Some("Half-Life"));
    }

    #[test]
    fn escaped_backslashes_in_paths_are_unescaped() {
        let block = parse(r#""path" "D:\\SteamLibrary\\steamapps""#).expect("should parse");

        assert_eq!(block.string("path"), Some(r"D:\SteamLibrary\steamapps"));
    }

    #[test]
    fn comments_are_ignored() {
        let block = parse(
            r#"
            // a note Valve left behind
            "key" "value" // and a trailing one
            "#,
        )
        .expect("should parse");

        assert_eq!(block.string("key"), Some("value"));
    }

    #[test]
    fn a_string_read_as_a_block_yields_nothing_rather_than_a_wrong_answer() {
        let block = parse(r#""key" "value""#).expect("should parse");

        assert_eq!(block.block("key"), None);
        assert_eq!(block.string("missing"), None);
    }

    #[test]
    fn an_unclosed_block_is_an_error() {
        assert_eq!(
            parse(r#""AppState" { "appid" "730""#),
            Err(ParseError::UnclosedBlock)
        );
    }

    #[test]
    fn a_stray_close_brace_is_an_error() {
        assert_eq!(parse("}"), Err(ParseError::UnbalancedClose));
    }

    #[test]
    fn an_unterminated_string_is_an_error() {
        assert_eq!(
            parse(r#""key" "unterminated"#),
            Err(ParseError::UnexpectedEnd)
        );
    }

    #[test]
    fn a_real_library_index_yields_its_paths() {
        let block = parse(
            r#"
            "libraryfolders"
            {
                "0"
                {
                    "path"      "C:\\Program Files (x86)\\Steam"
                    "apps"
                    {
                        "228980"    "250250473"
                    }
                }
                "1"
                {
                    "path"      "D:\\SteamLibrary"
                    "apps"      { "730" "71618803465" }
                }
            }
            "#,
        )
        .expect("should parse");

        let folders = block.block("libraryfolders").expect("should be a block");
        let paths: Vec<_> = folders
            .entries()
            .filter_map(|(_, value)| match value {
                Value::Block(folder) => folder.string("path"),
                Value::String(_) => None,
            })
            .collect();

        assert_eq!(paths, [r"C:\Program Files (x86)\Steam", r"D:\SteamLibrary"]);
    }
}
