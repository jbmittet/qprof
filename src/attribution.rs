//! Best-effort attribution of plan-node estimated costs to regions of the
//! normalized SQL text.
//!
//! SQL is not partitioned by planner cost: a plan node can cover several SQL
//! fragments, and a fragment can be influenced by several nodes. This module
//! therefore highlights tables and top-level clauses, never individual tokens,
//! and colors each region by its primary **plan step** rather than by a cost
//! band. Every associated step is listed separately.

use crate::model::{PlanNode, PlanNodeKind, PlanReport, extract_cte_names};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::collections::{HashMap, HashSet};

const MAX_SQL_BYTES: usize = 64 * 1024;
const MAX_REGIONS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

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
pub struct TableRef {
    pub span: ByteSpan,
    pub qualified: String,
    pub name: String,
    pub alias: Option<String>,
    pub alias_span: Option<ByteSpan>,
    pub is_cte: bool,
    pub is_derived: bool,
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

const STEP_COLORS: [Color; STEP_PALETTE_LEN] = [
    Color::Rgb(24, 62, 96),  // blue
    Color::Rgb(70, 50, 120), // indigo
    Color::Rgb(20, 82, 78),  // teal
    Color::Rgb(96, 76, 18),  // olive
    Color::Rgb(138, 62, 24), // orange
    Color::Rgb(104, 38, 96), // magenta
    Color::Rgb(38, 78, 36),  // green
    Color::Rgb(92, 60, 40),  // brown
    Color::Rgb(60, 60, 60),  // slate
    Color::Rgb(28, 82, 104), // cyan
    Color::Rgb(84, 42, 70),  // plum
    Color::Rgb(46, 68, 28),  // moss
];

/// Stable color for a 1-based plan step. The palette repeats after
/// `STEP_PALETTE_LEN`; step numbers remain visible so color is never the only
/// cue.
pub fn step_style(number: usize) -> Style {
    let index = number.saturating_sub(1) % STEP_PALETTE_LEN;
    Style::default().bg(STEP_COLORS[index]).fg(Color::White)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AttributionStep {
    /// 1-based, in plan order (root first).
    pub number: usize,
    pub node_id: usize,
    pub label: String,
    pub short_label: String,
    pub percent: f64,
    pub line_index: Option<usize>,
    pub depth: usize,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StepTag {
    pub number: usize,
    pub short_label: String,
    pub percent: f64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AttributedRegion {
    pub span: ByteSpan,
    pub priority: RegionPriority,
    pub percent: f64,
    pub primary_step: Option<usize>,
    pub label: String,
    pub associated: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    QuotedIdent,
    Symbol,
}

#[derive(Debug, Clone)]
struct Token {
    start: usize,
    end: usize,
    upper: Option<String>,
    kind: TokenKind,
    depth: usize,
}

impl Token {
    fn value(&self, sql: &str) -> String {
        match self.kind {
            TokenKind::Word => sql[self.start..self.end].to_string(),
            TokenKind::QuotedIdent => self.upper.clone().unwrap_or_default(),
            TokenKind::Symbol => sql[self.start..self.end].to_string(),
        }
    }

    fn is_word(&self, upper: &str) -> bool {
        self.kind == TokenKind::Word && self.upper.as_deref() == Some(upper)
    }

    fn is_symbol(&self, sql: &str, symbol: char) -> bool {
        self.kind == TokenKind::Symbol
            && self.end == self.start + symbol.len_utf8()
            && sql[self.start..self.end].starts_with(symbol)
    }
}

fn tokenize(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i = sql[i..]
                .find('\n')
                .map_or(bytes.len(), |offset| i + offset + 1);
            continue;
        }
        if byte == b'#' {
            i = sql[i..]
                .find('\n')
                .map_or(bytes.len(), |offset| i + offset + 1);
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = sql[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |offset| i + 2 + offset + 2);
            continue;
        }
        if byte == b'\'' {
            i = skip_single_quote(sql, i);
            continue;
        }
        if byte == b'$'
            && let Some(end) = skip_dollar_quote(sql, i)
        {
            i = end;
            continue;
        }
        if byte == b'`' || byte == b'[' || byte == b'"' {
            let (end, value) = read_quoted_identifier(sql, i);
            tokens.push(Token {
                start: i,
                end,
                upper: Some(value),
                kind: TokenKind::QuotedIdent,
                depth,
            });
            i = end;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let c = sql[i..].chars().next().unwrap();
                if c.is_alphanumeric() || c == '_' || c == '$' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                start,
                end: i,
                upper: Some(sql[start..i].to_ascii_uppercase()),
                kind: TokenKind::Word,
                depth,
            });
            continue;
        }
        if byte == b'(' {
            tokens.push(Token {
                start: i,
                end: i + 1,
                upper: None,
                kind: TokenKind::Symbol,
                depth,
            });
            depth += 1;
            i += 1;
            continue;
        }
        if byte == b')' {
            depth = depth.saturating_sub(1);
            tokens.push(Token {
                start: i,
                end: i + 1,
                upper: None,
                kind: TokenKind::Symbol,
                depth,
            });
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        tokens.push(Token {
            start: i,
            end: i + ch.len_utf8(),
            upper: None,
            kind: TokenKind::Symbol,
            depth,
        });
        i += ch.len_utf8();
    }
    tokens
}

fn skip_single_quote(sql: &str, start: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_dollar_quote(sql: &str, start: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    let delimiter = &sql[start..=i];
    sql[i + 1..]
        .find(delimiter)
        .map(|offset| i + 1 + offset + delimiter.len())
}

fn read_quoted_identifier(sql: &str, start: usize) -> (usize, String) {
    let bytes = sql.as_bytes();
    let open = bytes[start];
    let close = if open == b'[' { b']' } else { open };
    let mut i = start + 1;
    let mut value = String::new();
    while i < bytes.len() {
        if bytes[i] == close {
            if bytes.get(i + 1) == Some(&close) {
                value.push(close as char);
                i += 2;
            } else {
                return (i + 1, value);
            }
        } else {
            let ch = sql[i..].chars().next().unwrap();
            value.push(ch);
            i += ch.len_utf8();
        }
    }
    (bytes.len(), value)
}

pub fn scan_query(sql: &str) -> QueryScan {
    let mut result = QueryScan::default();
    if sql.len() > MAX_SQL_BYTES {
        result
            .notes
            .push("Query is too large for cost-region attribution.".to_string());
        return result;
    }

    let tokens = tokenize(sql);
    let cte_names: HashSet<String> = extract_cte_names(sql).into_iter().collect();
    let mut i = 0usize;
    while i < tokens.len() {
        let token = &tokens[i];
        if token.kind == TokenKind::Word {
            match token.upper.as_deref().unwrap_or("") {
                "FROM" | "JOIN" | "STRAIGHT_JOIN" => {
                    i = scan_table_list(sql, &tokens, i + 1, &cte_names, &mut result.tables);
                    continue;
                }
                "UPDATE" => {
                    i = scan_table_list(sql, &tokens, i + 1, &cte_names, &mut result.tables);
                    continue;
                }
                "INTO" | "TABLE" => {
                    i = scan_table_list_with(
                        sql,
                        &tokens,
                        i + 1,
                        &cte_names,
                        &mut result.tables,
                        true,
                    );
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }

    result.clauses = scan_clauses(sql, &tokens);
    if result.tables.len() + result.clauses.len() > MAX_REGIONS {
        result = QueryScan {
            notes: vec!["Query has too many attributable regions.".to_string()],
            ..QueryScan::default()
        };
    }
    result
}

fn scan_table_list(
    sql: &str,
    tokens: &[Token],
    start: usize,
    cte_names: &HashSet<String>,
    tables: &mut Vec<TableRef>,
) -> usize {
    scan_table_list_with(sql, tokens, start, cte_names, tables, false)
}

fn scan_table_list_with(
    sql: &str,
    tokens: &[Token],
    start: usize,
    cte_names: &HashSet<String>,
    tables: &mut Vec<TableRef>,
    paren_is_column_list: bool,
) -> usize {
    let mut i = start;
    loop {
        while i < tokens.len()
            && tokens[i].kind == TokenKind::Word
            && matches!(tokens[i].upper.as_deref(), Some("LATERAL" | "ONLY"))
        {
            i += 1;
        }
        if i >= tokens.len() {
            return i;
        }

        if tokens[i].kind == TokenKind::Symbol && tokens[i].is_symbol(sql, '(') {
            i = skip_balanced(sql, tokens, i);
            let (next, _, _) = read_alias(sql, tokens, i);
            i = next;
            if i < tokens.len() && tokens[i].is_symbol(sql, ',') {
                i += 1;
                continue;
            }
            return i;
        }

        let Some((qualified, span, next)) = read_qualified(sql, tokens, i) else {
            return i;
        };
        i = next;

        let mut derived = false;
        if !paren_is_column_list && i < tokens.len() && tokens[i].is_symbol(sql, '(') {
            derived = true;
            i = skip_balanced(sql, tokens, i);
        }
        let (next, alias, alias_span) = read_alias(sql, tokens, i);
        i = next;

        let name = qualified
            .rsplit('.')
            .next()
            .unwrap_or(&qualified)
            .to_ascii_lowercase();
        let is_cte = cte_names.contains(&name);
        if !derived && !is_noise_table(&name) {
            tables.push(TableRef {
                span,
                qualified,
                name,
                alias,
                alias_span,
                is_cte,
                is_derived: false,
            });
        }

        if i < tokens.len() && tokens[i].is_symbol(sql, ',') {
            i += 1;
            continue;
        }
        return i;
    }
}

fn skip_balanced(sql: &str, tokens: &[Token], open_index: usize) -> usize {
    let depth = tokens[open_index].depth;
    let mut i = open_index + 1;
    while i < tokens.len() {
        if tokens[i].kind == TokenKind::Symbol
            && tokens[i].is_symbol(sql, ')')
            && tokens[i].depth == depth
        {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn read_qualified(sql: &str, tokens: &[Token], start: usize) -> Option<(String, ByteSpan, usize)> {
    let first = tokens.get(start)?;
    if !matches!(first.kind, TokenKind::Word | TokenKind::QuotedIdent) {
        return None;
    }
    let mut parts = vec![first.value(sql)];
    let mut span = ByteSpan {
        start: first.start,
        end: first.end,
    };
    let mut i = start + 1;
    while i + 1 < tokens.len()
        && tokens[i].is_symbol(sql, '.')
        && matches!(tokens[i + 1].kind, TokenKind::Word | TokenKind::QuotedIdent)
    {
        parts.push(tokens[i + 1].value(sql));
        span.end = tokens[i + 1].end;
        i += 2;
    }
    Some((parts.join("."), span, i))
}

fn read_alias(
    sql: &str,
    tokens: &[Token],
    start: usize,
) -> (usize, Option<String>, Option<ByteSpan>) {
    let mut i = start;
    if i < tokens.len() && tokens[i].is_word("AS") {
        i += 1;
    }
    let Some(token) = tokens.get(i) else {
        return (i, None, None);
    };
    if !matches!(token.kind, TokenKind::Word | TokenKind::QuotedIdent) {
        return (i, None, None);
    }
    let value = token.value(sql);
    if token.kind == TokenKind::Word && is_clause_keyword(&value) {
        return (i, None, None);
    }
    let span = ByteSpan {
        start: token.start,
        end: token.end,
    };
    (i + 1, Some(value), Some(span))
}

fn is_noise_table(name: &str) -> bool {
    matches!(
        name,
        "select"
            | "dual"
            | "lateral"
            | "only"
            | "unnest"
            | "values"
            | "generate_series"
            | "json_table"
            | "jsonb_to_record"
            | "json_to_record"
            | "rows"
    )
}

fn is_clause_keyword(value: &str) -> bool {
    matches!(
        value.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "RETURNING"
            | "WINDOW"
            | "FOR"
            | "ON"
            | "USING"
            | "JOIN"
            | "STRAIGHT_JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "OUTER"
            | "SET"
            | "VALUES"
            | "CONFLICT"
            | "DO"
            | "UPDATE"
            | "DELETE"
            | "INSERT"
            | "INTO"
            | "FROM"
            | "AS"
    )
}

fn scan_clauses(sql: &str, tokens: &[Token]) -> Vec<ClauseRange> {
    const MAJOR_STOPS: &[&str] = &[
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "RETURNING",
        "WINDOW",
        "FOR",
    ];
    const JOIN_STOPS: &[&str] = &[
        "JOIN",
        "STRAIGHT_JOIN",
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "RETURNING",
        "WINDOW",
        "FOR",
    ];

    let mut clauses = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.depth != 0 || token.kind != TokenKind::Word {
            continue;
        }
        let upper = token.upper.as_deref().unwrap_or("");
        let (kind, stops, start_index) = match upper {
            "WHERE" => (ClauseKind::Where, MAJOR_STOPS, index + 1),
            "HAVING" => (
                ClauseKind::Having,
                &["ORDER", "LIMIT", "OFFSET", "UNION"][..],
                index + 1,
            ),
            "LIMIT" => (ClauseKind::Limit, &["OFFSET"][..], index + 1),
            "OFFSET" => (ClauseKind::Offset, &[][..], index + 1),
            "GROUP" if next_word(tokens, index, "BY") => {
                (ClauseKind::GroupBy, MAJOR_STOPS, index + 2)
            }
            "ORDER" if next_word(tokens, index, "BY") => (
                ClauseKind::OrderBy,
                &["LIMIT", "OFFSET", "FOR"][..],
                index + 2,
            ),
            "JOIN" | "STRAIGHT_JOIN" => (ClauseKind::JoinOn, JOIN_STOPS, index + 1),
            _ => continue,
        };
        let end = next_stop(sql, tokens, start_index, stops).unwrap_or(sql.len());
        let span = trim_span(
            sql,
            ByteSpan {
                start: token.start,
                end,
            },
        );
        if span.start >= span.end {
            continue;
        }
        let identifiers = tokens
            .iter()
            .filter(|candidate| {
                candidate.start >= span.start
                    && candidate.end <= span.end
                    && matches!(candidate.kind, TokenKind::Word | TokenKind::QuotedIdent)
            })
            .map(|candidate| candidate.value(sql).to_ascii_lowercase())
            .collect();
        clauses.push(ClauseRange {
            kind,
            span,
            identifiers,
        });
    }
    clauses
}

fn next_word(tokens: &[Token], index: usize, upper: &str) -> bool {
    tokens
        .get(index + 1)
        .is_some_and(|token| token.depth == 0 && token.is_word(upper))
}

fn next_stop(sql: &str, tokens: &[Token], start: usize, stops: &[&str]) -> Option<usize> {
    let _ = sql;
    for token in &tokens[start.min(tokens.len())..] {
        if token.depth != 0 || token.kind != TokenKind::Word {
            continue;
        }
        let upper = token.upper.as_deref().unwrap_or("");
        if stops.contains(&upper) {
            return Some(token.start);
        }
    }
    None
}

fn trim_span(sql: &str, span: ByteSpan) -> ByteSpan {
    let mut end = span.end.min(sql.len());
    while end > span.start {
        let ch = sql[..end].chars().next_back().unwrap();
        if ch.is_whitespace() {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    ByteSpan {
        start: span.start,
        end,
    }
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
            depth: node.depth,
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
                            if table.is_cte || table.is_derived {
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
                let before = primary_nodes.len();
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
                let _ = before;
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
            label: label.clone(),
            primary_step,
            associated: false,
        });
        if let Some(alias_span) = table.alias_span {
            logical.push(RegionDraft {
                span: alias_span,
                priority: RegionPriority::Table,
                percent,
                label: label.clone(),
                primary_step,
                associated: false,
            });
        }
        if let Some(alias) = &table.alias {
            for token in &tokenize(sql) {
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
                        label: label.clone(),
                        primary_step,
                        associated: false,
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
            label: label.clone(),
            primary_step,
            associated: aggregate.associated,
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
    label: String,
    primary_step: Option<usize>,
    associated: bool,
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
            percent: draft.percent,
            primary_step: draft.primary_step,
            label: draft.label.clone(),
            associated: draft.associated,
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

pub fn plain_query_lines(sql: &str) -> Vec<String> {
    sql.split('\n').map(str::to_string).collect()
}

pub fn styled_query_lines(sql: &str, attribution: &Attribution) -> Vec<Line<'static>> {
    let plain = plain_query_lines(sql);
    if attribution.regions.is_empty() {
        return plain.into_iter().map(Line::from).collect();
    }
    let mut lines = Vec::with_capacity(plain.len());
    let mut line_start = 0usize;
    for text in &plain {
        let line_end = line_start + text.len();
        let mut spans = Vec::new();
        let mut cursor = line_start;
        let mut regions: Vec<&AttributedRegion> = attribution
            .regions
            .iter()
            .filter(|region| {
                region.span.overlaps(ByteSpan {
                    start: line_start,
                    end: line_end,
                })
            })
            .collect();
        regions.sort_by_key(|region| region.span.start);
        for region in regions {
            let start = region.span.start.max(line_start);
            let end = region.span.end.min(line_end);
            if start >= end {
                continue;
            }
            if start > cursor {
                spans.push(Span::raw(sql[cursor..start].to_string()));
            }
            let text = sql[start..end].to_string();
            match region.primary_step {
                Some(number) => spans.push(Span::styled(text, step_style(number))),
                None => spans.push(Span::raw(text)),
            }
            cursor = cursor.max(end);
        }
        if cursor < line_end {
            spans.push(Span::raw(sql[cursor..line_end].to_string()));
        }
        if spans.is_empty() {
            spans.push(Span::raw(text.clone()));
        }
        lines.push(Line::from(spans));
        line_start = line_end + 1;
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PlanCostBasis, PlanCostSource};

    fn node(
        id: usize,
        kind: PlanNodeKind,
        relation: Option<&str>,
        alias: Option<&str>,
        percent: f64,
        conditions: &[&str],
    ) -> PlanNode {
        PlanNode {
            id,
            label: format!("{kind:?} {relation:?}"),
            kind,
            relation: relation.map(str::to_string),
            alias: alias.map(str::to_string),
            conditions: conditions.iter().map(|value| value.to_string()).collect(),
            percent: Some(percent),
            self_cost: Some(percent),
            inclusive_cost: Some(percent),
            ..Default::default()
        }
    }

    fn typed_node(
        id: usize,
        depth: usize,
        node_type: &str,
        relation: Option<&str>,
        percent: f64,
        conditions: &[&str],
    ) -> PlanNode {
        let label = match relation {
            Some(relation) => format!("{node_type} on {relation}"),
            None => node_type.to_string(),
        };
        PlanNode {
            id,
            depth,
            label,
            kind: PlanNodeKind::from_type(node_type),
            relation: relation.map(str::to_string),
            node_type: Some(node_type.to_string()),
            conditions: conditions.iter().map(|value| value.to_string()).collect(),
            percent: Some(percent),
            self_cost: Some(percent),
            inclusive_cost: Some(percent),
            ..Default::default()
        }
    }

    fn report(nodes: Vec<PlanNode>) -> PlanReport {
        PlanReport {
            cost_basis: Some(PlanCostBasis {
                source: PlanCostSource::PostgresJson,
                total_cost: 100.0,
            }),
            nodes,
            ..Default::default()
        }
    }

    const QUERY: &str = "SELECT o.id, c.name FROM shop.orders o JOIN shop.customers c \
                         ON c.id = o.customer_id WHERE o.created_at > ? \
                         ORDER BY o.created_at DESC LIMIT 10";

    #[test]
    fn scans_tables_and_top_level_clauses() {
        let scan = scan_query(QUERY);
        assert_eq!(scan.tables.len(), 2);
        assert_eq!(scan.tables[0].qualified, "shop.orders");
        assert_eq!(scan.tables[0].alias.as_deref(), Some("o"));
        assert_eq!(scan.tables[1].alias.as_deref(), Some("c"));
        assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::JoinOn));
        assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::Where));
        assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::OrderBy));
        assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::Limit));
    }

    #[test]
    fn attributes_tables_and_clauses_to_nodes() {
        let report = report(vec![
            node(
                0,
                PlanNodeKind::Scan,
                Some("shop.orders"),
                Some("o"),
                55.0,
                &["o.created_at > 1"],
            ),
            node(
                1,
                PlanNodeKind::Scan,
                Some("shop.customers"),
                Some("c"),
                20.0,
                &[],
            ),
            node(
                2,
                PlanNodeKind::Join,
                None,
                None,
                12.0,
                &["o.customer_id = c.id"],
            ),
            node(3, PlanNodeKind::Sort, None, None, 8.0, &[]),
            node(4, PlanNodeKind::Limit, None, None, 5.0, &[]),
        ]);
        let attr = attribute_query(QUERY, &report).unwrap();
        assert!(!attr.regions.is_empty());
        assert!(
            attr.entries
                .iter()
                .any(|entry| entry.label.contains("shop.orders"))
        );
        assert!(
            attr.entries
                .iter()
                .any(|entry| entry.label.starts_with("JOIN"))
        );
        assert!(
            attr.entries
                .iter()
                .any(|entry| entry.label.starts_with("WHERE"))
        );
        assert!(
            attr.entries
                .iter()
                .any(|entry| entry.label.starts_with("ORDER BY"))
        );
        assert!(
            attr.entries
                .iter()
                .any(|entry| entry.label.starts_with("LIMIT"))
        );
        assert!(attr.regions.iter().any(|region| {
            &QUERY[region.span.start..region.span.end] == "o"
                && region.priority == RegionPriority::Table
        }));
        let plain = plain_query_lines(QUERY);
        let styled = styled_query_lines(QUERY, &attr);
        assert_eq!(plain.len(), styled.len());
        let text: String = styled
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, QUERY);
    }

    #[test]
    fn bitmap_table_uses_index_step_and_where_uses_heap_step() {
        const DELETE: &str = "DELETE FROM sessions.session_store WHERE expires_at < ?";
        let report = report(vec![
            typed_node(0, 0, "Delete", None, 13.0, &[]),
            typed_node(
                1,
                1,
                "Bitmap Heap Scan",
                Some("sessions.session_store"),
                65.2,
                &["expires_at < 1"],
            ),
            typed_node(
                2,
                2,
                "Bitmap Index Scan",
                Some("sessions.session_store"),
                21.7,
                &[],
            ),
        ]);
        let attr = attribute_query(DELETE, &report).unwrap();

        let steps: Vec<(usize, &str)> = attr
            .steps
            .iter()
            .map(|step| (step.number, step.short_label.as_str()))
            .collect();
        assert_eq!(steps, vec![(1, "Delete"), (2, "Heap"), (3, "Index")]);

        let table = attr
            .entries
            .iter()
            .find(|entry| entry.label.starts_with("sessions.session_store"))
            .expect("table entry");
        assert_eq!(table.primary_step, Some(3));
        assert!(table.total_percent);
        assert!((table.percent - 86.9).abs() < 0.01);
        assert_eq!(
            table
                .steps
                .iter()
                .map(|step| step.number)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );

        let where_entry = attr
            .entries
            .iter()
            .find(|entry| entry.label.starts_with("WHERE"))
            .expect("WHERE entry");
        assert_eq!(where_entry.primary_step, Some(2));
        assert!(!where_entry.total_percent);
        assert_eq!(
            where_entry
                .steps
                .iter()
                .map(|step| step.number)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(where_entry.associated);

        let table_region = attr
            .regions
            .iter()
            .find(|region| &DELETE[region.span.start..region.span.end] == "sessions.session_store")
            .expect("table region");
        assert_eq!(table_region.primary_step, Some(3));
        let where_region = attr
            .regions
            .iter()
            .find(|region| DELETE[region.span.start..region.span.end].starts_with("WHERE"))
            .expect("WHERE region");
        assert_eq!(where_region.primary_step, Some(2));

        let styled = styled_query_lines(DELETE, &attr);
        let spans: Vec<&Span> = styled.iter().flat_map(|line| line.spans.iter()).collect();
        let table_span = spans
            .iter()
            .find(|span| span.content.as_ref() == "sessions.session_store")
            .expect("styled table span");
        let where_span = spans
            .iter()
            .find(|span| span.content.as_ref().contains("expires_at"))
            .expect("styled WHERE span");
        assert_eq!(table_span.style, step_style(3));
        assert_eq!(where_span.style, step_style(2));
        assert_ne!(table_span.style.bg, where_span.style.bg);

        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, DELETE);
    }

    #[test]
    fn handles_quoted_identifiers_and_cte_tables() {
        let query = "WITH recent AS (SELECT * FROM sales.orders WHERE created_at > ?) \
                     SELECT * FROM recent JOIN sales.lines ON lines.order_id = recent.id";
        let scan = scan_query(query);
        assert!(
            scan.tables
                .iter()
                .any(|table| table.name == "orders" && !table.is_cte)
        );
        assert!(
            scan.tables
                .iter()
                .any(|table| table.name == "recent" && table.is_cte)
        );
        assert!(scan.tables.iter().any(|table| table.name == "lines"));
        assert_eq!(
            scan.clauses
                .iter()
                .filter(|clause| clause.kind == ClauseKind::Where)
                .count(),
            0,
            "CTE WHERE is below top level"
        );

        let quoted = scan_query("SELECT * FROM \"shop\".\"orders\" AS o");
        assert_eq!(quoted.tables[0].qualified, "shop.orders");
        assert_eq!(quoted.tables[0].alias.as_deref(), Some("o"));

        let unicode = scan_query("SELECT * FROM café WHERE nom = 'é'");
        assert_eq!(unicode.tables[0].qualified, "café");
        assert!(
            unicode
                .clauses
                .iter()
                .any(|clause| clause.kind == ClauseKind::Where)
        );
    }

    #[test]
    fn no_cost_basis_has_no_attribution() {
        let report = PlanReport::default();
        assert!(attribute_query(QUERY, &report).is_none());
    }

    #[test]
    fn step_palette_is_distinct_and_cycles() {
        assert_ne!(step_style(1), step_style(2));
        assert_eq!(step_style(1), step_style(STEP_PALETTE_LEN + 1));
        assert!(step_style(1).bg.is_some());
        assert_eq!(step_style(1).fg, Some(Color::White));
    }
}
