use super::{CounterDelta, CounterTotals, MAX_COALESCE_GAP_SECS, MIN_ELAPSED_SECS};
use crate::fmt::{fmt_compact, fmt_ms, fmt_rate};
use crate::model::Metrics;

/// Coalesced counter totals and baseline anchors for an active metric segment.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveSegment {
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

impl ActiveSegment {
    pub fn from_delta(delta: &CounterDelta) -> Self {
        Self {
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

    pub(crate) fn totals(&self) -> CounterTotals {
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

    fn merge_delta(&mut self, delta: &CounterDelta) {
        self.sample_count = self.sample_count.saturating_add(1);
        self.elapsed_secs += delta.elapsed_secs;
        let mut totals = self.totals();
        totals.add_assign(&delta.totals());
        self.apply_totals(totals);
    }

    fn merge_active(&mut self, other: &ActiveSegment) {
        self.sample_count = self.sample_count.saturating_add(other.sample_count);
        self.elapsed_secs += other.elapsed_secs;
        let mut totals = self.totals();
        totals.add_assign(&other.totals());
        self.apply_totals(totals);
    }
}

/// Discriminated payload of a [`MetricSegment`]: either coalesced counter
/// deltas (`Active`) or an explicit server counter-reset marker (`Reset`).
#[derive(Debug, Clone, PartialEq)]
pub enum SegmentKind {
    Active(ActiveSegment),
    Reset,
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
    pub kind: SegmentKind,
}

impl MetricSegment {
    /// Start a new active metric segment from one interval delta.
    pub fn from_delta(started_at: i64, ended_at: i64, delta: &CounterDelta) -> Self {
        Self {
            id: 0,
            started_at,
            ended_at,
            kind: SegmentKind::Active(ActiveSegment::from_delta(delta)),
        }
    }

    /// Create an explicit counter-reset marker at `at_ts`.
    pub fn reset_marker(at_ts: i64) -> Self {
        Self {
            id: 0,
            started_at: at_ts,
            ended_at: at_ts,
            kind: SegmentKind::Reset,
        }
    }

    pub fn is_reset(&self) -> bool {
        matches!(self.kind, SegmentKind::Reset)
    }

    pub fn active(&self) -> Option<&ActiveSegment> {
        match &self.kind {
            SegmentKind::Active(active) => Some(active),
            SegmentKind::Reset => None,
        }
    }

    pub fn active_mut(&mut self) -> Option<&mut ActiveSegment> {
        match &mut self.kind {
            SegmentKind::Active(active) => Some(active),
            SegmentKind::Reset => None,
        }
    }

    fn active_totals(&self) -> Option<CounterTotals> {
        self.active().map(ActiveSegment::totals)
    }

    /// Fold another similar interval into this segment losslessly.
    pub fn merge_delta(&mut self, delta: &CounterDelta, ended_at: i64) {
        let SegmentKind::Active(active) = &mut self.kind else {
            debug_assert!(false, "cannot merge a delta into a reset marker");
            return;
        };
        self.ended_at = self.ended_at.max(ended_at);
        active.merge_delta(delta);
    }

    pub fn mean_latency_ms(&self) -> Option<f64> {
        self.active_totals()?.mean_latency_ms()
    }

    pub fn calls_per_sec(&self) -> Option<f64> {
        let active = self.active()?;
        (active.elapsed_secs >= MIN_ELAPSED_SECS)
            .then_some(active.calls as f64 / active.elapsed_secs)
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
    let Some(active) = open.active() else {
        return false;
    };
    if active.calls == 0
        || plan_changed_since_segment
        || !active.totals().presence_matches(&delta.totals())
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
        || !approx_equal(active.anchor_mean_ms, new_mean, 0.20, 0.5)
    {
        return false;
    }

    if let (Some(a), Some(b)) = (open.rows_examined_per_call(), delta.rows_examined_per_call())
        && !approx_equal(a, b, 0.20, 5.0)
    {
        return false;
    }
    if let (Some(anchor), Some(b)) = (active.anchor_work_per_call, delta.primary_work_per_call())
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


fn aggregate_segments<'a>(
    iter: impl Iterator<Item = &'a MetricSegment>,
) -> Option<MetricSegment> {
    let mut acc: Option<MetricSegment> = None;
    for seg in iter {
        let Some(active) = seg.active() else {
            continue;
        };
        if active.calls == 0 {
            continue;
        }
        match &mut acc {
            None => acc = Some(seg.clone()),
            Some(total) => {
                total.ended_at = total.ended_at.max(seg.ended_at);
                if let Some(total_active) = total.active_mut() {
                    total_active.merge_active(active);
                }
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

