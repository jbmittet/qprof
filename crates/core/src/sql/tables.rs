//! Heuristic extraction of the tables a SQL statement references, over the
//! shared [`lexer`](super::lexer). Used both for the Table column / filters
//! ([`extract_tables`]) and for plan attribution ([`find_tables`], which also
//! returns spans and aliases).

use super::lexer::{ByteSpan, Token, TokenKind, skip_balanced, tokenize};
use std::collections::HashSet;

/// One table reference found in a statement.
#[derive(Debug, Clone)]
pub struct TableRef {
    pub span: ByteSpan,
    /// As written, case preserved, schema-qualified if it was: `shop.orders`.
    pub qualified: String,
    /// Lower-cased last part: `orders`.
    pub name: String,
    pub alias: Option<String>,
    pub alias_span: Option<ByteSpan>,
    /// Refers to a CTE declared in the statement, not to a real table.
    pub is_cte: bool,
}

/// Real tables referenced by `sql`, case preserved, without CTEs, table
/// functions or duplicates (compared case-insensitively).
pub fn extract_tables(sql: &str) -> Vec<String> {
    let tokens = tokenize(sql);
    let ctes = cte_names(sql, &tokens);
    let mut out: Vec<String> = Vec::new();
    for table in find_tables(sql, &tokens, &ctes) {
        if !table.is_cte && !out.iter().any(|t| t.eq_ignore_ascii_case(&table.qualified)) {
            out.push(table.qualified);
        }
    }
    out
}

/// Sorted CTE names of `sql` (test helper over [`cte_names`]).
#[cfg(test)]
fn extract_cte_names(sql: &str) -> Vec<String> {
    let tokens = tokenize(sql);
    let mut names: Vec<String> = cte_names(sql, &tokens).into_iter().collect();
    names.sort();
    names
}

/// Lower-cased names declared by `WITH [RECURSIVE] name [(cols)] AS
/// [[NOT] MATERIALIZED] (…)`, for every `WITH` in the statement.
pub(crate) fn cte_names(sql: &str, tokens: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    for (with, token) in tokens.iter().enumerate() {
        if !token.is_word("WITH") {
            continue;
        }
        let mut i = with + 1;
        if tokens.get(i).is_some_and(|t| t.is_word("RECURSIVE")) {
            i += 1;
        }
        while let Some(name) = tokens.get(i).filter(|t| t.is_identifier()) {
            i += 1;
            if tokens.get(i).is_some_and(|t| t.is_symbol(sql, '(')) {
                i = skip_balanced(sql, tokens, i);
            }
            if !tokens.get(i).is_some_and(|t| t.is_word("AS")) {
                break;
            }
            i += 1;
            if tokens.get(i).is_some_and(|t| t.is_word("NOT")) {
                i += 1;
            }
            if tokens.get(i).is_some_and(|t| t.is_word("MATERIALIZED")) {
                i += 1;
            }
            if !tokens.get(i).is_some_and(|t| t.is_symbol(sql, '(')) {
                break;
            }
            names.insert(name.value(sql).to_ascii_lowercase());
            i = skip_balanced(sql, tokens, i);
            if tokens.get(i).is_some_and(|t| t.is_symbol(sql, ',')) {
                i += 1;
                continue;
            }
            break;
        }
    }
    names
}

/// Every table reference after `FROM`, `JOIN`, `UPDATE`, `INTO` and `TABLE`,
/// including inside subqueries, in text order.
pub(crate) fn find_tables(sql: &str, tokens: &[Token], ctes: &HashSet<String>) -> Vec<TableRef> {
    let mut tables = Vec::new();
    scan(sql, tokens, ctes, &mut tables);
    tables.sort_by_key(|table| table.span.start);
    tables
}

fn scan(sql: &str, tokens: &[Token], ctes: &HashSet<String>, tables: &mut Vec<TableRef>) {
    let mut i = 0usize;
    while i < tokens.len() {
        let token = &tokens[i];
        if token.kind == TokenKind::Word {
            let column_list = match token.upper.as_deref().unwrap_or("") {
                "FROM" | "JOIN" | "STRAIGHT_JOIN" | "UPDATE" => Some(false),
                // `INTO t (cols)` and `TABLE t (cols)`: parentheses after the
                // name are a column list, not a table-function call.
                "INTO" | "TABLE" => Some(true),
                _ => None,
            };
            if let Some(paren_is_column_list) = column_list {
                i = scan_table_list(sql, tokens, i + 1, ctes, tables, paren_is_column_list);
                continue;
            }
        }
        i += 1;
    }
}

