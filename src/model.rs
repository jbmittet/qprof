use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Which database produced a set of metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[serde(alias = "mysql")]
    MySql,
    #[serde(alias = "postgres", alias = "postgresql")]
    Postgres,
    Demo,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::MySql => "MySQL",
            Engine::Postgres => "PostgreSQL",
            Engine::Demo => "Demo",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Engine::MySql => "mysql",
            Engine::Postgres => "postgres",
            Engine::Demo => "demo",
        }
    }

    pub fn from_id(s: &str) -> Option<Engine> {
        match s.to_ascii_lowercase().as_str() {
            "mysql" | "mariadb" => Some(Engine::MySql),
            "postgres" | "postgresql" | "pg" => Some(Engine::Postgres),
            "demo" => Some(Engine::Demo),
            _ => None,
        }
    }
}

/// One aggregated query (a "digest" in MySQL, a normalized statement in
/// PostgreSQL). Fields that a given engine cannot provide stay `None` and are
/// rendered as an em dash in the UI.
#[derive(Debug, Clone)]
pub struct QueryRow {
    pub digest: String,
    pub query: String,
    pub schema: Option<String>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub tables: Vec<String>,
    pub calls: u64,
    pub total_time_ms: f64,
    pub mean_time_ms: f64,
    pub max_time_ms: Option<f64>,
    /// MySQL: SUM_ROWS_EXAMINED. PostgreSQL does not expose this metric.
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    /// MySQL: SUM_NO_INDEX_USED + SUM_NO_GOOD_INDEX_USED.
    pub no_index_used: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    /// PostgreSQL: shared_blks_hit + shared_blks_read.
    pub blocks_touched: Option<u64>,
    pub cache_hit_pct: Option<f64>,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_seen: Option<DateTime<Utc>>,
}

impl QueryRow {
    pub fn table_list(&self) -> String {
        if self.tables.is_empty() {
            "—".to_string()
        } else {
            self.tables.join(", ")
        }
    }

    /// Short form for the table column: first table plus a count of the rest.
    /// A schema/database prefix equal to the row's Schema/DB value is removed
    /// so the Table column does not repeat that information; tables from other
    /// schemas stay qualified.
    pub fn table_summary(&self) -> String {
        let default = self.schema.as_deref().or(self.database.as_deref());
        let names: Vec<String> = self
            .tables
            .iter()
            .map(|t| strip_default_prefix(t, default))
            .collect();
        match names.as_slice() {
            [] => "—".to_string(),
            [only] => only.clone(),
            [first, rest @ ..] => format!("{first} +{}", rest.len()),
        }
    }

    pub fn display_schema(&self) -> String {
        self.schema
            .clone()
            .or_else(|| self.database.clone())
            .unwrap_or_else(|| "—".to_string())
    }

    pub fn display_user(&self) -> String {
        self.user.clone().unwrap_or_else(|| "—".to_string())
    }
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub user: Option<String>,
    pub host: Option<String>,
    pub database: Option<String>,
    pub state: Option<String>,
    pub duration_ms: Option<f64>,
    pub query: Option<String>,
}

/// Catalog metadata for one table referenced by a query. Loaded on demand
/// when the query detail popup is opened.
#[derive(Debug, Clone)]
pub struct TableSchema {
    /// Actual schema/namespace as reported by the catalog.
    pub schema: String,
    pub name: String,
    /// MySQL storage engine, or PostgreSQL relation kind ("table", "view", …).
    pub kind: Option<String>,
    pub row_estimate: Option<u64>,
    pub size_bytes: Option<u64>,
    pub columns: Vec<ColumnSchema>,
    pub indexes: Vec<IndexSchema>,
    /// Set when the table could not be resolved or its metadata could not be read.
    pub note: Option<String>,
}

impl TableSchema {
    pub fn qualified_name(&self) -> String {
        if self.schema.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ColumnSchema {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    /// MySQL: PRI / UNI / MUL.
    pub key: Option<String>,
    pub default: Option<String>,
    pub extra: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IndexSchema {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// MySQL index type (BTREE/HASH/FULLTEXT); PostgreSQL uses `definition`.
    pub kind: Option<String>,
    /// PostgreSQL: full `CREATE INDEX …` statement.
    pub definition: Option<String>,
    /// Size in bytes when the catalog exposes it. PostgreSQL uses
    /// `pg_relation_size(indexrelid)`; demo data supplies synthetic values.
    /// MySQL's `information_schema.STATISTICS` has no per-index size.
    pub size_bytes: Option<u64>,
}

/// Where a plan's estimated cost figures came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanCostSource {
    PostgresJson,
    MySqlTree,
    MySqlJson,
}

impl PlanCostSource {
    pub fn description(self) -> &'static str {
        match self {
            PlanCostSource::PostgresJson => {
                "PostgreSQL planner estimates from EXPLAIN (FORMAT JSON)"
            }
            PlanCostSource::MySqlTree => "MySQL per-iterator estimates from EXPLAIN FORMAT=TREE",
            PlanCostSource::MySqlJson => {
                "MySQL/MariaDB table-level estimates from EXPLAIN FORMAT=JSON"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlanCostBasis {
    pub source: PlanCostSource,
    pub total_cost: f64,
}

/// Coarse role of a plan node, used to associate it with SQL regions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlanNodeKind {
    #[default]
    Unknown,
    Scan,
    Join,
    Aggregate,
    Sort,
    Limit,
    Offset,
    Filter,
}

impl PlanNodeKind {
    pub fn from_type(node_type: &str) -> Self {
        let lower = node_type.to_ascii_lowercase();
        if lower.contains("join") || lower.contains("nested loop") {
            Self::Join
        } else if lower.contains("aggregate") || lower.contains("group") {
            Self::Aggregate
        } else if lower.contains("sort") {
            Self::Sort
        } else if lower.contains("limit") {
            Self::Limit
        } else if lower.contains("offset") {
            Self::Offset
        } else if lower.contains("filter") || lower.contains("condition") {
            Self::Filter
        } else if lower.contains("scan") || lower.contains("lookup") || lower.contains("table scan")
        {
            Self::Scan
        } else {
            Self::Unknown
        }
    }
}

/// One node in a parsed plan with its own estimated cost and share of the
/// total plan cost. Percentages are planner estimates, never elapsed time.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct PlanNode {
    /// Preorder index, used as a stable tiebreaker.
    pub id: usize,
    pub depth: usize,
    pub label: String,
    pub estimated_rows: Option<u64>,
    /// Inclusive cost of this node and its children.
    pub inclusive_cost: Option<f64>,
    /// Inclusive cost minus direct children's subtree costs.
    pub self_cost: Option<f64>,
    pub percent: Option<f64>,
    /// Line in `PlanReport::lines` this node describes.
    pub line_index: Option<usize>,
    pub kind: PlanNodeKind,
    /// Raw engine node type/label, e.g. "Seq Scan" or "Nested loop inner join".
    pub node_type: Option<String>,
    pub relation: Option<String>,
    pub alias: Option<String>,
    pub index: Option<String>,
    /// Filter / Index Cond / Hash Cond / attached_condition expressions.
    pub conditions: Vec<String>,
    pub sort_keys: Vec<String>,
    pub group_keys: Vec<String>,
}

/// Result of an on-demand EXPLAIN. `lines` is already flattened and capped;
/// `warnings` are plan-derived red flags; `note` explains approximation and
/// execution guarantees. `nodes`/`cost_basis` carry the estimated-cost
/// breakdown (never measured time).
#[derive(Debug, Clone, Default)]
pub struct PlanReport {
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
    pub note: Option<String>,
    pub nodes: Vec<PlanNode>,
    pub cost_basis: Option<PlanCostBasis>,
}

impl PlanReport {
    /// Nodes with a positive share, sorted by self-cost percentage.
    pub fn hotspots(&self, limit: usize) -> Vec<&PlanNode> {
        let mut nodes: Vec<&PlanNode> = self
            .nodes
            .iter()
            .filter(|node| node.percent.is_some_and(|percent| percent > 0.0))
            .collect();
        nodes.sort_by(|a, b| {
            b.percent
                .unwrap_or(0.0)
                .total_cmp(&a.percent.unwrap_or(0.0))
                .then_with(|| a.id.cmp(&b.id))
        });
        nodes.truncate(limit);
        nodes
    }
}

/// How column names are rendered in the table header and the sort popup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnLabels {
    /// Abbreviated names so more columns fit on screen.
    Compact,
    /// Full names, with columns widening to fit them.
    #[default]
    Full,
}

impl ColumnLabels {
    pub fn label(self, column: SortColumn) -> &'static str {
        match self {
            ColumnLabels::Full => column.label(),
            ColumnLabels::Compact => column.compact_label(),
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            ColumnLabels::Full => ColumnLabels::Compact,
            ColumnLabels::Compact => ColumnLabels::Full,
        }
    }

    /// Name used in status messages and the saved TOML file.
    pub fn name(self) -> &'static str {
        match self {
            ColumnLabels::Full => "full",
            ColumnLabels::Compact => "compact",
        }
    }
}

