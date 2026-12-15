//! Synthetic EXPLAIN plan generation for `--demo` mode.
//!
//! Uses `qprof_core::attribution::scan_query` instead of a bespoke SQL parser
//! so synthetic filters, group/sort keys, and limits mirror the inspected query.

use crate::postgres::postgres_json_plan_report;
use anyhow::Result;
use chrono::{Duration, Utc};
use qprof_core::attribution::{ClauseKind, QueryScan, scan_query};
use qprof_core::history::PlanSource;
use qprof_core::model::{PlanReport, QueryRow};
use qprof_core::sql::{
    extract_tables, first_keyword, replace_mysql_placeholders, replace_pg_placeholders,
};
use serde_json::{Value, json};

fn demo_node(
    node_type: &str,
    total_cost: f64,
    rows: u64,
    plans: Vec<Value>,
    extras: Vec<(&str, Value)>,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("Node Type".into(), json!(node_type));
    map.insert("Startup Cost".into(), json!((total_cost * 0.05).max(0.01)));
    map.insert("Total Cost".into(), json!(total_cost));
    map.insert("Plan Rows".into(), json!(rows.max(1)));
    map.insert("Plan Width".into(), json!(64));
    for (key, value) in extras {
        map.insert(key.into(), value);
    }
    if !plans.is_empty() {
        map.insert("Plans".into(), Value::Array(plans));
    }
    Value::Object(map)
}

fn demo_total(node: &Value) -> f64 {
    node.get("Total Cost")
        .and_then(Value::as_f64)
        .unwrap_or(10.0)
}

fn demo_rows(node: &Value) -> u64 {
    node.get("Plan Rows").and_then(Value::as_u64).unwrap_or(1)
}

fn demo_scan_node(
    node_type: &str,
    table: &str,
    total_cost: f64,
    rows: u64,
    index: Option<String>,
    filter: Option<String>,
) -> Value {
    let mut extras = vec![
        ("Relation Name", json!(table)),
        ("Alias", json!(table)),
    ];
    if let Some(index) = index {
        extras.push(("Index Name", json!(index)));
    }
    if let Some(filter) = filter {
        extras.push(("Filter", json!(filter)));
    }
    demo_node(node_type, total_cost, rows, Vec::new(), extras)
}

fn demo_bitmap_scan(table: &str, total_cost: f64, rows: u64, filter: &str) -> Value {
    let index_scan = demo_scan_node(
        "Bitmap Index Scan",
        table,
        total_cost * 0.35,
        rows,
        Some(format!("idx_{}_lookup", table.replace('.', "_"))),
        Some(filter.to_string()),
    );
    demo_node(
        "Bitmap Heap Scan",
        total_cost,
        rows,
        vec![index_scan],
        vec![
            ("Relation Name", json!(table)),
            ("Alias", json!(table)),
            ("Recheck Cond", json!(filter)),
        ],
    )
}

fn strip_leading_keywords<'a>(text: &'a str, keywords: &[&str]) -> &'a str {
    let mut rest = text.trim();
    for kw in keywords {
        let Some(next) = rest.get(kw.len()..) else {
            return rest;
        };
        if rest[..kw.len()].eq_ignore_ascii_case(kw)
            && next.chars().next().is_none_or(char::is_whitespace)
        {
            rest = next.trim_start();
        }
    }
    rest.trim_end_matches(';').trim()
}

fn clause_text<'a>(
    sql: &'a str,
    scan: &QueryScan,
    kind: ClauseKind,
    keywords: &[&str],
) -> Option<&'a str> {
    let clause = scan.clauses.iter().find(|c| c.kind == kind)?;
    let raw = sql.get(clause.span.start..clause.span.end)?;
    let stripped = strip_leading_keywords(raw, keywords);
    (!stripped.is_empty()).then_some(stripped)
}

fn clause_key_list(
    sql: &str,
    scan: &QueryScan,
    kind: ClauseKind,
    keywords: &[&str],
) -> Vec<String> {
    clause_text(sql, scan, kind, keywords)
        .map(|text| {
            text.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(4)
                .collect()
        })
        .unwrap_or_default()
}

fn demo_filter(sql: &str, scan: &QueryScan) -> Option<String> {
    let predicate = clause_text(sql, scan, ClauseKind::Where, &["WHERE"])?;
    let (predicate, _) = replace_mysql_placeholders(predicate);
    let (predicate, _) = replace_pg_placeholders(&predicate);
    Some(predicate)
}

