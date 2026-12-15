//! Query performance history over time: counter diffing, steady-state segment
//! coalescing, structural EXPLAIN plan signatures/diffs, and timeline metrics.
//!
//! Pure domain logic with no SQLite, database driver, or terminal dependencies.

use crate::fmt::{fmt_compact, fmt_ms, fmt_rate};
use crate::model::{Metrics, QueryRow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Maximum wall-clock gap between consecutive active observations that may
/// still be merged into the same steady-state segment (30 minutes). Reopening
/// the TUI hours later starts a fresh segment even if metrics look similar.
pub const MAX_COALESCE_GAP_SECS: i64 = 30 * 60;

/// Minimum elapsed seconds between two raw snapshots before computing rates.
pub(crate) const MIN_ELAPSED_SECS: f64 = 0.1;

/// Borrowed statement identity key (zero-allocation counterpart to
/// [`DigestIdentity`]). MySQL keys by `(digest, schema)`, PostgreSQL by
/// `(digest, database, user)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DigestKey<'a> {
    pub digest: &'a str,
    pub schema: Option<&'a str>,
    pub database: Option<&'a str>,
    pub user: Option<&'a str>,
}

impl<'a> DigestKey<'a> {
    pub fn from_row(row: &'a QueryRow) -> Self {
        Self {
            digest: row.digest.as_str(),
            schema: row.schema.as_deref(),
            database: row.database.as_deref(),
            user: row.user.as_deref(),
        }
    }
}

/// Statement identity within one database target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DigestIdentity {
    pub digest: String,
    pub schema: Option<String>,
    pub database: Option<String>,
    pub user: Option<String>,
}

impl DigestIdentity {
    pub fn from_row(row: &QueryRow) -> Self {
        Self {
            digest: row.digest.clone(),
            schema: row.schema.clone(),
            database: row.database.clone(),
            user: row.user.clone(),
        }
    }

    pub fn matches_row(&self, row: &QueryRow) -> bool {
        self.digest == row.digest
            && self.schema.as_deref() == row.schema.as_deref()
            && self.database.as_deref() == row.database.as_deref()
            && self.user.as_deref() == row.user.as_deref()
    }
}

/// Shared aggregated counter totals used by both [`CounterDelta`] and
/// [`MetricSegment`] so every derived metric formula lives in one place.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct CounterTotals {
    pub calls: u64,
    pub time_ms: f64,
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    pub no_index_used: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    pub sort_merge_passes: Option<u64>,
    pub shared_blks_hit: Option<u64>,
    pub shared_blks_read: Option<u64>,
    pub temp_blks_written: Option<u64>,
}

impl CounterTotals {
    fn presence_matches(&self, other: &Self) -> bool {
        self.rows_examined.is_some() == other.rows_examined.is_some()
            && self.rows_sent.is_some() == other.rows_sent.is_some()
            && self.no_index_used.is_some() == other.no_index_used.is_some()
            && self.tmp_disk_tables.is_some() == other.tmp_disk_tables.is_some()
            && self.sort_merge_passes.is_some() == other.sort_merge_passes.is_some()
            && self.shared_blks_hit.is_some() == other.shared_blks_hit.is_some()
            && self.shared_blks_read.is_some() == other.shared_blks_read.is_some()
            && self.temp_blks_written.is_some() == other.temp_blks_written.is_some()
    }

    fn add_assign(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.time_ms += other.time_ms;
        self.rows_examined = add_opt_u64(self.rows_examined, other.rows_examined);
        self.rows_sent = add_opt_u64(self.rows_sent, other.rows_sent);
        self.no_index_used = add_opt_u64(self.no_index_used, other.no_index_used);
        self.tmp_disk_tables = add_opt_u64(self.tmp_disk_tables, other.tmp_disk_tables);
        self.sort_merge_passes = add_opt_u64(self.sort_merge_passes, other.sort_merge_passes);
        self.shared_blks_hit = add_opt_u64(self.shared_blks_hit, other.shared_blks_hit);
        self.shared_blks_read = add_opt_u64(self.shared_blks_read, other.shared_blks_read);
        self.temp_blks_written = add_opt_u64(self.temp_blks_written, other.temp_blks_written);
    }

    fn mean_latency_ms(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.time_ms / self.calls as f64)
    }

    fn rows_examined_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.rows_examined? as f64 / self.calls as f64)
    }

    fn rows_examined_per_sent(&self) -> Option<f64> {
        let examined = self.rows_examined?;
        let sent = self.rows_sent?;
        (sent > 0).then_some(examined as f64 / sent as f64)
    }

    fn no_index_pct(&self) -> Option<f64> {
        (self.calls > 0)
            .then_some((self.no_index_used? as f64 / self.calls as f64 * 100.0).min(100.0))
    }

    fn tmp_disk_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.tmp_disk_tables? as f64 / self.calls as f64)
    }

    fn sort_merges_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.sort_merge_passes? as f64 / self.calls as f64)
    }

    fn blocks_per_call(&self) -> Option<f64> {
        if self.calls == 0 {
            return None;
        }
        match (self.shared_blks_hit, self.shared_blks_read) {
            (Some(h), Some(r)) => Some(h.saturating_add(r) as f64 / self.calls as f64),
            _ => None,
        }
    }

    fn cache_hit_pct(&self) -> Option<f64> {
        let hit = self.shared_blks_hit?;
        let read = self.shared_blks_read?;
        let total = hit.saturating_add(read);
        (total > 0).then_some(hit as f64 * 100.0 / total as f64)
    }

    fn temp_blks_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.temp_blks_written? as f64 / self.calls as f64)
    }

    fn primary_work_per_call(&self) -> Option<f64> {
        self.rows_examined_per_call()
            .or_else(|| self.blocks_per_call())
    }
}

/// Raw cumulative counters read from `performance_schema` or
/// `pg_stat_statements` at one instant. Never stores raw query literals.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RawCounters {
    pub captured_at: i64,
    pub calls: u64,
    pub total_time_ms: f64,
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    pub no_index_used: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    pub sort_merge_passes: Option<u64>,
    pub shared_blks_hit: Option<u64>,
    pub shared_blks_read: Option<u64>,
    pub temp_blks_written: Option<u64>,
}

