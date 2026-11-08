//! Pure, engine-aware heuristics used by the query detail screen and the
//! plan-analysis helpers used by the MySQL/PostgreSQL sources.
//!
//! Nothing here talks to a database. Everything is a function of the query
//! text / already-fetched counters, so it is fully unit-testable.

use crate::fmt::{fmt_int, fmt_ms};
use crate::model::{
    Engine, PlanCostBasis, PlanCostSource, PlanNode, PlanNodeKind, PlanReport, QueryRow,
};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashSet;

const MAX_FINDINGS: usize = 12;
const MAX_PLAN_LINES: usize = 400;

const FUNCTION_NAMES: &[&str] = &[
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

/// Human-readable diagnosis lines for the detail popup.
pub fn diagnose(row: &QueryRow, engine: Engine) -> Vec<String> {
    let mut findings = counter_findings(row, engine);
    findings.extend(sql_findings(&row.query, engine));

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

pub fn counter_findings(row: &QueryRow, engine: Engine) -> Vec<String> {
    let mut out = Vec::new();
    if row.calls == 0 {
        return out;
    }
    let calls = row.calls as f64;
    let mysql = matches!(engine, Engine::MySql | Engine::Demo);
    let pg = matches!(engine, Engine::Postgres | Engine::Demo);

    if mysql {
        if let Some(no_index) = row.no_index_used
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

        if let Some(tmp) = row.tmp_disk_tables
            && tmp > 0
        {
            out.push(format!(
                "{} execution(s) created on-disk temporary tables.",
                fmt_int(tmp)
            ));
        }
    }

    if pg {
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

pub fn sql_findings(sql: &str, _engine: Engine) -> Vec<String> {
    let mut out = Vec::new();
    let mut functions: Vec<String> = Vec::new();
    let mut leading_wildcard = false;
    let mut has_or = false;
    let mut has_not_in = false;
    let mut has_loose_compare = false;
    let mut has_subquery = false;

    for segment in predicate_segments(sql) {
        for name in FUNCTION_NAMES {
            if function_wraps_column(segment, name) {
                functions.push(format!("{name}()"));
            }
        }
        leading_wildcard |= has_leading_wildcard(segment);
        has_or |= contains_word(segment, "OR");
        has_not_in |= contains_word(segment, "NOT") && contains_word(segment, "IN");
        has_loose_compare |=
            operator_outside_strings(segment, b"<>") || operator_outside_strings(segment, b"!=");
        has_subquery |= contains_word(segment, "SELECT");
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
    if selects_star(sql) {
        out.push(
            "SELECT * fetches every column; narrowing columns can help covering indexes."
                .to_string(),
        );
    }
    if contains_word(sql, "OFFSET") {
        out.push("OFFSET present; large offsets scan and discard rows.".to_string());
    }
    out
}

// ------------------------------------------------------------------ plan reports

pub fn mysql_plan_report(columns: &[String], rows: &[Vec<Option<String>>]) -> PlanReport {
    let mut lines = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();

    for (n, row) in rows.iter().enumerate() {
        let cells: Vec<String> = columns
            .iter()
            .zip(row)
            .map(|(name, value)| {
                format!(
                    "{name}={}",
                    value.as_deref().filter(|v| !v.is_empty()).unwrap_or("NULL")
                )
            })
            .collect();
        lines.push(format!("#{} {}", n + 1, cells.join(" · ")));

        let get = |name: &str| -> Option<&str> {
            columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .and_then(|i| row.get(i))
                .and_then(|v| v.as_deref())
        };
        let table = get("table").unwrap_or("");
        let access = get("type").unwrap_or("");
        let key = get("key").unwrap_or("");
        let possible = get("possible_keys").unwrap_or("");
        let extra = get("Extra").unwrap_or("");
        let derived = table.starts_with('<');

        if !derived && access.eq_ignore_ascii_case("ALL") {
            let msg = format!("Full table scan on {table}.");
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if !derived
            && key.is_empty()
            && !possible.is_empty()
            && !access.eq_ignore_ascii_case("const")
            && !access.eq_ignore_ascii_case("system")
        {
            let msg = format!("No index chosen for {table} (possible: {possible}).");
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if extra.to_ascii_lowercase().contains("using filesort") {
            let msg = format!("Sorting without an index on {table} (Using filesort).");
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if extra.to_ascii_lowercase().contains("using temporary") {
            let msg = format!("Temporary table needed for {table} (Using temporary).");
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if extra.to_ascii_lowercase().contains("using join buffer") {
            let msg = format!("Join buffer used for {table} (no suitable join index).");
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if let Some(rows) = get("rows").and_then(|v| v.parse::<u64>().ok())
            && rows >= 100_000
        {
            let msg = format!("Large estimated row count on {table}: {}.", fmt_int(rows));
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
    }

    if lines.len() > MAX_PLAN_LINES {
        let extra = lines.len() - MAX_PLAN_LINES;
        lines.truncate(MAX_PLAN_LINES);
        lines.push(format!("… {extra} plan row(s) omitted"));
    }
    PlanReport {
        lines,
        warnings,
        note: None,
        ..Default::default()
    }
}

pub fn postgres_plan_report(lines: &[String], _approximate: bool) -> PlanReport {
    let mut flat = Vec::new();
    for line in lines {
        for part in line.split('\n') {
            flat.push(part.to_string());
        }
    }

    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    let mut sort_seen = false;
    let mut high_rows_seen = false;

    for line in &flat {
        let lower = line.to_ascii_lowercase();
        for marker in ["Seq Scan on ", "Parallel Seq Scan on "] {
            if let Some(pos) = line.find(marker) {
                let rel = line[pos + marker.len()..]
                    .split([' ', '('])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !rel.is_empty() {
                    let msg = format!("Sequential scan on {rel}.");
                    if seen.insert(msg.clone()) {
                        warnings.push(msg);
                    }
                }
            }
        }
        if lower.contains("external merge")
            || lower.contains("disk usage:")
            || lower.contains("batches:")
        {
            let msg = "Sort/hash operation is spilling to disk.".to_string();
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if !sort_seen && lower.trim_start().starts_with("->  sort") {
            sort_seen = true;
            warnings.push(
                "Sort node present; sorting can consume memory or spill to disk.".to_string(),
            );
        }
        if lower.contains("filter:") && line_has_function(line) {
            let msg = "A Filter contains a function call; it may not use an index.".to_string();
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        if !high_rows_seen
            && let Some(rows) = estimated_rows(line)
            && rows >= 100_000
        {
            high_rows_seen = true;
            warnings.push(format!(
                "Large estimated row count in the plan: {}.",
                fmt_int(rows)
            ));
        }
    }

    if flat.len() > MAX_PLAN_LINES {
        let extra = flat.len() - MAX_PLAN_LINES;
        flat.truncate(MAX_PLAN_LINES);
        flat.push(format!("… {extra} plan line(s) omitted"));
    }
    PlanReport {
        lines: flat,
        warnings,
        note: None,
        ..Default::default()
    }
}

fn line_has_function(line: &str) -> bool {
    // Reuse the predicate-aware detector so a function-looking string literal
    // in the Filter line does not produce a false warning.
    FUNCTION_NAMES
        .iter()
        .any(|name| function_wraps_column(line, name))
}

fn estimated_rows(line: &str) -> Option<u64> {
    let pos = line.find("rows=")?;
    let rest = &line[pos + 5..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E'))
        .collect();
    let value: f64 = token.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value.round() as u64)
}

fn parse_cost(text: &str) -> Option<f64> {
    let pos = text.find("cost=")?;
    let rest = &text[pos + 5..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E'))
        .collect();
    let value = token
        .rsplit_once("..")
        .map_or(token.as_str(), |(_, total)| total);
    let value: f64 = value.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn json_f64(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn json_u64(value: &Value, key: &str) -> Option<u64> {
    match value.get(key)? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64)),
        Value::String(text) => text.trim().parse().ok().or_else(|| {
            text.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64)
        }),
        _ => None,
    }
}

fn json_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
}

fn json_detail(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        _ => None,
    }
}

fn json_text_list(value: &Value, key: &str) -> Vec<String> {
    match value.get(key) {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Number(number)) => vec![number.to_string()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

const PG_CONDITION_KEYS: &[&str] = &[
    "Filter",
    "Index Cond",
    "Hash Cond",
    "Merge Cond",
    "Join Filter",
    "Recheck Cond",
    "TID Cond",
    "One-Time Filter",
];

fn subtree_cost(
    index: usize,
    nodes: &[PlanNode],
    children: &[Vec<usize>],
    memo: &mut [Option<f64>],
) -> f64 {
    if let Some(value) = memo[index] {
        return value;
    }
    let value = nodes[index].inclusive_cost.unwrap_or_else(|| {
        let mut sum = 0.0;
        for &child in &children[index] {
            sum += subtree_cost(child, nodes, children, memo);
        }
        sum
    });
    memo[index] = Some(value);
    value
}

fn sum_root_costs(nodes: &[PlanNode], children: &[Vec<usize>], roots: &[usize]) -> f64 {
    let mut memo = vec![None; nodes.len()];
    roots
        .iter()
        .map(|&root| subtree_cost(root, nodes, children, &mut memo))
        .sum()
}

fn finalize_plan_nodes(nodes: &mut [PlanNode], children: &[Vec<usize>], total: f64) {
    let mut memo = vec![None; nodes.len()];
    for index in 0..nodes.len() {
        subtree_cost(index, nodes, children, &mut memo);
    }
    let has_total = total.is_finite() && total > 0.0;
    for (index, node) in nodes.iter_mut().enumerate() {
        let child_sum: f64 = children[index]
            .iter()
            .map(|&child| memo[child].unwrap_or(0.0))
            .sum();
        if let Some(inclusive) = node.inclusive_cost {
            let self_cost = (inclusive - child_sum).max(0.0);
            node.self_cost = Some(self_cost);
            if has_total {
                node.percent = Some((self_cost / total * 100.0).clamp(0.0, 100.0));
            }
        }
    }
}

fn cap_plan_lines(lines: &mut Vec<String>, nodes: &mut [PlanNode]) {
    if lines.len() <= MAX_PLAN_LINES {
        return;
    }
    let extra = lines.len() - MAX_PLAN_LINES;
    lines.truncate(MAX_PLAN_LINES);
    lines.push(format!("… {extra} plan line(s) omitted"));
    for node in nodes {
        if node.line_index.is_some_and(|index| index >= MAX_PLAN_LINES) {
            node.line_index = None;
        }
    }
}

const PG_DETAIL_KEYS: &[&str] = &[
    "Filter",
    "Index Cond",
    "Hash Cond",
    "Merge Cond",
    "Join Filter",
    "Recheck Cond",
    "TID Cond",
    "One-Time Filter",
    "Sort Key",
    "Group Key",
    "Sort Method",
    "Batches",
    "Disk Usage",
];

pub fn postgres_json_plan_report(value: &Value, approximate: bool) -> Result<PlanReport> {
    let plan = match value {
        Value::Array(items) => items.first().and_then(|item| item.get("Plan")),
        _ => value.get("Plan"),
    };
    let Some(plan) = plan else {
        bail!("PostgreSQL EXPLAIN JSON did not contain a Plan");
    };

    let mut lines = Vec::new();
    let mut nodes = Vec::new();
    let mut children = Vec::new();
    let root = build_postgres_json_node(plan, 0, &mut lines, &mut nodes, &mut children)?;
    let roots = [root];
    let total = sum_root_costs(&nodes, &children, &roots);
    finalize_plan_nodes(&mut nodes, &children, total);

    let mut warnings = postgres_plan_report(&lines, approximate).warnings;
    warnings.retain(|warning| !warning.is_empty());
    let cost_basis = (total.is_finite()
        && total > 0.0
        && nodes
            .iter()
            .any(|node| node.percent.is_some_and(|percent| percent > 0.0)))
    .then_some(PlanCostBasis {
        source: PlanCostSource::PostgresJson,
        total_cost: total,
    });
    cap_plan_lines(&mut lines, &mut nodes);

    Ok(PlanReport {
        lines,
        warnings,
        note: None,
        nodes,
        cost_basis,
    })
}

fn build_postgres_json_node(
    node: &Value,
    depth: usize,
    lines: &mut Vec<String>,
    nodes: &mut Vec<PlanNode>,
    children: &mut Vec<Vec<usize>>,
) -> Result<usize> {
    if !node.is_object() {
        bail!("invalid PostgreSQL plan node");
    }
    let label = postgres_json_label(node);
    let startup = json_f64(node, "Startup Cost");
    let total = json_f64(node, "Total Cost");
    let rows = json_u64(node, "Plan Rows");
    let width = json_u64(node, "Plan Width");
    let mut metrics = Vec::new();
    if let Some(total) = total {
        metrics.push(format!("cost={:.2}..{total:.2}", startup.unwrap_or(0.0)));
    }
    if let Some(rows) = rows {
        metrics.push(format!("rows={rows}"));
    }
    if let Some(width) = width {
        metrics.push(format!("width={width}"));
    }
    let suffix = if metrics.is_empty() {
        String::new()
    } else {
        format!("  ({})", metrics.join(" "))
    };
    let line = if depth == 0 {
        format!("{label}{suffix}")
    } else {
        format!("{}->  {label}{suffix}", "  ".repeat(depth))
    };
    let line_index = lines.len();
    lines.push(line);

    let node_type = json_str(node, "Node Type");
    let conditions: Vec<String> = PG_CONDITION_KEYS
        .iter()
        .filter_map(|key| json_detail(node, key))
        .collect();
    let kind = PlanNodeKind::from_type(node_type.as_deref().unwrap_or(""));
    let id = nodes.len();
    nodes.push(PlanNode {
        id,
        depth,
        label,
        estimated_rows: rows,
        inclusive_cost: total,
        self_cost: None,
        percent: None,
        line_index: Some(line_index),
        kind,
        node_type,
        relation: json_str(node, "Relation Name"),
        alias: json_str(node, "Alias"),
        index: json_str(node, "Index Name"),
        conditions,
        sort_keys: json_text_list(node, "Sort Key"),
        group_keys: json_text_list(node, "Group Key"),
    });
    children.push(Vec::new());

    for key in PG_DETAIL_KEYS {
        if let Some(text) = json_detail(node, key) {
            lines.push(format!("{}{key}: {text}", "  ".repeat(depth + 1)));
        }
    }

    if let Some(Value::Array(plans)) = node.get("Plans") {
        for child in plans {
            let child_id = build_postgres_json_node(child, depth + 1, lines, nodes, children)?;
            children[id].push(child_id);
        }
    }
    Ok(id)
}

fn postgres_json_label(node: &Value) -> String {
    let node_type = json_str(node, "Node Type").unwrap_or_else(|| "Plan node".to_string());
    let relation = json_str(node, "Relation Name");
    let alias = json_str(node, "Alias");
    let index = json_str(node, "Index Name");
    let cte = json_str(node, "CTE Name");
    let join_type = json_str(node, "Join Type");
    let subplan = json_str(node, "Subplan Name");

    let mut label = node_type;
    if let Some(index) = index {
        label.push_str(&format!(" using {index}"));
    }
    if let Some(relation) = relation {
        label.push_str(&format!(" on {relation}"));
        if let Some(alias) = alias
            && !alias.eq_ignore_ascii_case(&relation)
        {
            label.push(' ');
            label.push_str(&alias);
        }
    } else if let Some(cte) = cte {
        label.push_str(&format!(" on {cte}"));
    } else if let Some(alias) = alias {
        label.push_str(&format!(" on {alias}"));
    }
    if let Some(join_type) = join_type
        && !join_type.eq_ignore_ascii_case("Inner")
    {
        label.push_str(&format!(" ({join_type} join)"));
    }
    if let Some(subplan) = subplan {
        label.push_str(&format!(" [{subplan}]"));
    }
    label
}

// ------------------------------------------------------------------ MySQL TREE

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn mysql_tree_label(line: &str) -> String {
    let text = line
        .trim_start()
        .strip_prefix("->")
        .unwrap_or(line.trim_start())
        .trim();
    let cut = text.find("(cost=").or_else(|| text.find("(rows="));
    match cut {
        Some(pos) => text[..pos].trim_end().to_string(),
        None => text.to_string(),
    }
}

fn mysql_tree_table(label: &str) -> Option<String> {
    const MARKER: &str = "table scan on ";
    let lower = label.to_ascii_lowercase();
    let pos = lower.find(MARKER)?;
    let table = label[pos + MARKER.len()..]
        .trim_start()
        .trim_start_matches('`')
        .split([' ', '(', '`'])
        .next()
        .unwrap_or("")
        .trim();
    (!table.is_empty()).then(|| table.to_string())
}

fn mysql_tree_metadata(label: &str) -> (PlanNodeKind, Option<String>, Option<String>, Vec<String>) {
    let kind = PlanNodeKind::from_type(label);
    let lower = label.to_ascii_lowercase();
    let relation = if kind == PlanNodeKind::Scan {
        token_after(label, &lower, " on ")
    } else {
        None
    };
    let index = token_after(label, &lower, " using ");
    let mut conditions = Vec::new();
    if kind == PlanNodeKind::Filter
        && let Some((_, condition)) = label.split_once(':')
        && !condition.trim().is_empty()
    {
        conditions.push(condition.trim().to_string());
    }
    (kind, relation, index, conditions)
}

fn token_after(label: &str, lower: &str, marker: &str) -> Option<String> {
    let pos = lower.find(marker)?;
    label[pos + marker.len()..]
        .trim_start()
        .split([' ', '(', ')', ',', '`', '"'])
        .find(|token| !token.is_empty())
        .map(str::to_string)
}

fn push_plan_warning(warnings: &mut Vec<String>, seen: &mut HashSet<String>, message: String) {
    if seen.insert(message.clone()) {
        warnings.push(message);
    }
}

pub fn mysql_tree_plan_report(output: &str) -> Result<PlanReport> {
    let lines: Vec<String> = output.lines().map(str::to_string).collect();
    if lines.is_empty() {
        bail!("MySQL EXPLAIN FORMAT=TREE returned no output");
    }

    let mut nodes: Vec<PlanNode> = Vec::new();
    let mut children = Vec::new();
    let mut roots = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new();

    for (line_index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("->") {
            continue;
        }
        let indent = leading_indent(line);
        while stack
            .last()
            .is_some_and(|&(parent_indent, _)| indent <= parent_indent)
        {
            stack.pop();
        }
        let parent = stack.last().map(|&(_, id)| id);
        let depth = parent.map(|id| nodes[id].depth + 1).unwrap_or(0);
        let label = mysql_tree_label(line);
        let (kind, relation, index, conditions) = mysql_tree_metadata(&label);
        let node_type = Some(label.clone());
        let id = nodes.len();
        nodes.push(PlanNode {
            id,
            depth,
            label,
            estimated_rows: estimated_rows(line),
            inclusive_cost: parse_cost(line),
            self_cost: None,
            percent: None,
            line_index: Some(line_index),
            kind,
            node_type,
            relation,
            alias: None,
            index,
            conditions,
            sort_keys: Vec::new(),
            group_keys: Vec::new(),
        });
        children.push(Vec::new());
        if let Some(parent) = parent {
            children[parent].push(id);
        } else {
            roots.push(id);
        }
        stack.push((indent, id));
    }

    if nodes.is_empty() {
        bail!("MySQL FORMAT=TREE output contained no plan nodes");
    }

    let total = sum_root_costs(&nodes, &children, &roots);
    finalize_plan_nodes(&mut nodes, &children, total);

    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    let mut sort_warned = false;
    let mut temporary_warned = false;
    let mut join_buffer_warned = false;
    for (index, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("filter:") && line_has_function(line) {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                "A Filter contains a function call; it may not use an index.".to_string(),
            );
        }
        if let Some(node) = nodes.iter().find(|node| node.line_index == Some(index)) {
            let label_lower = node.label.to_ascii_lowercase();
            if let Some(table) = mysql_tree_table(&node.label)
                && !table.starts_with('<')
            {
                push_plan_warning(
                    &mut warnings,
                    &mut seen,
                    format!("Full table scan on {table}."),
                );
            }
            if !sort_warned && (label_lower.starts_with("sort") || label_lower.contains("filesort"))
            {
                sort_warned = true;
                push_plan_warning(
                    &mut warnings,
                    &mut seen,
                    "Sort operation present; sorting can consume memory or spill to disk."
                        .to_string(),
                );
            }
            if !temporary_warned && label_lower.contains("temporary table") {
                temporary_warned = true;
                push_plan_warning(
                    &mut warnings,
                    &mut seen,
                    "Temporary table needed; this can be expensive.".to_string(),
                );
            }
            if !join_buffer_warned && label_lower.contains("join buffer") {
                join_buffer_warned = true;
                push_plan_warning(
                    &mut warnings,
                    &mut seen,
                    "Join buffer used (no suitable join index).".to_string(),
                );
            }
            if let Some(rows) = node.estimated_rows
                && rows >= 100_000
            {
                push_plan_warning(
                    &mut warnings,
                    &mut seen,
                    format!("Large estimated row count in the plan: {}.", fmt_int(rows)),
                );
            }
        }
    }

    let cost_basis = (total.is_finite()
        && total > 0.0
        && nodes
            .iter()
            .any(|node| node.percent.is_some_and(|percent| percent > 0.0)))
    .then_some(PlanCostBasis {
        source: PlanCostSource::MySqlTree,
        total_cost: total,
    });

    let mut lines = lines;
    cap_plan_lines(&mut lines, &mut nodes);

    Ok(PlanReport {
        lines,
        warnings,
        note: None,
        nodes,
        cost_basis,
    })
}

// ------------------------------------------------------------------ MySQL JSON

const MYSQL_SUBQUERY_KEYS: &[&str] = &[
    "materialized_from_subquery",
    "attached_subqueries",
    "select_list_subqueries",
    "having_subqueries",
    "order_by_subqueries",
    "group_by_subqueries",
];

#[derive(Default)]
struct MySqlJsonBuild {
    nodes: Vec<PlanNode>,
    lines: Vec<String>,
    query_costs: Vec<f64>,
    warnings: Vec<String>,
    seen: HashSet<String>,
}

impl MySqlJsonBuild {
    fn line(&mut self, label: &str, depth: usize) {
        self.lines
            .push(format!("{}->  {label}", "  ".repeat(depth)));
    }

    fn warn(&mut self, message: String) {
        push_plan_warning(&mut self.warnings, &mut self.seen, message);
    }
}

pub fn mysql_json_plan_report(json: &str) -> Result<PlanReport> {
    let parsed: Value = serde_json::from_str(json)
        .map_err(|error| anyhow::anyhow!("invalid MySQL EXPLAIN JSON: {error}"))?;
    let root = match parsed {
        Value::Array(mut items) => items.drain(..).next().unwrap_or(Value::Null),
        other => other,
    };
    if !root.is_object() {
        bail!("MySQL EXPLAIN JSON did not contain a plan object");
    }

    let mut build = MySqlJsonBuild::default();
    walk_mysql_json(&root, 0, &mut build);
    if build.nodes.is_empty() {
        bail!("MySQL EXPLAIN JSON contained no table entries");
    }

    let known_sum: f64 = build.nodes.iter().filter_map(|node| node.self_cost).sum();
    let query_sum: f64 = build.query_costs.iter().sum();
    let mut total = if query_sum > 0.0 {
        query_sum
    } else {
        known_sum
    };
    if total < known_sum {
        total = known_sum;
    }
    if total > known_sum + 1e-9 {
        let overhead = total - known_sum;
        let id = build.nodes.len();
        build.nodes.push(PlanNode {
            id,
            depth: 0,
            label: "Unattributed/optimizer overhead (derived)".to_string(),
            estimated_rows: None,
            inclusive_cost: Some(overhead),
            self_cost: Some(overhead),
            percent: None,
            line_index: None,
            ..Default::default()
        });
    }
    if total > 0.0 && total.is_finite() {
        for node in &mut build.nodes {
            if let Some(self_cost) = node.self_cost {
                node.percent = Some((self_cost / total * 100.0).clamp(0.0, 100.0));
            }
        }
    }

    let cost_basis = (total.is_finite()
        && total > 0.0
        && build
            .nodes
            .iter()
            .any(|node| node.percent.is_some_and(|percent| percent > 0.0)))
    .then_some(PlanCostBasis {
        source: PlanCostSource::MySqlJson,
        total_cost: total,
    });

    let mut lines = build.lines;
    cap_plan_lines(&mut lines, &mut build.nodes);

    Ok(PlanReport {
        lines,
        warnings: build.warnings,
        note: None,
        nodes: build.nodes,
        cost_basis,
    })
}

fn walk_mysql_json(value: &Value, depth: usize, build: &mut MySqlJsonBuild) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk_mysql_json(item, depth, build);
            }
        }
        Value::Object(map) => {
            if let Some(name) = json_str(value, "table_name") {
                add_mysql_json_table(value, &name, depth, build);
                return;
            }

            if map.contains_key("select_id")
                && let Some(cost) = json_f64(value, "cost").or_else(|| {
                    value
                        .get("cost_info")
                        .and_then(|info| json_f64(info, "query_cost"))
                })
            {
                build.query_costs.push(cost);
            }

            for (flag, message) in [
                (
                    "using_filesort",
                    "Sorting without an index (Using filesort).",
                ),
                (
                    "using_temporary_table",
                    "Temporary table needed (Using temporary).",
                ),
                (
                    "using_join_buffer",
                    "Join buffer used (no suitable join index).",
                ),
            ] {
                if map.get(flag).and_then(Value::as_bool) == Some(true) {
                    build.warn(message.to_string());
                }
            }

            for (key, child) in map {
                match key.as_str() {
                    "query_block" | "table" => walk_mysql_json(child, depth, build),
                    "nested_loop" => {
                        build.line("Nested loop", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "block-nl-join" => {
                        build.line("Block nested loop", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "ordering_operation" => {
                        add_mysql_json_sort(child, depth, build);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "grouping_operation" => {
                        build.line("Grouping", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "duplicates_removal" => {
                        build.line("Distinct", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "union_result" => {
                        build.line("Union", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    "query_specifications" => {
                        build.line("Query specification", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    key if MYSQL_SUBQUERY_KEYS.contains(&key) => {
                        build.line("Subquery", depth);
                        walk_mysql_json(child, depth + 1, build);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn add_mysql_json_table(value: &Value, name: &str, depth: usize, build: &mut MySqlJsonBuild) {
    let access = json_str(value, "access_type").unwrap_or_default();
    let access_name = if access.is_empty() {
        "Index"
    } else {
        access.as_str()
    };
    let key = json_str(value, "key");
    let possible = json_detail(value, "possible_keys");
    let rows = json_u64(value, "rows_examined_per_scan")
        .or_else(|| json_u64(value, "rows_produced_per_join"))
        .or_else(|| json_u64(value, "rows"));
    let cost = mysql_table_cost(value);

    let label = if access.eq_ignore_ascii_case("ALL") {
        format!("Table scan on {name}")
    } else if let Some(key) = &key {
        format!("{access_name} access on {name} using {key}")
    } else if access.is_empty() {
        format!("Table {name}")
    } else {
        format!("{access_name} access on {name}")
    };
    let metrics = match (cost, rows) {
        (Some(cost), Some(rows)) => format!("  (cost={cost:.2} rows={rows})"),
        (Some(cost), None) => format!("  (cost={cost:.2})"),
        (None, Some(rows)) => format!("  (rows={rows})"),
        (None, None) => String::new(),
    };
    let line_index = build.lines.len();
    build
        .lines
        .push(format!("{}->  {label}{metrics}", "  ".repeat(depth)));
    let id = build.nodes.len();
    build.nodes.push(PlanNode {
        id,
        depth,
        label,
        estimated_rows: rows,
        inclusive_cost: cost,
        self_cost: cost,
        percent: None,
        line_index: Some(line_index),
        kind: PlanNodeKind::Scan,
        node_type: Some(if access.is_empty() {
            "Table".to_string()
        } else {
            format!("{access} access")
        }),
        relation: Some(name.to_string()),
        alias: None,
        index: key.clone(),
        conditions: json_str(value, "attached_condition").into_iter().collect(),
        sort_keys: Vec::new(),
        group_keys: Vec::new(),
    });
    if let Some(condition) = json_str(value, "attached_condition") {
        build.lines.push(format!(
            "{}  Condition: {condition}",
            "  ".repeat(depth + 1)
        ));
    }

    if access.eq_ignore_ascii_case("ALL") && !name.starts_with('<') {
        build.warn(format!("Full table scan on {name}."));
    }
    if key.is_none()
        && possible.as_deref().is_some_and(|value| !value.is_empty())
        && !access.eq_ignore_ascii_case("const")
        && !access.eq_ignore_ascii_case("system")
    {
        build.warn(format!(
            "No index chosen for {name} (possible: {}).",
            possible.unwrap_or_default()
        ));
    }
    if let Some(rows) = rows
        && rows >= 100_000
    {
        build.warn(format!(
            "Large estimated row count on {name}: {}.",
            fmt_int(rows)
        ));
    }
    for (flag, message) in [
        (
            "using_filesort",
            "Sorting without an index (Using filesort).",
        ),
        (
            "using_temporary_table",
            "Temporary table needed (Using temporary).",
        ),
        (
            "using_join_buffer",
            "Join buffer used (no suitable join index).",
        ),
    ] {
        if value.get(flag).and_then(Value::as_bool) == Some(true) {
            build.warn(message.to_string());
        }
    }

    for subquery in MYSQL_SUBQUERY_KEYS {
        if let Some(child) = value.get(*subquery) {
            build.line("Subquery", depth + 1);
            walk_mysql_json(child, depth + 2, build);
        }
    }
}

fn mysql_table_cost(value: &Value) -> Option<f64> {
    let info = value.get("cost_info");
    let read = info.and_then(|info| json_f64(info, "read_cost"));
    let eval = info.and_then(|info| json_f64(info, "eval_cost"));
    if read.is_some() || eval.is_some() {
        return Some(read.unwrap_or(0.0) + eval.unwrap_or(0.0));
    }
    json_f64(value, "cost").or_else(|| info.and_then(|info| json_f64(info, "prefix_cost")))
}

fn add_mysql_json_sort(value: &Value, depth: usize, build: &mut MySqlJsonBuild) {
    let cost = value
        .get("cost_info")
        .and_then(|info| json_f64(info, "sort_cost"))
        .or_else(|| json_f64(value, "sort_cost"));
    if let Some(cost) = cost {
        let line_index = build.lines.len();
        build
            .lines
            .push(format!("{}->  Sort  (cost={cost:.2})", "  ".repeat(depth)));
        let id = build.nodes.len();
        build.nodes.push(PlanNode {
            id,
            depth,
            label: "Sort".to_string(),
            estimated_rows: None,
            inclusive_cost: Some(cost),
            self_cost: Some(cost),
            percent: None,
            line_index: Some(line_index),
            kind: PlanNodeKind::Sort,
            node_type: Some("Sort".to_string()),
            ..Default::default()
        });
    } else {
        build.line("Sort", depth);
    }
}

// --------------------------------------------------------------- validation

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

// ---------------------------------------------------------------------- scanner

#[derive(Debug)]
struct Word {
    upper: String,
    start: usize,
    end: usize,
}

fn word_spans(sql: &str) -> Vec<Word> {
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

fn code_mask(sql: &str) -> Vec<bool> {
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

fn operator_outside_strings(text: &str, needle: &[u8]) -> bool {
    let mask = code_mask(text);
    let bytes = text.as_bytes();
    bytes
        .windows(needle.len())
        .enumerate()
        .any(|(i, w)| w == needle && (i..i + needle.len()).all(|k| mask[k]))
}

fn contains_word(text: &str, word: &str) -> bool {
    word_spans(text).iter().any(|w| w.upper == word)
}

fn predicate_segments(sql: &str) -> Vec<&str> {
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
    for word in word_spans(sql) {
        if START.contains(&word.upper.as_str()) {
            if let Some(s) = start.take() {
                let segment = sql[s..word.start].trim();
                if !segment.is_empty() {
                    out.push(segment);
                }
            }
            start = Some(word.end);
        } else if STOP.contains(&word.upper.as_str())
            && let Some(s) = start.take()
        {
            let segment = sql[s..word.start].trim();
            if !segment.is_empty() {
                out.push(segment);
            }
        }
    }
    if let Some(s) = start {
        let segment = sql[s..].trim();
        if !segment.is_empty() {
            out.push(segment);
        }
    }
    out
}

fn has_leading_wildcard(segment: &str) -> bool {
    for word in word_spans(segment) {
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

fn function_wraps_column(segment: &str, name: &str) -> bool {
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

fn read_word(text: &str) -> (&str, &str) {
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

fn selects_star(sql: &str) -> bool {
    let mask = code_mask(sql);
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
        }
    }

    #[test]
    fn detects_function_and_or_in_predicates() {
        let findings = sql_findings(
            "SELECT * FROM orders WHERE DATE(created_at) = '2026-01-01' OR status = ?",
            Engine::MySql,
        );
        assert!(findings.iter().any(|f| f.contains("DATE()")));
        assert!(findings.iter().any(|f| f.contains("OR")));
        assert!(findings.iter().any(|f| f.contains("SELECT *")));
    }

    #[test]
    fn ignores_functions_in_select_list_and_literals() {
        let findings = sql_findings("SELECT LOWER(name) FROM users WHERE id = ?", Engine::MySql);
        assert!(!findings.iter().any(|f| f.contains("LOWER")));

        let findings = sql_findings(
            "SELECT * FROM users WHERE LOWER('X') = ? AND created_at > NOW()",
            Engine::MySql,
        );
        assert!(!findings.iter().any(|f| f.contains("LOWER")));
    }

    #[test]
    fn plain_equality_predicates_have_no_function_finding() {
        let findings = sql_findings(
            "SELECT * FROM payments.charges WHERE customer_id = ? AND created_at > ?",
            Engine::MySql,
        );
        assert!(!findings.iter().any(|f| f.contains("function")));
    }

    #[test]
    fn detects_extract_on_column() {
        let findings = sql_findings(
            "SELECT 1 FROM events WHERE EXTRACT(YEAR FROM occurred_at) = 2026",
            Engine::Postgres,
        );
        assert!(findings.iter().any(|f| f.contains("EXTRACT()")));
    }

    #[test]
    fn leading_wildcard_and_params() {
        assert!(
            sql_findings("SELECT id FROM t WHERE name LIKE '%bob'", Engine::MySql)
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
        assert!(
            !sql_findings("SELECT id FROM t WHERE name LIKE 'bob%'", Engine::MySql)
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
        assert!(
            !sql_findings("SELECT id FROM t WHERE name LIKE ?", Engine::MySql)
                .iter()
                .any(|f| f.contains("leading-wildcard"))
        );
    }

    #[test]
    fn keywords_in_strings_are_ignored() {
        let findings = sql_findings(
            "SELECT id FROM t WHERE note = 'OR LOWER(x)' AND id = 1",
            Engine::MySql,
        );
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
        let mysql = counter_findings(&r, Engine::MySql);
        assert!(mysql.iter().any(|f| f.contains("no index")));
        assert!(mysql.iter().any(|f| f.contains("rows examined")));
        assert!(counter_findings(&r, Engine::Postgres).is_empty());

        r.cache_hit_pct = Some(80.0);
        r.blocks_touched = Some(2_000_000);
        let pg = counter_findings(&r, Engine::Postgres);
        assert!(pg.iter().any(|f| f.contains("cache hit")));
        assert!(pg.iter().any(|f| f.contains("blocks")));
    }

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

    #[test]
    fn mysql_plan_report_warns_on_full_scan() {
        let columns = vec![
            "id".to_string(),
            "table".to_string(),
            "type".to_string(),
            "possible_keys".to_string(),
            "key".to_string(),
            "rows".to_string(),
            "Extra".to_string(),
        ];
        let rows = vec![vec![
            Some("1".into()),
            Some("orders".into()),
            Some("ALL".into()),
            Some("idx_created".into()),
            None,
            Some("120000".into()),
            Some("Using where; Using filesort".into()),
        ]];
        let report = mysql_plan_report(&columns, &rows);
        assert!(report.cost_basis.is_none());
        assert!(report.nodes.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Full table scan"))
        );
        assert!(report.warnings.iter().any(|w| w.contains("No index")));
        assert!(report.warnings.iter().any(|w| w.contains("filesort")));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Large estimated"))
        );
    }

    #[test]
    fn postgres_plan_report_warns_on_seq_scan() {
        let lines = vec![
            "Seq Scan on orders  (cost=0.00..100.00 rows=200000 width=64)".to_string(),
            "  Filter: (date(created_at) > '2026-01-01'::date)".to_string(),
            "  ->  Sort  (cost=1.00..2.00 rows=10 width=4)".to_string(),
        ];
        let report = postgres_plan_report(&lines, true);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Sequential scan"))
        );
        assert!(report.warnings.iter().any(|w| w.contains("Filter")));
        assert!(report.warnings.iter().any(|w| w.contains("Sort node")));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Large estimated"))
        );

        let plain = vec![
            "Seq Scan on charges  (cost=0.00..100.00 rows=10 width=64)".to_string(),
            "  Filter: (customer_id = 1)".to_string(),
            "  Filter: (note = 'date(created_at)'::text)".to_string(),
        ];
        let report = postgres_plan_report(&plain, false);
        assert!(
            !report.warnings.iter().any(|w| w.contains("Filter")),
            "plain predicates must not be reported as functions: {:?}",
            report.warnings
        );
    }

    #[test]
    fn select_star_ignores_count_and_multiply() {
        assert!(selects_star("SELECT * FROM t"));
        assert!(selects_star("SELECT DISTINCT * FROM t"));
        assert!(!selects_star("SELECT count(*) FROM t"));
        assert!(!selects_star("SELECT a * b FROM t"));
        assert!(!selects_star("SELECT 'SELECT *' FROM t"));
    }

    #[test]
    fn sorts_a_row_still_compiles() {
        // Keeps the test module honest about QueryRow changes.
        let mut rows = vec![row("SELECT 1")];
        crate::model::sort_rows(&mut rows, SortSpec::default());
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn postgres_json_reports_self_cost_hotspots() {
        let plan = serde_json::json!([{
            "Plan": {
                "Node Type": "Nested Loop",
                "Startup Cost": 0.0,
                "Total Cost": 100.0,
                "Plan Rows": 10,
                "Plan Width": 8,
                "Plans": [
                    {
                        "Node Type": "Seq Scan",
                        "Relation Name": "orders",
                        "Alias": "orders",
                        "Startup Cost": 0.0,
                        "Total Cost": 70.0,
                        "Plan Rows": 200000,
                        "Plan Width": 4,
                        "Filter": "(status = 1)"
                    },
                    {
                        "Node Type": "Index Scan",
                        "Index Name": "idx_customers",
                        "Relation Name": "customers",
                        "Alias": "customers",
                        "Startup Cost": 0.0,
                        "Total Cost": 20.0,
                        "Plan Rows": 1,
                        "Plan Width": 4,
                        "Index Cond": "(id = 1)"
                    }
                ]
            }
        }]);
        let report = postgres_json_plan_report(&plan, false).unwrap();
        let basis = report.cost_basis.as_ref().unwrap();
        assert_eq!(basis.source, PlanCostSource::PostgresJson);
        assert_eq!(basis.total_cost, 100.0);
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("Seq Scan on orders"))
        );
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("Index Cond: (id = 1)"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Sequential scan"))
        );

        let hotspots = report.hotspots(3);
        assert_eq!(hotspots[0].label, "Seq Scan on orders");
        assert!((hotspots[0].percent.unwrap() - 70.0).abs() < 0.01);
        assert!((hotspots[1].percent.unwrap() - 20.0).abs() < 0.01);
        assert!((hotspots[2].percent.unwrap() - 10.0).abs() < 0.01);
        let sum: f64 = hotspots.iter().filter_map(|node| node.percent).sum();
        assert!((sum - 100.0).abs() < 0.01);
    }

    #[test]
    fn postgres_json_clamps_costs_and_skips_missing_ones() {
        let plan = serde_json::json!([{
            "Plan": {
                "Node Type": "Nested Loop",
                "Total Cost": 10.0,
                "Plan Rows": 1,
                "Plans": [
                    {"Node Type": "Seq Scan", "Relation Name": "a", "Total Cost": 15.0},
                    {"Node Type": "Result"}
                ]
            }
        }]);
        let report = postgres_json_plan_report(&plan, false).unwrap();
        let root = &report.nodes[0];
        assert_eq!(root.self_cost, Some(0.0));
        let child = report
            .nodes
            .iter()
            .find(|node| node.label == "Seq Scan on a")
            .unwrap();
        assert_eq!(child.percent, Some(100.0));
        let result = report
            .nodes
            .iter()
            .find(|node| node.label == "Result")
            .unwrap();
        assert!(result.self_cost.is_none());
        assert!(result.percent.is_none());
    }

    #[test]
    fn postgres_json_zero_total_has_no_breakdown() {
        let plan = serde_json::json!([{
            "Plan": {"Node Type": "Result", "Total Cost": 0.0, "Plan Rows": 1}
        }]);
        let report = postgres_json_plan_report(&plan, false).unwrap();
        assert!(report.cost_basis.is_none());
        assert!(report.nodes.iter().all(|node| node.percent.is_none()));
    }

    #[test]
    fn mysql_tree_reports_self_cost_and_handles_transparent_nodes() {
        let output = "\
-> Nested loop inner join  (cost=1.15 rows=2)
    -> Index scan on t2 using PRIMARY  (cost=0.45 rows=2)
    -> Single-row index lookup on t1 using PRIMARY (i=t2.i)  (cost=0.30 rows=1)
";
        let report = mysql_tree_plan_report(output).unwrap();
        let basis = report.cost_basis.as_ref().unwrap();
        assert_eq!(basis.source, PlanCostSource::MySqlTree);
        assert!((basis.total_cost - 1.15).abs() < 0.001);
        let hotspots = report.hotspots(3);
        assert_eq!(hotspots.len(), 3);
        assert!(
            hotspots
                .iter()
                .any(|node| node.label.contains("Index scan on t2"))
        );
        let root = report
            .nodes
            .iter()
            .find(|node| node.label.starts_with("Nested loop"))
            .unwrap();
        assert!((root.self_cost.unwrap() - 0.40).abs() < 0.001);

        let transparent = "\
-> Root  (cost=10)
    -> Wrapper
        -> Child  (cost=6)
";
        let report = mysql_tree_plan_report(transparent).unwrap();
        let root = &report.nodes[0];
        assert_eq!(root.self_cost, Some(4.0));
        assert!(
            report
                .nodes
                .iter()
                .all(|node| node.percent.is_some() || node.self_cost.is_none())
        );
    }

    #[test]
    fn mysql_tree_warns_about_scans_and_large_rows() {
        let report = mysql_tree_plan_report(
            "-> Table scan on `orders`  (cost=10.0 rows=200000)\n\
             -> Table scan on <derived2>  (cost=1.0 rows=20)\n",
        )
        .unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Full table scan on orders"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Large estimated row count"))
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("<derived2>"))
        );
    }

    #[test]
    fn mysql_json_reads_cost_info_and_derived_overhead() {
        let json = r#"{
          "query_block": {
            "select_id": 1,
            "cost_info": {"query_cost": "100.00"},
            "nested_loop": [
              {"table": {
                "table_name": "orders",
                "access_type": "ALL",
                "rows_examined_per_scan": 200000,
                "possible_keys": ["idx_status"],
                "cost_info": {"read_cost": "70.00", "eval_cost": "10.00"}
              }},
              {"table": {
                "table_name": "customers",
                "access_type": "eq_ref",
                "key": "PRIMARY",
                "rows_examined_per_scan": 1,
                "cost_info": {"read_cost": "10.00", "eval_cost": "2.00"}
              }}
            ]
          }
        }"#;
        let report = mysql_json_plan_report(json).unwrap();
        let basis = report.cost_basis.as_ref().unwrap();
        assert_eq!(basis.source, PlanCostSource::MySqlJson);
        assert!((basis.total_cost - 100.0).abs() < 0.01);
        let orders = report
            .nodes
            .iter()
            .find(|node| node.label.contains("orders"))
            .unwrap();
        assert!((orders.percent.unwrap() - 80.0).abs() < 0.01);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("Full table scan on orders"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("No index chosen for orders"))
        );
        assert!(
            report
                .nodes
                .iter()
                .any(|node| node.label.contains("Unattributed"))
        );
    }

    #[test]
    fn mysql_json_reads_mariadb_cost_and_rejects_bad_json() {
        let report = mysql_json_plan_report(
            r#"{"query_block":{"select_id":1,"cost":50.0,"table":{"table_name":"t","access_type":"ALL","rows":10,"cost":50.0}}}"#,
        )
        .unwrap();
        let basis = report.cost_basis.as_ref().unwrap();
        assert!((basis.total_cost - 50.0).abs() < 0.01);
        assert_eq!(report.hotspots(1)[0].percent, Some(100.0));
        assert!(mysql_json_plan_report("not json").is_err());
        assert!(mysql_json_plan_report(r#"{"unexpected":true}"#).is_err());
    }

    #[test]
    fn mysql_json_traverses_block_nested_loop_and_union() {
        let json = r#"{
          "query_block": {
            "select_id": 1,
            "cost": 100.0,
            "block-nl-join": {
              "table": {"table_name": "outer_t", "access_type": "ALL", "cost": 60.0}
            },
            "union_result": {
              "query_specifications": [{
                "query_block": {
                  "select_id": 2,
                  "cost": 40.0,
                  "table": {"table_name": "inner_t", "access_type": "index", "cost": 40.0}
                }
              }]
            }
          }
        }"#;
        let report = mysql_json_plan_report(json).unwrap();
        assert!(
            report
                .nodes
                .iter()
                .any(|node| node.label.contains("outer_t"))
        );
        assert!(
            report
                .nodes
                .iter()
                .any(|node| node.label.contains("inner_t"))
        );
        assert!(report.cost_basis.is_some());
    }

    #[test]
    fn plan_line_cap_keeps_hotspots_and_clears_late_indexes() {
        let mut output = String::new();
        for index in 0..500 {
            output.push_str(&format!("-> Node {index}  (cost=1 rows=1)\n"));
        }
        let report = mysql_tree_plan_report(&output).unwrap();
        assert_eq!(report.lines.len(), MAX_PLAN_LINES + 1);
        assert!(
            report
                .lines
                .last()
                .unwrap()
                .contains("plan line(s) omitted")
        );
        assert!(report.nodes[450].line_index.is_none());
        assert!(!report.hotspots(1).is_empty());
    }
}
