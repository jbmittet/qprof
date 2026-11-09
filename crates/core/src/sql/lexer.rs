//! The one SQL lexer shared by every heuristic in this crate (keyword checks,
//! placeholder replacement, table extraction, plan attribution), so they all
//! agree on what is code and what is a string, comment or quoted identifier.
//!
//! Lexical rules (MySQL and PostgreSQL, as seen in normalized statement text):
//! - comments: `-- …` to end of line, `/* … */`; `#` is *not* a comment
//!   (MySQL digests have no comments, and `#` is XOR in PostgreSQL);
//! - strings: `'…'` with `''` and, unless disabled, backslash escapes;
//!   PostgreSQL dollar quotes `$tag$…$tag$`;
//! - quoted identifiers: `` `…` `` and `"…"`, with doubled-quote escapes
//!   (`[` is array syntax in PostgreSQL, not a quote);
//! - an unterminated string, comment or quote runs to the end of the text.

/// A byte range of the statement text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// Unquoted word: keyword or identifier.
    Word,
    QuotedIdent,
    Symbol,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Upper-cased text for words; the unquoted name for quoted identifiers.
    pub(crate) upper: Option<String>,
    pub(crate) kind: TokenKind,
    /// Parenthesis nesting depth (a `(` and its matching `)` share a depth).
    pub(crate) depth: usize,
}

impl Token {
    /// The identifier or symbol as written (case preserved, quotes removed).
    pub(crate) fn value(&self, sql: &str) -> String {
        match self.kind {
            TokenKind::QuotedIdent => self.upper.clone().unwrap_or_default(),
            TokenKind::Word | TokenKind::Symbol => sql[self.start..self.end].to_string(),
        }
    }

    pub(crate) fn is_word(&self, upper: &str) -> bool {
        self.kind == TokenKind::Word && self.upper.as_deref() == Some(upper)
    }

    pub(crate) fn is_symbol(&self, sql: &str, symbol: char) -> bool {
        self.kind == TokenKind::Symbol
            && self.end == self.start + symbol.len_utf8()
            && sql[self.start..self.end].starts_with(symbol)
    }

    pub(crate) fn is_identifier(&self) -> bool {
        matches!(self.kind, TokenKind::Word | TokenKind::QuotedIdent)
    }
}

/// Lexer output: the tokens, plus every region that is not code (strings,
/// comments and quoted identifiers), in order.
pub(crate) struct Lexed {
    pub(crate) tokens: Vec<Token>,
    pub(crate) not_code: Vec<ByteSpan>,
}

/// Tokenize with the usual string rules (backslash escapes allowed).
pub(crate) fn tokenize(sql: &str) -> Vec<Token> {
    lex(sql, true).tokens
}

/// Tokenize `sql`. With `backslash_escapes = false`, a backslash never
/// escapes a closing quote: strings may end early, which over-reports code
/// but never hides a real statement separator (used by the EXPLAIN safety
/// check).
pub(crate) fn lex(sql: &str, backslash_escapes: bool) -> Lexed {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut not_code = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let skipped_to = if byte == b'-' && bytes.get(i + 1) == Some(&b'-') {
            Some(sql[i..].find('\n').map_or(bytes.len(), |offset| i + offset))
        } else if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            Some(
                sql[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |offset| i + 2 + offset + 2),
            )
        } else if byte == b'\'' {
            Some(skip_single_quote(sql, i, backslash_escapes))
        } else if byte == b'$' {
            skip_dollar_quote(sql, i)
        } else {
            None
        };
        if let Some(end) = skipped_to {
            not_code.push(ByteSpan { start: i, end });
            i = end;
            continue;
        }
        if byte == b'`' || byte == b'"' {
            let (end, value) = read_quoted_identifier(sql, i);
            not_code.push(ByteSpan { start: i, end });
            tokens.push(Token {
                start: i,
                end,
                upper: Some(value),
                kind: TokenKind::QuotedIdent,
                depth,
            });
            i = end;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap();
                if c.is_alphanumeric() || c == '_' || c == '$' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                start,
                end: i,
                upper: Some(sql[start..i].to_ascii_uppercase()),
                kind: TokenKind::Word,
                depth,
            });
            continue;
        }
        if byte == b')' {
            depth = depth.saturating_sub(1);
        }
        tokens.push(Token {
            start: i,
            end: i + ch.len_utf8(),
            upper: None,
            kind: TokenKind::Symbol,
            depth,
        });
        if byte == b'(' {
            depth += 1;
        }
        i += ch.len_utf8();
    }
    Lexed { tokens, not_code }
}