impl RawCounters {
    pub fn from_row(row: &QueryRow, captured_at: i64) -> Self {
        Self {
            captured_at,
            calls: row.calls,
            total_time_ms: row.total_time_ms,
            rows_examined: row.rows_examined,
            rows_sent: row.rows_sent,
            no_index_used: row.no_index_used,
            tmp_disk_tables: row.tmp_disk_tables,
            sort_merge_passes: row.sort_merge_passes,
            shared_blks_hit: row.shared_blks_hit,
            shared_blks_read: row.shared_blks_read,
            temp_blks_written: row.temp_blks_written,
        }
    }
}

/// Exact counter growth across one observation interval (`calls > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CounterDelta {
    pub elapsed_secs: f64,
    pub calls: u64,
    pub time_ms: f64,
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    pub no_index_used: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    pub sort_merge_passes: Option<u64>,
    pub shared_blks_hit: Option<u64>,
    pub shared_blks_read: Option<u64>,
    pub temp_blks_written: Option<u64>,
}

impl CounterDelta {
    fn totals(&self) -> CounterTotals {
        CounterTotals {
            calls: self.calls,
            time_ms: self.time_ms,
            rows_examined: self.rows_examined,
            rows_sent: self.rows_sent,
            no_index_used: self.no_index_used,
            tmp_disk_tables: self.tmp_disk_tables,
            sort_merge_passes: self.sort_merge_passes,
            shared_blks_hit: self.shared_blks_hit,
            shared_blks_read: self.shared_blks_read,
            temp_blks_written: self.temp_blks_written,
        }
    }

    pub fn mean_latency_ms(&self) -> f64 {
        self.totals().mean_latency_ms().unwrap_or(0.0)
    }

    pub fn rows_examined_per_call(&self) -> Option<f64> {
        self.totals().rows_examined_per_call()
    }

    pub fn rows_examined_per_sent(&self) -> Option<f64> {
        self.totals().rows_examined_per_sent()
    }

    pub fn no_index_pct(&self) -> Option<f64> {
        self.totals().no_index_pct()
    }

    pub fn tmp_disk_per_call(&self) -> Option<f64> {
        self.totals().tmp_disk_per_call()
    }

    pub fn sort_merges_per_call(&self) -> Option<f64> {
        self.totals().sort_merges_per_call()
    }

    pub fn blocks_per_call(&self) -> Option<f64> {
        self.totals().blocks_per_call()
    }

    pub fn cache_hit_pct(&self) -> Option<f64> {
        self.totals().cache_hit_pct()
    }

    pub fn temp_blks_per_call(&self) -> Option<f64> {
        self.totals().temp_blks_per_call()
    }

    /// Primary "work per execution" metric used as a drift anchor:
    /// MySQL `rows_examined / call`, or PostgreSQL `blocks / call`.
    pub fn primary_work_per_call(&self) -> Option<f64> {
        self.totals().primary_work_per_call()
    }
}

/// Result of comparing two consecutive cumulative snapshots for one digest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeltaOutcome {
    /// At least one execution occurred since the previous snapshot.
    Active(CounterDelta),
    /// Counters did not advance (`calls` unchanged and nothing went backwards).
    Idle,
    /// At least one monotonic counter decreased (server restart or stats reset).
    Reset,
}

fn checked_opt_diff(prev: Option<u64>, curr: Option<u64>) -> Result<Option<u64>, ()> {
    match (prev, curr) {
        (Some(p), Some(c)) => c.checked_sub(p).map(Some).ok_or(()),
        _ => Ok(None),
    }
}

/// Diff two cumulative counter snapshots for the same digest.
pub fn diff_counters(prev: &RawCounters, curr: &RawCounters) -> DeltaOutcome {
    let Some(calls) = curr.calls.checked_sub(prev.calls) else {
        return DeltaOutcome::Reset;
    };
    let time_ms = curr.total_time_ms - prev.total_time_ms;
    // Allow tiny floating-point jitter around 0, but reject NaN/inf and genuine drops.
    if !time_ms.is_finite() || time_ms < -1e-3 {
        return DeltaOutcome::Reset;
    }
    let time_ms = time_ms.max(0.0);

    let Ok(rows_examined) = checked_opt_diff(prev.rows_examined, curr.rows_examined) else {
        return DeltaOutcome::Reset;
    };
    let Ok(rows_sent) = checked_opt_diff(prev.rows_sent, curr.rows_sent) else {
        return DeltaOutcome::Reset;
    };
    let Ok(no_index_used) = checked_opt_diff(prev.no_index_used, curr.no_index_used) else {
        return DeltaOutcome::Reset;
    };
    let Ok(tmp_disk_tables) = checked_opt_diff(prev.tmp_disk_tables, curr.tmp_disk_tables) else {
        return DeltaOutcome::Reset;
    };
    let Ok(sort_merge_passes) = checked_opt_diff(prev.sort_merge_passes, curr.sort_merge_passes)
    else {
        return DeltaOutcome::Reset;
    };
    let Ok(shared_blks_hit) = checked_opt_diff(prev.shared_blks_hit, curr.shared_blks_hit) else {
        return DeltaOutcome::Reset;
    };
    let Ok(shared_blks_read) = checked_opt_diff(prev.shared_blks_read, curr.shared_blks_read)
    else {
        return DeltaOutcome::Reset;
    };
    let Ok(temp_blks_written) = checked_opt_diff(prev.temp_blks_written, curr.temp_blks_written)
    else {
        return DeltaOutcome::Reset;
    };

    if calls == 0 {
        return DeltaOutcome::Idle;
    }

    let elapsed_secs = (curr.captured_at - prev.captured_at).max(0) as f64;
    DeltaOutcome::Active(CounterDelta {
        elapsed_secs,
        calls,
        time_ms,
        rows_examined,
        rows_sent,
        no_index_used,
        tmp_disk_tables,
        sort_merge_passes,
        shared_blks_hit,
        shared_blks_read,
        temp_blks_written,
    })
}

