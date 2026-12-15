use super::{ByteSpan, ClauseKind, ClauseRange, MAX_REGIONS, MAX_SQL_BYTES, QueryScan};
use crate::sql::lexer::{Token, TokenKind, tokenize};
use crate::sql::tables::{cte_names, find_tables};

pub fn scan_query(sql: &str) -> QueryScan {
    let mut result = QueryScan::default();
    if sql.len() > MAX_SQL_BYTES {
        result
            .notes
            .push("Query is too large for cost-region attribution.".to_string());
        return result;
    }

    let tokens = tokenize(sql);
    let ctes = cte_names(sql, &tokens);
    result.tables = find_tables(sql, &tokens, &ctes);

    result.clauses = scan_clauses(sql, &tokens);
    if result.tables.len() + result.clauses.len() > MAX_REGIONS {
        result = QueryScan {
            notes: vec!["Query has too many attributable regions.".to_string()],
            ..QueryScan::default()
        };
    }
    result
}

fn scan_clauses(sql: &str, tokens: &[Token]) -> Vec<ClauseRange> {
    const MAJOR_STOPS: &[&str] = &[
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "RETURNING",
        "WINDOW",
        "FOR",
    ];
    const JOIN_STOPS: &[&str] = &[
        "JOIN",
        "STRAIGHT_JOIN",
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "RETURNING",
        "WINDOW",
        "FOR",
    ];

    let mut clauses = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.depth != 0 || token.kind != TokenKind::Word {
            continue;
        }
        let upper = token.upper.as_deref().unwrap_or("");
        let (kind, stops, start_index) = match upper {
            "WHERE" => (ClauseKind::Where, MAJOR_STOPS, index + 1),
            "HAVING" => (
                ClauseKind::Having,
                &["ORDER", "LIMIT", "OFFSET", "UNION"][..],
                index + 1,
            ),
            "LIMIT" => (ClauseKind::Limit, &["OFFSET"][..], index + 1),
            "OFFSET" => (ClauseKind::Offset, &[][..], index + 1),
            "GROUP" if next_word(tokens, index, "BY") => {
                (ClauseKind::GroupBy, MAJOR_STOPS, index + 2)
            }
            "ORDER" if next_word(tokens, index, "BY") => (
                ClauseKind::OrderBy,
                &["LIMIT", "OFFSET", "FOR"][..],
                index + 2,
            ),
            "JOIN" | "STRAIGHT_JOIN" => (ClauseKind::JoinOn, JOIN_STOPS, index + 1),
            _ => continue,
        };
        let end = next_stop(tokens, start_index, stops).unwrap_or(sql.len());
        let span = trim_span(
            sql,
            ByteSpan {
                start: token.start,
                end,
            },
        );
        if span.start >= span.end {
            continue;
        }
        let identifiers = tokens
            .iter()
            .filter(|candidate| {
                candidate.start >= span.start
                    && candidate.end <= span.end
                    && matches!(candidate.kind, TokenKind::Word | TokenKind::QuotedIdent)
            })
            .map(|candidate| candidate.value(sql).to_ascii_lowercase())
            .collect();
        clauses.push(ClauseRange {
            kind,
            span,
            identifiers,
        });
    }
    clauses
}

fn next_word(tokens: &[Token], index: usize, upper: &str) -> bool {
    tokens
        .get(index + 1)
        .is_some_and(|token| token.depth == 0 && token.is_word(upper))
}

fn next_stop(tokens: &[Token], start: usize, stops: &[&str]) -> Option<usize> {
    for token in &tokens[start.min(tokens.len())..] {
        if token.depth != 0 || token.kind != TokenKind::Word {
            continue;
        }
        let upper = token.upper.as_deref().unwrap_or("");
        if stops.contains(&upper) {
            return Some(token.start);
        }
    }
    None
}

fn trim_span(sql: &str, span: ByteSpan) -> ByteSpan {
    let mut end = span.end.min(sql.len());
    while end > span.start {
        let ch = sql[..end].chars().next_back().unwrap();
        if ch.is_whitespace() {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    ByteSpan {
        start: span.start,
        end,
    }
}

