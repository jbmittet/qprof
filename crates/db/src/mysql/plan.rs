//! MySQL / MariaDB EXPLAIN parsing: traditional tabular output,
//! FORMAT=TREE and FORMAT=JSON.

use crate::plan_common::{
    MAX_PLAN_LINES, cap_plan_lines, estimated_rows, finalize_plan_nodes, json_detail, json_f64,
    json_str, json_u64, parse_cost, push_plan_warning, sum_root_costs,
};
use anyhow::{Result, bail};
use db_tools_core::fmt::fmt_int;
use db_tools_core::history::{PlanSignature, PlanStep};
use db_tools_core::model::{PlanCostBasis, PlanCostSource, PlanNode, PlanNodeKind, PlanReport};
use db_tools_core::sql::line_has_function;
use serde_json::Value;
use std::collections::HashSet;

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
        ..Default::default()
    })
}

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
    let signature = extract_mysql_json_signature(&root);

    Ok(PlanReport {
        lines,
        warnings: build.warnings,
        note: None,
        nodes: build.nodes,
        cost_basis,
        signature: (!signature.is_empty()).then_some(signature),
        ..Default::default()
    })
}

/// Build a cost-free, literal-free structural signature from MySQL/MariaDB
/// `EXPLAIN FORMAT=JSON` output.
pub fn mysql_json_plan_signature(json: &str) -> Result<PlanSignature> {
    let parsed: Value = serde_json::from_str(json)
        .map_err(|error| anyhow::anyhow!("invalid MySQL EXPLAIN JSON: {error}"))?;
    let root = match parsed {
        Value::Array(mut items) => items.drain(..).next().unwrap_or(Value::Null),
        other => other,
    };
    if !root.is_object() {
        bail!("MySQL EXPLAIN JSON did not contain a plan object");
    }
    let sig = extract_mysql_json_signature(&root);
    if sig.is_empty() {
        bail!("MySQL EXPLAIN JSON contained no structural plan steps");
    }
    Ok(sig)
}

fn extract_mysql_json_signature(root: &Value) -> PlanSignature {
    let mut steps = Vec::new();
    walk_mysql_sig(root, 0, &mut steps);
    PlanSignature { steps }
}

fn collect_mysql_flags(map: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut flags = Vec::new();
    for (key, label) in [
        ("using_filesort", "filesort"),
        ("using_temporary_table", "temporary_table"),
        ("using_join_buffer", "join_buffer"),
        ("using_index", "covering_index"),
    ] {
        let enabled = match map.get(key) {
            Some(Value::Bool(true)) => true,
            Some(Value::String(s)) if !s.is_empty() => true,
            _ => false,
        };
        if enabled {
            flags.push(label.to_string());
        }
    }
    flags.sort();
    flags.dedup();
    flags
}