/// Columns the table can be ordered by. The same names are used for both
/// engines; engine-specific metrics are simply empty for the other engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortColumn {
    TotalTime,
    MeanTime,
    MaxTime,
    Calls,
    RowsExamined,
    RowsReturned,
    NoIndexUsed,
    BlocksTouched,
    CacheHit,
    User,
    Schema,
    Tables,
    Query,
    LastSeen,
}

/// Per-column display weights. Higher values move a column further left;
/// missing and zero weights mean "keep the default position".
pub type ColumnWeights = BTreeMap<SortColumn, i32>;

/// Order columns appear in the Queries table, excluding the always-pinned
/// `Query` column. This is the default order and the tie-breaker for equal
/// weights; it also preserves the compact and wide layouts.
pub const COLUMN_ORDER: &[SortColumn] = &[
    SortColumn::Calls,
    SortColumn::TotalTime,
    SortColumn::MeanTime,
    SortColumn::RowsExamined,
    SortColumn::Schema,
    SortColumn::Tables,
    SortColumn::RowsReturned,
    SortColumn::User,
    SortColumn::MaxTime,
    SortColumn::NoIndexUsed,
    SortColumn::BlocksTouched,
    SortColumn::CacheHit,
    SortColumn::LastSeen,
];

impl SortColumn {
    pub fn label(self) -> &'static str {
        match self {
            SortColumn::TotalTime => "Total time",
            SortColumn::MeanTime => "Mean time",
            SortColumn::MaxTime => "Max time",
            SortColumn::Calls => "Calls",
            SortColumn::RowsExamined => "Rows examined",
            SortColumn::RowsReturned => "Rows returned",
            SortColumn::NoIndexUsed => "No index used",
            SortColumn::BlocksTouched => "Blocks touched",
            SortColumn::CacheHit => "Cache hit %",
            SortColumn::User => "User",
            SortColumn::Schema => "Schema / database",
            SortColumn::Tables => "Table",
            SortColumn::Query => "Query text",
            SortColumn::LastSeen => "Last seen",
        }
    }

    /// Abbreviated name used when [`ColumnLabels::Compact`] is selected.
    pub const fn compact_label(self) -> &'static str {
        match self {
            SortColumn::TotalTime => "Total",
            SortColumn::MeanTime => "Mean",
            SortColumn::MaxTime => "Max",
            SortColumn::Calls => "Calls",
            SortColumn::RowsExamined => "Rows exam",
            SortColumn::RowsReturned => "Rows out",
            SortColumn::NoIndexUsed => "No idx",
            SortColumn::BlocksTouched => "Blocks",
            SortColumn::CacheHit => "Cache %",
            SortColumn::User => "User",
            SortColumn::Schema => "Schema/DB",
            SortColumn::Tables => "Table",
            SortColumn::Query => "Query",
            SortColumn::LastSeen => "Last seen",
        }
    }

    /// Extra explanation shown in the sort popup. Names the engine-specific
    /// source of the metric when it differs between MySQL and PostgreSQL.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            SortColumn::RowsExamined => {
                Some("MySQL: SUM_ROWS_EXAMINED (not tracked by PostgreSQL)")
            }
            SortColumn::NoIndexUsed => Some("MySQL: SUM_NO_INDEX_USED (not tracked by PostgreSQL)"),
            SortColumn::BlocksTouched => Some("PostgreSQL: shared blocks hit + read (MySQL: n/a)"),
            SortColumn::CacheHit => Some("PostgreSQL: shared block cache hit ratio"),
            SortColumn::TotalTime | SortColumn::MeanTime => {
                Some("MySQL: timer wait / 1e9 · PostgreSQL: exec time")
            }
            SortColumn::User => {
                Some("PostgreSQL: role · MySQL: n/a in digest stats (see Sessions)")
            }
            SortColumn::Schema => Some("MySQL: SCHEMA_NAME · PostgreSQL: database name"),
            SortColumn::LastSeen => Some("MySQL: LAST_SEEN · PostgreSQL: n/a"),
            SortColumn::Tables => Some("From query text (same heuristic for both engines)"),
            _ => None,
        }
    }

    /// Whether the connected engine can populate this column at all.
    /// Columns with no source are hidden from the table window and the sort
    /// popup instead of showing an always-empty column. `User` and `MaxTime`
    /// stay available on MySQL (they render `—`), matching the previous UI.
    pub fn available_for(self, engine: Engine) -> bool {
        match engine {
            Engine::MySql => !matches!(self, SortColumn::BlocksTouched | SortColumn::CacheHit),
            Engine::Postgres => !matches!(
                self,
                SortColumn::RowsExamined | SortColumn::NoIndexUsed | SortColumn::LastSeen
            ),
            Engine::Demo => true,
        }
    }
}

