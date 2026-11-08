//! Lexical helpers over normalized SQL text: masking of quotes and comments,
//! word scanning, placeholder replacement, EXPLAIN-safety normalization and
//! heuristic table extraction. Nothing here talks to a database.

mod tables;

pub(crate) use tables::extract_cte_names;
pub use tables::extract_tables;

use crate::model::Engine;
use anyhow::{Result, bail};

pub(crate) const FUNCTION_NAMES: &[&str] = &[
    "DATE",
    "LOWER",
    "UPPER",
    "LCASE",
    "UCASE",
    "CAST",
    "CONVERT",
    "COALESCE",
    "IFNULL",
    "NULLIF",
    "DATE_FORMAT",
    "STR_TO_DATE",
    "TO_CHAR",
    "TO_DATE",
    "TO_TIMESTAMP",
    "DATE_TRUNC",
    "EXTRACT",
    "SUBSTRING",
    "SUBSTR",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "REPLACE",
    "ABS",
    "ROUND",
    "FLOOR",
    "CEIL",
    "CEILING",
    "LENGTH",
    "CHAR_LENGTH",
    "CONVERT_TZ",
    "UNIX_TIMESTAMP",
    "FROM_UNIXTIME",
    "JSON_EXTRACT",
    "JSON_VALUE",
    "REGEXP_REPLACE",
    "MD5",
    "TO_TSVECTOR",
    "TO_TSQUERY",
    "PLAINTO_TSQUERY",
    "PHRASETO_TSQUERY",
    "WEBSEARCH_TO_TSQUERY",
    "LEFT",
    "RIGHT",
];

pub fn line_has_function(line: &str) -> bool {
    // Reuse the predicate-aware detector so a function-looking string literal
    // in the Filter line does not produce a false warning.
    FUNCTION_NAMES
        .iter()
        .any(|name| function_wraps_column(line, name))
}

pub fn normalize_for_explain(sql: &str, engine: Engine) -> Result<String> {
    let mut text = sql.trim().to_string();
    if text.is_empty() {
        bail!("the query text is empty");
    }
    if let Some(stripped) = text.strip_suffix(';') {
        text = stripped.trim_end().to_string();
    }
    if text.is_empty() {
        bail!("the query text is empty");
    }
    if has_semicolon_outside_quotes(&text) {
        bail!("EXPLAIN safety check: multiple statements are not allowed");
    }
    let keyword = first_keyword(&text).unwrap_or_default();
    if keyword == "EXPLAIN" {
        bail!("the query is already an EXPLAIN; EXPLAIN ANALYZE is never used by this tool");
    }
    let allowed: &[&str] = match engine {
        Engine::MySql => &["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE"],
        Engine::Postgres => &["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE"],
        Engine::Demo => &[
            "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE",
        ],
    };
    if !allowed.contains(&keyword.as_str()) {
        bail!(
            "EXPLAIN is not attempted for this statement (first keyword: {}); \
             allowed data statements are {}",
            if keyword.is_empty() { "?" } else { &keyword },
            allowed.join(", ")
        );
    }
    Ok(text)
}

pub fn is_truncated_digest(sql: &str) -> bool {
    let t = sql.trim_end();
    t.ends_with("...") || t.ends_with('…')
}

pub fn replace_mysql_placeholders(sql: &str) -> (String, usize) {
    let mask = code_mask(sql);
    let mut out = String::with_capacity(sql.len());
    let mut count = 0usize;
    for (idx, ch) in sql.char_indices() {
        if ch == '?' && mask[idx] {
            out.push('1');
            count += 1;
        } else {
            out.push(ch);
        }
    }
    (out, count)
}

