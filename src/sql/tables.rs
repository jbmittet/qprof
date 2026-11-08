//! Heuristic extraction of table names referenced by a SQL statement.

/// Extract table names referenced by a (possibly normalized) SQL statement.
/// This is deliberately heuristic: it understands the usual
/// `FROM` / `JOIN` / `UPDATE` / `INTO` positions, schema-qualified and quoted
/// identifiers, and ignores subqueries and CTE names as best it can.
pub fn extract_tables(sql: &str) -> Vec<String> {
    let cte_names = extract_cte_names(sql);
    let mut tables: Vec<String> = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Quoted/skip regions: treat string literals and comments as opaque.
        if sql[i..].starts_with("--") {
            if let Some(nl) = sql[i..].find('\n') {
                i += nl + 1;
            } else {
                break;
            }
            continue;
        }
        if sql[i..].starts_with("/*") {
            if let Some(end) = sql[i..].find("*/") {
                i += end + 2;
            } else {
                break;
            }
            continue;
        }
        let c = sql[i..].chars().next().unwrap();
        if c == '\'' || c == '"' && !looks_like_identifier_quote(sql, i) {
            let quote = c;
            i += 1;
            while i < bytes.len() {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\\' {
                    if i < bytes.len() {
                        let n = sql[i..].chars().next().unwrap();
                        i += n.len_utf8();
                    }
                } else if ch == quote {
                    break;
                }
            }
            continue;
        }

        if c.is_alphanumeric() || c == '_' || c == '$' || c == '`' || c == '"' {
            let ident = read_identifier(sql, &mut i);
            let upper = ident.to_ascii_uppercase();
            let trigger = matches!(
                upper.as_str(),
                "FROM" | "JOIN" | "UPDATE" | "INTO" | "TABLE"
            );
            if trigger {
                let names = read_table_list(sql, &mut i, &upper);
                for name in names {
                    let lower = name.to_ascii_lowercase();
                    let is_cte = cte_names.iter().any(|c| c == &lower);
                    if !is_cte
                        && !tables.iter().any(|t| t.eq_ignore_ascii_case(&lower))
                        && !is_noise_table(&lower)
                    {
                        // Preserve case: catalog lookups are case-sensitive in
                        // some databases, and filters compare case-insensitively.
                        tables.push(name);
                    }
                }
            }
        } else {
            i += c.len_utf8();
        }
    }
    tables
}