/// Index of a column in [`COLUMN_ORDER`]; `Query` and unknown columns sort last.
fn column_order_index(column: SortColumn) -> usize {
    COLUMN_ORDER
        .iter()
        .position(|candidate| *candidate == column)
        .unwrap_or(usize::MAX)
}

/// Table columns in display order: higher weight first, ties by
/// [`COLUMN_ORDER`]. Missing and zero weights are equivalent, so an empty map
/// yields exactly [`COLUMN_ORDER`]. `Query` is not included (it always leads).
pub fn ordered_columns(weights: &ColumnWeights) -> Vec<SortColumn> {
    let mut columns = COLUMN_ORDER.to_vec();
    columns.sort_by(|a, b| {
        let weight_a = weights.get(a).copied().unwrap_or(0);
        let weight_b = weights.get(b).copied().unwrap_or(0);
        weight_b
            .cmp(&weight_a)
            .then_with(|| column_order_index(*a).cmp(&column_order_index(*b)))
    });
    columns
}

/// Drop `Query` and zero-valued weights. Engine-unavailable columns are kept so
/// their weights survive an engine switch; only ordering filters them.
pub fn sanitize_weights(weights: &ColumnWeights) -> ColumnWeights {
    weights
        .iter()
        .filter(|(column, weight)| **column != SortColumn::Query && **weight != 0)
        .map(|(column, weight)| (*column, *weight))
        .collect()
}

/// Sort-popup candidates, filtered to what the engine can populate. The active
/// sort column leads regardless of its weight, followed by the pinned columns
/// and then the remaining columns; each group is ordered by weight with
/// [`COLUMN_ORDER`] as the tie-breaker. `Query` is appended last (or leads when
/// it is the sort column): it is always the leading table column and cannot be
/// moved or weighted.
pub fn sort_columns_for(
    engine: Engine,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let mut columns = Vec::with_capacity(COLUMN_ORDER.len() + 1);
    if sort.available_for(engine) {
        columns.push(sort);
    }
    let sticky = sanitize_sticky(sticky, weights);
    columns.extend(
        sticky
            .iter()
            .copied()
            .filter(|column| *column != sort && column.available_for(engine)),
    );
    columns.extend(ordered_columns(weights).into_iter().filter(|column| {
        *column != sort && !sticky.contains(column) && column.available_for(engine)
    }));
    if sort != SortColumn::Query {
        columns.push(SortColumn::Query);
    }
    columns
}

/// Drop `Query`, duplicates and unknown ordering, and sort by display weight.
pub fn sanitize_sticky(sticky: &[SortColumn], weights: &ColumnWeights) -> Vec<SortColumn> {
    ordered_columns(weights)
        .into_iter()
        .filter(|column| sticky.contains(column))
        .collect()
}

/// Sticky columns that are also meaningful for the connected engine. Pins for
/// the other engine stay in the settings file but are ignored for this session.
pub fn normalize_sticky(
    engine: Engine,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    sanitize_sticky(sticky, weights)
        .into_iter()
        .filter(|column| column.available_for(engine))
        .collect()
}

/// Hidden columns, ordered like the table. `Query` cannot be hidden.
pub fn sanitize_hidden(hidden: &[SortColumn], weights: &ColumnWeights) -> Vec<SortColumn> {
    sanitize_sticky(hidden, weights)
}

/// Hidden columns that the connected engine could otherwise populate.
pub fn normalize_hidden(
    engine: Engine,
    hidden: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    normalize_sticky(engine, hidden, weights)
}

/// Columns pinned after `Query`, with the active sort column first. The sort
/// column is always pinned so the ordering is visible; user-pinned columns
/// follow in weighted order. Sorting by `Query` needs no extra pin (Query is
/// already the leading column).
pub fn sticky_columns_for(
    engine: Engine,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let mut sticky = normalize_sticky(engine, sticky, weights);
    if sort == SortColumn::Query || !sort.available_for(engine) {
        return sticky;
    }
    sticky.retain(|column| *column != sort);
    sticky.insert(0, sort);
    sticky
}

/// Columns that can be hidden: engine-relevant, not pinned and not the active
/// sort column.
pub fn hideable_columns(
    engine: Engine,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    scroll_columns_for(engine, sort, sticky, &[], weights)
}

/// Columns that slide with `←`/`→`: non-Query columns in weighted order minus
/// pinned, sort and hidden columns.
pub fn scroll_columns_for(
    engine: Engine,
    sort: SortColumn,
    sticky: &[SortColumn],
    hidden: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let sticky = sticky_columns_for(engine, sort, sticky, weights);
    ordered_columns(weights)
        .into_iter()
        .filter(|column| {
            column.available_for(engine) && !sticky.contains(column) && !hidden.contains(column)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SortSpec {
    pub column: SortColumn,
    pub desc: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            column: SortColumn::TotalTime,
            desc: true,
        }
    }
}

impl SortSpec {
    pub fn summary(&self) -> String {
        format!(
            "{} {}",
            self.column.label(),
            if self.desc { "▼" } else { "▲" }
        )
    }
}

/// A reusable set of filters. All criteria are ANDed together; empty criteria
/// are ignored. The struct is serialized as-is into SQLite and into exported
/// JSON files, so keep field names stable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterSet {
    pub query_contains: String,
    pub schema: String,
    pub table: String,
    pub user: String,
    pub min_calls: Option<u64>,
    pub min_total_ms: Option<f64>,
    pub min_mean_ms: Option<f64>,
    pub min_rows_examined: Option<u64>,
    pub min_rows_returned: Option<u64>,
    pub only_no_index: bool,
    pub only_tmp_disk: bool,
}

impl FilterSet {
    pub fn is_empty(&self) -> bool {
        *self == FilterSet::default()
    }

