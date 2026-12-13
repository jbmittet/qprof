//! Content of the detail popups: query, session and saved-view details and
//! the EXPLAIN plan. Builders return a [`Doc`]: plain text lines whose segments
//! may be tagged with a plan step. Colors are applied when rendering
//! (`palette::styled_lines`), so this module has no terminal dependency.

use crate::config::ExplainQueryPosition;
use crate::history_store::QueryHistory;
use chrono::{DateTime, Local};
use db_tools_core::attribution::{self, Segment};
use db_tools_core::diagnose;
use db_tools_core::fmt::{empty_dash, fmt_bytes, fmt_cost, fmt_int, fmt_ms, fmt_opt, fmt_rate};
use db_tools_core::history::{PlanSignature, before_after_summary, diff_signatures};
use db_tools_core::model::{Metrics, PlanReport, QueryRow, SavedView, SessionRow, TableSchema};
use std::collections::HashMap;

/// A titled, scrollable text document. Each line is a sequence of segments;
/// a segment tagged with a plan step is drawn in that step's color.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doc {
    pub title: String,
    pub lines: Vec<Vec<Segment>>,
}

impl Doc {
    /// A document of untagged lines.
    pub fn from_lines(title: impl Into<String>, lines: Vec<String>) -> Self {
        let mut doc = Self {
            title: title.into(),
            lines: Vec::with_capacity(lines.len()),
        };
        for line in lines {
            doc.push(line);
        }
        doc
    }

    /// Append untagged text; embedded newlines start new lines.
    pub fn push(&mut self, text: impl Into<String>) {
        let text = text.into();
        for line in text.split('\n') {
            self.lines.push(vec![Segment::plain(line)]);
        }
    }

    fn push_segments(&mut self, segments: Vec<Segment>) {
        self.lines.push(segments);
    }

    fn blank(&mut self) {
        self.push(String::new());
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Each line's text without tags.
    pub fn plain_lines(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| line.iter().map(|seg| seg.text.as_str()).collect())
            .collect()
    }

    /// The whole document as plain text (for copying).
    pub fn text(&self) -> String {
        self.plain_lines().join("\n")
    }
}