/// Read comma-separated table references starting at `start`; returns the
/// index of the first token after them.
fn scan_table_list(
    sql: &str,
    tokens: &[Token],
    start: usize,
    ctes: &HashSet<String>,
    tables: &mut Vec<TableRef>,
    paren_is_column_list: bool,
) -> usize {
    let mut i = start;
    loop {
        // `CREATE TABLE IF NOT EXISTS t`, `DROP TABLE IF EXISTS t`.
        if tokens.get(i).is_some_and(|t| t.is_word("IF")) {
            i += 1;
            if tokens.get(i).is_some_and(|t| t.is_word("NOT")) {
                i += 1;
            }
            if tokens.get(i).is_some_and(|t| t.is_word("EXISTS")) {
                i += 1;
            }
        }
        while tokens
            .get(i)
            .is_some_and(|t| t.is_word("LATERAL") || t.is_word("ONLY"))
        {
            i += 1;
        }
        let Some(token) = tokens.get(i) else {
            return i;
        };

        if token.is_symbol(sql, '(') {
            // Derived table / subquery: its own tables count too.
            let close = skip_balanced(sql, tokens, i);
            let closed = close > i + 1 && tokens[close - 1].is_symbol(sql, ')');
            let inner_end = if closed { close - 1 } else { close };
            scan(sql, &tokens[i + 1..inner_end], ctes, tables);
            let (next, _, _) = read_alias(sql, tokens, close);
            i = next;
        } else {
            let Some((qualified, span, next)) = read_qualified(sql, tokens, i) else {
                return i;
            };
            i = next;
            let mut table_function = false;
            if !paren_is_column_list && tokens.get(i).is_some_and(|t| t.is_symbol(sql, '(')) {
                table_function = true;
                i = skip_balanced(sql, tokens, i);
            }
            let (next, alias, alias_span) = read_alias(sql, tokens, i);
            i = next;

            let name = qualified
                .rsplit('.')
                .next()
                .unwrap_or(&qualified)
                .to_ascii_lowercase();
            if !table_function && !is_noise_table(&name) {
                tables.push(TableRef {
                    span,
                    is_cte: ctes.contains(&name),
                    qualified,
                    name,
                    alias,
                    alias_span,
                });
            }
        }

        if tokens.get(i).is_some_and(|t| t.is_symbol(sql, ',')) {
            i += 1;
            continue;
        }
        return i;
    }
}

fn read_qualified(sql: &str, tokens: &[Token], start: usize) -> Option<(String, ByteSpan, usize)> {
    let first = tokens.get(start).filter(|t| t.is_identifier())?;
    let mut parts = vec![first.value(sql)];
    let mut span = ByteSpan {
        start: first.start,
        end: first.end,
    };
    let mut i = start + 1;
    while i + 1 < tokens.len() && tokens[i].is_symbol(sql, '.') && tokens[i + 1].is_identifier() {
        parts.push(tokens[i + 1].value(sql));
        span.end = tokens[i + 1].end;
        i += 2;
    }
    Some((parts.join("."), span, i))
}

fn read_alias(
    sql: &str,
    tokens: &[Token],
    start: usize,
) -> (usize, Option<String>, Option<ByteSpan>) {
    let mut i = start;
    if tokens.get(i).is_some_and(|t| t.is_word("AS")) {
        i += 1;
    }
    let Some(token) = tokens.get(i).filter(|t| t.is_identifier()) else {
        return (i, None, None);
    };
    let value = token.value(sql);
    if token.kind == TokenKind::Word && is_clause_keyword(&value) {
        return (i, None, None);
    }
    let span = ByteSpan {
        start: token.start,
        end: token.end,
    };
    (i + 1, Some(value), Some(span))
}

/// Names that follow `FROM` but are not tables.
fn is_noise_table(name: &str) -> bool {
    matches!(
        name,
        "select"
            | "dual"
            | "lateral"
            | "only"
            | "unnest"
            | "values"
            | "generate_series"
            | "json_table"
            | "jsonb_to_record"
            | "json_to_record"
            | "rows"
    )
}

