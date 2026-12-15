//! MySQL / MariaDB EXPLAIN parsing: traditional tabular output,
//! FORMAT=TREE and FORMAT=JSON.

mod json;
#[cfg(test)]
mod tests;

pub use json::{mysql_json_plan_report, mysql_json_plan_signature};

use crate::plan_common::{
    cap_plan_lines, estimated_rows, finalize_plan_nodes, parse_cost, plan_cost_basis,
    push_plan_warning, sum_root_costs,
};
use anyhow::{Result, bail};
use qprof_core::fmt::fmt_int;
use qprof_core::model::{PlanCostSource, PlanNode, PlanNodeKind, PlanReport};
use qprof_core::sql::line_has_function;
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
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("Full table scan on {table}."),
            );
        }
        if !derived
            && key.is_empty()
            && !possible.is_empty()
            && !access.eq_ignore_ascii_case("const")
            && !access.eq_ignore_ascii_case("system")
        {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("No index chosen for {table} (possible: {possible})."),
            );
        }
        if extra.to_ascii_lowercase().contains("using filesort") {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("Sorting without an index on {table} (Using filesort)."),
            );
        }
        if extra.to_ascii_lowercase().contains("using temporary") {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("Temporary table needed for {table} (Using temporary)."),
            );
        }
        if extra.to_ascii_lowercase().contains("using join buffer") {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("Join buffer used for {table} (no suitable join index)."),
            );
        }
        if let Some(rows) = get("rows").and_then(|v| v.parse::<u64>().ok())
            && rows >= 100_000
        {
            push_plan_warning(
                &mut warnings,
                &mut seen,
                format!("Large estimated row count on {table}: {}.", fmt_int(rows)),
            );
        }
    }

    cap_plan_lines(&mut lines, &mut []);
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

fn mysql_tree_metadata(label: &str) -> (PlanNodeKind, Option<String>, Vec<String>) {
    let kind = PlanNodeKind::from_type(label);
    let lower = label.to_ascii_lowercase();
    let relation = if kind == PlanNodeKind::Scan {
        token_after(label, &lower, " on ")
    } else {
        None
    };
    let mut conditions = Vec::new();
    if kind == PlanNodeKind::Filter
        && let Some((_, condition)) = label.split_once(':')
        && !condition.trim().is_empty()
    {
        conditions.push(condition.trim().to_string());
    }
    (kind, relation, conditions)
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
        let (kind, relation, conditions) = mysql_tree_metadata(&label);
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
            conditions,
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

    let cost_basis = plan_cost_basis(PlanCostSource::MySqlTree, total, &nodes);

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