    pub fn active_count(&self) -> usize {
        let mut n = 0;
        if !self.query_contains.trim().is_empty() {
            n += 1;
        }
        if !self.schema.trim().is_empty() {
            n += 1;
        }
        if !self.table.trim().is_empty() {
            n += 1;
        }
        if !self.user.trim().is_empty() {
            n += 1;
        }
        n + [
            self.min_calls.is_some(),
            self.min_total_ms.is_some(),
            self.min_mean_ms.is_some(),
            self.min_rows_examined.is_some(),
            self.min_rows_returned.is_some(),
            self.only_no_index,
            self.only_tmp_disk,
        ]
        .iter()
        .filter(|b| **b)
        .count()
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "no filters".to_string();
        }
        let mut parts = Vec::new();
        if !self.query_contains.trim().is_empty() {
            parts.push(format!("query ~ \"{}\"", self.query_contains.trim()));
        }
        if !self.schema.trim().is_empty() {
            parts.push(format!("schema = {}", self.schema.trim()));
        }
        if !self.table.trim().is_empty() {
            parts.push(format!("table = {}", self.table.trim()));
        }
        if !self.user.trim().is_empty() {
            parts.push(format!("user = {}", self.user.trim()));
        }
        if let Some(v) = self.min_calls {
            parts.push(format!("calls ≥ {v}"));
        }
        if let Some(v) = self.min_total_ms {
            parts.push(format!("total ≥ {v} ms"));
        }
        if let Some(v) = self.min_mean_ms {
            parts.push(format!("mean ≥ {v} ms"));
        }
        if let Some(v) = self.min_rows_examined {
            parts.push(format!("rows examined ≥ {v}"));
        }
        if let Some(v) = self.min_rows_returned {
            parts.push(format!("rows returned ≥ {v}"));
        }
        if self.only_no_index {
            parts.push("no index used".into());
        }
        if self.only_tmp_disk {
            parts.push("disk temp table".into());
        }
        parts.join(" · ")
    }

    pub fn matches(&self, row: &QueryRow) -> bool {
        let q = self.query_contains.trim().to_ascii_lowercase();
        if !q.is_empty() && !row.query.to_ascii_lowercase().contains(&q) {
            return false;
        }
        if !self.schema.trim().is_empty() {
            let want = self.schema.trim();
            let schema_ok = row
                .schema
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want));
            let db_ok = row
                .database
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want));
            if !schema_ok && !db_ok {
                return false;
            }
        }
        if !self.table.trim().is_empty() && !self.table_matches(row, self.table.trim()) {
            return false;
        }
        if !self.user.trim().is_empty() {
            let want = self.user.trim();
            if !row
                .user
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(want))
            {
                return false;
            }
        }
        if self.min_calls.is_some_and(|min| row.calls < min) {
            return false;
        }
        if self.min_total_ms.is_some_and(|min| row.total_time_ms < min) {
            return false;
        }
        if self.min_mean_ms.is_some_and(|min| row.mean_time_ms < min) {
            return false;
        }
        if self
            .min_rows_examined
            .is_some_and(|min| row.rows_examined.is_none_or(|v| v < min))
        {
            return false;
        }
        if self
            .min_rows_returned
            .is_some_and(|min| row.rows_sent.is_none_or(|v| v < min))
        {
            return false;
        }
        if self.only_no_index && row.no_index_used.unwrap_or(0) == 0 {
            return false;
        }
        if self.only_tmp_disk && row.tmp_disk_tables.unwrap_or(0) == 0 {
            return false;
        }
        true
    }

    fn table_matches(&self, row: &QueryRow, want: &str) -> bool {
        let want = want.to_ascii_lowercase();
        row.tables.iter().any(|t| {
            let t = t.to_ascii_lowercase();
            t == want
                || t.ends_with(&format!(".{want}"))
                || t.trim_matches(|c| c == '"' || c == '`').contains(&want)
        })
    }
}

/// A filter + ordering combination saved by the user. Stored in SQLite and
/// exchanged as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `None` means the view is valid for every engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub filters: FilterSet,
    #[serde(default)]
    pub sort: SortSpec,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn opt_cmp<T: Ord>(a: Option<T>, b: Option<T>, desc: bool) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            let o = a.cmp(&b);
            if desc { o.reverse() } else { o }
        }
        // Missing values always sort last, whatever the direction.
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn f64_cmp(a: Option<f64>, b: Option<f64>, desc: bool) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            let o = a.total_cmp(&b);
            if desc { o.reverse() } else { o }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn str_cmp(a: &str, b: &str, desc: bool) -> Ordering {
    let o = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
    if desc { o.reverse() } else { o }
}

pub fn sort_rows(rows: &mut [QueryRow], spec: SortSpec) {
    let desc = spec.desc;
    rows.sort_by(|a, b| {
        let primary = match spec.column {
            SortColumn::TotalTime => f64_cmp(Some(a.total_time_ms), Some(b.total_time_ms), desc),
            SortColumn::MeanTime => f64_cmp(Some(a.mean_time_ms), Some(b.mean_time_ms), desc),
            SortColumn::MaxTime => f64_cmp(a.max_time_ms, b.max_time_ms, desc),
            SortColumn::Calls => {
                let o = a.calls.cmp(&b.calls);
                if desc { o.reverse() } else { o }
            }
            SortColumn::RowsExamined => opt_cmp(a.rows_examined, b.rows_examined, desc),
            SortColumn::RowsReturned => opt_cmp(a.rows_sent, b.rows_sent, desc),
            SortColumn::NoIndexUsed => opt_cmp(a.no_index_used, b.no_index_used, desc),
            SortColumn::BlocksTouched => opt_cmp(a.blocks_touched, b.blocks_touched, desc),
            SortColumn::CacheHit => f64_cmp(a.cache_hit_pct, b.cache_hit_pct, desc),
            SortColumn::User => str_cmp(&a.display_user(), &b.display_user(), desc),
            SortColumn::Schema => str_cmp(&a.display_schema(), &b.display_schema(), desc),
            SortColumn::Tables => str_cmp(&a.table_list(), &b.table_list(), desc),
            SortColumn::Query => str_cmp(&a.query, &b.query, desc),
            SortColumn::LastSeen => opt_cmp(a.last_seen, b.last_seen, desc),
        };
        // Stable secondary ordering so equally-ranked rows keep a sensible
        // order (highest total time first).
        primary.then_with(|| b.total_time_ms.total_cmp(&a.total_time_ms))
    });
}

fn strip_default_prefix(table: &str, default: Option<&str>) -> String {
    if let (Some(default), Some((prefix, rest))) = (default, table.split_once('.'))
        && prefix.eq_ignore_ascii_case(default)
    {
        return rest.to_string();
    }
    table.to_string()
}

