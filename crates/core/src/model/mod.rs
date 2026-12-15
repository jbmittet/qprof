mod columns;
mod filters;
mod plan_sig;
#[cfg(test)]
mod tests;

pub use columns::{
    COLUMN_ORDER, ColumnLabels, ColumnWeights, SortColumn, SortSpec, hideable_columns,
    normalize_hidden, normalize_sticky, ordered_columns, sanitize_hidden, sanitize_sticky,
    sanitize_weights, scroll_columns_for, sort_columns_for, sort_rows, sticky_columns_for,
};
pub use filters::{FilterSet, SavedView};
pub use plan_sig::{PlanSignature, PlanSource, PlanStep, PlanVersion, diff_signatures};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Counter growth for one statement between two snapshots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Interval {
    pub calls: u64,
    pub time_ms: f64,
    /// Wall time between the two snapshots (not the configured interval:
    /// manual refreshes and pauses make it vary).
    pub elapsed: Duration,
}

impl Interval {
    pub fn calls_per_sec(&self) -> f64 {
        self.calls as f64 / self.elapsed.as_secs_f64()
    }

    /// Seconds of execution per second of wall time: roughly how many
    /// connections this statement kept busy on average.
    pub fn time_per_sec(&self) -> f64 {
        self.time_ms / 1_000.0 / self.elapsed.as_secs_f64()
    }
}

/// A database server's SQL dialect and catalogs. Which counters are
/// available is a separate question, answered by [`Metrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    MySql,
    Postgres,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::MySql => "MySQL",
            Engine::Postgres => "PostgreSQL",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Engine::MySql => "mysql",
            Engine::Postgres => "postgres",
        }
    }

    pub fn from_id(s: &str) -> Option<Engine> {
        match s.to_ascii_lowercase().as_str() {
            "mysql" | "mariadb" => Some(Engine::MySql),
            "postgres" | "postgresql" | "pg" => Some(Engine::Postgres),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Engine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)?;
        Engine::from_id(&id)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown engine {id:?}")))
    }
}

/// Counter capabilities reported by a query-performance source.
///
/// Modeled as per-counter capability flags rather than vendor names so adding a
/// new database engine or version-specific metric set does not require vendor
/// branching across core, UI, or history logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metrics(u32);

impl Metrics {
    const ROWS_EXAMINED: u32 = 1 << 0;
    const NO_INDEX_USED: u32 = 1 << 1;
    const TMP_DISK_TABLES: u32 = 1 << 2;
    const SORT_MERGE_PASSES: u32 = 1 << 3;
    const TIMESTAMPS: u32 = 1 << 4;
    const SHARED_BLOCKS: u32 = 1 << 5;
    const TEMP_BLOCKS: u32 = 1 << 6;
    const MAX_TIME: u32 = 1 << 7;
    const USER_ATTRIBUTION: u32 = 1 << 8;

    pub const MYSQL: Metrics = Metrics(
        Self::ROWS_EXAMINED
            | Self::NO_INDEX_USED
            | Self::TMP_DISK_TABLES
            | Self::SORT_MERGE_PASSES
            | Self::TIMESTAMPS,
    );
    pub const POSTGRES: Metrics = Metrics(
        Self::SHARED_BLOCKS | Self::TEMP_BLOCKS | Self::MAX_TIME | Self::USER_ATTRIBUTION,
    );
    pub const ALL: Metrics = Metrics(Self::MYSQL.0 | Self::POSTGRES.0);

    pub fn of(engine: Engine) -> Metrics {
        match engine {
            Engine::MySql => Metrics::MYSQL,
            Engine::Postgres => Metrics::POSTGRES,
        }
    }

    pub const fn rows_examined(self) -> bool {
        (self.0 & Self::ROWS_EXAMINED) != 0
    }

    pub const fn no_index_used(self) -> bool {
        (self.0 & Self::NO_INDEX_USED) != 0
    }

    pub const fn tmp_disk_tables(self) -> bool {
        (self.0 & Self::TMP_DISK_TABLES) != 0
    }

    pub const fn sort_merge_passes(self) -> bool {
        (self.0 & Self::SORT_MERGE_PASSES) != 0
    }

    pub const fn timestamps(self) -> bool {
        (self.0 & Self::TIMESTAMPS) != 0
    }

