//! PostgreSQL EXPLAIN parsing: FORMAT=JSON with a FORMAT=TEXT fallback.

use crate::plan_common::{
    MAX_PLAN_LINES, cap_plan_lines, estimated_rows, finalize_plan_nodes, json_detail, json_f64,
    json_str, json_text_list, json_u64, sum_root_costs,
};
use anyhow::{Result, bail};
use db_tools_core::fmt::fmt_int;
use db_tools_core::history::{PlanSignature, PlanStep};
use db_tools_core::model::{PlanCostBasis, PlanCostSource, PlanNode, PlanNodeKind, PlanReport};
use db_tools_core::sql::line_has_function;
use serde_json::Value;
use std::collections::HashSet;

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
    let signature = extract_postgres_plan_signature(plan);

    Ok(PlanReport {
        lines,
        warnings,
        note: None,
        nodes,
        cost_basis,
        signature: (!signature.is_empty()).then_some(signature),
        ..Default::default()
    })
}

/// Build a cost-free, literal-free structural signature from PostgreSQL
/// `EXPLAIN (FORMAT JSON)` output.
pub fn postgres_json_plan_signature(value: &Value) -> Result<PlanSignature> {
    let plan = match value {
        Value::Array(items) => items.first().and_then(|item| item.get("Plan")),
        _ => value.get("Plan"),
    };
    let Some(plan) = plan else {
        bail!("PostgreSQL EXPLAIN JSON did not contain a Plan");
    };
    let sig = extract_postgres_plan_signature(plan);
    if sig.is_empty() {
        bail!("PostgreSQL EXPLAIN JSON contained no plan steps");
    }
    Ok(sig)
}

fn extract_postgres_plan_signature(plan: &Value) -> PlanSignature {
    let mut steps = Vec::new();
    walk_postgres_sig(plan, 0, &mut steps);
    PlanSignature { steps }
}

fn walk_postgres_sig(node: &Value, depth: usize, steps: &mut Vec<PlanStep>) {
    let Some(map) = node.as_object() else {
        return;
    };
    let node_type = json_str(node, "Node Type").unwrap_or_else(|| "Plan".to_string());
    let join_type = json_str(node, "Join Type");
    let strategy = json_str(node, "Strategy");
    let op = match (join_type, strategy) {
        (Some(jt), _) => format!("{node_type} ({jt})"),
        (None, Some(st)) => format!("{node_type} ({st})"),
        (None, None) => node_type.clone(),
    };
    let table = json_str(node, "Relation Name").or_else(|| json_str(node, "CTE Name"));
    let index = json_str(node, "Index Name");
    let access = table.as_ref().map(|_| node_type.clone());

    let mut flags = Vec::new();
    if map.get("Parallel Aware").and_then(Value::as_bool) == Some(true)
        || node_type.starts_with("Parallel ")
    {
        flags.push("parallel".to_string());
    }
    if json_str(node, "Sort Space Type")
        .is_some_and(|s| s.eq_ignore_ascii_case("Disk"))
    {
        flags.push("disk_sort".to_string());
    }
    if json_u64(node, "Hash Batches").is_some_and(|b| b > 1) {
        flags.push("hash_batches".to_string());
    }
    flags.sort();
    flags.dedup();

    steps.push(PlanStep {
        depth,
        op,
        table,
        access,
        index,
        key_parts: Vec::new(),
        flags,
    });

    if let Some(Value::Array(children)) = map.get("Plans") {
        for child in children {
            walk_postgres_sig(child, depth + 1, steps);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn postgres_json_signature_ignores_costs_and_detects_index_switch() {
        let seq_a = serde_json::json!([{
            "Plan": {
                "Node Type": "Seq Scan",
                "Relation Name": "orders",
                "Startup Cost": 0.0,
                "Total Cost": 1200.0,
                "Plan Rows": 50000,
                "Plan Width": 64,
                "Filter": "(status = 'open')"
            }
        }]);
        let seq_b = serde_json::json!([{
            "Plan": {
                "Node Type": "Seq Scan",
                "Relation Name": "orders",
                "Startup Cost": 0.0,
                "Total Cost": 98765.0,
                "Plan Rows": 999999,
                "Plan Width": 128,
                "Filter": "(status = 'closed')"
            }
        }]);
        let idx = serde_json::json!([{
            "Plan": {
                "Node Type": "Index Scan",
                "Relation Name": "orders",
                "Index Name": "idx_orders_status",
                "Startup Cost": 0.42,
                "Total Cost": 8.44,
                "Plan Rows": 12,
                "Plan Width": 64
            }
        }]);

        let s1 = postgres_json_plan_signature(&seq_a).unwrap();
        let s2 = postgres_json_plan_signature(&seq_b).unwrap();
        let s3 = postgres_json_plan_signature(&idx).unwrap();
        assert_eq!(s1.hash(), s2.hash());
        assert_ne!(s1.hash(), s3.hash());
        let diffs = db_tools_core::history::diff_signatures(&s1, &s3);
        assert!(diffs
            .iter()
            .any(|d| d.contains("orders: Seq Scan → Index Scan (idx_orders_status)")));
    }
}
