//! MySQL / MariaDB `EXPLAIN FORMAT=JSON` report and cost-free structural
//! signature extraction.

use crate::plan_common::{
    cap_plan_lines, json_detail, json_f64, json_str, json_u64, plan_cost_basis, push_plan_warning,
};
use anyhow::{Result, bail};
use qprof_core::fmt::fmt_int;
use qprof_core::history::{PlanSignature, PlanStep};
use qprof_core::model::{PlanCostSource, PlanNode, PlanNodeKind, PlanReport};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

/// Canonical traversal order for MySQL/MariaDB JSON plan operators, shared by
/// both report rendering (`walk_mysql_json`) and structural signature hashing
/// (`walk_mysql_sig`) so they stay in exact lockstep regardless of JSON key order.
const MYSQL_STRUCTURAL_OPS: &[(&str, &str, &str)] = &[
    ("ordering_operation", "sort", "Sort"),
    ("grouping_operation", "group", "Grouping"),
    ("duplicates_removal", "distinct", "Distinct"),
    ("union_result", "union", "Union"),
    ("query_specifications", "query_spec", "Query specification"),
    ("nested_loop", "nested_loop", "Nested loop"),
    ("block-nl-join", "block_nl_join", "Block nested loop"),
];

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

    let cost_basis = plan_cost_basis(PlanCostSource::MySqlJson, total, &build.nodes);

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

fn collect_mysql_flags(map: &serde_json::Map<String, Value>) -> BTreeSet<String> {
    let mut flags = BTreeSet::new();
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
            flags.insert(label.to_string());
        }
    }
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
                            flags: BTreeSet::new(),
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
            for &(key, op, _) in MYSQL_STRUCTURAL_OPS {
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
                        flags: BTreeSet::new(),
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

            // Visit structural keys in the exact same canonical order as `walk_mysql_sig`.
            if let Some(child) = map.get("query_block") {
                walk_mysql_json(child, depth, build);
            }
            for &(key, _, label) in MYSQL_STRUCTURAL_OPS {
                if let Some(child) = map.get(key) {
                    if key == "ordering_operation" {
                        add_mysql_json_sort(child, depth, build);
                    } else {
                        build.line(label, depth);
                    }
                    walk_mysql_json(child, depth + 1, build);
                }
            }
            if let Some(child) = map.get("table") {
                walk_mysql_json(child, depth, build);
            }
            for subquery in MYSQL_SUBQUERY_KEYS {
                if let Some(child) = map.get(*subquery) {
                    build.line("Subquery", depth);
                    walk_mysql_json(child, depth + 1, build);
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
        conditions: json_str(value, "attached_condition").into_iter().collect(),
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

