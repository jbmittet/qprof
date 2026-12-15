//! Best-effort attribution of plan-node estimated costs to regions of the
//! normalized SQL text.
//!
//! SQL is not partitioned by planner cost: a plan node can cover several SQL
//! fragments, and a fragment can be influenced by several nodes. This module
//! therefore highlights tables and top-level clauses, never individual tokens,
//! and colors each region by its primary **plan step** rather than by a cost
//! band. Every associated step is listed separately.

mod scan;
mod segments;
#[cfg(test)]
mod tests;

pub use scan::scan_query;
pub use segments::{Segment, plain_query_lines, query_segments};

use crate::model::{PlanNode, PlanNodeKind, PlanReport};
pub use crate::sql::lexer::ByteSpan;
use crate::sql::lexer::{TokenKind, tokenize};
pub use crate::sql::tables::TableRef;
use std::collections::{HashMap, HashSet};

pub(super) const MAX_SQL_BYTES: usize = 64 * 1024;
pub(super) const MAX_REGIONS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClauseKind {
    JoinOn,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Limit,
    Offset,
}

impl ClauseKind {
    pub fn label(self) -> &'static str {
        match self {
            ClauseKind::JoinOn => "JOIN ... ON",
            ClauseKind::Where => "WHERE",
            ClauseKind::GroupBy => "GROUP BY",
            ClauseKind::Having => "HAVING",
            ClauseKind::OrderBy => "ORDER BY",
            ClauseKind::Limit => "LIMIT",
            ClauseKind::Offset => "OFFSET",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegionPriority {
    Clause = 1,
    JoinOn = 2,
    Table = 3,
}

#[derive(Debug, Clone)]
pub struct ClauseRange {
    pub kind: ClauseKind,
    pub span: ByteSpan,
    pub identifiers: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct QueryScan {
    pub tables: Vec<TableRef>,
    pub clauses: Vec<ClauseRange>,
    pub notes: Vec<String>,
}

pub const STEP_PALETTE_LEN: usize = 12;

#[derive(Debug, Clone)]
pub struct AttributionStep {
    /// 1-based, in plan order (root first).
    pub number: usize,
    pub node_id: usize,
    pub label: String,
    pub short_label: String,
    pub percent: f64,
    pub line_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct StepTag {
    pub number: usize,
    pub short_label: String,
    pub percent: f64,
}

#[derive(Debug, Clone)]
pub struct AttributedRegion {
    pub span: ByteSpan,
    pub priority: RegionPriority,
    pub primary_step: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct AttributionEntry {
    pub label: String,
    pub percent: f64,
    /// True when `percent` sums several associated nodes (table entries).
    pub total_percent: bool,
    pub primary_step: Option<usize>,
    pub steps: Vec<StepTag>,
    pub associated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Attribution {
    /// Every positive-cost plan node, in plan order.
    pub steps: Vec<AttributionStep>,
    /// Non-overlapping, display-ready regions after priority painting.
    pub regions: Vec<AttributedRegion>,
    /// Logical table/clause entries for the numeric list.
    pub entries: Vec<AttributionEntry>,
    pub unattributed_percent: f64,
    pub unattributed_nodes: usize,
    pub unmatched_tables: Vec<String>,
    pub notes: Vec<String>,
}

impl Attribution {
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.entries.is_empty()
    }

    pub fn step_for_node(&self, node_id: usize) -> Option<&AttributionStep> {
        self.steps.iter().find(|step| step.node_id == node_id)
    }
}

fn short_step_label(node: &PlanNode) -> String {
    let text = node.node_type.as_deref().unwrap_or(&node.label);
    let lower = text.to_ascii_lowercase();
    let label = if lower.contains("bitmap heap") {
        "Heap"
    } else if lower.contains("bitmap index")
        || lower.contains("index scan")
        || lower.contains("index lookup")
        || lower.contains("index only")
    {
        "Index"
    } else if lower.contains("seq scan") || lower.contains("table scan") {
        "Seq"
    } else if lower.contains("hash join") {
        "Join"
    } else if lower.contains("nested loop") {
        "Loop"
    } else if lower.contains("merge join") {
        "Merge"
    } else if lower.contains("aggregate") || lower.contains("group") {
        "Agg"
    } else if lower.contains("sort") {
        "Sort"
    } else if lower.contains("limit") {
        "Limit"
    } else if lower.contains("offset") {
        "Offset"
    } else if lower.contains("filter") || lower.contains("condition") {
        "Filter"
    } else if lower.contains("delete") {
        "Delete"
    } else if lower.contains("update") {
        "Update"
    } else if lower.contains("insert") {
        "Insert"
    } else {
        let end = [" on ", " using "]
            .iter()
            .filter_map(|separator| lower.find(separator))
            .min()
            .unwrap_or(text.len());
        return short_text(text[..end].trim(), 10);
    };
    label.to_string()
}

fn short_text(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let shortened: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn step_tags(
    node_ids: &[usize],
    step_by_node: &HashMap<usize, usize>,
    steps: &[AttributionStep],
) -> Vec<StepTag> {
    let mut tags: Vec<StepTag> = node_ids
        .iter()
        .filter_map(|node_id| {
            let number = *step_by_node.get(node_id)?;
            let step = steps.get(number.checked_sub(1)?)?;
            Some(StepTag {
                number,
                short_label: step.short_label.clone(),
                percent: step.percent,
            })
        })
        .collect();
    tags.sort_by_key(|tag| tag.number);
    tags
}

fn primary_table_node<'a>(
    node_ids: &[usize],
    nodes: &HashMap<usize, &'a PlanNode>,
) -> Option<&'a PlanNode> {
    let mut candidates: Vec<&PlanNode> = node_ids
        .iter()
        .filter_map(|node_id| nodes.get(node_id).copied())
        .filter(|node| node.kind == PlanNodeKind::Scan)
        .collect();
    if candidates.is_empty() {
        candidates = node_ids
            .iter()
            .filter_map(|node_id| nodes.get(node_id).copied())
            .collect();
    }
    candidates.into_iter().max_by(|left, right| {
        left.depth
            .cmp(&right.depth)
            .then_with(|| {
                left.percent
                    .unwrap_or(0.0)
                    .total_cmp(&right.percent.unwrap_or(0.0))
            })
            .then_with(|| right.id.cmp(&left.id))
    })
}

fn primary_clause_node<'a>(
    node_ids: &[usize],
    nodes: &HashMap<usize, &'a PlanNode>,
) -> Option<&'a PlanNode> {
    node_ids
        .iter()
        .filter_map(|node_id| nodes.get(node_id).copied())
        .max_by(|left, right| {
            left.percent
                .unwrap_or(0.0)
                .total_cmp(&right.percent.unwrap_or(0.0))
                .then_with(|| right.id.cmp(&left.id))
        })
}


pub fn attribute_query(sql: &str, report: &PlanReport) -> Option<Attribution> {
    if report.cost_basis.is_none() || report.nodes.is_empty() {
        return None;
    }
    let positive: Vec<&PlanNode> = report
        .nodes
        .iter()
        .filter(|node| node.percent.is_some_and(|percent| percent > 0.0))
        .collect();
    if positive.is_empty() {
        return None;
    }

    let mut ordered = positive.clone();
    ordered.sort_by_key(|node| node.id);
    let mut steps = Vec::with_capacity(ordered.len());
    let mut step_by_node = HashMap::with_capacity(ordered.len());
    let mut node_by_id = HashMap::with_capacity(ordered.len());
    for (index, node) in ordered.into_iter().enumerate() {
        let number = index + 1;
        step_by_node.insert(node.id, number);
        node_by_id.insert(node.id, node);
        steps.push(AttributionStep {
            number,
            node_id: node.id,
            label: node.label.clone(),
            short_label: short_step_label(node),
            percent: node.percent.unwrap_or(0.0),
            line_index: node.line_index,
        });
    }

    let scan = scan_query(sql);
    let mut table_aggregates: HashMap<usize, TableAggregate> = HashMap::new();
    let mut clause_aggregates: HashMap<usize, ClauseAggregate> = HashMap::new();
    let mut primary_nodes = HashSet::new();
    let mut unmatched_tables = Vec::new();
    let mut notes = scan.notes.clone();

    for node in &positive {
        let percent = node.percent.unwrap_or(0.0);
        match node.kind {
            PlanNodeKind::Scan => {
                if let Some(relation) = node.relation.as_deref() {
                    match match_table_ref(&scan.tables, relation, node.alias.as_deref()) {
                        TableMatch::Unique(index) => {
                            let table = &scan.tables[index];
                            if table.is_cte {
                                continue;
                            }
                            table_aggregates
                                .entry(index)
                                .or_default()
                                .add(node, percent);
                            primary_nodes.insert(node.id);
                        }
                        TableMatch::Ambiguous => {
                            notes.push(format!(
                                "Table {relation:?} is ambiguous in the SQL; its cost is not \
                                 attributed."
                            ));
                        }
                        TableMatch::None => {
                            unmatched_tables.push(relation.to_string());
                        }
                    }
                    if !node.conditions.is_empty()
                        && let Some(index) = predicate_clause_index(&scan.clauses, node)
                    {
                        clause_aggregates
                            .entry(index)
                            .or_default()
                            .add(node, percent, true);
                    }
                }
            }
            PlanNodeKind::Join => {
                for (index, clause) in scan.clauses.iter().enumerate() {
                    if clause.kind == ClauseKind::JoinOn {
                        clause_aggregates
                            .entry(index)
                            .or_default()
                            .add(node, percent, false);
                    }
                }
                if scan.clauses.iter().enumerate().any(|(index, clause)| {
                    clause.kind == ClauseKind::JoinOn
                        && clause_aggregates
                            .get(&index)
                            .is_some_and(|aggregate| aggregate.node_ids.contains(&node.id))
                }) {
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Aggregate => {
                if let Some(index) = first_clause(&scan.clauses, ClauseKind::GroupBy)
                    .or_else(|| first_clause(&scan.clauses, ClauseKind::Having))
                {
                    clause_aggregates
                        .entry(index)
                        .or_default()
                        .add(node, percent, false);
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Sort => {
                if let Some(index) = first_clause(&scan.clauses, ClauseKind::OrderBy) {
                    clause_aggregates
                        .entry(index)
                        .or_default()
                        .add(node, percent, false);
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Limit => {
                if let Some(index) = first_clause(&scan.clauses, ClauseKind::Limit) {
                    clause_aggregates
                        .entry(index)
                        .or_default()
                        .add(node, percent, false);
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Offset => {
                if let Some(index) = first_clause(&scan.clauses, ClauseKind::Offset) {
                    clause_aggregates
                        .entry(index)
                        .or_default()
                        .add(node, percent, false);
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Filter => {
                if let Some(index) = predicate_clause_index(&scan.clauses, node) {
                    clause_aggregates
                        .entry(index)
                        .or_default()
                        .add(node, percent, false);
                    primary_nodes.insert(node.id);
                }
            }
            PlanNodeKind::Unknown => {}
        }
    }

    if table_aggregates.is_empty() && clause_aggregates.is_empty() {
        notes.push(
            "No reliable table/clause attribution was found for this plan. Colors are omitted."
                .to_string(),
        );
    }

    let mut logical = Vec::new();
    let mut entries = Vec::new();
    let sql_tokens = tokenize(sql);

    for (index, aggregate) in &table_aggregates {
        let table = &scan.tables[*index];
        let percent = aggregate.percent.min(100.0);
        let label = table_label(table);
        let primary_step = primary_table_node(&aggregate.node_ids, &node_by_id)
            .and_then(|node| step_by_node.get(&node.id).copied());
        let tags = step_tags(&aggregate.node_ids, &step_by_node, &steps);
        logical.push(RegionDraft {
            span: table.span,
            priority: RegionPriority::Table,
            percent,
            primary_step,
        });
        if let Some(alias_span) = table.alias_span {
            logical.push(RegionDraft {
                span: alias_span,
                priority: RegionPriority::Table,
                percent,
                primary_step,
            });
        }
        if let Some(alias) = &table.alias {
            for token in &sql_tokens {
                if matches!(token.kind, TokenKind::Word | TokenKind::QuotedIdent)
                    && token.value(sql).eq_ignore_ascii_case(alias)
                {
                    logical.push(RegionDraft {
                        span: ByteSpan {
                            start: token.start,
                            end: token.end,
                        },
                        priority: RegionPriority::Table,
                        percent,
                        primary_step,
                    });
                }
            }
        }
        entries.push(AttributionEntry {
            label,
            percent,
            total_percent: true,
            primary_step,
            steps: tags,
            associated: false,
        });
    }

    for (index, aggregate) in &clause_aggregates {
        let clause = &scan.clauses[*index];
        let percent = aggregate.percent.min(100.0);
        let label = clause_label(sql, clause);
        let primary_step = primary_clause_node(&aggregate.node_ids, &node_by_id)
            .and_then(|node| step_by_node.get(&node.id).copied());
        logical.push(RegionDraft {
            span: clause.span,
            priority: match clause.kind {
                ClauseKind::JoinOn => RegionPriority::JoinOn,
                _ => RegionPriority::Clause,
            },
            percent,
            primary_step,
        });
        entries.push(AttributionEntry {
            label,
            percent,
            total_percent: false,
            primary_step,
            steps: step_tags(&aggregate.node_ids, &step_by_node, &steps),
            associated: aggregate.associated,
        });
    }

    entries.sort_by(|a, b| b.percent.total_cmp(&a.percent));
    let assigned: HashSet<usize> = positive
        .iter()
        .filter(|node| primary_nodes.contains(&node.id))
        .map(|node| node.id)
        .collect();
    let unattributed_nodes = positive
        .iter()
        .filter(|node| !assigned.contains(&node.id))
        .count();
    let unattributed_percent = positive
        .iter()
        .filter(|node| !assigned.contains(&node.id))
        .filter_map(|node| node.percent)
        .sum::<f64>()
        .clamp(0.0, 100.0);

    let regions = paint_regions(sql.len(), &logical);
    Some(Attribution {
        steps,
        regions,
        entries,
        unattributed_percent,
        unattributed_nodes,
        unmatched_tables: dedup(unmatched_tables),
        notes: dedup(notes),
    })
}

#[derive(Default)]
struct TableAggregate {
    percent: f64,
    node_ids: Vec<usize>,
}

impl TableAggregate {
    fn add(&mut self, node: &PlanNode, percent: f64) {
        if !self.node_ids.contains(&node.id) {
            self.node_ids.push(node.id);
            self.percent += percent;
        }
    }
}

#[derive(Default)]
struct ClauseAggregate {
    percent: f64,
    node_ids: Vec<usize>,
    associated: bool,
}

impl ClauseAggregate {
    fn add(&mut self, node: &PlanNode, percent: f64, associated: bool) {
        if self.node_ids.is_empty() {
            self.associated = associated;
        } else {
            self.associated &= associated;
        }
        if !self.node_ids.contains(&node.id) {
            self.node_ids.push(node.id);
            self.percent = self.percent.max(percent);
        }
    }
}

struct RegionDraft {
    span: ByteSpan,
    priority: RegionPriority,
    percent: f64,
    primary_step: Option<usize>,
}

enum TableMatch {
    Unique(usize),
    Ambiguous,
    None,
}

fn match_table_ref(tables: &[TableRef], relation: &str, alias: Option<&str>) -> TableMatch {
    let relation = normalize_relation(relation);
    if let Some(alias) = alias.filter(|alias| !alias.is_empty()) {
        let matches: Vec<usize> = tables
            .iter()
            .enumerate()
            .filter(|(_, table)| {
                table.alias.as_deref().is_some_and(|candidate| {
                    candidate.eq_ignore_ascii_case(alias)
                        || candidate.eq_ignore_ascii_case(&relation)
                })
            })
            .map(|(index, _)| index)
            .collect();
        return match matches.as_slice() {
            [index] => TableMatch::Unique(*index),
            [] => match_table_ref(tables, &relation, None),
            _ => TableMatch::Ambiguous,
        };
    }
    let matches: Vec<usize> = tables
        .iter()
        .enumerate()
        .filter(|(_, table)| {
            !table.is_cte
                && (table.name.eq_ignore_ascii_case(&relation)
                    || table.qualified.eq_ignore_ascii_case(&relation))
        })
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [index] => TableMatch::Unique(*index),
        [] => TableMatch::None,
        _ => TableMatch::Ambiguous,
    }
}

fn normalize_relation(relation: &str) -> String {
    relation
        .trim_matches(['`', '"', '[', ']'])
        .rsplit('.')
        .next()
        .unwrap_or(relation)
        .to_ascii_lowercase()
}

fn first_clause(clauses: &[ClauseRange], kind: ClauseKind) -> Option<usize> {
    clauses.iter().position(|clause| clause.kind == kind)
}

fn predicate_clause_index(clauses: &[ClauseRange], node: &PlanNode) -> Option<usize> {
    let wanted = node
        .conditions
        .iter()
        .map(|condition| condition.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    for (index, clause) in clauses.iter().enumerate() {
        if matches!(
            clause.kind,
            ClauseKind::Where | ClauseKind::Having | ClauseKind::JoinOn
        ) && (wanted.is_empty()
            || wanted
                .iter()
                .any(|condition| identifiers_overlap(condition, &clause.identifiers)))
        {
            candidates.push(index);
        }
    }
    candidates.first().copied().or_else(|| {
        first_clause(clauses, ClauseKind::Where)
            .or_else(|| first_clause(clauses, ClauseKind::Having))
            .or_else(|| first_clause(clauses, ClauseKind::JoinOn))
    })
}

fn identifiers_overlap(text: &str, identifiers: &[String]) -> bool {
    identifiers.iter().any(|identifier| {
        !identifier.is_empty()
            && text
                .to_ascii_lowercase()
                .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.')
                .any(|word| word == identifier)
    })
}

fn table_label(table: &TableRef) -> String {
    match &table.alias {
        Some(alias) if !alias.eq_ignore_ascii_case(&table.name) => {
            format!("{} (alias {alias})", table.qualified)
        }
        _ => table.qualified.clone(),
    }
}

fn clause_label(sql: &str, clause: &ClauseRange) -> String {
    let fragment = sql[clause.span.start..clause.span.end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let upper = fragment.to_ascii_uppercase();
    let rest = match clause.kind {
        ClauseKind::JoinOn => upper
            .find(" ON ")
            .map(|position| fragment[position + 4..].trim())
            .unwrap_or(""),
        ClauseKind::Where => strip_prefix(&fragment, &upper, "WHERE"),
        ClauseKind::GroupBy => strip_prefix(&fragment, &upper, "GROUP BY"),
        ClauseKind::Having => strip_prefix(&fragment, &upper, "HAVING"),
        ClauseKind::OrderBy => strip_prefix(&fragment, &upper, "ORDER BY"),
        ClauseKind::Limit => strip_prefix(&fragment, &upper, "LIMIT"),
        ClauseKind::Offset => strip_prefix(&fragment, &upper, "OFFSET"),
    };
    let rest: String = rest.chars().take(56).collect();
    if rest.is_empty() {
        clause.kind.label().to_string()
    } else {
        format!("{}: {rest}", clause.kind.label())
    }
}

fn strip_prefix<'a>(fragment: &'a str, upper: &str, prefix: &str) -> &'a str {
    if upper.starts_with(prefix) {
        fragment[prefix.len()..].trim()
    } else {
        fragment
    }
}

fn paint_regions(sql_len: usize, logical: &[RegionDraft]) -> Vec<AttributedRegion> {
    if logical.is_empty() || sql_len == 0 {
        return Vec::new();
    }
    let mut owners: Vec<Option<usize>> = vec![None; sql_len];
    for (index, region) in logical.iter().enumerate() {
        for slot in &mut owners[region.span.start.min(sql_len)..region.span.end.min(sql_len)] {
            let replace = match *slot {
                None => true,
                Some(current) => {
                    let current = &logical[current];
                    region.priority > current.priority
                        || (region.priority == current.priority && region.percent > current.percent)
                }
            };
            if replace {
                *slot = Some(index);
            }
        }
    }
    let mut regions = Vec::new();
    let mut index = 0usize;
    while index < owners.len() {
        let Some(owner) = owners[index] else {
            index += 1;
            continue;
        };
        let start = index;
        while index < owners.len() && owners[index] == Some(owner) {
            index += 1;
        }
        let draft = &logical[owner];
        regions.push(AttributedRegion {
            span: ByteSpan { start, end: index },
            priority: draft.priority,
            primary_step: draft.primary_step,
        });
    }
    regions
}

fn dedup(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

