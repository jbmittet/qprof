//! Query performance history over time: counter diffing, steady-state segment
//! coalescing, structural EXPLAIN plan signatures/diffs, and timeline metrics.
//!
//! Pure domain logic with no SQLite, database driver, or terminal dependencies.

mod plan_sig;
mod segments;
mod sha256;
#[cfg(test)]
mod tests;

pub use plan_sig::{PlanSignature, PlanSource, PlanStep, PlanVersion, diff_signatures};
pub use segments::{
    ActiveSegment, HistoryMetric, MetricSegment, SegmentKind, TimeRange, before_after_summary,
    should_merge_segment, sparkline_string,
};
pub use sha256::sha256_hex;

use crate::model::QueryRow;
use serde::{Deserialize, Serialize};

fn add_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        _ => None,
    }
}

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
    pub(super) fn presence_matches(&self, other: &Self) -> bool {
        self.rows_examined.is_some() == other.rows_examined.is_some()
            && self.rows_sent.is_some() == other.rows_sent.is_some()
            && self.no_index_used.is_some() == other.no_index_used.is_some()
            && self.tmp_disk_tables.is_some() == other.tmp_disk_tables.is_some()
            && self.sort_merge_passes.is_some() == other.sort_merge_passes.is_some()
            && self.shared_blks_hit.is_some() == other.shared_blks_hit.is_some()
            && self.shared_blks_read.is_some() == other.shared_blks_read.is_some()
            && self.temp_blks_written.is_some() == other.temp_blks_written.is_some()
    }

    pub(super) fn add_assign(&mut self, other: &Self) {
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

    pub(super) fn mean_latency_ms(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.time_ms / self.calls as f64)
    }

    pub(super) fn rows_examined_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.rows_examined? as f64 / self.calls as f64)
    }

    pub(super) fn rows_examined_per_sent(&self) -> Option<f64> {
        let examined = self.rows_examined?;
        let sent = self.rows_sent?;
        (sent > 0).then_some(examined as f64 / sent as f64)
    }

    pub(super) fn no_index_pct(&self) -> Option<f64> {
        (self.calls > 0)
            .then_some((self.no_index_used? as f64 / self.calls as f64 * 100.0).min(100.0))
    }

    pub(super) fn tmp_disk_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.tmp_disk_tables? as f64 / self.calls as f64)
    }

    pub(super) fn sort_merges_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.sort_merge_passes? as f64 / self.calls as f64)
    }

    pub(super) fn blocks_per_call(&self) -> Option<f64> {
        if self.calls == 0 {
            return None;
        }
        match (self.shared_blks_hit, self.shared_blks_read) {
            (Some(h), Some(r)) => Some(h.saturating_add(r) as f64 / self.calls as f64),
            _ => None,
        }
    }

    pub(super) fn cache_hit_pct(&self) -> Option<f64> {
        let hit = self.shared_blks_hit?;
        let read = self.shared_blks_read?;
        let total = hit.saturating_add(read);
        (total > 0).then_some(hit as f64 * 100.0 / total as f64)
    }

    pub(super) fn temp_blks_per_call(&self) -> Option<f64> {
        (self.calls > 0).then_some(self.temp_blks_written? as f64 / self.calls as f64)
    }

    pub(super) fn primary_work_per_call(&self) -> Option<f64> {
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
    pub(super) fn totals(&self) -> CounterTotals {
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

