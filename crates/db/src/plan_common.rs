//! Engine-neutral helpers shared by the MySQL and PostgreSQL EXPLAIN parsers:
//! cost roll-up, line capping and JSON field access.

use db_tools_core::model::PlanNode;
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const MAX_PLAN_LINES: usize = 400;

pub(crate) fn estimated_rows(line: &str) -> Option<u64> {
    let pos = line.find("rows=")?;
    let rest = &line[pos + 5..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E'))
        .collect();
    let value: f64 = token.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value.round() as u64)
}

pub(crate) fn parse_cost(text: &str) -> Option<f64> {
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

pub(crate) fn json_f64(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

pub(crate) fn json_u64(value: &Value, key: &str) -> Option<u64> {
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

pub(crate) fn json_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
}

pub(crate) fn json_detail(value: &Value, key: &str) -> Option<String> {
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

pub(crate) fn json_text_list(value: &Value, key: &str) -> Vec<String> {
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

pub(crate) fn sum_root_costs(nodes: &[PlanNode], children: &[Vec<usize>], roots: &[usize]) -> f64 {
    let mut memo = vec![None; nodes.len()];
    roots
        .iter()
        .map(|&root| subtree_cost(root, nodes, children, &mut memo))
        .sum()
}

pub(crate) fn finalize_plan_nodes(nodes: &mut [PlanNode], children: &[Vec<usize>], total: f64) {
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

pub(crate) fn cap_plan_lines(lines: &mut Vec<String>, nodes: &mut [PlanNode]) {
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

pub(crate) fn push_plan_warning(
    warnings: &mut Vec<String>,
    seen: &mut HashSet<String>,
    message: String,
) {
    if seen.insert(message.clone()) {
        warnings.push(message);
    }
}