/// Extract table names referenced by a (possibly normalized) SQL statement.
/// This is deliberately heuristic: it understands the usual
/// `FROM` / `JOIN` / `UPDATE` / `INTO` positions, schema-qualified and quoted
/// identifiers, and ignores subqueries and CTE names as best it can.
pub fn extract_tables(sql: &str) -> Vec<String> {
    let cte_names = extract_cte_names(sql);
    let mut tables: Vec<String> = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Quoted/skip regions: treat string literals and comments as opaque.
        if sql[i..].starts_with("--") {
            if let Some(nl) = sql[i..].find('\n') {
                i += nl + 1;
            } else {
                break;
            }
            continue;
        }
        if sql[i..].starts_with("/*") {
            if let Some(end) = sql[i..].find("*/") {
                i += end + 2;
            } else {
                break;
            }
            continue;
        }
        let c = sql[i..].chars().next().unwrap();
        if c == '\'' || c == '"' && !looks_like_identifier_quote(sql, i) {
            let quote = c;
            i += 1;
            while i < bytes.len() {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\\' {
                    if i < bytes.len() {
                        let n = sql[i..].chars().next().unwrap();
                        i += n.len_utf8();
                    }
                } else if ch == quote {
                    break;
                }
            }
            continue;
        }

        if c.is_alphanumeric() || c == '_' || c == '$' || c == '`' || c == '"' {
            let ident = read_identifier(sql, &mut i);
            let upper = ident.to_ascii_uppercase();
            let trigger = matches!(
                upper.as_str(),
                "FROM" | "JOIN" | "UPDATE" | "INTO" | "TABLE"
            );
            if trigger {
                let names = read_table_list(sql, &mut i, &upper);
                for name in names {
                    let lower = name.to_ascii_lowercase();
                    let is_cte = cte_names.iter().any(|c| c == &lower);
                    if !is_cte
                        && !tables.iter().any(|t| t.eq_ignore_ascii_case(&lower))
                        && !is_noise_table(&lower)
                    {
                        // Preserve case: catalog lookups are case-sensitive in
                        // some databases, and filters compare case-insensitively.
                        tables.push(name);
                    }
                }
            }
        } else {
            i += c.len_utf8();
        }
    }
    tables
}