/// One coalesced steady-state period (or a counter-reset marker) stored in
/// SQLite. Merging consecutive similar intervals simply adds their exact
/// counter deltas, so every derived metric (`mean_latency_ms`,
/// `rows_examined_per_sent`, `cache_hit_pct`, …) is an exact weighted mean with
/// zero "average of averages" distortion.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSegment {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub is_reset: bool,
    pub sample_count: u64,
    pub elapsed_secs: f64,
    pub calls: u64,
    pub time_ms: f64,
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    pub no_index_used: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    pub sort_merge_passes: Option<u64>,
    pub shared_blks_hit: Option<u64>,
    pub shared_blks_read: Option<u64>,
    pub temp_blks_written: Option<u64>,
    /// Baseline mean latency from the first interval in this segment, used to
    /// prevent slow gradual drift from coalescing indefinitely.
    pub anchor_mean_ms: f64,
    /// Baseline work/call (rows examined or blocks) from the first interval.
    pub anchor_work_per_call: Option<f64>,
}

fn add_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        _ => None,
    }
}

fn counter_presence_matches(open: &MetricSegment, delta: &CounterDelta) -> bool {
    open.totals().presence_matches(&delta.totals())
}

impl MetricSegment {
    /// Start a new active metric segment from one interval delta.
    pub fn from_delta(started_at: i64, ended_at: i64, delta: &CounterDelta) -> Self {
        Self {
            id: 0,
            started_at,
            ended_at,
            is_reset: false,
            sample_count: 1,
            elapsed_secs: delta.elapsed_secs,
            calls: delta.calls,
            time_ms: delta.time_ms,
            rows_examined: delta.rows_examined,
            rows_sent: delta.rows_sent,
            no_index_used: delta.no_index_used,
            tmp_disk_tables: delta.tmp_disk_tables,
            sort_merge_passes: delta.sort_merge_passes,
            shared_blks_hit: delta.shared_blks_hit,
            shared_blks_read: delta.shared_blks_read,
            temp_blks_written: delta.temp_blks_written,
            anchor_mean_ms: delta.mean_latency_ms(),
            anchor_work_per_call: delta.primary_work_per_call(),
        }
    }

    /// Create an explicit counter-reset marker at `at_ts`.
    pub fn reset_marker(at_ts: i64) -> Self {
        Self {
            id: 0,
            started_at: at_ts,
            ended_at: at_ts,
            is_reset: true,
            sample_count: 0,
            elapsed_secs: 0.0,
            calls: 0,
            time_ms: 0.0,
            rows_examined: None,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            sort_merge_passes: None,
            shared_blks_hit: None,
            shared_blks_read: None,
            temp_blks_written: None,
            anchor_mean_ms: 0.0,
            anchor_work_per_call: None,
        }
    }

    fn totals(&self) -> CounterTotals {
        CounterTotals {
            calls: self.calls,
            time_ms: self.time_ms,
            rows_examined: self.rows_examined,
            rows_sent: self.rows_sent,
            no_index_used: self.no_index_used,
            tmp_disk_tables: self.tmp_disk_tables,
            sort_merge_passes: self.sort_merge_passes,
            shared_blks_hit: self.shared_blks_hit,
            shared_blks_read: self.shared_blks_read,
            temp_blks_written: self.temp_blks_written,
        }
    }

    fn apply_totals(&mut self, totals: CounterTotals) {
        self.calls = totals.calls;
        self.time_ms = totals.time_ms;
        self.rows_examined = totals.rows_examined;
        self.rows_sent = totals.rows_sent;
        self.no_index_used = totals.no_index_used;
        self.tmp_disk_tables = totals.tmp_disk_tables;
        self.sort_merge_passes = totals.sort_merge_passes;
        self.shared_blks_hit = totals.shared_blks_hit;
        self.shared_blks_read = totals.shared_blks_read;
        self.temp_blks_written = totals.temp_blks_written;
    }

    fn active_totals(&self) -> Option<CounterTotals> {
        (!self.is_reset).then(|| self.totals())
    }

    /// Fold another similar interval into this segment losslessly.
    pub fn merge_delta(&mut self, delta: &CounterDelta, ended_at: i64) {
        debug_assert!(!self.is_reset, "cannot merge a delta into a reset marker");
        if self.is_reset {
            return;
        }
        self.ended_at = self.ended_at.max(ended_at);
        self.sample_count = self.sample_count.saturating_add(1);
        self.elapsed_secs += delta.elapsed_secs;
        let mut totals = self.totals();
        totals.add_assign(&delta.totals());
        self.apply_totals(totals);
    }

    pub fn mean_latency_ms(&self) -> Option<f64> {
        self.active_totals()?.mean_latency_ms()
    }

    pub fn calls_per_sec(&self) -> Option<f64> {
        (!self.is_reset && self.elapsed_secs >= MIN_ELAPSED_SECS)
            .then_some(self.calls as f64 / self.elapsed_secs)
    }

    pub fn rows_examined_per_call(&self) -> Option<f64> {
        self.active_totals()?.rows_examined_per_call()
    }

    pub fn rows_examined_per_sent(&self) -> Option<f64> {
        self.active_totals()?.rows_examined_per_sent()
    }

    pub fn no_index_pct(&self) -> Option<f64> {
        self.active_totals()?.no_index_pct()
    }

    pub fn tmp_disk_per_call(&self) -> Option<f64> {
        self.active_totals()?.tmp_disk_per_call()
    }

    pub fn sort_merges_per_call(&self) -> Option<f64> {
        self.active_totals()?.sort_merges_per_call()
    }

    pub fn blocks_per_call(&self) -> Option<f64> {
        self.active_totals()?.blocks_per_call()
    }

    pub fn cache_hit_pct(&self) -> Option<f64> {
        self.active_totals()?.cache_hit_pct()
    }

    pub fn temp_blks_per_call(&self) -> Option<f64> {
        self.active_totals()?.temp_blks_per_call()
    }

    pub fn primary_work_per_call(&self) -> Option<f64> {
        self.active_totals()?.primary_work_per_call()
    }