/// Replace PostgreSQL `$n` placeholders with NULL, outside strings/comments.
/// The driver's Parse step rejects any multi-statement text, so this remains
/// safe even if the lexer misses an exotic quoting form.
pub fn replace_pg_placeholders(sql: &str) -> (String, usize) {
    let mask = code_mask(sql);
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut count = 0usize;
    let mut i = 0usize;
    while i < sql.len() {
        if !mask[i] {
            let ch = sql[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'$'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                out.push_str("NULL");
                count += 1;
                i = j;
                continue;
            }
        }
        let ch = sql[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, count)
}

pub fn first_keyword(sql: &str) -> Option<String> {
    word_spans(sql).first().map(|w| w.upper.clone())
}

#[derive(Debug)]
pub(crate) struct Word {
    pub(crate) upper: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

pub(crate) fn word_spans(sql: &str) -> Vec<Word> {
    let mask = code_mask(sql);
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < sql.len() {
        if !mask[i] {
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            let mut end = i;
            while end < sql.len() && mask[end] {
                let c = sql[end..].chars().next().unwrap();
                if c.is_alphanumeric() || c == '_' || c == '$' {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Word {
                upper: sql[start..end].to_ascii_uppercase(),
                start,
                end,
            });
            i = end;
        } else {
            i += ch.len_utf8();
        }
    }
    out
}

pub(crate) fn code_mask(sql: &str) -> Vec<bool> {
    code_mask_with(sql, true)
}

/// Conservative mask for the semicolon safety check: backslash never escapes
/// the closing quote. This can over-mask (false rejections) but must never
/// miss a semicolon that could separate a second statement under either
/// `NO_BACKSLASH_ESCAPES` or standard MySQL/PostgreSQL string rules.
fn code_mask_conservative(sql: &str) -> Vec<bool> {
    code_mask_with(sql, false)
}

fn code_mask_with(sql: &str, backslash_escapes: bool) -> Vec<bool> {
    let bytes = sql.as_bytes();
    let mut mask = vec![true; bytes.len()];
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"--") {
            let end = sql[i..].find('\n').map(|p| i + p).unwrap_or(bytes.len());
            mask[i..end].fill(false);
            i = end;
        } else if bytes[i..].starts_with(b"/*") {
            let end = sql[i + 2..]
                .find("*/")
                .map(|p| i + 2 + p + 2)
                .unwrap_or(bytes.len());
            mask[i..end].fill(false);
            i = end;
        } else if bytes[i] == b'\'' || bytes[i] == b'"' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if backslash_escapes && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == quote {
                    if i + 1 < bytes.len() && bytes[i + 1] == quote {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            mask[start..i].fill(false);
        } else if bytes[i] == b'`' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            mask[start..i].fill(false);
        } else if bytes[i] == b'$' {
            if let Some(end) = dollar_quote_end(sql, i) {
                mask[i..end].fill(false);
                i = end;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    mask
}

fn dollar_quote_end(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut j = i + 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'$' {
        return None;
    }
    let tag = &sql[i + 1..j];
    let open_end = j + 1;
    let needle = format!("${tag}$");
    sql[open_end..]
        .find(&needle)
        .map(|p| open_end + p + needle.len())
}

fn has_semicolon_outside_quotes(sql: &str) -> bool {
    let mask = code_mask_conservative(sql);
    sql.bytes().enumerate().any(|(i, b)| mask[i] && b == b';')
}

pub(crate) fn operator_outside_strings(text: &str, needle: &[u8]) -> bool {
    let mask = code_mask(text);
    let bytes = text.as_bytes();
    bytes
        .windows(needle.len())
        .enumerate()
        .any(|(i, w)| w == needle && (i..i + needle.len()).all(|k| mask[k]))
}

pub(crate) fn contains_word(text: &str, word: &str) -> bool {
    word_spans(text).iter().any(|w| w.upper == word)
}

pub(crate) fn function_wraps_column(segment: &str, name: &str) -> bool {
    for word in word_spans(segment) {
        if word.upper != name {
            continue;
        }
        let rest = segment[word.end..].trim_start();
        if !rest.starts_with('(') {
            continue;
        }
        if function_arg_is_column(rest, name) {
            return true;
        }
    }
    false
}

fn function_arg_is_column(rest_after_name: &str, name: &str) -> bool {
    let arg = rest_after_name[1..].trim_start();
    if name == "EXTRACT" {
        let (unit, after_unit) = read_word(arg);
        if unit.is_empty() {
            return false;
        }
        let after_unit = after_unit.trim_start();
        let (from, after_from) = read_word(after_unit);
        if !from.eq_ignore_ascii_case("FROM") {
            return false;
        }
        return first_token_is_column(after_from, 0);
    }
    first_token_is_column(arg, 0)
}

fn first_token_is_column(text: &str, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let text = text.trim_start();
    let Some(c) = text.chars().next() else {
        return false;
    };
    if c == '\'' {
        return false;
    }
    if c.is_ascii_digit() || matches!(c, '-' | '+' | '?' | ':' | '@' | '$') {
        return false;
    }
    if c == '"' || c == '`' || c == '[' {
        return true;
    }
    if c == '(' {
        return first_token_is_column(&text[1..], depth + 1);
    }
    let (word, rest) = read_word(text);
    if word.is_empty() {
        return false;
    }
    let upper = word.to_ascii_uppercase();
    const CONSTANTS: &[&str] = &[
        "NULL",
        "TRUE",
        "FALSE",
        "UNKNOWN",
        "NOW",
        "CURRENT_DATE",
        "CURRENT_TIMESTAMP",
        "CURRENT_TIME",
        "LOCALTIME",
        "LOCALTIMESTAMP",
        "CURRENT_USER",
        "SESSION_USER",
        "CURRENT_ROLE",
    ];
    if CONSTANTS.contains(&upper.as_str()) {
        return false;
    }
    let rest = rest.trim_start();
    if let Some(inner) = rest.strip_prefix('(') {
        return first_token_is_column(inner, depth + 1);
    }
    true
}

pub(crate) fn read_word(text: &str) -> (&str, &str) {
    let mut end = 0usize;
    for (idx, c) in text.char_indices() {
        if c.is_alphanumeric() || c == '_' || c == '$' {
            end = idx + c.len_utf8();
        } else {
            break;
        }
    }
    (&text[..end], &text[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_rejects_unsafe_statements() {
        assert_eq!(
            normalize_for_explain(" SELECT 1; ", Engine::MySql).unwrap(),
            "SELECT 1"
        );
        assert!(normalize_for_explain("SELECT 1; DELETE FROM t", Engine::MySql).is_err());
        assert!(normalize_for_explain("EXPLAIN SELECT 1", Engine::MySql).is_err());
        assert!(normalize_for_explain("ALTER TABLE t ADD c int", Engine::MySql).is_err());
        assert!(normalize_for_explain("SELECT ';'", Engine::MySql).is_ok());
        assert!(
            normalize_for_explain("SELECT 'a\\'; DROP TABLE t", Engine::MySql).is_err(),
            "a semicolon that could be a statement separator must be rejected"
        );
        assert!(normalize_for_explain("MERGE INTO t USING s ON 1=1", Engine::Postgres).is_ok());
        assert!(normalize_for_explain("REPLACE INTO t VALUES (1)", Engine::MySql).is_ok());
        assert!(normalize_for_explain("REPLACE INTO t VALUES (1)", Engine::Postgres).is_err());
    }

    #[test]
    fn replaces_only_unquoted_placeholders() {
        let (sql, n) = replace_mysql_placeholders(
            "SELECT '?' , \"?\", `?`, a FROM t -- ?\n WHERE a = ? AND b = ? /* ? */",
        );
        assert_eq!(n, 2);
        assert!(sql.contains("WHERE a = 1 AND b = 1"));
        assert!(sql.contains("'?'"));
        assert!(sql.contains("\"?\""));
        assert!(sql.contains("`?`"));
    }

    #[test]
    fn replaces_pg_parameters_outside_strings() {
        let (sql, n) = replace_pg_placeholders("SELECT $1, '$2', $10, $$ $99 $$");
        assert_eq!(n, 2);
        assert!(sql.contains("SELECT NULL, '$2', NULL, $$ $99 $$"));
        let (sql, n) = replace_pg_placeholders("SELECT foo$1, $2::int");
        assert_eq!(n, 1);
        assert!(sql.contains("foo$1, NULL::int"));
        assert_eq!(replace_pg_placeholders("SELECT 1"), ("SELECT 1".into(), 0));
    }
}
