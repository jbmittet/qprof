use super::{Metrics, QueryRow};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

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
    /// Calls per second since the previous refresh.
    CallsPerSec,
    /// Execution seconds per second since the previous refresh.
    TimePerSec,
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
    SortColumn::CallsPerSec,
    SortColumn::TimePerSec,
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
            SortColumn::CallsPerSec => "Calls/s",
            SortColumn::TimePerSec => "Time/s",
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
            SortColumn::CallsPerSec => "Calls/s",
            SortColumn::TimePerSec => "Time/s",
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
            SortColumn::CallsPerSec => Some("Since the previous refresh, not cumulative"),
            SortColumn::TimePerSec => {
                Some("Execution s per s since the previous refresh (≈ busy connections)")
            }
            _ => None,
        }
    }

    /// Whether a source reporting `metrics` can populate this column.
    pub fn available_for(self, metrics: Metrics) -> bool {
        match self {
            SortColumn::BlocksTouched | SortColumn::CacheHit => metrics.shared_blocks(),
            SortColumn::RowsExamined => metrics.rows_examined(),
            SortColumn::NoIndexUsed => metrics.no_index_used(),
            SortColumn::LastSeen => metrics.timestamps(),
            _ => true,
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
    metrics: Metrics,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let mut columns = Vec::with_capacity(COLUMN_ORDER.len() + 1);
    if sort.available_for(metrics) {
        columns.push(sort);
    }
    let sticky = sanitize_sticky(sticky, weights);
    columns.extend(
        sticky
            .iter()
            .copied()
            .filter(|column| *column != sort && column.available_for(metrics)),
    );
    columns.extend(ordered_columns(weights).into_iter().filter(|column| {
        *column != sort && !sticky.contains(column) && column.available_for(metrics)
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
    metrics: Metrics,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    sanitize_sticky(sticky, weights)
        .into_iter()
        .filter(|column| column.available_for(metrics))
        .collect()
}

/// Hidden columns, ordered like the table. `Query` cannot be hidden.
pub fn sanitize_hidden(hidden: &[SortColumn], weights: &ColumnWeights) -> Vec<SortColumn> {
    sanitize_sticky(hidden, weights)
}

/// Hidden columns that the connected engine could otherwise populate.
pub fn normalize_hidden(
    metrics: Metrics,
    hidden: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    normalize_sticky(metrics, hidden, weights)
}

/// Columns pinned after `Query`, with the active sort column first. The sort
/// column is always pinned so the ordering is visible; user-pinned columns
/// follow in weighted order. Sorting by `Query` needs no extra pin (Query is
/// already the leading column).
pub fn sticky_columns_for(
    metrics: Metrics,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let mut sticky = normalize_sticky(metrics, sticky, weights);
    if sort == SortColumn::Query || !sort.available_for(metrics) {
        return sticky;
    }
    sticky.retain(|column| *column != sort);
    sticky.insert(0, sort);
    sticky
}

/// Columns that can be hidden: engine-relevant, not pinned and not the active
/// sort column.
pub fn hideable_columns(
    metrics: Metrics,
    sort: SortColumn,
    sticky: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    scroll_columns_for(metrics, sort, sticky, &[], weights)
}

/// Columns that slide with `←`/`→`: non-Query columns in weighted order minus
/// pinned, sort and hidden columns.
pub fn scroll_columns_for(
    metrics: Metrics,
    sort: SortColumn,
    sticky: &[SortColumn],
    hidden: &[SortColumn],
    weights: &ColumnWeights,
) -> Vec<SortColumn> {
    let sticky = sticky_columns_for(metrics, sort, sticky, weights);
    ordered_columns(weights)
        .into_iter()
        .filter(|column| {
            column.available_for(metrics) && !sticky.contains(column) && !hidden.contains(column)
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
            SortColumn::BlocksTouched => opt_cmp(a.blocks_touched(), b.blocks_touched(), desc),
            SortColumn::CacheHit => f64_cmp(a.cache_hit_pct(), b.cache_hit_pct(), desc),
            SortColumn::User => str_cmp(&a.display_user(), &b.display_user(), desc),
            SortColumn::Schema => str_cmp(&a.display_schema(), &b.display_schema(), desc),
            SortColumn::Tables => str_cmp(&a.table_list(), &b.table_list(), desc),
            SortColumn::Query => str_cmp(&a.query, &b.query, desc),
            SortColumn::LastSeen => opt_cmp(a.last_seen, b.last_seen, desc),
            SortColumn::CallsPerSec => f64_cmp(
                a.interval.map(|i| i.calls_per_sec()),
                b.interval.map(|i| i.calls_per_sec()),
                desc,
            ),
            SortColumn::TimePerSec => f64_cmp(
                a.interval.map(|i| i.time_per_sec()),
                b.interval.map(|i| i.time_per_sec()),
                desc,
            ),
        };
        // Stable secondary ordering so equally-ranked rows keep a sensible
        // order (highest total time first).
        primary.then_with(|| b.total_time_ms.total_cmp(&a.total_time_ms))
    });
}