    pub fn metric_value(&self, metric: HistoryMetric) -> Option<f64> {
        match metric {
            HistoryMetric::MeanLatency => self.mean_latency_ms(),
            HistoryMetric::RowsExaminedPerSent => self.rows_examined_per_sent(),
            HistoryMetric::RowsExaminedPerCall => self.rows_examined_per_call(),
            HistoryMetric::NoIndexPct => self.no_index_pct(),
            HistoryMetric::TmpDiskPerCall => self.tmp_disk_per_call(),
            HistoryMetric::SortMergesPerCall => self.sort_merges_per_call(),
            HistoryMetric::BlocksPerCall => self.blocks_per_call(),
            HistoryMetric::CacheHitPct => self.cache_hit_pct(),
            HistoryMetric::TempBlksPerCall => self.temp_blks_per_call(),
            HistoryMetric::CallsPerSec => self.calls_per_sec(),
        }
    }
}

fn approx_equal(a: f64, b: f64, rel_tol: f64, abs_floor: f64) -> bool {
    let scale = a.abs().max(b.abs());
    (a - b).abs() <= abs_floor.max(scale * rel_tol)
}

fn rate_changed_meaningfully(prev: Option<f64>, curr: Option<f64>, abs_floor: f64) -> bool {
    match (prev, curr) {
        (Some(a), Some(b)) => {
            // Crossing between zero and non-zero (above floor) is always notable
            // (e.g. disk temp tables or sort merges starting or disappearing).
            let a_on = a >= abs_floor;
            let b_on = b >= abs_floor;
            if a_on != b_on {
                return true;
            }
            !approx_equal(a, b, 0.25, abs_floor)
        }
        _ => false,
    }
}

/// Decide whether a new active `delta` represents the same performance regime
/// as the currently open `segment` (so it can be safely merged into the
/// segment's exact weighted mean) or whether a meaningful change occurred and a
/// new segment should be started.
pub fn should_merge_segment(
    open: &MetricSegment,
    delta: &CounterDelta,
    now_ts: i64,
    plan_changed_since_segment: bool,
) -> bool {
    if open.is_reset
        || open.calls == 0
        || plan_changed_since_segment
        || !counter_presence_matches(open, delta)
    {
        return false;
    }
    if now_ts - open.ended_at > MAX_COALESCE_GAP_SECS {
        return false;
    }

    let new_mean = delta.mean_latency_ms();
    let Some(open_mean) = open.mean_latency_ms() else {
        return false;
    };
    if !approx_equal(open_mean, new_mean, 0.20, 0.5)
        || !approx_equal(open.anchor_mean_ms, new_mean, 0.20, 0.5)
    {
        return false;
    }

    if let (Some(a), Some(b)) = (open.rows_examined_per_call(), delta.rows_examined_per_call())
        && !approx_equal(a, b, 0.20, 5.0)
    {
        return false;
    }
    if let (Some(anchor), Some(b)) = (open.anchor_work_per_call, delta.primary_work_per_call())
        && !approx_equal(anchor, b, 0.20, 5.0)
    {
        return false;
    }
    if let (Some(a), Some(b)) = (open.rows_examined_per_sent(), delta.rows_examined_per_sent())
        && !approx_equal(a, b, 0.25, 2.0)
    {
        return false;
    }
    if let (Some(a), Some(b)) = (open.no_index_pct(), delta.no_index_pct())
        && ((a >= 1.0) != (b >= 1.0) || (a - b).abs() > 5.0)
    {
        return false;
    }
    if rate_changed_meaningfully(open.tmp_disk_per_call(), delta.tmp_disk_per_call(), 0.05) {
        return false;
    }
    if rate_changed_meaningfully(
        open.sort_merges_per_call(),
        delta.sort_merges_per_call(),
        0.05,
    ) {
        return false;
    }
    if let (Some(a), Some(b)) = (open.blocks_per_call(), delta.blocks_per_call())
        && !approx_equal(a, b, 0.20, 5.0)
    {
        return false;
    }
    if let (Some(a), Some(b)) = (open.cache_hit_pct(), delta.cache_hit_pct())
        && (a - b).abs() > 3.0
    {
        return false;
    }
    !rate_changed_meaningfully(open.temp_blks_per_call(), delta.temp_blks_per_call(), 1.0)
}

/// Metrics selectable in the Query History chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryMetric {
    MeanLatency,
    RowsExaminedPerCall,
    RowsExaminedPerSent,
    NoIndexPct,
    TmpDiskPerCall,
    SortMergesPerCall,
    BlocksPerCall,
    CacheHitPct,
    TempBlksPerCall,
    CallsPerSec,
}

