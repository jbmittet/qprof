//! Pure, engine-aware heuristics used by the query detail screen.
//!
//! Nothing here talks to a database. Everything is a function of the query
//! text / already-fetched counters, so it is fully unit-testable.

use crate::fmt::{fmt_int, fmt_ms};
use crate::model::{Metrics, QueryRow};
use crate::sql::{
    Word, contains_word_in, first_keyword, functions_wrapping_columns, lex_words_and_mask,
    operator_in_mask, read_word,
};
use std::collections::HashSet;

const MAX_FINDINGS: usize = 12;

/// Human-readable diagnosis lines for the detail popup.
pub fn diagnose(row: &QueryRow, metrics: Metrics) -> Vec<String> {
    let mut findings = counter_findings(row, metrics);
    findings.extend(sql_findings(&row.query));

    let mut seen = HashSet::new();
    findings.retain(|f| seen.insert(f.clone()));
    if findings.len() > MAX_FINDINGS {
        let extra = findings.len() - MAX_FINDINGS;
        findings.truncate(MAX_FINDINGS);
        findings.push(format!("… {extra} more finding(s) not shown"));
    }
    findings
}

// -------------------------------------------------------------------- counters

/// Findings from the counters the source reports (`metrics`).
pub fn counter_findings(row: &QueryRow, metrics: Metrics) -> Vec<String> {
    let mut out = Vec::new();
    if row.calls == 0 {
        return out;
    }
    let calls = row.calls as f64;
    if metrics.no_index_used()
        && let Some(no_index) = row.no_index_used
        && no_index > 0
    {
        let pct = (no_index as f64 / calls * 100.0).min(100.0);
        if pct >= 1.0 {
            out.push(format!(
                "{pct:.1}% of executions reported no index use ({} of {}).",
                fmt_int(no_index),
                fmt_int(row.calls)
            ));
        }
    }

    if metrics.rows_examined() {
        let keyword = first_keyword(&row.query);
        if matches!(keyword.as_deref(), Some("SELECT" | "WITH"))
            && let Some(examined) = row.rows_examined
        {
            let per_call = examined as f64 / calls;
            if per_call >= 1_000.0 {
                out.push(format!(
                    "About {} rows examined per execution.",
                    fmt_int(per_call as u64)
                ));
            }
            match row.rows_sent {
                Some(0) if examined >= 10_000 => out.push(format!(
                    "{} rows examined but no rows returned.",
                    fmt_int(examined)
                )),
                Some(sent) if sent > 0 => {
                    let ratio = examined as f64 / sent as f64;
                    if ratio >= 100.0 {
                        out.push(format!(
                            "{} rows examined for every row returned ({ratio:.0}:1).",
                            fmt_int(examined)
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    if metrics.tmp_disk_tables()
        && let Some(tmp) = row.tmp_disk_tables
        && tmp > 0
    {
        out.push(format!(
            "{} execution(s) created on-disk temporary tables.",
            fmt_int(tmp)
        ));
    }

    if metrics.shared_blocks() {
        if let Some(hit) = row.cache_hit_pct
            && row.blocks_touched.unwrap_or(0) >= 1_000
            && hit < 95.0
        {
            out.push(format!(
                "Shared-buffer cache hit ratio is {hit:.1}% (below 95%)."
            ));
        }
        if let Some(blocks) = row.blocks_touched {
            let per_call = blocks as f64 / calls;
            if per_call >= 1_000.0 {
                out.push(format!(
                    "About {} blocks touched per execution.",
                    fmt_int(per_call as u64)
                ));
            }
        }
        if let Some(rows) = row.rows_sent {
            let per_call = rows as f64 / calls;
            if per_call >= 10_000.0 {
                out.push(format!(
                    "About {} rows returned per execution.",
                    fmt_int(per_call as u64)
                ));
            }
        }
    }

    if let Some(max) = row.max_time_ms
        && row.mean_time_ms > 0.0
    {
        let ratio = max / row.mean_time_ms;
        if max >= 100.0 && ratio >= 20.0 {
            out.push(format!(
                "Max execution {} vs mean {} ({ratio:.0}x); a parameter-dependent \
                 plan or intermittent contention is possible.",
                fmt_ms(max),
                fmt_ms(row.mean_time_ms)
            ));
        }
    }
    if row.mean_time_ms >= 1_000.0 {
        out.push(format!(
            "Mean execution time is {}.",
            fmt_ms(row.mean_time_ms)
        ));
    }
    out
}

// ------------------------------------------------------------------ SQL patterns

pub fn sql_findings(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut functions: Vec<String> = Vec::new();
    let mut leading_wildcard = false;
    let mut has_or = false;
    let mut has_not_in = false;
    let mut has_loose_compare = false;
    let mut has_subquery = false;

    // Lex the full query once; slice words & code mask per predicate segment.
    let (all_words, all_mask) = lex_words_and_mask(sql);

    for (seg_start, seg_end) in predicate_ranges(sql, &all_words) {
        let segment = &sql[seg_start..seg_end];
        let seg_mask = &all_mask[seg_start..seg_end];
        let seg_words: Vec<Word> = all_words
            .iter()
            .filter(|w| w.start >= seg_start && w.end <= seg_end)
            .map(|w| Word {
                upper: w.upper.clone(),
                start: w.start - seg_start,
                end: w.end - seg_start,
            })
            .collect();

        for name in functions_wrapping_columns(segment, &seg_words) {
            functions.push(format!("{name}()"));
        }
        leading_wildcard |= has_leading_wildcard(segment, &seg_words);
        has_or |= contains_word_in(&seg_words, "OR");
        has_not_in |=
            contains_word_in(&seg_words, "NOT") && contains_word_in(&seg_words, "IN");
        has_loose_compare |= operator_in_mask(segment, seg_mask, b"<>")
            || operator_in_mask(segment, seg_mask, b"!=");
        has_subquery |= contains_word_in(&seg_words, "SELECT");
    }

    functions.sort();
    functions.dedup();
    if leading_wildcard {
        out.push(
            "Possible leading-wildcard LIKE/ILIKE; a normal B-tree index usually cannot help."
                .to_string(),
        );
    }
    if !functions.is_empty() {
        let list = functions
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        out.push(format!(
            "Possible function applied to a column in a predicate: {list}. \
             This can prevent index use."
        ));
    }
    if has_or {
        out.push(
            "Possible OR in a predicate; ORs can prevent index use unless every branch is indexed."
                .to_string(),
        );
    }
    if has_not_in {
        out.push("Possible NOT IN in a predicate; this is often not sargable.".to_string());
    }
    if has_loose_compare {
        out.push("Possible <> or != comparison; these are often not index-friendly.".to_string());
    }
    if has_subquery {
        out.push(
            "Subquery in a predicate; check whether it is planned as a scan or join.".to_string(),
        );
    }
    if selects_star(sql, &all_mask) {
        out.push(
            "SELECT * fetches every column; narrowing columns can help covering indexes."
                .to_string(),
        );
    }
    if contains_word_in(&all_words, "OFFSET") {
        out.push("OFFSET present; large offsets scan and discard rows.".to_string());
    }
    out
}

// --------------------------------------------------------- SQL pattern helpers

fn predicate_ranges(sql: &str, words: &[Word]) -> Vec<(usize, usize)> {
    const START: &[&str] = &["WHERE", "ON", "HAVING"];
    const STOP: &[&str] = &[
        "GROUP",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "RETURNING",
        "WINDOW",
        "FOR",
        "SET",
        "VALUES",
        "JOIN",
        "LEFT",
        "RIGHT",
        "INNER",
        "FULL",
        "CROSS",
        "NATURAL",
        "STRAIGHT_JOIN",
    ];
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for word in words {
        if START.contains(&word.upper.as_str()) {
            if let Some(s) = start.take()
                && !sql[s..word.start].trim().is_empty()
            {
                out.push((s, word.start));
            }
            start = Some(word.end);
        } else if STOP.contains(&word.upper.as_str())
            && let Some(s) = start.take()
            && !sql[s..word.start].trim().is_empty()
        {
            out.push((s, word.start));
        }
    }
    if let Some(s) = start
        && !sql[s..].trim().is_empty()
    {
        out.push((s, sql.len()));
    }
    out
}

fn has_leading_wildcard(segment: &str, words: &[Word]) -> bool {
    for word in words {
        if word.upper != "LIKE" && word.upper != "ILIKE" {
            continue;
        }
        let rest = segment[word.end..].trim_start();
        if let Some(q) = rest.chars().next()
            && (q == '\'' || q == '"')
        {
            let after = rest[q.len_utf8()..].trim_start();
            if after.starts_with('%') {
                return true;
            }
        }
        let lower = rest.to_ascii_lowercase();
        if lower.starts_with("concat(") && (rest.contains("'%") || rest.contains("\"%")) {
            return true;
        }
    }
    false
}

fn selects_star(sql: &str, mask: &[bool]) -> bool {
    let bytes = sql.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        if !mask[i] {
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        match ch {
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            c if c.is_alphabetic() || c == '_' => {
                let (word, rest) = read_word(&sql[i..]);
                if depth == 0 && word.eq_ignore_ascii_case("SELECT") {
                    let mut after = rest.trim_start();
                    let (next_word, next_rest) = read_word(after);
                    if next_word.eq_ignore_ascii_case("DISTINCT")
                        || next_word.eq_ignore_ascii_case("ALL")
                    {
                        after = next_rest.trim_start();
                    }
                    if after.starts_with('*') {
                        return true;
                    }
                }
                i += word.len();
            }
            _ => i += ch.len_utf8(),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{QueryRow, SortSpec};

    fn row(query: &str) -> QueryRow {
        QueryRow {
            digest: "d".into(),
            query: query.into(),
            schema: None,
            database: None,
            user: None,
            tables: vec![],
            calls: 100,
            total_time_ms: 10_000.0,
            mean_time_ms: 100.0,
            max_time_ms: None,
            rows_examined: None,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            blocks_touched: None,
            cache_hit_pct: None,
            first_seen: None,
            last_seen: None,
            interval: None,
            ..Default::default()
        }
    }

    #[test]
    fn detects_function_and_or_in_predicates() {
        let findings = sql_findings(
            "SELECT * FROM orders WHERE DATE(created_at) = '2026-01-01' OR status = ?",
        );
        assert!(findings.iter().any(|f| f.contains("DATE()")));
        assert!(findings.iter().any(|f| f.contains("OR")));
        assert!(findings.iter().any(|f| f.contains("SELECT *")));
    }

    #[test]
    fn ignores_functions_in_select_list_and_literals() {
        let findings = sql_findings("SELECT LOWER(name) FROM users WHERE id = ?");
        assert!(!findings.iter().any(|f| f.contains("LOWER")));

        let findings =
            sql_findings("SELECT * FROM users WHERE LOWER('X') = ? AND created_at > NOW()");
        assert!(!findings.iter().any(|f| f.contains("LOWER")));
    }

    #[test]
    fn plain_equality_predicates_have_no_function_finding() {
        let findings =
            sql_findings("SELECT * FROM payments.charges WHERE customer_id = ? AND created_at > ?");
        assert!(!findings.iter().any(|f| f.contains("function")));
    }

    #[test]
    fn detects_extract_on_column() {
        let findings =
            sql_findings("SELECT 1 FROM events WHERE EXTRACT(YEAR FROM occurred_at) = 2026");
        assert!(findings.iter().any(|f| f.contains("EXTRACT()")));
    }

    #[test]
    fn leading_wildcard_and_params() {
        assert!(
            sql_findings("SELECT id FROM t WHERE name LIKE '%bob'")
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
        assert!(
            !sql_findings("SELECT id FROM t WHERE name LIKE 'bob%'")
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
        assert!(
            !sql_findings("SELECT id FROM t WHERE name LIKE ?")
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
    }

    #[test]
    fn keywords_in_strings_are_ignored() {
        let findings = sql_findings("SELECT id FROM t WHERE note = 'OR LOWER(x)' AND id = 1");
        assert!(!findings.iter().any(|f| f.contains("OR")));
        assert!(!findings.iter().any(|f| f.contains("LOWER")));
    }

    #[test]
    fn counter_findings_are_engine_gated() {
        let mut r = row("SELECT * FROM t WHERE id = ?");
        r.no_index_used = Some(50);
        r.rows_examined = Some(5_000_000);
        r.rows_sent = Some(100);
        r.tmp_disk_tables = Some(5);
        let mysql = counter_findings(&r, Metrics::MYSQL);
        assert!(mysql.iter().any(|f| f.contains("no index")));
        assert!(mysql.iter().any(|f| f.contains("rows examined")));
        assert!(counter_findings(&r, Metrics::POSTGRES).is_empty());

        r.cache_hit_pct = Some(80.0);
        r.blocks_touched = Some(2_000_000);
        let pg = counter_findings(&r, Metrics::POSTGRES);
        assert!(pg.iter().any(|f| f.contains("cache hit")));
        assert!(pg.iter().any(|f| f.contains("blocks")));
    }

    #[test]
    fn select_star_ignores_count_and_multiply() {
        let has_star = |sql: &str| {
            let (_, mask) = lex_words_and_mask(sql);
            selects_star(sql, &mask)
        };
        assert!(has_star("SELECT * FROM t"));
        assert!(has_star("SELECT DISTINCT * FROM t"));
        assert!(!has_star("SELECT count(*) FROM t"));
        assert!(!has_star("SELECT a * b FROM t"));
        assert!(!has_star("SELECT 'SELECT *' FROM t"));
    }

    #[test]
    fn sorts_a_row_still_compiles() {
        // Keeps the test module honest about QueryRow changes.
        let mut rows = vec![row("SELECT 1")];
        crate::model::sort_rows(&mut rows, SortSpec::default());
        assert_eq!(rows.len(), 1);
    }
}