fn looks_like_identifier_quote(sql: &str, i: usize) -> bool {
    // Treat `"` as an identifier quote only when it starts with a letter and is
    // closed soon after, which covers `"schema"."table"`.
    let rest = &sql[i + 1..];
    rest.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Collect CTE names declared by `WITH [RECURSIVE] name [(cols)] AS (...)`.
/// They look like tables to the simple scanner but are not real tables, so
/// they must not appear in the Table column or match a table filter.
pub(crate) fn extract_cte_names(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0usize;
    while i < sql.len() {
        if sql[i..].starts_with("--") {
            match sql[i..].find('\n') {
                Some(nl) => i += nl + 1,
                None => break,
            }
            continue;
        }
        if sql[i..].starts_with("/*") {
            match sql[i..].find("*/") {
                Some(end) => i += end + 2,
                None => break,
            }
            continue;
        }
        let c = sql[i..].chars().next().unwrap();
        if c == '\'' {
            i += 1;
            while i < sql.len() {
                let ch = sql[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\'' {
                    break;
                }
            }
            continue;
        }
        if c.is_alphanumeric() || c == '_' || c == '$' {
            let word = read_identifier_part(sql, &mut i);
            if !word.eq_ignore_ascii_case("WITH") {
                continue;
            }
            skip_space_and_comments(sql, &mut i);
            // Optional RECURSIVE keyword.
            let save = i;
            let maybe_recursive = read_identifier_part(sql, &mut i);
            if !maybe_recursive.eq_ignore_ascii_case("RECURSIVE") {
                i = save;
            }
            loop {
                skip_space_and_comments(sql, &mut i);
                let name = read_identifier_part(sql, &mut i);
                if name.is_empty() {
                    break;
                }
                skip_space_and_comments(sql, &mut i);
                // Optional column list: name (col, col) AS (...)
                if i < sql.len() && sql[i..].starts_with('(') {
                    skip_balanced_parens(sql, &mut i);
                    skip_space_and_comments(sql, &mut i);
                }
                let as_kw = read_identifier_part(sql, &mut i);
                if !as_kw.eq_ignore_ascii_case("AS") {
                    break;
                }
                skip_space_and_comments(sql, &mut i);
                // Optional MATERIALIZED / NOT MATERIALIZED (PostgreSQL).
                let before_modifier = i;
                let modifier = read_identifier_part(sql, &mut i);
                if modifier.eq_ignore_ascii_case("MATERIALIZED") {
                    skip_space_and_comments(sql, &mut i);
                } else if modifier.eq_ignore_ascii_case("NOT") {
                    skip_space_and_comments(sql, &mut i);
                    let second = read_identifier_part(sql, &mut i);
                    if second.eq_ignore_ascii_case("MATERIALIZED") {
                        skip_space_and_comments(sql, &mut i);
                    } else {
                        i = before_modifier;
                    }
                } else {
                    i = before_modifier;
                }
                if !(i < sql.len() && sql[i..].starts_with('(')) {
                    break;
                }
                skip_balanced_parens(sql, &mut i);
                names.push(name.to_ascii_lowercase());
                skip_space_and_comments(sql, &mut i);
                if i < sql.len() && sql[i..].starts_with(',') {
                    // The next item is either another CTE or the main query.
                    // The loop top will read a name and stop harmlessly if it
                    // is not followed by AS (...).
                    i += 1;
                    continue;
                }
                break;
            }
            break;
        }
        i += c.len_utf8();
    }
    names
}

fn skip_balanced_parens(sql: &str, i: &mut usize) {
    if !(*i < sql.len() && sql[*i..].starts_with('(')) {
        return;
    }
    let mut depth = 0usize;
    while *i < sql.len() {
        let c = sql[*i..].chars().next().unwrap();
        *i += c.len_utf8();
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            '\'' => {
                while *i < sql.len() {
                    let ch = sql[*i..].chars().next().unwrap();
                    *i += ch.len_utf8();
                    if ch == '\'' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn is_noise_table(name: &str) -> bool {
    matches!(
        name,
        "select" | "dual" | "lateral" | "only" | "unnest" | "values" | "generate_series"
    )
}

/// Read a possibly schema-qualified and/or quoted identifier such as
/// `shop.orders`, "shop"."orders" or `orders`. Parts are joined with a dot.
fn read_identifier(sql: &str, i: &mut usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let part = read_identifier_part(sql, i);
        if part.is_empty() {
            break;
        }
        parts.push(part);
        // Allow whitespace around the qualifier dot, then decide whether to
        // consume the next part.
        let save = *i;
        skip_plain_space(sql, i);
        if *i < sql.len() && sql[*i..].starts_with('.') {
            *i += 1;
            skip_plain_space(sql, i);
        } else {
            *i = save;
            break;
        }
    }
    parts.join(".")
}

fn read_identifier_part(sql: &str, i: &mut usize) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::new();
    if *i < bytes.len() {
        let c = sql[*i..].chars().next().unwrap();
        if c == '`' || c == '"' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            *i += c.len_utf8();
            while *i < bytes.len() {
                let ch = sql[*i..].chars().next().unwrap();
                *i += ch.len_utf8();
                if ch == close {
                    break;
                }
                out.push(ch);
            }
            return out;
        }
    }
    while *i < bytes.len() {
        let ch = sql[*i..].chars().next().unwrap();
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            out.push(ch);
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn skip_plain_space(sql: &str, i: &mut usize) {
    while *i < sql.len() {
        let ch = sql[*i..].chars().next().unwrap();
        if ch.is_whitespace() {
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
}

/// After a trigger keyword, read one or more comma-separated table names.
/// Subqueries (`FROM (`), `LATERAL`, aliases and table-valued functions are
/// handled. `trigger` decides whether a following `(` is a column list
/// (`INSERT INTO t (…)`, `CREATE TABLE t (…)`) or a function call
/// (`FROM generate_series(…)`, which is not a table).
fn read_table_list(sql: &str, i: &mut usize, trigger: &str) -> Vec<String> {
    let mut out = Vec::new();
    let paren_is_column_list =
        trigger.eq_ignore_ascii_case("INTO") || trigger.eq_ignore_ascii_case("TABLE");
    loop {
        skip_space_and_comments(sql, i);
        if *i >= sql.len() {
            break;
        }
        let c = sql[*i..].chars().next().unwrap();
        if c == '(' {
            // Subquery: don't try to descend.
            break;
        }
        if c == '`' || c == '"' || c == '[' || c.is_alphanumeric() || c == '_' {
            let name = read_identifier(sql, i);
            let upper = name.to_ascii_uppercase();
            if matches!(
                upper.as_str(),
                "SELECT" | "LATERAL" | "ONLY" | "UNNEST" | "IF" | "NOT" | "EXISTS"
            ) {
                continue;
            }
            skip_space_and_comments(sql, i);
            if *i < sql.len() && sql[*i..].starts_with('(') && !paren_is_column_list {
                // Table-valued function: not a relation.
                skip_balanced_parens(sql, i);
                skip_space_and_comments(sql, i);
                if *i < sql.len() && sql[*i..].starts_with(',') {
                    *i += 1;
                    continue;
                }
                break;
            }
            if !name.is_empty() {
                out.push(name);
            }
            skip_table_alias(sql, i);
            skip_space_and_comments(sql, i);
            if *i < sql.len() && sql[*i..].starts_with(',') {
                *i += 1;
                continue;
            }
            break;
        }
        break;
    }
    out
}

/// Consume an optional `AS alias` or bare alias after a table name, leaving
/// clause keywords (WHERE, JOIN, …) for the outer scanner.
fn skip_table_alias(sql: &str, i: &mut usize) {
    skip_space_and_comments(sql, i);
    let save = *i;
    let word = read_identifier(sql, i);
    if word.eq_ignore_ascii_case("AS") {
        skip_space_and_comments(sql, i);
        let _ = read_identifier(sql, i);
        return;
    }
    if word.is_empty() || is_clause_keyword(&word) {
        *i = save;
    }
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "GROUP"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "HAVING"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "ON"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "STRAIGHT_JOIN"
            | "SET"
            | "VALUES"
            | "RETURNING"
            | "WINDOW"
            | "FOR"
            | "LOCK"
            | "INTO"
            | "PARTITION"
            | "AS"
    )
}

fn skip_space_and_comments(sql: &str, i: &mut usize) {
    loop {
        while *i < sql.len() {
            let c = sql[*i..].chars().next().unwrap();
            if c.is_whitespace() {
                *i += c.len_utf8();
            } else {
                break;
            }
        }
        if sql[*i..].starts_with("--") {
            if let Some(nl) = sql[*i..].find('\n') {
                *i += nl + 1;
            } else {
                *i = sql.len();
            }
        } else if sql[*i..].starts_with("/*") {
            if let Some(end) = sql[*i..].find("*/") {
                *i += end + 2;
            } else {
                *i = sql.len();
            }
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_simple_tables() {
        let t = extract_tables(
            "SELECT * FROM `shop`.`orders` o JOIN customers c ON c.id = o.customer_id",
        );
        assert!(t.contains(&"shop.orders".to_string()));
        assert!(t.contains(&"customers".to_string()));
    }

    #[test]
    fn extracts_dml_tables() {
        assert!(
            extract_tables("UPDATE users SET a = 1 WHERE id = ?").contains(&"users".to_string())
        );
        assert!(extract_tables("INSERT INTO logs (a) VALUES (?)").contains(&"logs".to_string()));
        assert!(
            extract_tables("DELETE FROM sessions WHERE id = ?").contains(&"sessions".to_string())
        );
    }

    #[test]
    fn ignores_cte_names() {
        let t = extract_tables(
            "WITH recent AS (SELECT * FROM sales.orders WHERE created_at > ?) \
             SELECT * FROM recent JOIN sales.lines ON lines.order_id = recent.id",
        );
        assert!(t.contains(&"sales.orders".to_string()));
        assert!(t.contains(&"sales.lines".to_string()));
        assert!(!t.contains(&"recent".to_string()));
    }

    #[test]
    fn handles_aliases_and_table_functions() {
        let t = extract_tables(
            "SELECT * FROM a.orders o, b.customers AS c LEFT JOIN b.addresses addr ON 1=1",
        );
        assert!(t.contains(&"a.orders".to_string()));
        assert!(t.contains(&"b.customers".to_string()));
        assert!(t.contains(&"b.addresses".to_string()));

        let t = extract_tables("SELECT * FROM generate_series(1, 10) g");
        assert!(t.is_empty(), "unexpected tables: {t:?}");

        let t = extract_tables("SELECT * FROM json_table(payload, '$' COLUMNS(x int)) jt");
        assert!(!t.iter().any(|n| n.contains("json_table")));
    }

    #[test]
    fn preserves_identifier_case_for_catalog_lookup() {
        let t = extract_tables("SELECT * FROM `Shop`.`Orders` JOIN Customers");
        assert!(t.contains(&"Shop.Orders".to_string()));
        assert!(t.contains(&"Customers".to_string()));
    }

    #[test]
    fn handles_cte_materialized_and_alter_table() {
        let t = extract_tables("WITH x AS MATERIALIZED (SELECT * FROM a.b) SELECT * FROM x");
        assert!(t.contains(&"a.b".to_string()));
        assert!(!t.contains(&"x".to_string()));
        assert!(
            extract_tables("ALTER TABLE billing.invoices ADD COLUMN paid_at timestamp")
                .contains(&"billing.invoices".to_string())
        );
        assert!(
            extract_tables("CREATE TEMPORARY TABLE IF NOT EXISTS cache (id int)")
                .contains(&"cache".to_string())
        );
    }

    #[test]
    fn ignores_subqueries_and_strings() {
        let t = extract_tables(
            "SELECT * FROM (SELECT * FROM inner_t) x WHERE note = 'from fake_table'",
        );
        assert!(!t.iter().any(|n| n == "fake_table"));
    }

    #[test]
    fn table_filter_is_flexible() {
        let f = FilterSet {
            table: "orders".into(),
            ..Default::default()
        };
        let row = QueryRow {
            digest: "d".into(),
            query: "select * from shop.orders".into(),
            schema: None,
            database: None,
            user: None,
            tables: vec!["shop.orders".into()],
            calls: 1,
            total_time_ms: 1.0,
            mean_time_ms: 1.0,
            max_time_ms: None,
            rows_examined: None,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            blocks_touched: None,
            cache_hit_pct: None,
            first_seen: None,
            last_seen: None,
        };
        assert!(f.matches(&row));
    }

    #[test]
    fn table_summary_drops_matching_schema_prefix() {
        let mut row = QueryRow {
            digest: "d".into(),
            query: "q".into(),
            schema: Some("shop".into()),
            database: None,
            user: None,
            tables: vec!["shop.orders".into(), "shop.customers".into()],
            calls: 1,
            total_time_ms: 1.0,
            mean_time_ms: 1.0,
            max_time_ms: None,
            rows_examined: None,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            blocks_touched: None,
            cache_hit_pct: None,
            first_seen: None,
            last_seen: None,
        };
        assert_eq!(row.table_summary(), "orders +1");
        row.tables = vec!["shop.orders".into(), "other.audit".into()];
        assert_eq!(row.table_summary(), "orders +1");
        row.tables = vec!["other.audit".into()];
        assert_eq!(row.table_summary(), "other.audit");
    }

    #[test]
    fn sorting_puts_none_last_both_ways() {
        let mk = |v: Option<u64>| QueryRow {
            digest: "d".into(),
            query: "q".into(),
            schema: None,
            database: None,
            user: None,
            tables: vec![],
            calls: 1,
            total_time_ms: 1.0,
            mean_time_ms: 1.0,
            max_time_ms: None,
            rows_examined: v,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            blocks_touched: None,
            cache_hit_pct: None,
            first_seen: None,
            last_seen: None,
        };
        for desc in [true, false] {
            let mut rows = vec![mk(None), mk(Some(5)), mk(Some(9))];
            sort_rows(
                &mut rows,
                SortSpec {
                    column: SortColumn::RowsExamined,
                    desc,
                },
            );
            assert!(rows.last().unwrap().rows_examined.is_none());
        }
    }

    #[test]
    fn availability_is_engine_specific() {
        assert!(SortColumn::RowsExamined.available_for(Engine::MySql));
        assert!(SortColumn::NoIndexUsed.available_for(Engine::MySql));
        assert!(SortColumn::LastSeen.available_for(Engine::MySql));
        assert!(SortColumn::User.available_for(Engine::MySql));
        assert!(SortColumn::MaxTime.available_for(Engine::MySql));
        assert!(!SortColumn::BlocksTouched.available_for(Engine::MySql));
        assert!(!SortColumn::CacheHit.available_for(Engine::MySql));

        assert!(SortColumn::BlocksTouched.available_for(Engine::Postgres));
        assert!(SortColumn::CacheHit.available_for(Engine::Postgres));
        assert!(SortColumn::User.available_for(Engine::Postgres));
        assert!(!SortColumn::RowsExamined.available_for(Engine::Postgres));
        assert!(!SortColumn::NoIndexUsed.available_for(Engine::Postgres));
        assert!(!SortColumn::LastSeen.available_for(Engine::Postgres));

        assert!(COLUMN_ORDER.iter().all(|c| c.available_for(Engine::Demo)));
        assert!(SortColumn::Query.available_for(Engine::Demo));
    }

    #[test]
    fn sort_columns_put_the_sort_key_first_and_query_last() {
        let weights = ColumnWeights::new();
        let mysql = sort_columns_for(Engine::MySql, SortColumn::TotalTime, &[], &weights);
        let postgres = sort_columns_for(Engine::Postgres, SortColumn::TotalTime, &[], &weights);
        let demo = sort_columns_for(Engine::Demo, SortColumn::TotalTime, &[], &weights);
        assert_eq!(mysql.len(), 12);
        assert_eq!(postgres.len(), 11);
        assert_eq!(demo.len(), COLUMN_ORDER.len() + 1);
        assert_eq!(mysql[0], SortColumn::TotalTime);
        assert_eq!(mysql.last(), Some(&SortColumn::Query));
        let mut expected = COLUMN_ORDER.to_vec();
        expected.retain(|column| *column != SortColumn::TotalTime);
        expected.insert(0, SortColumn::TotalTime);
        expected.push(SortColumn::Query);
        assert_eq!(demo, expected);

        // Sorting by Query moves it to the front instead of the back.
        let by_query = sort_columns_for(Engine::Demo, SortColumn::Query, &[], &weights);
        assert_eq!(by_query.first(), Some(&SortColumn::Query));
        assert_eq!(by_query.len(), COLUMN_ORDER.len() + 1);
    }

    #[test]
    fn sort_columns_group_sticky_columns_before_unpinned_ones() {
        let weights = ColumnWeights::from([
            (SortColumn::Calls, 1),
            (SortColumn::Schema, 5),
            (SortColumn::Tables, 2),
        ]);
        let sticky = [SortColumn::Tables, SortColumn::Calls];
        let columns = sort_columns_for(Engine::Demo, SortColumn::MeanTime, &sticky, &weights);

        assert_eq!(columns[0], SortColumn::MeanTime);
        // Sticky group keeps weighted order: Tables (2) before Calls (1).
        assert_eq!(&columns[1..3], &[SortColumn::Tables, SortColumn::Calls]);
        // Unpinned group keeps weighted order: Schema (5) leads.
        assert_eq!(columns[3], SortColumn::Schema);
        assert_eq!(columns.last(), Some(&SortColumn::Query));
        assert_eq!(
            columns
                .iter()
                .filter(|column| **column == SortColumn::MeanTime)
                .count(),
            1
        );

        // A sticky sort key is not repeated in the sticky group.
        let by_tables = sort_columns_for(Engine::Demo, SortColumn::Tables, &sticky, &weights);
        assert_eq!(by_tables[0], SortColumn::Tables);
        assert_eq!(by_tables[1], SortColumn::Calls);
    }

    #[test]
    fn scroll_columns_exclude_sticky_and_preserve_display_order() {
        let sticky = [SortColumn::Calls, SortColumn::TotalTime];
        let sort = SortColumn::TotalTime;
        let weights = ColumnWeights::new();
        let mysql = scroll_columns_for(Engine::MySql, sort, &sticky, &[], &weights);
        let postgres = scroll_columns_for(Engine::Postgres, sort, &sticky, &[], &weights);
        let demo = scroll_columns_for(Engine::Demo, sort, &sticky, &[], &weights);
        assert_eq!(mysql.len(), COLUMN_ORDER.len() - 4);
        assert_eq!(postgres.len(), COLUMN_ORDER.len() - 5);
        assert_eq!(demo.len(), COLUMN_ORDER.len() - 2);
        assert_eq!(demo[0], SortColumn::MeanTime);
        assert!(!demo.contains(&SortColumn::Calls));
        assert!(!demo.contains(&SortColumn::TotalTime));
        assert!(!demo.contains(&SortColumn::Query));
        assert!(!mysql.contains(&SortColumn::BlocksTouched));
        assert!(!postgres.contains(&SortColumn::RowsExamined));

        // Hidden columns leave the window entirely. Pinned columns stay
        // visible even when a config also lists them as hidden.
        let hidden = [SortColumn::LastSeen, SortColumn::Calls];
        let with_hidden = scroll_columns_for(Engine::Demo, sort, &sticky, &hidden, &weights);
        assert!(!with_hidden.contains(&SortColumn::LastSeen));
        assert!(!with_hidden.contains(&SortColumn::Calls));
        assert_eq!(with_hidden.len(), COLUMN_ORDER.len() - 3);
        assert_eq!(
            normalize_sticky(Engine::Demo, &sticky, &weights),
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );
        // Only unpinned columns can be hidden.
        assert_eq!(
            hideable_columns(Engine::Demo, sort, &sticky, &weights),
            vec![
                SortColumn::MeanTime,
                SortColumn::RowsExamined,
                SortColumn::Schema,
                SortColumn::Tables,
                SortColumn::RowsReturned,
                SortColumn::User,
                SortColumn::MaxTime,
                SortColumn::NoIndexUsed,
                SortColumn::BlocksTouched,
                SortColumn::CacheHit,
                SortColumn::LastSeen,
            ]
        );
    }

    #[test]
    fn the_sort_column_is_the_first_sticky_column() {
        let sticky = [SortColumn::Calls, SortColumn::TotalTime];
        let weights = ColumnWeights::new();

        // Sorting by a column that is already pinned moves it to the front.
        assert_eq!(
            sticky_columns_for(Engine::Demo, SortColumn::TotalTime, &sticky, &weights),
            vec![SortColumn::TotalTime, SortColumn::Calls]
        );

        // Sorting by an unpinned column pins it first without touching config.
        assert_eq!(
            sticky_columns_for(Engine::Demo, SortColumn::MeanTime, &sticky, &weights),
            vec![
                SortColumn::MeanTime,
                SortColumn::Calls,
                SortColumn::TotalTime
            ]
        );

        // Query is already the leading column, so nothing extra is pinned.
        assert_eq!(
            sticky_columns_for(Engine::Demo, SortColumn::Query, &sticky, &weights),
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );

        // The sort column is never hideable and never duplicated in the window.
        assert!(
            !hideable_columns(Engine::Demo, SortColumn::MeanTime, &sticky, &weights)
                .contains(&SortColumn::MeanTime)
        );
        let scroll = scroll_columns_for(Engine::Demo, SortColumn::MeanTime, &sticky, &[], &weights);
        assert!(!scroll.contains(&SortColumn::MeanTime));
        assert_eq!(scroll.len(), COLUMN_ORDER.len() - 3);
    }

    #[test]
    fn normalize_sticky_dedupes_drops_query_and_filters_engine() {
        let sticky = [
            SortColumn::Query,
            SortColumn::Calls,
            SortColumn::Calls,
            SortColumn::BlocksTouched,
        ];
        let weights = ColumnWeights::new();
        assert_eq!(
            normalize_sticky(Engine::MySql, &sticky, &weights),
            vec![SortColumn::Calls]
        );
        assert_eq!(
            normalize_sticky(Engine::Postgres, &sticky, &weights),
            vec![SortColumn::Calls, SortColumn::BlocksTouched]
        );
        // Ordering follows COLUMN_ORDER rather than insertion order.
        assert_eq!(
            sanitize_sticky(&[SortColumn::Tables, SortColumn::Calls], &weights),
            vec![SortColumn::Calls, SortColumn::Tables]
        );
    }

    #[test]
    fn ordered_columns_without_weights_is_column_order() {
        assert_eq!(
            ordered_columns(&ColumnWeights::new()),
            COLUMN_ORDER.to_vec()
        );
    }

    #[test]
    fn weights_promote_demote_and_tie_break_by_default_order() {
        let weights = ColumnWeights::from([
            (SortColumn::Schema, 10),
            (SortColumn::Calls, 5),
            (SortColumn::MeanTime, 5),
            (SortColumn::LastSeen, -3),
        ]);
        assert_eq!(
            ordered_columns(&weights),
            vec![
                SortColumn::Schema,
                SortColumn::Calls, // 5, earlier than Mean in COLUMN_ORDER
                SortColumn::MeanTime,
                SortColumn::TotalTime,
                SortColumn::RowsExamined,
                SortColumn::Tables,
                SortColumn::RowsReturned,
                SortColumn::User,
                SortColumn::MaxTime,
                SortColumn::NoIndexUsed,
                SortColumn::BlocksTouched,
                SortColumn::CacheHit,
                SortColumn::LastSeen,
            ]
        );
    }

    #[test]
    fn sanitize_weights_drops_query_and_zero_entries() {
        let weights = ColumnWeights::from([
            (SortColumn::Query, 5),
            (SortColumn::Calls, 0),
            (SortColumn::Schema, -2),
            (SortColumn::BlocksTouched, 7),
        ]);
        assert_eq!(
            sanitize_weights(&weights),
            ColumnWeights::from([(SortColumn::Schema, -2), (SortColumn::BlocksTouched, 7),])
        );
    }

    #[test]
    fn weights_order_sticky_and_scroll_but_sort_stays_first() {
        let sticky = [SortColumn::Calls, SortColumn::TotalTime];
        let weights = ColumnWeights::from([
            (SortColumn::TotalTime, 10),
            (SortColumn::Calls, 5),
            (SortColumn::Schema, 20),
        ]);

        // Pinned columns follow weights, but the sort column still leads.
        assert_eq!(
            sticky_columns_for(Engine::Demo, SortColumn::Query, &sticky, &weights),
            vec![SortColumn::TotalTime, SortColumn::Calls]
        );
        assert_eq!(
            sticky_columns_for(Engine::Demo, SortColumn::Calls, &sticky, &weights),
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );

        // The sliding window starts with the highest-weight unpinned column;
        // weights cannot lift an unpinned column above a pinned one.
        let scroll = scroll_columns_for(Engine::Demo, SortColumn::Calls, &sticky, &[], &weights);
        assert_eq!(scroll[0], SortColumn::Schema);
    }
}