impl HistoryMetric {
    pub const ALL: &'static [HistoryMetric] = &[
        HistoryMetric::MeanLatency,
        HistoryMetric::RowsExaminedPerCall,
        HistoryMetric::RowsExaminedPerSent,
        HistoryMetric::NoIndexPct,
        HistoryMetric::TmpDiskPerCall,
        HistoryMetric::SortMergesPerCall,
        HistoryMetric::BlocksPerCall,
        HistoryMetric::CacheHitPct,
        HistoryMetric::TempBlksPerCall,
        HistoryMetric::CallsPerSec,
    ];

    pub fn available_for(metrics: Metrics) -> Vec<HistoryMetric> {
        Self::ALL
            .iter()
            .copied()
            .filter(|m| m.is_available_for(metrics))
            .collect()
    }

    pub fn is_available_for(self, metrics: Metrics) -> bool {
        match self {
            HistoryMetric::MeanLatency | HistoryMetric::CallsPerSec => true,
            HistoryMetric::RowsExaminedPerCall | HistoryMetric::RowsExaminedPerSent => {
                metrics.rows_examined()
            }
            HistoryMetric::NoIndexPct => metrics.no_index_used(),
            HistoryMetric::TmpDiskPerCall => metrics.tmp_disk_tables(),
            HistoryMetric::SortMergesPerCall => metrics.sort_merge_passes(),
            HistoryMetric::BlocksPerCall | HistoryMetric::CacheHitPct => metrics.shared_blocks(),
            HistoryMetric::TempBlksPerCall => metrics.temp_blocks(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HistoryMetric::MeanLatency => "Mean latency",
            HistoryMetric::RowsExaminedPerCall => "Rows exam / call",
            HistoryMetric::RowsExaminedPerSent => "Rows exam / sent",
            HistoryMetric::NoIndexPct => "No-index %",
            HistoryMetric::TmpDiskPerCall => "Tmp disk / call",
            HistoryMetric::SortMergesPerCall => "Sort merges / call",
            HistoryMetric::BlocksPerCall => "Blocks / call",
            HistoryMetric::CacheHitPct => "Cache hit %",
            HistoryMetric::TempBlksPerCall => "Temp blks / call",
            HistoryMetric::CallsPerSec => "Calls / s",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            HistoryMetric::MeanLatency => "Latency",
            HistoryMetric::RowsExaminedPerCall => "Exam/call",
            HistoryMetric::RowsExaminedPerSent => "Exam/sent",
            HistoryMetric::NoIndexPct => "No-idx %",
            HistoryMetric::TmpDiskPerCall => "Tmp disk",
            HistoryMetric::SortMergesPerCall => "Sort mrg",
            HistoryMetric::BlocksPerCall => "Blks/call",
            HistoryMetric::CacheHitPct => "Cache %",
            HistoryMetric::TempBlksPerCall => "Tmp blks",
            HistoryMetric::CallsPerSec => "Calls/s",
        }
    }

    pub fn format_value(self, value: f64) -> String {
        match self {
            HistoryMetric::MeanLatency => fmt_ms(value),
            HistoryMetric::RowsExaminedPerCall | HistoryMetric::BlocksPerCall => {
                if value < 10.0 {
                    format!("{value:.1}")
                } else {
                    fmt_compact(value.round() as u64)
                }
            }
            HistoryMetric::RowsExaminedPerSent => {
                if value >= 100.0 {
                    format!("{}:1", fmt_compact(value.round() as u64))
                } else {
                    format!("{value:.1}:1")
                }
            }
            HistoryMetric::NoIndexPct | HistoryMetric::CacheHitPct => format!("{value:.1}%"),
            HistoryMetric::TmpDiskPerCall
            | HistoryMetric::SortMergesPerCall
            | HistoryMetric::TempBlksPerCall => {
                if value == 0.0 {
                    "0".to_string()
                } else if value < 10.0 {
                    format!("{value:.2}")
                } else {
                    fmt_compact(value.round() as u64)
                }
            }
            HistoryMetric::CallsPerSec => fmt_rate(value),
        }
    }
}

/// Selectable time windows in the Query History chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeRange {
    Hour1,
    Hour6,
    Hour24,
    Days7,
    Days30,
    #[default]
    All,
}

impl TimeRange {
    pub const ALL: &'static [TimeRange] = &[
        TimeRange::Hour1,
        TimeRange::Hour6,
        TimeRange::Hour24,
        TimeRange::Days7,
        TimeRange::Days30,
        TimeRange::All,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TimeRange::Hour1 => "1h",
            TimeRange::Hour6 => "6h",
            TimeRange::Hour24 => "24h",
            TimeRange::Days7 => "7d",
            TimeRange::Days30 => "30d",
            TimeRange::All => "All",
        }
    }

    pub fn since_ts(self, now_ts: i64) -> Option<i64> {
        let secs = match self {
            TimeRange::Hour1 => 3_600,
            TimeRange::Hour6 => 6 * 3_600,
            TimeRange::Hour24 => 24 * 3_600,
            TimeRange::Days7 => 7 * 86_400,
            TimeRange::Days30 => 30 * 86_400,
            TimeRange::All => return None,
        };
        Some(now_ts - secs)
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&r| r == self).unwrap_or(0);
        Self::ALL[idx.saturating_sub(1)]
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&r| r == self).unwrap_or(0);
        Self::ALL[(idx + 1).min(Self::ALL.len() - 1)]
    }
}

// ------------------------------------------------------------------ Plan hash

/// How the statement was supplied to EXPLAIN when capturing a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// MySQL 8.0+ `QUERY_SAMPLE_TEXT` (in-memory only; literals are not saved).
    SampleText,
    /// Normalized digest text with `?` / `$n` placeholders replaced.
    #[default]
    DigestApprox,
    /// Synthetic demo plan.
    Demo,
}

impl PlanSource {
    pub fn id(self) -> &'static str {
        match self {
            PlanSource::SampleText => "sample_text",
            PlanSource::DigestApprox => "digest_approx",
            PlanSource::Demo => "demo",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s {
            "sample_text" => PlanSource::SampleText,
            "demo" => PlanSource::Demo,
            _ => PlanSource::DigestApprox,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            PlanSource::SampleText => "sample",
            PlanSource::DigestApprox => "digest",
            PlanSource::Demo => "demo",
        }
    }
}

/// One structural node in a canonicalized execution plan. Volatile planner
/// estimates (cost, row counts, widths, filtered %) and query literals are
/// intentionally excluded so the hash changes only when plan structure changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub depth: usize,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_parts: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub flags: BTreeSet<String>,
}

/// Cost-free, literal-free structural signature of an execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanSignature {
    pub steps: Vec<PlanStep>,
}

impl PlanSignature {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Canonical textual representation fed into the structural hash.
    /// Each string field is length-prefixed (`len:val`) so quoted SQL
    /// identifiers containing delimiters (`|`, `,`, `\n`) cannot collide.
    pub(crate) fn canonical_text(&self) -> String {
        fn push_tagged(out: &mut String, tag: &str, val: &str) {
            out.push_str(&format!("|{tag}={}:{val}", val.len()));
        }
        let mut out = String::new();
        for step in &self.steps {
            out.push_str(&format!("d={}", step.depth));
            push_tagged(&mut out, "op", &step.op);
            if let Some(table) = &step.table {
                push_tagged(&mut out, "t", table);
            }
            if let Some(access) = &step.access {
                push_tagged(&mut out, "a", access);
            }
            if let Some(index) = &step.index {
                push_tagged(&mut out, "k", index);
            }
            if !step.key_parts.is_empty() {
                out.push_str(&format!("|kp={}", step.key_parts.len()));
                for kp in &step.key_parts {
                    out.push_str(&format!(",{}:{kp}", kp.len()));
                }
            }
            if !step.flags.is_empty() {
                out.push_str(&format!("|f={}", step.flags.len()));
                for f in &step.flags {
                    out.push_str(&format!(",{}:{f}", f.len()));
                }
            }
            out.push('\n');
        }
        out
    }