/// Keywords that can follow a table reference, so they are never an alias.
pub(crate) fn is_clause_keyword(value: &str) -> bool {
    matches!(
        value.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "RETURNING"
            | "WINDOW"
            | "FOR"
            | "ON"
            | "USING"
            | "JOIN"
            | "STRAIGHT_JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "OUTER"
            | "SET"
            | "VALUES"
            | "CONFLICT"
            | "DO"
            | "UPDATE"
            | "DELETE"
            | "INSERT"
            | "INTO"
            | "FROM"
            | "AS"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_simple_tables() {
        let t = extract_tables(
            "SELECT * FROM `shop`.`orders` o JOIN customers c ON c.id = o.customer_id",
        );
        assert!(t.contains(&"shop.orders".to_string()));
        assert!(t.contains(&"customers".to_string()));
    }

    #[test]
    fn extracts_dml_tables() {
        assert!(
            extract_tables("UPDATE users SET a = 1 WHERE id = ?").contains(&"users".to_string())
        );
        assert!(extract_tables("INSERT INTO logs (a) VALUES (?)").contains(&"logs".to_string()));
        assert!(
            extract_tables("DELETE FROM sessions WHERE id = ?").contains(&"sessions".to_string())
        );
    }

    #[test]
    fn ignores_cte_names() {
        let t = extract_tables(
            "WITH recent AS (SELECT * FROM sales.orders WHERE created_at > ?) \
             SELECT * FROM recent JOIN sales.lines ON lines.order_id = recent.id",
        );
        assert!(t.contains(&"sales.orders".to_string()));
        assert!(t.contains(&"sales.lines".to_string()));
        assert!(!t.contains(&"recent".to_string()));
    }

    #[test]
    fn handles_aliases_and_table_functions() {
        let t = extract_tables(
            "SELECT * FROM a.orders o, b.customers AS c LEFT JOIN b.addresses addr ON 1=1",
        );
        assert!(t.contains(&"a.orders".to_string()));
        assert!(t.contains(&"b.customers".to_string()));
        assert!(t.contains(&"b.addresses".to_string()));

        let t = extract_tables("SELECT * FROM generate_series(1, 10) g");
        assert!(t.is_empty(), "unexpected tables: {t:?}");

        let t = extract_tables("SELECT * FROM json_table(payload, '$' COLUMNS(x int)) jt");
        assert!(!t.iter().any(|n| n.contains("json_table")));
    }

    #[test]
    fn preserves_identifier_case_for_catalog_lookup() {
        let t = extract_tables("SELECT * FROM `Shop`.`Orders` JOIN Customers");
        assert!(t.contains(&"Shop.Orders".to_string()));
        assert!(t.contains(&"Customers".to_string()));
        let t = extract_tables("SELECT * FROM \"Shop\".\"Orders\" o");
        assert_eq!(t, vec!["Shop.Orders"]);
    }

    #[test]
    fn handles_cte_materialized_and_alter_table() {
        let t = extract_tables("WITH x AS MATERIALIZED (SELECT * FROM a.b) SELECT * FROM x");
        assert!(t.contains(&"a.b".to_string()));
        assert!(!t.contains(&"x".to_string()));
        assert!(
            extract_tables("ALTER TABLE billing.invoices ADD COLUMN paid_at timestamp")
                .contains(&"billing.invoices".to_string())
        );
        assert_eq!(
            extract_tables("CREATE TEMPORARY TABLE IF NOT EXISTS cache (id int)"),
            vec!["cache"]
        );
        assert_eq!(
            extract_tables("DROP TABLE IF EXISTS old_cache"),
            vec!["old_cache"]
        );
    }

    #[test]
    fn ignores_subqueries_and_strings() {
        let t = extract_tables(
            "SELECT * FROM (SELECT * FROM inner_t) x WHERE note = 'from fake_table'",
        );
        assert!(!t.iter().any(|n| n == "fake_table"));
        assert_eq!(t, vec!["inner_t"]);
        assert_eq!(
            extract_tables("SELECT $$ FROM inside_dollar $$ FROM t3 -- FROM c1"),
            vec!["t3"]
        );
    }

    #[test]
    fn subqueries_in_table_position_contribute_their_tables() {
        assert_eq!(
            extract_tables(
                "SELECT * FROM shop.orders AS o, LATERAL (SELECT * FROM shop.items i \
                 WHERE i.order_id = o.id) x JOIN billing.invoices inv ON true"
            ),
            vec!["shop.orders", "shop.items", "billing.invoices"]
        );
        // A table after a derived table in a comma list is still found.
        assert_eq!(
            extract_tables("SELECT * FROM (SELECT 1 FROM a) d, b WHERE x IN (SELECT y FROM c)"),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn cte_names_cover_every_with_clause() {
        assert_eq!(
            extract_cte_names(
                "WITH RECURSIVE a (n) AS (SELECT 1), b AS NOT MATERIALIZED (SELECT 2) \
                 SELECT * FROM (WITH c AS (SELECT 3) SELECT * FROM c) s"
            ),
            vec!["a", "b", "c"]
        );
    }
}