pub fn query_detail(
    row: &QueryRow,
    schemas: &[TableSchema],
    schema_note: Option<&str>,
    history_note: Option<&str>,
    metrics: Metrics,
) -> Doc {
    // Engine-specific sections: MySQL-only lines when connected to MySQL,
    // PostgreSQL-only lines when connected to PostgreSQL, both for demo data.
    let show_mysql = metrics.mysql();
    let show_pg = metrics.postgres();

    let schema_line = match (show_mysql, show_pg) {
        (false, _) => format!(
            "Database:      {}",
            row.database
                .clone()
                .or_else(|| row.schema.clone())
                .unwrap_or_else(|| "—".into())
        ),
        (true, false) => format!("Schema:        {}", row.display_schema()),
        (true, true) => format!("Schema/DB:     {}", row.display_schema()),
    };
    let mut lines = vec![
        format!("Digest:        {}", empty_dash(&row.digest)),
        schema_line,
    ];
    if show_pg {
        lines.push(format!("User:          {}", row.display_user()));
    }
    lines.push(format!("Tables:        {}", row.table_list()));
    if !schemas.is_empty() {
        let summary = schemas
            .iter()
            .map(|s| {
                format!(
                    "{} ({} cols, {} idx)",
                    s.qualified_name(),
                    s.columns.len(),
                    s.indexes.len()
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        lines.push(format!("Schema objects: {summary}"));
    }
    lines.extend([
        format!("Calls:         {}", fmt_int(row.calls)),
        format!("Total time:    {}", fmt_ms(row.total_time_ms)),
        format!("Mean time:     {}", fmt_ms(row.mean_time_ms)),
    ]);
    lines.push(match row.interval {
        Some(interval) => format!(
            "Recent rate:   {} calls/s · {} execution per s (over last {:.1} s)",
            fmt_rate(interval.calls_per_sec()),
            fmt_ms(interval.time_per_sec() * 1_000.0),
            interval.elapsed.as_secs_f64()
        ),
        None => "Recent rate:   — (available after the next refresh)".to_string(),
    });
    if show_pg {
        lines.push(format!(
            "Max time (PG):  {}",
            row.max_time_ms.map(fmt_ms).unwrap_or_else(|| "—".into())
        ));
    }
    lines.push(format!("Rows returned: {}", fmt_opt(row.rows_sent)));
    if show_mysql {
        lines.push(format!(
            "Rows examined (MySQL): {}",
            fmt_opt(row.rows_examined)
        ));
        lines.push(format!(
            "No index used (MySQL): {}",
            fmt_opt(row.no_index_used)
        ));
        lines.push(format!(
            "Disk temp (MySQL):     {}",
            fmt_opt(row.tmp_disk_tables)
        ));
        lines.push(format!(
            "Sort merges (MySQL):   {}",
            fmt_opt(row.sort_merge_passes)
        ));
    }
    if show_pg {
        lines.push(format!(
            "Blocks touched (PG):   {}",
            fmt_opt(row.blocks_touched)
        ));
        lines.push(format!(
            "Cache hit (PG): {}",
            row.cache_hit_pct
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "—".into())
        ));
        lines.push(format!(
            "Temp blocks (PG):      {}",
            fmt_opt(row.temp_blks_written)
        ));
    }
    if let Some(note) = history_note {
        lines.push(format!("History:       {note}"));
    }
    if show_mysql {
        lines.push(format!(
            "First seen:    {}",
            row.first_seen
                .map(|d| d.with_timezone(&Local).to_rfc3339())
                .unwrap_or_else(|| "—".into())
        ));
        lines.push(format!(
            "Last seen:     {}",
            row.last_seen
                .map(|d| d.with_timezone(&Local).to_rfc3339())
                .unwrap_or_else(|| "—".into())
        ));
    }

    let findings = diagnose::diagnose(row, metrics);
    lines.push(String::new());
    lines.push("Diagnosis (cumulative counters + SQL heuristics):".to_string());
    if findings.is_empty() {
        lines.push("  No obvious red flags from the available counters/SQL patterns.".to_string());
    } else {
        for finding in findings {
            lines.push(format!("  ⚠ {finding}"));
        }
    }
    lines.push("  Press x to run EXPLAIN (plan only; the statement is not executed).".to_string());
    lines.push("  Press t for performance timeline · w to watch/unwatch.".to_string());

    lines.push(String::new());
    lines.push("Query:".to_string());
    lines.extend(row.query.lines().map(|l| l.to_string()));

    if !row.tables.is_empty() {
        lines.push(String::new());
        lines.push("Table schema and indexes:".to_string());
        if let Some(note) = schema_note {
            lines.push(format!("  note: {note}"));
        }
        if schemas.is_empty() {
            lines.push("  (no catalog metadata available)".to_string());
        } else {
            for schema in schemas {
                lines.extend(table_schema_lines(schema));
            }
        }
    }

    let title = format!(
        "Query detail — {}…",
        row.query
            .chars()
            .take(48)
            .collect::<String>()
            .replace('\n', " ")
    );
    Doc::from_lines(title, lines)
}

pub fn plan_detail(
    row: &QueryRow,
    report: &PlanReport,
    query_position: ExplainQueryPosition,
) -> Doc {
    let attribution = attribution::attribute_query(&row.query, report);
    let mut body = Doc::default();
    body.push("EXPLAIN only — the statement was not executed (no ANALYZE).");
    body.blank();
    if let Some(note) = &report.note {
        body.push(format!("Note: {note}"));
        body.blank();
    }

    let query_first = query_position == ExplainQueryPosition::First;
    if query_first {
        push_query_section(&mut body, row, attribution.as_ref());
        body.blank();
    }

    if let Some(basis) = &report.cost_basis {
        let hotspots = report.hotspots(6);
        if !hotspots.is_empty() {
            body.push("Estimated cost breakdown (planner estimates, NOT measured time):");
            body.push(format!("  Basis: {}", basis.source.description()));
            body.push(format!(
                "  Total estimated cost: {} (planner cost units)",
                fmt_cost(basis.total_cost)
            ));
            body.push("  Top contributors (self cost; child nodes excluded):");
            for node in &hotspots {
                if let Some(percent) = node.percent {
                    let mut detail = Vec::new();
                    if let Some(cost) = node.self_cost {
                        detail.push(format!("self {}", fmt_cost(cost)));
                    }
                    if let Some(rows) = node.estimated_rows {
                        detail.push(format!("rows {}", fmt_int(rows)));
                    }
                    let detail = if detail.is_empty() {
                        String::new()
                    } else {
                        format!("  ({})", detail.join(", "))
                    };
                    let mut spans = vec![Segment::plain("    ")];
                    if let Some(step) = attribution
                        .as_ref()
                        .and_then(|attribution| attribution.step_for_node(node.id))
                    {
                        spans.push(Segment::step(format!("▌{} ", step.number), step.number));
                    }
                    spans.push(Segment::plain(format!(
                        "~{percent:.1}%  {}{detail}",
                        node.label
                    )));
                    body.push_segments(spans);
                }
            }
            let contributors = report
                .nodes
                .iter()
                .filter(|node| node.percent.is_some_and(|percent| percent > 0.0))
                .count();
            if contributors > hotspots.len() {
                body.push(format!(
                    "    … {} more contributor(s)",
                    contributors - hotspots.len()
                ));
            }
            body.push("  Shares exclude child nodes and may not sum exactly to 100%.");
            body.blank();
        }
    }

    body.push("Plan warnings:");
    if report.warnings.is_empty() {
        body.push("  none detected");
    } else {
        for warning in &report.warnings {
            body.push(format!("  ⚠ {warning}"));
        }
    }
    body.blank();
    body.push("Execution plan:");
    if let Some(attribution) = &attribution {
        push_step_legend(&mut body, attribution);
    }
    if report.lines.is_empty() {
        body.push("  (empty plan)");
    } else {
        let mut line_steps: HashMap<usize, &attribution::AttributionStep> = HashMap::new();
        if let Some(attribution) = &attribution {
            for step in &attribution.steps {
                if let Some(index) = step.line_index {
                    let replace = line_steps
                        .get(&index)
                        .is_none_or(|current| step.percent > current.percent);
                    if replace {
                        line_steps.insert(index, step);
                    }
                }
            }
        }
        for (index, line) in report.lines.iter().enumerate() {
            match line_steps.get(&index) {
                Some(step) => {
                    let indent_len = line.len() - line.trim_start_matches(' ').len();
                    let (indent, rest) = line.split_at(indent_len);
                    body.push_segments(vec![
                        Segment::plain(indent.to_string()),
                        Segment::step(format!("▌{} ", step.number), step.number),
                        Segment::plain(rest.to_string()),
                        Segment::plain(format!("   [~{:.1}% est. cost]", step.percent)),
                    ]);
                }
                None => body.push(line.clone()),
            }
        }
    }

    if !query_first {
        body.blank();
        push_query_section(&mut body, row, attribution.as_ref());
    }

    let title = format!(
        "EXPLAIN — {}…",
        row.query
            .chars()
            .take(48)
            .collect::<String>()
            .replace('\n', " ")
    );
    body.title = title;
    body
}

fn push_step_legend(body: &mut Doc, attribution: &attribution::Attribution) {
    if attribution.steps.is_empty() {
        return;
    }
    body.push("Step colors (▌N = plan step N; estimated planner cost, NOT time):");
    for step in attribution.steps.iter().take(attribution::STEP_PALETTE_LEN) {
        let label = shorten_step_label(&step.label, 56);
        body.push_segments(vec![
            Segment::plain("  "),
            Segment::step(format!("▌{}", step.number), step.number),
            Segment::plain(format!("  ~{:5.1}%  {label}", step.percent)),
        ]);
    }
    if attribution.steps.len() > attribution::STEP_PALETTE_LEN {
        body.push(format!(
            "  … {} more step(s); the ▌N markers in the plan identify them.",
            attribution.steps.len() - attribution::STEP_PALETTE_LEN
        ));
    }
}

fn shorten_step_label(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let shortened: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn push_query_section(
    body: &mut Doc,
    row: &QueryRow,
    attribution: Option<&attribution::Attribution>,
) {
    let has_attribution = attribution.is_some_and(|attribution| !attribution.is_empty());

    if has_attribution {
        body.push("Query text (normalized) — plan-step attribution (approximate, NOT time):");
    } else {
        body.push("Query text (normalized):");
    }

    match attribution {
        Some(attribution) => {
            for line in attribution::query_segments(&row.query, attribution) {
                body.push_segments(line);
            }
        }
        None => {
            for line in attribution::plain_query_lines(&row.query) {
                body.push(line);
            }
        }
    }

    if let Some(attribution) = attribution {
        if has_attribution {
            body.blank();
            for entry in attribution.entries.iter().take(10) {
                let associated = if entry.associated {
                    " (associated)"
                } else {
                    ""
                };
                let mut spans = vec![
                    Segment::plain("    "),
                    Segment::plain(format!("~{:5.1}%", entry.percent)),
                ];
                if entry.total_percent && entry.steps.len() > 1 {
                    spans.push(Segment::plain(" total"));
                }
                spans.push(Segment::plain(format!("  {}{}  ", entry.label, associated)));
                for (index, step) in entry.steps.iter().enumerate() {
                    if index > 0 {
                        spans.push(Segment::plain(" "));
                    }
                    spans.push(Segment::step(
                        format!(
                            "[{} {} {:.1}%]",
                            step.number, step.short_label, step.percent
                        ),
                        step.number,
                    ));
                }
                body.push_segments(spans);
            }
            if attribution.unattributed_percent > 0.05 {
                body.push(format!(
                    "    ~{:5.1}%  unattributed ({} node(s))",
                    attribution.unattributed_percent, attribution.unattributed_nodes
                ));
            }
            body.push(
                "Approximate attribution: the query text is normalized, not the original \
                 statement; colors identify plan steps (not cost severity) and come from \
                 estimated planner costs, not elapsed time. Table text uses the access \
                 step (deepest matching scan); clauses use their predicate step. Tags list \
                 every associated step, and a step can cover several fragments.",
            );
            if !attribution.unmatched_tables.is_empty() {
                body.push(format!(
                    "  unmatched table(s): {}",
                    attribution.unmatched_tables.join(", ")
                ));
            }
            for note in &attribution.notes {
                body.push(format!("  note: {note}"));
            }
        } else {
            body.blank();
            body.push(
                "Cost attribution is unavailable for this plan format or no reliable \
                 table/clause match was found.",
            );
            if !attribution.steps.is_empty() {
                body.push("  Plan-step markers and colors are still shown in the execution plan.");
            }
            for note in &attribution.notes {
                body.push(format!("  note: {note}"));
            }
        }
    } else {
        body.blank();
        body.push(
            "Cost attribution is unavailable for this plan format (no per-node planner costs).",
        );
    }
}

fn table_schema_lines(schema: &TableSchema) -> Vec<String> {
    const MAX_COLUMNS: usize = 80;
    const MAX_INDEXES: usize = 40;
    let mut lines = Vec::new();
    let mut head = schema.qualified_name();
    if let Some(kind) = &schema.kind {
        head.push_str(" · ");
        head.push_str(kind);
    }
    if let Some(rows) = schema.row_estimate {
        head.push_str(&format!(" · ~{} rows", fmt_int(rows)));
    }
    if let Some(size) = schema.size_bytes {
        head.push_str(&format!(" · {}", fmt_bytes(size)));
    }
    lines.push(String::new());
    lines.push(head);
    if let Some(note) = &schema.note {
        lines.push(format!("  note: {note}"));
    }

    if schema.columns.is_empty() {
        lines.push("  Columns: (none visible)".to_string());
    } else {
        lines.push(format!("  Columns ({}):", schema.columns.len()));
        for col in schema.columns.iter().take(MAX_COLUMNS) {
            let mut line = format!(
                "    {:<28} {:<24} {}",
                col.name,
                col.data_type,
                if col.nullable { "NULL" } else { "NOT NULL" }
            );
            if let Some(key) = &col.key {
                line.push_str(&format!("  {key}"));
            }
            if let Some(default) = &col.default {
                line.push_str(&format!("  default={default}"));
            }
            if let Some(extra) = &col.extra {
                line.push_str(&format!("  {extra}"));
            }
            lines.push(line);
        }
        if schema.columns.len() > MAX_COLUMNS {
            lines.push(format!(
                "    … {} more column(s)",
                schema.columns.len() - MAX_COLUMNS
            ));
        }
    }

    if schema.indexes.is_empty() {
        lines.push("  Indexes: (none)".to_string());
    } else {
        lines.push(format!("  Indexes ({}):", schema.indexes.len()));
        for index in schema.indexes.iter().take(MAX_INDEXES) {
            let mut line = format!("    {:<30}", index.name);
            if let Some(definition) = &index.definition {
                line.push_str(definition);
            } else {
                line.push('(');
                line.push_str(&index.columns.join(", "));
                line.push(')');
                if index.unique {
                    line.push_str(" UNIQUE");
                }
                if let Some(kind) = &index.kind {
                    line.push(' ');
                    line.push_str(kind);
                }
            }
            if let Some(size) = index.size_bytes {
                line.push_str(&format!(" · ~{}", fmt_bytes(size)));
            }
            lines.push(line);
        }
        if schema.indexes.len() > MAX_INDEXES {
            lines.push(format!(
                "    … {} more index(es)",
                schema.indexes.len() - MAX_INDEXES
            ));
        }
    }
    lines
}

pub fn session_detail(row: &SessionRow) -> Doc {
    let mut lines = vec![
        format!("Session id: {}", empty_dash(&row.id)),
        format!("User:       {}", row.user.as_deref().unwrap_or("—")),
        format!("Host:       {}", row.host.as_deref().unwrap_or("—")),
        format!("Database:   {}", row.database.as_deref().unwrap_or("—")),
        format!("State:      {}", row.state.as_deref().unwrap_or("—")),
        format!(
            "Duration:   {}",
            row.duration_ms.map(fmt_ms).unwrap_or_else(|| "—".into())
        ),
        String::new(),
        "Query:".to_string(),
    ];
    lines.extend(
        row.query
            .as_deref()
            .unwrap_or("(no current query)")
            .lines()
            .map(|l| l.to_string()),
    );
    Doc::from_lines(format!("Session {}", row.id), lines)
}

pub fn view_detail(view: &SavedView) -> Doc {
    let lines = vec![
        format!("Name:        {}", view.name),
        format!(
            "Engine:      {}",
            view.engine
                .map(|e| e.label().to_string())
                .unwrap_or_else(|| "any".into())
        ),
        format!("Description: {}", empty_dash(&view.description)),
        format!("Filters:     {}", view.filters.summary()),
        format!("Sort:        {}", view.sort.summary()),
        format!("Created:     {}", empty_dash(&view.created_at)),
        format!("Updated:     {}", empty_dash(&view.updated_at)),
    ];
    Doc::from_lines(format!("Saved view — {}", view.name), lines)
}

pub fn plan_version_detail(history: &QueryHistory, index: usize, metrics: Metrics) -> Doc {
    let Some(plan) = history.plans.get(index) else {
        return Doc::from_lines("Plan version", vec!["Plan version not found.".to_string()]);
    };
    let label = format!("P{}", index + 1);
    let captured = DateTime::from_timestamp(plan.captured_at, 0)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| plan.captured_at.to_string());
    let short_hash = &plan.plan_hash[..plan.plan_hash.len().min(12)];

    let mut doc = Doc {
        title: format!(
            "Plan {label} ({}) — {}…",
            plan.plan_source.badge(),
            history
                .digest_text
                .chars()
                .take(40)
                .collect::<String>()
                .replace('\n', " ")
        ),
        lines: Vec::new(),
    };
    doc.push(format!("Version:       {label} of {}", history.plans.len()));
    doc.push(format!("Captured at:   {captured}"));
    doc.push(format!(
        "Plan source:   {} ({})",
        plan.plan_source.badge(),
        match plan.plan_source {
            db_tools_core::history::PlanSource::SampleText =>
                "in-memory MySQL QUERY_SAMPLE_TEXT; literals not stored",
            db_tools_core::history::PlanSource::DigestApprox =>
                "normalized digest text with placeholders replaced",
            db_tools_core::history::PlanSource::Demo => "synthetic demo plan",
        }
    ));
    doc.push(format!("Plan hash:     {short_hash}"));
    doc.push(format!("Summary:       {}", empty_dash(&plan.summary)));

    if let Some(impact) = before_after_summary(&history.segments, plan.captured_at, metrics) {
        doc.push(format!("Metric impact: {impact}"));
    }

    if index > 0 {
        let prev = &history.plans[index - 1];
        doc.blank();
        doc.push(format!("Changes from P{index} → {label}:"));
        let changes = match (
            serde_json::from_str::<PlanSignature>(&prev.canonical_json),
            serde_json::from_str::<PlanSignature>(&plan.canonical_json),
        ) {
            (Ok(old_sig), Ok(new_sig)) => diff_signatures(&old_sig, &new_sig),
            _ if !plan.diff_summary.is_empty() => vec![plan.diff_summary.clone()],
            _ => Vec::new(),
        };
        if changes.is_empty() {
            doc.push("  (no structural diff details)".to_string());
        } else {
            for change in changes {
                doc.push(format!("  • {change}"));
            }
        }
    }

    doc.blank();
    doc.push("Stored execution plan:");
    if plan.rendered_plan.trim().is_empty() {
        doc.push("  (no rendered plan text stored)".to_string());
    } else {
        for line in plan.rendered_plan.lines() {
            doc.push(format!("  {line}"));
        }
    }

    doc.blank();
    doc.push("Normalized digest SQL:");
    for line in history.digest_text.lines() {
        doc.push(line.to_string());
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_tools_core::model::{
        ColumnSchema, IndexSchema, PlanCostBasis, PlanCostSource, PlanNode, PlanNodeKind,
    };

    fn metric_row() -> QueryRow {
        QueryRow {
            digest: "d".into(),
            query: "SELECT 1".into(),
            schema: Some("shop".into()),
            database: Some("shop".into()),
            user: Some("alice".into()),
            tables: vec![],
            calls: 10,
            total_time_ms: 1_000.0,
            mean_time_ms: 100.0,
            max_time_ms: Some(500.0),
            rows_examined: Some(1_000),
            rows_sent: Some(10),
            no_index_used: Some(2),
            tmp_disk_tables: Some(1),
            blocks_touched: Some(500),
            cache_hit_pct: Some(90.0),
            first_seen: None,
            last_seen: None,
            interval: None,
            ..Default::default()
        }
    }

    fn has(lines: &[String], prefix: &str) -> bool {
        lines.iter().any(|line| line.starts_with(prefix))
    }

    fn plan_detail_lines(row: &QueryRow, report: &PlanReport) -> (String, Vec<String>) {
        let doc = plan_detail(row, report, ExplainQueryPosition::After);
        (doc.title.clone(), doc.plain_lines())
    }

    fn query_detail_lines(
        row: &QueryRow,
        schemas: &[TableSchema],
        schema_note: Option<&str>,
        metrics: Metrics,
    ) -> (String, Vec<String>) {
        let doc = query_detail(row, schemas, schema_note, None, metrics);
        (doc.title.clone(), doc.plain_lines())
    }

    #[test]
    fn push_splits_embedded_newlines_and_text_round_trips() {
        let mut doc = Doc::default();
        doc.push("a\nb");
        doc.push_segments(vec![Segment::plain("c "), Segment::step("d", 2)]);
        assert_eq!(doc.plain_lines(), vec!["a", "b", "c d"]);
        assert_eq!(doc.text(), "a\nb\nc d");
    }

    #[test]
    fn plan_detail_lines_omits_breakdown_without_cost_basis() {
        let row = metric_row();
        let report = PlanReport {
            lines: vec!["Seq Scan on shop.orders  (cost=0.00..1.00 rows=1 width=4)".into()],
            note: Some("EXPLAIN only; the statement was not executed.".into()),
            ..Default::default()
        };
        let (_, lines) = plan_detail_lines(&row, &report);
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("Estimated cost breakdown"))
        );
        assert!(lines.iter().any(|line| line.contains("Execution plan:")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Seq Scan on shop.orders"))
        );
    }

    #[test]
    fn plan_step_markers_and_entry_tags_carry_their_step() {
        let mut row = metric_row();
        row.query = "DELETE FROM sessions.session_store WHERE expires_at < ?".into();

        let node = |id: usize,
                    depth: usize,
                    node_type: &str,
                    kind: PlanNodeKind,
                    percent: f64,
                    line_index: usize,
                    conditions: Vec<String>| PlanNode {
            id,
            depth,
            label: format!("{node_type} on sessions.session_store"),
            kind,
            percent: Some(percent),
            self_cost: Some(percent),
            inclusive_cost: Some(percent),
            line_index: Some(line_index),
            node_type: Some(node_type.to_string()),
            relation: Some("sessions.session_store".into()),
            conditions,
            ..Default::default()
        };
        let report = PlanReport {
            lines: vec![
                "Delete on sessions.session_store".into(),
                "  ->  Bitmap Heap Scan on sessions.session_store".into(),
                "        ->  Bitmap Index Scan on sessions.session_store".into(),
            ],
            cost_basis: Some(PlanCostBasis {
                source: PlanCostSource::PostgresJson,
                total_cost: 126.5,
            }),
            nodes: vec![
                node(0, 0, "Delete", PlanNodeKind::Unknown, 13.0, 0, vec![]),
                node(
                    1,
                    1,
                    "Bitmap Heap Scan",
                    PlanNodeKind::Scan,
                    65.2,
                    1,
                    vec!["expires_at < ?".into()],
                ),
                node(
                    2,
                    2,
                    "Bitmap Index Scan",
                    PlanNodeKind::Scan,
                    21.7,
                    2,
                    vec![],
                ),
            ],
            ..Default::default()
        };
        let doc = plan_detail(&row, &report, ExplainQueryPosition::After);
        let plain = doc.plain_lines();

        let has_marker = |text: &str, number: usize| {
            doc.lines.iter().any(|line| {
                line.iter()
                    .any(|seg| seg.text == format!("▌{number} ") && seg.step == Some(number))
                    && line.iter().any(|seg| seg.text.contains(text))
            })
        };
        assert!(has_marker("Bitmap Heap Scan", 2));
        assert!(has_marker("Bitmap Index Scan", 3));

        let entry = plain
            .iter()
            .position(|line| line.contains("86.9%") && line.contains("sessions.session_store"))
            .expect("table entry line");
        let tagged_entry = &doc.lines[entry];
        assert!(
            tagged_entry
                .iter()
                .any(|seg| seg.text == "[2 Heap 65.2%]" && seg.step == Some(2))
        );
        assert!(
            tagged_entry
                .iter()
                .any(|seg| seg.text == "[3 Index 21.7%]" && seg.step == Some(3))
        );
        assert!(
            plain
                .iter()
                .any(|line| line.contains("Step colors") && line.contains("plan step N"))
        );
    }

    #[test]
    fn detail_metrics_follow_the_connected_engine() {
        let row = metric_row();

        let (_, mysql) = query_detail_lines(&row, &[], None, Metrics::MYSQL);
        assert!(has(&mysql, "Schema:"));
        assert!(has(&mysql, "Rows examined (MySQL):"));
        assert!(has(&mysql, "No index used (MySQL):"));
        assert!(has(&mysql, "Disk temp (MySQL):"));
        assert!(has(&mysql, "First seen:"));
        assert!(has(&mysql, "Last seen:"));
        assert!(has(&mysql, "Rows returned:"));
        assert!(!has(&mysql, "User:"));
        assert!(!has(&mysql, "Max time"));
        assert!(!has(&mysql, "Blocks touched"));
        assert!(!has(&mysql, "Cache hit"));

        let (_, pg) = query_detail_lines(&row, &[], None, Metrics::POSTGRES);
        assert!(has(&pg, "Database:"));
        assert!(has(&pg, "User:"));
        assert!(has(&pg, "Max time (PG):"));
        assert!(has(&pg, "Blocks touched (PG):"));
        assert!(has(&pg, "Cache hit (PG):"));
        assert!(has(&pg, "Rows returned:"));
        assert!(!has(&pg, "Rows examined"));
        assert!(!has(&pg, "No index used"));
        assert!(!has(&pg, "Disk temp"));
        assert!(!has(&pg, "First seen"));
        assert!(!has(&pg, "Last seen"));

        let (_, demo) = query_detail_lines(&row, &[], None, Metrics::ALL);
        assert!(has(&demo, "Rows examined (MySQL):"));
        assert!(has(&demo, "Max time (PG):"));
        assert!(has(&demo, "User:"));
        assert!(has(&demo, "Blocks touched (PG):"));
        assert!(has(&demo, "First seen:"));
    }

    #[test]
    fn table_metadata_lines_include_columns_and_indexes() {
        let schema = TableSchema {
            schema: "shop".into(),
            name: "orders".into(),
            kind: Some("InnoDB".into()),
            row_estimate: Some(12_345),
            size_bytes: Some(2 * 1024 * 1024),
            columns: vec![
                ColumnSchema {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    key: Some("PRI".into()),
                    default: None,
                    extra: Some("auto_increment".into()),
                },
                ColumnSchema {
                    name: "customer_id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    key: Some("MUL".into()),
                    default: None,
                    extra: None,
                },
            ],
            indexes: vec![IndexSchema {
                name: "idx_orders_customer".into(),
                columns: vec!["customer_id".into()],
                unique: false,
                kind: Some("BTREE".into()),
                definition: None,
                size_bytes: None,
            }],
            note: None,
        };
        let lines = table_schema_lines(&schema);
        assert!(lines.iter().any(|l| l.contains("shop.orders")));
        assert!(lines.iter().any(|l| l.contains("2.0 MB")));
        assert!(lines.iter().any(|l| l.contains("customer_id")));
        assert!(lines.iter().any(|l| l.contains("idx_orders_customer")));
        assert!(lines.iter().any(|l| l.contains("PRI")));
    }
}