    /// Deterministic SHA-256 hex digest of the canonical plan structure.
    pub fn hash(&self) -> String {
        sha256_hex(self.canonical_text().as_bytes())
    }

    /// One-line human summary of the plan's table accesses and major flags.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let mut extra_flags: BTreeSet<&str> = BTreeSet::new();

        for step in &self.steps {
            if let Some(table) = &step.table {
                let mut desc = match (&step.access, &step.index) {
                    (Some(access), Some(index)) => format!("{table}: {access} ({index})"),
                    (Some(access), None) => format!("{table}: {access}"),
                    (None, Some(index)) => format!("{table}: {} ({index})", step.op),
                    (None, None) => format!("{table}: {}", step.op),
                };
                if !step.flags.is_empty() {
                    let flags: Vec<&str> = step.flags.iter().map(String::as_str).collect();
                    desc.push_str(&format!(" [{}]", flags.join(", ")));
                }
                parts.push(desc);
            } else {
                for flag in &step.flags {
                    extra_flags.insert(flag.as_str());
                }
            }
        }

        if parts.is_empty() {
            parts = self
                .steps
                .iter()
                .take(4)
                .map(|s| s.op.clone())
                .collect();
        }
        let mut line = parts.join(" → ");
        if !extra_flags.is_empty() {
            let flags: Vec<&str> = extra_flags.into_iter().collect();
            if !line.is_empty() {
                line.push_str(" · ");
            }
            line.push_str(&flags.join(", "));
        }
        line
    }
}

/// One stored plan version recorded when the structural hash changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanVersion {
    pub id: i64,
    pub plan_hash: String,
    pub captured_at: i64,
    pub plan_source: PlanSource,
    pub summary: String,
    pub canonical_json: String,
    pub rendered_plan: String,
    pub diff_summary: String,
}

/// Produce concise, human-readable differences between two structural plans.
pub fn diff_signatures(old: &PlanSignature, new: &PlanSignature) -> Vec<String> {
    let mut changes = Vec::new();

    fn table_steps(sig: &PlanSignature) -> Vec<&PlanStep> {
        sig.steps.iter().filter(|s| s.table.is_some()).collect()
    }
    let old_tables = table_steps(old);
    let new_tables = table_steps(new);

    let old_order: Vec<&str> = old_tables
        .iter()
        .filter_map(|s| s.table.as_deref())
        .collect();
    let new_order: Vec<&str> = new_tables
        .iter()
        .filter_map(|s| s.table.as_deref())
        .collect();
    if old_order.len() > 1 && old_order != new_order {
        let mut old_sorted = old_order.clone();
        let mut new_sorted = new_order.clone();
        old_sorted.sort_unstable();
        new_sorted.sort_unstable();
        if old_sorted == new_sorted {
            changes.push(format!(
                "join order: [{}] → [{}]",
                old_order.join(", "),
                new_order.join(", ")
            ));
        }
    }

    let format_access = |step: &PlanStep| -> String {
        let base = step.access.as_deref().unwrap_or(step.op.as_str());
        match (&step.index, step.key_parts.is_empty()) {
            (Some(idx), false) => format!("{base} ({idx} [{}])", step.key_parts.join(",")),
            (Some(idx), true) => format!("{base} ({idx})"),
            (None, _) => base.to_string(),
        }
    };

    // Match table steps by table name (in order for repeated self-joins).
    let mut used_old = vec![false; old_tables.len()];
    for new_step in &new_tables {
        let Some(table) = new_step.table.as_deref() else {
            continue;
        };
        if let Some((idx, old_step)) = old_tables
            .iter()
            .enumerate()
            .find(|(i, s)| !used_old[*i] && s.table.as_deref() == Some(table))
        {
            used_old[idx] = true;
            let a = format_access(old_step);
            let b = format_access(new_step);
            if a != b {
                changes.push(format!("{table}: {a} → {b}"));
            }
        } else {
            changes.push(format!("+ {table}: {}", format_access(new_step)));
        }
    }
    for (idx, old_step) in old_tables.iter().enumerate() {
        if !used_old[idx]
            && let Some(table) = old_step.table.as_deref()
        {
            changes.push(format!("- {table}: {}", format_access(old_step)));
        }
    }

    // Compare aggregate structural flags (filesort, temporary_table, join_buffer, …).
    let collect_flags = |sig: &PlanSignature| -> BTreeSet<String> {
        sig.steps
            .iter()
            .flat_map(|s| s.flags.iter().cloned())
            .collect()
    };
    let old_flags = collect_flags(old);
    let new_flags = collect_flags(new);
    for flag in new_flags.difference(&old_flags) {
        changes.push(format!("+ {flag}"));
    }
    for flag in old_flags.difference(&new_flags) {
        changes.push(format!("- {flag}"));
    }

    // Compare join / high-level operator types when table accesses look unchanged
    // (e.g. PostgreSQL Nested Loop → Hash Join).
    if changes.is_empty() {
        fn ops(sig: &PlanSignature) -> Vec<&str> {
            sig.steps
                .iter()
                .filter(|s| s.table.is_none())
                .map(|s| s.op.as_str())
                .collect()
        }
        let old_ops = ops(old);
        let new_ops = ops(new);
        if old_ops != new_ops {
            changes.push(format!(
                "plan ops: [{}] → [{}]",
                old_ops.join(" → "),
                new_ops.join(" → ")
            ));
        }
    }

    if changes.is_empty() && old.hash() != new.hash() {
        changes.push("plan structure changed".to_string());
    }
    changes
}

fn aggregate_segments<'a>(
    iter: impl Iterator<Item = &'a MetricSegment>,
) -> Option<MetricSegment> {
    let mut acc: Option<MetricSegment> = None;
    for seg in iter {
        if seg.is_reset || seg.calls == 0 {
            continue;
        }
        match &mut acc {
            None => acc = Some(seg.clone()),
            Some(total) => {
                total.ended_at = total.ended_at.max(seg.ended_at);
                total.sample_count = total.sample_count.saturating_add(seg.sample_count);
                total.elapsed_secs += seg.elapsed_secs;
                let mut totals = total.totals();
                totals.add_assign(&seg.totals());
                total.apply_totals(totals);
            }
        }
    }
    acc
}