fn looks_like_identifier_quote(sql: &str, i: usize) -> bool {
    // Treat `"` as an identifier quote only when it starts with a letter and is
    // closed soon after, which covers `"schema"."table"`.
    let rest = &sql[i + 1..];
    rest.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Collect CTE names declared by `WITH [RECURSIVE] name [(cols)] AS (...)`.
/// They look like tables to the simple scanner but are not real tables, so
/// they must not appear in the Table column or match a table filter.
pub(crate) fn extract_cte_names(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0usize;
    while i < sql.len() {
        if sql[i..].starts_with("--") {
            match sql[i..].find('\n') {
                Some(nl) => i += nl + 1,
                None => break,
            }
            continue;
        }
        if sql[i..].starts_with("/*") {
            match sql[i..].find("*/") {
                Some(end) => i += end + 2,
                None => break,
            }
            continue;
        }
        let c = sql[i..].chars().next().unwrap();
        if c == '\'' {
            i += 1;
            while i < sql.len() {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\'' {
                    break;
                }
            }
            continue;
        }
        if c.is_alphanumeric() || c == '_' || c == '$' {
            let word = read_identifier_part(sql, &mut i);
            if !word.eq_ignore_ascii_case("WITH") {
                continue;
            }
            skip_space_and_comments(sql, &mut i);
            // Optional RECURSIVE keyword.
            let save = i;
            let maybe_recursive = read_identifier_part(sql, &mut i);
            if !maybe_recursive.eq_ignore_ascii_case("RECURSIVE") {
                i = save;
            }
            loop {
                skip_space_and_comments(sql, &mut i);
                let name = read_identifier_part(sql, &mut i);
                if name.is_empty() {
                    break;
                }
                skip_space_and_comments(sql, &mut i);
                // Optional column list: name (col, col) AS (...)
                if i < sql.len() && sql[i..].starts_with('(') {
                    skip_balanced_parens(sql, &mut i);
                    skip_space_and_comments(sql, &mut i);
                }
                let as_kw = read_identifier_part(sql, &mut i);
                if !as_kw.eq_ignore_ascii_case("AS") {
                    break;
                }
                skip_space_and_comments(sql, &mut i);
                // Optional MATERIALIZED / NOT MATERIALIZED (PostgreSQL).
                let before_modifier = i;
                let modifier = read_identifier_part(sql, &mut i);
                if modifier.eq_ignore_ascii_case("MATERIALIZED") {
                    skip_space_and_comments(sql, &mut i);
                } else if modifier.eq_ignore_ascii_case("NOT") {
                    skip_space_and_comments(sql, &mut i);
                    let second = read_identifier_part(sql, &mut i);
                    if second.eq_ignore_ascii_case("MATERIALIZED") {
                        skip_space_and_comments(sql, &mut i);
                    } else {
                        i = before_modifier;
                    }
                } else {
                    i = before_modifier;
                }
                if !(i < sql.len() && sql[i..].starts_with('(')) {
                    break;
                }
                skip_balanced_parens(sql, &mut i);
                names.push(name.to_ascii_lowercase());
                skip_space_and_comments(sql, &mut i);
                if i < sql.len() && sql[i..].starts_with(',') {
                    // The next item is either another CTE or the main query.
                    // The loop top will read a name and stop harmlessly if it
                    // is not followed by AS (...).
                    i += 1;
                    continue;
                }
                break;
            }
            break;
        }
        i += c.len_utf8();
    }
    names
}

fn skip_balanced_parens(sql: &str, i: &mut usize) {
    if !(*i < sql.len() && sql[*i..].starts_with('(')) {
        return;
    }
    let mut depth = 0usize;
    while *i < sql.len() {
        let c = sql[*i..].chars().next().unwrap();
        *i += c.len_utf8();
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            '\'' => {
                while *i < sql.len() {
                    let ch = sql[*i..].chars().next().unwrap();
                    *i += ch.len_utf8();
                    if ch == '\'' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_noise_table(name: &str) -> bool {
    matches!(
        name,
        "select" | "dual" | "lateral" | "only" | "unnest" | "values" | "generate_series"
    )
}

/// Read a possibly schema-qualified and/or quoted identifier such as
/// `shop.orders`, "shop"."orders" or `orders`. Parts are joined with a dot.
fn read_identifier(sql: &str, i: &mut usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let part = read_identifier_part(sql, i);
        if part.is_empty() {
            break;
        }
        parts.push(part);
        // Allow whitespace around the qualifier dot, then decide whether to
        // consume the next part.
        let save = *i;
        skip_plain_space(sql, i);
        if *i < sql.len() && sql[*i..].starts_with('.') {
            *i += 1;
            skip_plain_space(sql, i);
        } else {
            *i = save;
            break;
        }
    }
    parts.join(".")
}

fn read_identifier_part(sql: &str, i: &mut usize) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::new();
    if *i < bytes.len() {
        let c = sql[*i..].chars().next().unwrap();
        if c == '`' || c == '"' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            *i += c.len_utf8();
            while *i < bytes.len() {
                let ch = sql[*i..].chars().next().unwrap();
                *i += ch.len_utf8();
                if ch == close {
                    break;
                }
                out.push(ch);
            }
            return out;
        }
    }
    while *i < bytes.len() {
        let ch = sql[*i..].chars().next().unwrap();
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            out.push(ch);
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn skip_plain_space(sql: &str, i: &mut usize) {
    while *i < sql.len() {
        let ch = sql[*i..].chars().next().unwrap();
        if ch.is_whitespace() {
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
}

/// After a trigger keyword, read one or more comma-separated table names.
/// Subqueries (`FROM (`), `LATERAL`, aliases and table-valued functions are
/// handled. `trigger` decides whether a following `(` is a column list
/// (`INSERT INTO t (…)`, `CREATE TABLE t (…)`) or a function call
/// (`FROM generate_series(…)`, which is not a table).
fn read_table_list(sql: &str, i: &mut usize, trigger: &str) -> Vec<String> {
    let mut out = Vec::new();
    let paren_is_column_list =
        trigger.eq_ignore_ascii_case("INTO") || trigger.eq_ignore_ascii_case("TABLE");
    loop {
        skip_space_and_comments(sql, i);
        if *i >= sql.len() {
            break;
        }
        let c = sql[*i..].chars().next().unwrap();
        if c == '(' {
            // Subquery: don't try to descend.
            break;
        }
        if c == '`' || c == '"' || c == '[' || c.is_alphanumeric() || c == '_' {
            let name = read_identifier(sql, i);
            let upper = name.to_ascii_uppercase();
            if matches!(
                upper.as_str(),
                "SELECT" | "LATERAL" | "ONLY" | "UNNEST" | "IF" | "NOT" | "EXISTS"
            ) {
                continue;
            }
            skip_space_and_comments(sql, i);
            if *i < sql.len() && sql[*i..].starts_with('(') && !paren_is_column_list {
                // Table-valued function: not a relation.
                skip_balanced_parens(sql, i);
                skip_space_and_comments(sql, i);
                if *i < sql.len() && sql[*i..].starts_with(',') {
                    *i += 1;
                    continue;
                }
                break;
            }
            if !name.is_empty() {
                out.push(name);
            }
            skip_table_alias(sql, i);
            skip_space_and_comments(sql, i);
            if *i < sql.len() && sql[*i..].starts_with(',') {
                *i += 1;
                continue;
            }
            break;
        }
        break;
    }
    out
}

/// Consume an optional `AS alias` or bare alias after a table name, leaving
/// clause keywords (WHERE, JOIN, …) for the outer scanner.
fn skip_table_alias(sql: &str, i: &mut usize) {
    skip_space_and_comments(sql, i);
    let save = *i;
    let word = read_identifier(sql, i);
    if word.eq_ignore_ascii_case("AS") {
        skip_space_and_comments(sql, i);
        let _ = read_identifier(sql, i);
        return;
    }
    if word.is_empty() || is_clause_keyword(&word) {
        *i = save;
    }
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "HAVING"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "ON"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "STRAIGHT_JOIN"
            | "SET"
            | "VALUES"
            | "RETURNING"
            | "WINDOW"
            | "FOR"
            | "LOCK"
            | "INTO"
            | "PARTITION"
            | "AS"
    )
}

fn skip_space_and_comments(sql: &str, i: &mut usize) {
    loop {
        while *i < sql.len() {
            let c = sql[*i..].chars().next().unwrap();
            if c.is_whitespace() {
                *i += c.len_utf8();
            } else {
                break;
            }
        }
        if sql[*i..].starts_with("--") {
            if let Some(nl) = sql[*i..].find('\n') {
                *i += nl + 1;
            } else {
                *i = sql.len();
            }
        } else if sql[*i..].starts_with("/*") {
            if let Some(end) = sql[*i..].find("*/") {
                *i += end + 2;
            } else {
                *i = sql.len();
            }
        } else {
            break;
        }
    }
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
        assert!(
            extract_tables("CREATE TEMPORARY TABLE IF NOT EXISTS cache (id int)")
                .contains(&"cache".to_string())
        );
    }

    #[test]
    fn ignores_subqueries_and_strings() {
        let t = extract_tables(
            "SELECT * FROM (SELECT * FROM inner_t) x WHERE note = 'from fake_table'",
        );
        assert!(!t.iter().any(|n| n == "fake_table"));
    }
}