pub(super) fn demo_short_plan(row: &QueryRow, full_scan: bool) -> Value {
    let tables: Vec<String> = row.tables.iter().take(4).cloned().collect();
    if tables.is_empty() {
        return json!([{
            "Plan": demo_node("Result", 5.0, 1, Vec::new(), Vec::new())
        }]);
    }

    let scan = scan_query(&row.query);
    let query_upper = row.query.to_ascii_uppercase();
    let filter = demo_filter(&row.query, &scan);
    let order_keys = clause_key_list(&row.query, &scan, ClauseKind::OrderBy, &["ORDER", "BY"]);
    let group_keys = clause_key_list(&row.query, &scan, ClauseKind::GroupBy, &["GROUP", "BY"]);
    let has_group = !group_keys.is_empty()
        || ["COUNT(", "SUM(", "AVG(", "MIN(", "MAX("]
            .iter()
            .any(|marker| query_upper.contains(marker));
    let has_limit = clause_text(&row.query, &scan, ClauseKind::Limit, &["LIMIT"]).is_some();
    let base_rows = row.rows_examined.unwrap_or(1_000).max(1);

    let mut table_nodes = Vec::new();
    for (index, table) in tables.iter().enumerate() {
        let is_full = full_scan && index == 0;
        let base_cost = if is_full {
            420.0
        } else {
            110.0 + index as f64 * 25.0
        };
        let rows = base_rows / (index as u64 + 1);
        let filter_here = (index == 0).then(|| filter.clone()).flatten();
        let node = if is_full && tables.len() == 1 {
            demo_scan_node("Parallel Seq Scan", table, base_cost, rows, None, filter_here)
        } else if is_full {
            demo_scan_node("Seq Scan", table, base_cost, rows, None, filter_here)
        } else if index == 0
            && let Some(pred) = filter_here.as_deref()
        {
            demo_bitmap_scan(table, base_cost, rows, pred)
        } else {
            demo_scan_node(
                "Index Scan",
                table,
                base_cost,
                rows,
                Some(format!("idx_{}_lookup", table.replace('.', "_"))),
                filter_here,
            )
        };
        let node = if index > 0 {
            demo_node("Hash", demo_total(&node) * 1.12, demo_rows(&node), vec![node], Vec::new())
        } else {
            node
        };
        table_nodes.push(node);
    }

    let mut current = if tables.len() == 1 && full_scan {
        let child = table_nodes.pop().unwrap();
        demo_node(
            "Gather",
            demo_total(&child) * 1.08,
            demo_rows(&child),
            vec![child],
            vec![("Workers Planned", json!(4))],
        )
    } else {
        let mut children = table_nodes.into_iter();
        let mut acc = children.next().unwrap();
        for (join_index, child) in (1usize..).zip(children) {
            let total = demo_total(&acc) + demo_total(&child) + 90.0;
            let rows = demo_rows(&acc).min(demo_rows(&child));
            acc = demo_node(
                "Hash Join",
                total,
                rows,
                vec![acc, child],
                vec![
                    ("Join Type", json!("Inner")),
                    (
                        "Hash Cond",
                        json!(format!("(t{}.id = t{}.join_key)", join_index - 1, join_index)),
                    ),
                ],
            );
        }
        acc
    };

    if has_group {
        let keys = if group_keys.is_empty() {
            vec!["grouped columns".to_string()]
        } else {
            group_keys
        };
        current = demo_node(
            "HashAggregate",
            demo_total(&current) * 1.18,
            (demo_rows(&current) / 10).max(1),
            vec![current],
            vec![("Group Key", json!(keys))],
        );
    }
    if !order_keys.is_empty() {
        current = demo_node(
            "Sort",
            demo_total(&current) * 1.12,
            demo_rows(&current),
            vec![current],
            vec![("Sort Key", json!(order_keys))],
        );
    }
    if has_limit {
        current = demo_node(
            "Limit",
            demo_total(&current) * 1.02,
            demo_rows(&current).min(1_000),
            vec![current],
            Vec::new(),
        );
    }
    if let Some(op) = match first_keyword(&row.query).as_deref() {
        Some("INSERT" | "REPLACE") => Some("Insert"),
        Some("UPDATE") => Some("Update"),
        Some("DELETE") => Some("Delete"),
        _ => None,
    } {
        let table = tables.first().cloned().unwrap_or_default();
        current = demo_node(
            op,
            demo_total(&current) * 1.15,
            demo_rows(&current),
            vec![current],
            vec![("Relation Name", json!(table)), ("Alias", json!(table))],
        );
    }

    json!([{ "Plan": current }])
}