fn walk_mysql_sig(value: &Value, depth: usize, steps: &mut Vec<PlanStep>) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk_mysql_sig(item, depth, steps);
            }
        }
        Value::Object(map) => {
            if let Some(name) = json_str(value, "table_name") {
                let key_parts = map
                    .get("used_key_parts")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                steps.push(PlanStep {
                    depth,
                    op: "table".to_string(),
                    table: Some(name),
                    access: json_str(value, "access_type"),
                    index: json_str(value, "key"),
                    key_parts,
                    flags: collect_mysql_flags(map),
                });
                for subquery in MYSQL_SUBQUERY_KEYS {
                    if let Some(child) = map.get(*subquery) {
                        steps.push(PlanStep {
                            depth: depth + 1,
                            op: (*subquery).to_string(),
                            table: None,
                            access: None,
                            index: None,
                            key_parts: Vec::new(),
                            flags: Vec::new(),
                        });
                        walk_mysql_sig(child, depth + 2, steps);
                    }
                }
                return;
            }

            // Visit structural keys in deterministic canonical order so the
            // signature hash is invariant to JSON key ordering.
            let block_flags = collect_mysql_flags(map);
            if !block_flags.is_empty() && map.contains_key("select_id") {
                steps.push(PlanStep {
                    depth,
                    op: "query_block".to_string(),
                    table: None,
                    access: None,
                    index: None,
                    key_parts: Vec::new(),
                    flags: block_flags,
                });
            }

            if let Some(child) = map.get("query_block") {
                walk_mysql_sig(child, depth, steps);
            }
            for (key, op) in [
                ("ordering_operation", "sort"),
                ("grouping_operation", "group"),
                ("duplicates_removal", "distinct"),
                ("union_result", "union"),
                ("query_specifications", "query_spec"),
                ("nested_loop", "nested_loop"),
                ("block-nl-join", "block_nl_join"),
            ] {
                if let Some(child) = map.get(key) {
                    let child_flags = child
                        .as_object()
                        .map(collect_mysql_flags)
                        .unwrap_or_default();
                    steps.push(PlanStep {
                        depth,
                        op: op.to_string(),
                        table: None,
                        access: None,
                        index: None,
                        key_parts: Vec::new(),
                        flags: child_flags,
                    });
                    walk_mysql_sig(child, depth + 1, steps);
                }
            }
            if let Some(child) = map.get("table") {
                walk_mysql_sig(child, depth, steps);
            }
            for subquery in MYSQL_SUBQUERY_KEYS {
                if let Some(child) = map.get(*subquery) {
                    steps.push(PlanStep {
                        depth,
                        op: (*subquery).to_string(),
                        table: None,
                        access: None,
                        index: None,
                        key_parts: Vec::new(),
                        flags: Vec::new(),
                    });
                    walk_mysql_sig(child, depth + 1, steps);
                }
            }
        }
        _ => {}
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn mysql_json_signature_ignores_costs_rows_and_literals_but_tracks_structure() {
        let base = r#"{
          "query_block": {
            "select_id": 1,
            "cost_info": {"query_cost": "100.00"},
            "nested_loop": [
              {"table": {
                "table_name": "orders",
                "access_type": "ALL",
                "rows_examined_per_scan": 50000,
                "filtered": "10.00",
                "attached_condition": "(`orders`.`status` = 'pending')",
                "cost_info": {"read_cost": "70.00", "eval_cost": "10.00"}
              }},
              {"table": {
                "table_name": "customers",
                "access_type": "eq_ref",
                "key": "PRIMARY",
                "used_key_parts": ["id"],
                "rows_examined_per_scan": 1,
                "cost_info": {"read_cost": "10.00", "eval_cost": "2.00"}
              }}
            ]
          }
        }"#;
        let same_structure_different_estimates = r#"{
          "query_block": {
            "select_id": 1,
            "cost_info": {"query_cost": "987654.32"},
            "nested_loop": [
              {"table": {
                "table_name": "orders",
                "access_type": "ALL",
                "rows_examined_per_scan": 999999,
                "filtered": "42.50",
                "attached_condition": "(`orders`.`status` = 'shipped')",
                "cost_info": {"read_cost": "999.00", "eval_cost": "888.00"}
              }},
              {"table": {
                "table_name": "customers",
                "access_type": "eq_ref",
                "key": "PRIMARY",
                "used_key_parts": ["id"],
                "rows_examined_per_scan": 5,
                "cost_info": {"read_cost": "55.00", "eval_cost": "9.00"}
              }}
            ]
          }
        }"#;
        let indexed = r#"{
          "query_block": {
            "select_id": 1,
            "nested_loop": [
              {"table": {
                "table_name": "orders",
                "access_type": "ref",
                "key": "idx_orders_status",
                "used_key_parts": ["status"]
              }},
              {"table": {
                "table_name": "customers",
                "access_type": "eq_ref",
                "key": "PRIMARY",
                "used_key_parts": ["id"]
              }}
            ]
          }
        }"#;

        let s1 = mysql_json_plan_signature(base).unwrap();
        let s2 = mysql_json_plan_signature(same_structure_different_estimates).unwrap();
        let s3 = mysql_json_plan_signature(indexed).unwrap();
        assert_eq!(s1.hash(), s2.hash());
        assert_ne!(s1.hash(), s3.hash());
        let diffs = db_tools_core::history::diff_signatures(&s1, &s3);
        assert!(diffs.iter().any(|d| d.contains("orders: ALL → ref (idx_orders_status")));
    }
}