fn skip_single_quote(sql: &str, start: usize, backslash_escapes: bool) -> usize {
    let bytes = sql.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if backslash_escapes && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// End of a `$tag$ … $tag$` string starting at `start`, or `None` if `$` does
/// not open one (e.g. a `$1` placeholder).
fn skip_dollar_quote(sql: &str, start: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    let delimiter = &sql[start..=i];
    sql[i + 1..]
        .find(delimiter)
        .map(|offset| i + 1 + offset + delimiter.len())
}

fn read_quoted_identifier(sql: &str, start: usize) -> (usize, String) {
    let bytes = sql.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    let mut value = String::new();
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                value.push(quote as char);
                i += 2;
            } else {
                return (i + 1, value);
            }
        } else {
            let ch = sql[i..].chars().next().unwrap();
            value.push(ch);
            i += ch.len_utf8();
        }
    }
    (bytes.len(), value)
}

/// Index just past the `)` matching the `(` at `open_index`.
pub(crate) fn skip_balanced(sql: &str, tokens: &[Token], open_index: usize) -> usize {
    let depth = tokens[open_index].depth;
    let mut i = open_index + 1;
    while i < tokens.len() {
        if tokens[i].is_symbol(sql, ')') && tokens[i].depth == depth {
            return i + 1;
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(sql: &str) -> Vec<String> {
        tokenize(sql)
            .iter()
            .filter(|t| t.kind != TokenKind::Symbol)
            .map(|t| t.value(sql))
            .collect()
    }

    #[test]
    fn strings_comments_and_dollar_quotes_are_not_code() {
        assert_eq!(
            words("SELECT 'a FROM b', $$ FROM c $$, $q$x$q$ -- FROM d\n/* FROM e */ FROM t"),
            vec!["SELECT", "FROM", "t"]
        );
        assert_eq!(
            words("SELECT 'it''s', 'a\\'b' FROM t"),
            vec!["SELECT", "FROM", "t"]
        );
    }

    #[test]
    fn quoted_identifiers_keep_their_case_and_escapes() {
        assert_eq!(
            words("SELECT * FROM `Shop`.\"Or\"\"ders\""),
            vec!["SELECT", "FROM", "Shop", "Or\"ders"]
        );
        let lexed = lex("SELECT \"x\" FROM t", true);
        assert_eq!(lexed.not_code, vec![ByteSpan { start: 7, end: 10 }]);
    }

    #[test]
    fn placeholders_hash_and_brackets_are_code() {
        // `$1` is a placeholder, `#` is XOR in PostgreSQL, `[1]` indexes an array.
        assert_eq!(
            words("SELECT a # b FROM t WHERE tags[1] = $1"),
            vec!["SELECT", "a", "b", "FROM", "t", "WHERE", "tags"]
        );
        assert!(lex("SELECT a # b, $1", true).not_code.is_empty());
    }

    #[test]
    fn without_backslash_escapes_a_backslash_ends_nothing() {
        // MySQL NO_BACKSLASH_ESCAPES: the string is 'a\' and `;` is code.
        let sql = "SELECT 'a\\'; DROP TABLE t";
        assert!(lex(sql, true).tokens.iter().all(|t| !t.is_symbol(sql, ';')));
        assert!(lex(sql, false).tokens.iter().any(|t| t.is_symbol(sql, ';')));
    }

    #[test]
    fn parentheses_share_their_depth_and_unterminated_regions_run_to_the_end() {
        let sql = "f((a), b) 'open";
        let tokens = tokenize(sql);
        assert_eq!(skip_balanced(sql, &tokens, 1), tokens.len());
        assert_eq!(
            lex(sql, true).not_code.last(),
            Some(&ByteSpan { start: 10, end: 15 })
        );
    }
}