/// A deliberately huge query used to exercise scrolling. It references eight
/// tables, each of which has a wide synthetic catalog entry, and produces a
/// long synthetic EXPLAIN plan.
fn long_demo_query() -> String {
    let mut sql = String::from(
        "/* Demo: intentionally long query — select this row (j, Enter) to test scrolling */\n\
         WITH recent_sales AS (\n    SELECT\n",
    );
    for i in 0..24 {
        sql.push_str(&format!("        f.metric_{i:02} AS metric_{i:02},\n"));
    }
    for column in [
        "f.id", "f.date_key", "f.store_id", "f.product_id", "f.customer_id", "f.channel_id",
        "f.region_id", "f.promotion_id", "f.order_id", "f.line_number", "f.quantity",
        "f.gross_amount", "f.discount_amount", "f.net_amount", "f.tax_amount", "f.cost_amount",
        "f.status", "f.currency", "f.created_at", "f.updated_at",
    ] {
        sql.push_str(&format!("        {column},\n"));
    }
    sql.push_str(
        "    FROM warehouse.fact_sales f\n    \
         WHERE f.date_key >= ? AND f.store_id = ?\n)\n\nSELECT\n",
    );
    for i in 0..18 {
        sql.push_str(&format!("    r.metric_{i:02},\n"));
    }
    sql.push_str(
        "    r.order_id,\n    r.line_number,\n    r.net_amount,\n    r.currency,\n    \
         p.name AS product_name,\n    p.category AS product_category,\n    \
         s.name AS store_name,\n    s.region_code,\n    c.name AS customer_name,\n    \
         d.year,\n    d.quarter,\n    d.month,\n    pr.name AS promotion_name,\n    \
         ch.name AS channel_name,\n    reg.name AS region_name\n\
         FROM recent_sales r\n",
    );
    for (alias, table, fk) in [
        ("p", "dim_product", "product_id"),
        ("s", "dim_store", "store_id"),
        ("c", "dim_customer", "customer_id"),
        ("d", "dim_date", "date_key"),
        ("pr", "dim_promotion", "promotion_id"),
        ("ch", "dim_channel", "channel_id"),
        ("reg", "dim_region", "region_id"),
    ] {
        sql.push_str(&format!(
            "JOIN warehouse.{table} {alias} ON {alias}.id = r.{fk}\n"
        ));
    }
    sql.push_str(
        "WHERE p.category = ?\n  AND s.region_code = ?\n  AND d.year = ?\n  \
         AND r.net_amount > ?\n  AND r.status IN (?, ?, ?)\n\
         GROUP BY p.category, s.region_code, d.year, d.quarter, d.month,\n         \
         p.name, s.name, c.name, pr.name, ch.name, reg.name, r.currency\n\
         ORDER BY r.net_amount DESC, d.year DESC, d.quarter DESC\n\
         LIMIT ?",
    );
    sql
}

pub(super) fn long_demo_row(now: chrono::DateTime<Utc>, tick: u64) -> QueryRow {
    let query = long_demo_query();
    let calls = 42u64;
    let total = 950_000.0 + tick as f64 * 3.0;
    QueryRow {
        digest: "demo-long-modal".to_string(),
        tables: extract_tables(&query),
        query,
        schema: Some("warehouse".to_string()),
        database: Some("warehouse".to_string()),
        user: Some("bi_reader".to_string()),
        calls,
        total_time_ms: total,
        mean_time_ms: total / calls as f64,
        max_time_ms: Some(48_000.0),
        rows_examined: Some(8_800_000_000),
        rows_sent: Some(4_200_000),
        no_index_used: Some(0),
        tmp_disk_tables: Some(12),
        sort_merge_passes: Some(28),
        blocks_touched: Some(9_400_000),
        shared_blks_hit: Some(9_071_000),
        shared_blks_read: Some(329_000),
        temp_blks_written: Some(48_000),
        cache_hit_pct: Some(96.5),
        first_seen: Some(now - Duration::days(30)),
        last_seen: Some(now - Duration::seconds(12)),
        sample_query: None,
        interval: None,
    }
}

pub(super) fn long_demo_plan(row: &QueryRow) -> Result<PlanReport> {
    let mut tables = Vec::new();
    for (i, table) in row.tables.iter().enumerate() {
        let hashes: Vec<Value> = (0..5)
            .map(|j| {
                demo_node(
                    "Hash",
                    10_000.0 + j as f64 * 100.0,
                    10_000,
                    Vec::new(),
                    vec![("Hash Cond", json!(format!("(t{i}_{j}.id = r.key_{i}_{j})")))],
                )
            })
            .collect();
        let mut extras = vec![("Relation Name", json!(table)), ("Alias", json!(table))];
        if i == 0 {
            extras.push(("Filter", json!("(date_key >= 1 AND store_id = 1)")));
        }
        tables.push(demo_node(
            if i == 0 { "Seq Scan" } else { "Index Scan" },
            250_000.0 + i as f64 * 10_000.0,
            8_400_000_000u64 / (i as u64 + 1),
            hashes,
            extras,
        ));
    }

    let agg = demo_node(
        "HashAggregate",
        2_400_000.0,
        400_000,
        tables,
        vec![(
            "Group Key",
            json!(["p.category", "s.region_code", "d.year", "d.quarter", "d.month"]),
        )],
    );
    let sort = demo_node(
        "Sort",
        2_420_000.0,
        200_000,
        vec![agg],
        vec![("Sort Key", json!(["r.net_amount DESC", "d.year DESC", "d.quarter DESC"]))],
    );

    let mut report = postgres_json_plan_report(&json!([{ "Plan": sort }]))?;
    report.plan_source = PlanSource::Demo;
    report.note = Some(
        "Demo plan — no database was contacted. This is an intentionally long \
         synthetic plan with estimated costs, not measured time; use it to test \
         scroll up/down."
            .to_string(),
    );
    Ok(report)
}