/// Summarize before-vs-after weighted averages across a plan-change timestamp.
pub fn before_after_summary(
    segments: &[MetricSegment],
    at_ts: i64,
    metrics: Metrics,
) -> Option<String> {
    let before = aggregate_segments(segments.iter().filter(|s| s.ended_at <= at_ts))?;
    let after = aggregate_segments(segments.iter().filter(|s| s.started_at >= at_ts))?;

    let mut parts = Vec::new();
    if let (Some(a), Some(b)) = (before.mean_latency_ms(), after.mean_latency_ms()) {
        parts.push(format!("mean {} → {}", fmt_ms(a), fmt_ms(b)));
    }
    if metrics.rows_examined()
        && let (Some(a), Some(b)) = (
            before.rows_examined_per_call(),
            after.rows_examined_per_call(),
        )
    {
        parts.push(format!(
            "rows/call {} → {}",
            HistoryMetric::RowsExaminedPerCall.format_value(a),
            HistoryMetric::RowsExaminedPerCall.format_value(b)
        ));
    }
    if metrics.shared_blocks()
        && let (Some(a), Some(b)) = (before.blocks_per_call(), after.blocks_per_call())
    {
        parts.push(format!(
            "blks/call {} → {}",
            HistoryMetric::BlocksPerCall.format_value(a),
            HistoryMetric::BlocksPerCall.format_value(b)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Render a compact Unicode sparkline (e.g. `▇▇▆▂▁▁`) for a sequence of values.
pub fn sparkline_string(values: &[f64], max_chars: usize) -> String {
    const BARS: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.is_empty() || max_chars == 0 {
        return "—".to_string();
    }
    let slice = if values.len() > max_chars {
        &values[values.len() - max_chars..]
    } else {
        values
    };
    let min = slice.iter().copied().fold(f64::INFINITY, f64::min);
    let max = slice.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !min.is_finite() || !max.is_finite() {
        return "—".to_string();
    }
    let span = max - min;
    slice
        .iter()
        .map(|&v| {
            if span <= 1e-12 {
                BARS[3]
            } else {
                let idx = (((v - min) / span) * (BARS.len() - 1) as f64).round() as usize;
                BARS[idx.min(BARS.len() - 1)]
            }
        })
        .collect()
}

// -------------------------------------------------------------------- SHA-256

/// Standard FIPS 180-4 SHA-256 returning lowercase hex, with zero external deps.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, &word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mysql_raw(at: i64, calls: u64, time_ms: f64, exam: u64, sent: u64, no_idx: u64) -> RawCounters {
        RawCounters {
            captured_at: at,
            calls,
            total_time_ms: time_ms,
            rows_examined: Some(exam),
            rows_sent: Some(sent),
            no_index_used: Some(no_idx),
            tmp_disk_tables: Some(0),
            sort_merge_passes: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn diff_counters_distinguishes_active_idle_and_reset() {
        let a = mysql_raw(100, 10, 100.0, 50_000, 500, 10);
        let b = mysql_raw(130, 20, 220.0, 100_000, 1_000, 20);
        let DeltaOutcome::Active(delta) = diff_counters(&a, &b) else {
            panic!("expected active delta");
        };
        assert_eq!(delta.calls, 10);
        assert!((delta.mean_latency_ms() - 12.0).abs() < 1e-6);
        assert_eq!(delta.rows_examined, Some(50_000));
        assert_eq!(delta.elapsed_secs, 30.0);

        assert_eq!(diff_counters(&b, &b), DeltaOutcome::Idle);

        let restarted = mysql_raw(160, 2, 10.0, 24, 2, 0);
        assert_eq!(diff_counters(&b, &restarted), DeltaOutcome::Reset);
    }

    #[test]
    fn steady_state_deltas_coalesce_and_real_changes_split() {
        let d1 = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 12_000.0, // 120 ms/call
            rows_examined: Some(5_000_000), // 50k/call
            rows_sent: Some(1_000),
            no_index_used: Some(100),
            tmp_disk_tables: Some(0),
            sort_merge_passes: Some(0),
            ..Default::default()
        };
        let mut seg = MetricSegment::from_delta(1_000, 1_030, &d1);

        // Similar interval (+5% latency, +4% rows): should merge into exact weighted mean.
        let d2 = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 12_600.0, // 126 ms/call
            rows_examined: Some(5_200_000), // 52k/call
            rows_sent: Some(1_000),
            no_index_used: Some(100),
            tmp_disk_tables: Some(0),
            sort_merge_passes: Some(0),
            ..Default::default()
        };
        assert!(should_merge_segment(&seg, &d2, 1_060, false));
        seg.merge_delta(&d2, 1_060);
        assert_eq!(seg.sample_count, 2);
        assert_eq!(seg.calls, 200);
        assert!((seg.mean_latency_ms().unwrap() - 123.0).abs() < 1e-6);
        assert!((seg.rows_examined_per_call().unwrap() - 51_000.0).abs() < 1e-6);

        // After adding an index: latency drops to 2 ms, rows/call drops to 12.
        let improved = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 200.0,
            rows_examined: Some(1_200),
            rows_sent: Some(1_000),
            no_index_used: Some(0),
            tmp_disk_tables: Some(0),
            sort_merge_passes: Some(0),
            ..Default::default()
        };
        assert!(!should_merge_segment(&seg, &improved, 1_090, false));

        // Plan change forces a split even if metrics haven't shifted yet.
        assert!(!should_merge_segment(&seg, &d2, 1_090, true));

        // Long gap (> 30 min) also forces a split.
        assert!(!should_merge_segment(
            &seg,
            &d2,
            1_060 + MAX_COALESCE_GAP_SECS + 1,
            false
        ));
    }

    #[test]
    fn anchor_prevents_gradual_drift_from_merging_forever() {
        let base = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 10_000.0, // 100 ms
            ..Default::default()
        };
        let mut seg = MetricSegment::from_delta(1_000, 1_030, &base);
        // Step up +15% (115 ms): still within 20% of running mean and 25% of anchor (100 ms).
        let step1 = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 11_500.0,
            ..Default::default()
        };
        assert!(should_merge_segment(&seg, &step1, 1_060, false));
        seg.merge_delta(&step1, 1_060);

        // Step up again to 132 ms: within ~23% of running mean 107.5, >25% of anchor 100 -> splits!
        let step2 = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 13_200.0,
            ..Default::default()
        };
        assert!(!should_merge_segment(&seg, &step2, 1_090, false));
    }

    #[test]
    fn plan_signature_hashes_structure_and_diffs_meaningfully() {
        let old = PlanSignature {
            steps: vec![
                PlanStep {
                    depth: 0,
                    op: "nested_loop".into(),
                    table: None,
                    access: None,
                    index: None,
                    key_parts: vec![],
                    flags: BTreeSet::from(["filesort".into()]),
                },
                PlanStep {
                    depth: 1,
                    op: "table".into(),
                    table: Some("orders".into()),
                    access: Some("ALL".into()),
                    index: None,
                    key_parts: vec![],
                    flags: BTreeSet::new(),
                },
                PlanStep {
                    depth: 1,
                    op: "table".into(),
                    table: Some("customers".into()),
                    access: Some("eq_ref".into()),
                    index: Some("PRIMARY".into()),
                    key_parts: vec!["id".into()],
                    flags: BTreeSet::new(),
                },
            ],
        };
        let new = PlanSignature {
            steps: vec![
                PlanStep {
                    depth: 0,
                    op: "nested_loop".into(),
                    table: None,
                    access: None,
                    index: None,
                    key_parts: vec![],
                    flags: BTreeSet::new(),
                },
                PlanStep {
                    depth: 1,
                    op: "table".into(),
                    table: Some("orders".into()),
                    access: Some("range".into()),
                    index: Some("idx_orders_created".into()),
                    key_parts: vec!["created_at".into()],
                    flags: BTreeSet::new(),
                },
                PlanStep {
                    depth: 1,
                    op: "table".into(),
                    table: Some("customers".into()),
                    access: Some("eq_ref".into()),
                    index: Some("PRIMARY".into()),
                    key_parts: vec!["id".into()],
                    flags: BTreeSet::new(),
                },
            ],
        };

        assert_ne!(old.hash(), new.hash());
        let diffs = diff_signatures(&old, &new);
        assert!(diffs.iter().any(|d| d.contains("orders: ALL → range (idx_orders_created")));
        assert!(diffs.iter().any(|d| d == "- filesort"));
    }

    #[test]
    fn before_after_summary_highlights_improvement() {
        let before = MetricSegment::from_delta(
            1_000,
            2_000,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 14_500.0,
                rows_examined: Some(5_000_000),
                rows_sent: Some(1_000),
                ..Default::default()
            },
        );
        let after = MetricSegment::from_delta(
            2_100,
            3_100,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 180.0,
                rows_examined: Some(1_200),
                rows_sent: Some(1_000),
                ..Default::default()
            },
        );
        let summary = before_after_summary(&[before, after], 2_050, Metrics::MYSQL).unwrap();
        assert!(summary.contains("145.0 ms → 1.80 ms"), "{summary}");
        assert!(summary.contains("50.0K → 12"), "{summary}");
    }

    #[test]
    fn segment_does_not_merge_when_optional_counter_presence_differs() {
        let open = MetricSegment::from_delta(
            1_000,
            1_030,
            &CounterDelta {
                elapsed_secs: 30.0,
                calls: 10,
                time_ms: 100.0,
                rows_examined: Some(1_000),
                ..Default::default()
            },
        );
        let missing_counter = CounterDelta {
            elapsed_secs: 30.0,
            calls: 100,
            time_ms: 1_000.0,
            rows_examined: None,
            ..Default::default()
        };
        assert!(!should_merge_segment(&open, &missing_counter, 1_060, false));
    }

    #[test]
    fn plan_signature_avoids_delimiter_collisions() {
        let sig_a = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "Seq Scan".into(),
                table: Some("a|b".into()),
                access: Some("c".into()),
                index: None,
                key_parts: Vec::new(),
                flags: BTreeSet::new(),
            }],
        };
        let sig_b = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "Seq Scan".into(),
                table: Some("a".into()),
                access: Some("b|c".into()),
                index: None,
                key_parts: Vec::new(),
                flags: BTreeSet::new(),
            }],
        };
        assert_ne!(sig_a.canonical_text(), sig_b.canonical_text());
        assert_ne!(sig_a.hash(), sig_b.hash());

        // Reordered flags produce equal PlanSignatures and identical hashes.
        let flags_a: PlanStep = serde_json::from_str(
            r#"{"depth":0,"op":"table","flags":["temporary_table","filesort","filesort"]}"#,
        )
        .unwrap();
        let flags_b: PlanStep = serde_json::from_str(
            r#"{"depth":0,"op":"table","flags":["filesort","temporary_table"]}"#,
        )
        .unwrap();
        assert_eq!(flags_a, flags_b);
        assert_eq!(
            PlanSignature {
                steps: vec![flags_a]
            }
            .hash(),
            PlanSignature {
                steps: vec![flags_b]
            }
            .hash()
        );
    }

    #[test]
    fn diff_counters_treats_non_finite_time_as_reset() {
        let prev = RawCounters {
            captured_at: 100,
            calls: 10,
            total_time_ms: 50.0,
            ..Default::default()
        };
        let curr = RawCounters {
            captured_at: 110,
            calls: 15,
            total_time_ms: f64::NAN,
            ..Default::default()
        };
        assert!(matches!(diff_counters(&prev, &curr), DeltaOutcome::Reset));
    }

    #[test]
    fn before_after_summary_shows_pg_blocks_under_metrics_all() {
        let before = MetricSegment::from_delta(
            1_000,
            2_000,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 5_000.0,
                shared_blks_hit: Some(9_000),
                shared_blks_read: Some(1_000),
                ..Default::default()
            },
        );
        let after = MetricSegment::from_delta(
            2_100,
            3_100,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 500.0,
                shared_blks_hit: Some(900),
                shared_blks_read: Some(100),
                ..Default::default()
            },
        );
        let summary = before_after_summary(&[before, after], 2_050, Metrics::ALL).unwrap();
        assert!(summary.contains("blks/call"), "{summary}");
    }
}