    pub const fn shared_blocks(self) -> bool {
        (self.0 & Self::SHARED_BLOCKS) != 0
    }

    pub const fn temp_blocks(self) -> bool {
        (self.0 & Self::TEMP_BLOCKS) != 0
    }

    pub const fn max_time(self) -> bool {
        (self.0 & Self::MAX_TIME) != 0
    }

    pub const fn user_attribution(self) -> bool {
        (self.0 & Self::USER_ATTRIBUTION) != 0
    }

    /// True when the source exposes MySQL-family scan counters (rows examined / no-index).
    pub const fn mysql(self) -> bool {
        self.rows_examined() || self.no_index_used() || self.tmp_disk_tables()
    }

    /// True when the source exposes PostgreSQL-family buffer counters (shared/temp blocks).
    pub const fn postgres(self) -> bool {
        self.shared_blocks() || self.temp_blocks()
    }
}

/// What the TUI is connected to: a real server's dialect, if any, and the
/// counters its source reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceProfile {
    /// `None` for the synthetic demo dataset, which has no SQL dialect.
    pub engine: Option<Engine>,
    pub metrics: Metrics,
}

impl SourceProfile {
    pub const DEMO: SourceProfile = SourceProfile {
        engine: None,
        metrics: Metrics::ALL,
    };

    pub fn server(engine: Engine) -> SourceProfile {
        SourceProfile {
            engine: Some(engine),
            metrics: Metrics::of(engine),
        }
    }

    pub fn label(self) -> &'static str {
        self.engine.map_or("Demo", Engine::label)
    }
}

/// One aggregated query (a "digest" in MySQL, a normalized statement in
/// PostgreSQL). Fields that a given engine cannot provide stay `None` and are
/// rendered as an em dash in the UI.
#[derive(Debug, Clone, Default)]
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
    /// MySQL: SUM_SORT_MERGE_PASSES.
    pub sort_merge_passes: Option<u64>,
    /// PostgreSQL: raw monotonic shared_blks_hit counter.
    pub shared_blks_hit: Option<u64>,
    /// PostgreSQL: raw monotonic shared_blks_read counter.
    pub shared_blks_read: Option<u64>,
    /// PostgreSQL: raw monotonic temp_blks_written counter.
    pub temp_blks_written: Option<u64>,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_seen: Option<DateTime<Utc>>,
    /// MySQL 8.0+ `QUERY_SAMPLE_TEXT`: transient in-memory sample used only to
    /// obtain a more realistic EXPLAIN plan; never persisted to SQLite.
    pub sample_query: Option<String>,
    /// Growth since the previous refresh; set by `rates::attach_intervals`,
    /// `None` until two snapshots exist.
    pub interval: Option<Interval>,
}

impl QueryRow {
    /// Total shared buffer blocks touched (`shared_blks_hit + shared_blks_read`).
    pub fn blocks_touched(&self) -> Option<u64> {
        match (self.shared_blks_hit, self.shared_blks_read) {
            (Some(hit), Some(read)) => Some(hit.saturating_add(read)),
            _ => None,
        }
    }

    /// Buffer-cache hit percentage (`hit * 100 / (hit + read)`), or `None` when
    /// no blocks were touched or block counters are unavailable.
    pub fn cache_hit_pct(&self) -> Option<f64> {
        let hit = self.shared_blks_hit?;
        let total = self.blocks_touched()?;
        (total > 0).then(|| hit as f64 * 100.0 / total as f64)
    }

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
    /// Filter / Index Cond / Hash Cond / attached_condition expressions.
    pub conditions: Vec<String>,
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
    /// Cost-free, literal-free structural signature used to detect plan changes
    /// over time without false positives from fluctuating estimates.
    pub signature: Option<PlanSignature>,
    /// Whether EXPLAIN ran on MySQL's in-memory `QUERY_SAMPLE_TEXT` or on the
    /// placeholder-approximated digest text.
    pub plan_source: PlanSource,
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


fn strip_default_prefix(table: &str, default: Option<&str>) -> String {
    if let (Some(default), Some((prefix, rest))) = (default, table.split_once('.'))
        && prefix.eq_ignore_ascii_case(default)
    {
        return rest.to_string();
    }
    table.to_string()
}

