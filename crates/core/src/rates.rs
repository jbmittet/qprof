//! Recent activity derived from two snapshots of cumulative counters.
//!
//! Servers only expose totals since their counters were last reset (often
//! days ago). Comparing consecutive refreshes shows what is busy *now*. Each
//! row keeps the raw [`Interval`] (counter growth and the real elapsed time);
//! rates are computed from it, so a delta presentation can be added later
//! without changing how the data is collected.

use crate::model::QueryRow;
use std::collections::HashMap;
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

/// Shorter windows are treated as "no data" rather than dividing by ~0.
const MIN_WINDOW: Duration = Duration::from_millis(100);

/// Identity of a statement across snapshots. MySQL keys digests by
/// (schema, digest); PostgreSQL by (user, database, queryid).
fn key(row: &QueryRow) -> (&str, Option<&str>, Option<&str>, Option<&str>) {
    (
        row.digest.as_str(),
        row.schema.as_deref(),
        row.database.as_deref(),
        row.user.as_deref(),
    )
}

/// Set `interval` on each row of `current` from the matching row of
/// `previous`, taken `elapsed` earlier. Rows without a previous match (first
/// snapshot, newly fetched statement) or whose counters went down (reset on
/// the server) get `None`.
pub fn attach_intervals(previous: &[QueryRow], current: &mut [QueryRow], elapsed: Duration) {
    let usable = elapsed >= MIN_WINDOW;
    let before: HashMap<_, &QueryRow> = if usable {
        previous.iter().map(|row| (key(row), row)).collect()
    } else {
        HashMap::new()
    };
    for row in current {
        row.interval = before.get(&key(row)).and_then(|old| {
            let calls = row.calls.checked_sub(old.calls)?;
            let time_ms = row.total_time_ms - old.total_time_ms;
            (time_ms >= 0.0).then_some(Interval {
                calls,
                time_ms,
                elapsed,
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(digest: &str, schema: &str, calls: u64, total_ms: f64) -> QueryRow {
        QueryRow {
            digest: digest.into(),
            query: "SELECT 1".into(),
            schema: Some(schema.into()),
            database: None,
            user: None,
            tables: vec![],
            calls,
            total_time_ms: total_ms,
            mean_time_ms: 0.0,
            max_time_ms: None,
            rows_examined: None,
            rows_sent: None,
            no_index_used: None,
            tmp_disk_tables: None,
            blocks_touched: None,
            cache_hit_pct: None,
            first_seen: None,
            last_seen: None,
            interval: None,
            ..Default::default()
        }
    }

    #[test]
    fn rates_come_from_counter_growth_over_the_real_window() {
        let previous = vec![row("a", "shop", 1_000, 50_000.0)];
        let mut current = vec![row("a", "shop", 1_500, 150_000.0)];
        attach_intervals(&previous, &mut current, Duration::from_secs(10));
        let interval = current[0].interval.expect("matched row");
        assert_eq!(interval.calls, 500);
        assert_eq!(interval.calls_per_sec(), 50.0);
        // 100 s of execution in 10 s: ten connections busy on average.
        assert_eq!(interval.time_per_sec(), 10.0);

        // The same growth over a shorter window is a higher rate.
        attach_intervals(&previous, &mut current, Duration::from_secs(5));
        assert_eq!(current[0].interval.unwrap().calls_per_sec(), 100.0);
    }

    #[test]
    fn rows_match_on_their_full_identity() {
        let previous = vec![row("a", "shop", 10, 10.0), row("a", "billing", 900, 900.0)];
        let mut current = vec![row("a", "shop", 20, 30.0), row("b", "shop", 5, 5.0)];
        attach_intervals(&previous, &mut current, Duration::from_secs(1));
        assert_eq!(
            current[0].interval.unwrap().calls,
            10,
            "same digest, other schema ignored"
        );
        assert_eq!(current[1].interval, None, "new statement has no rate yet");
    }

    #[test]
    fn a_counter_reset_or_tiny_window_gives_no_rate() {
        let previous = vec![row("a", "shop", 1_000, 5_000.0)];
        let mut current = vec![row("a", "shop", 3, 9.0)];
        attach_intervals(&previous, &mut current, Duration::from_secs(10));
        assert_eq!(current[0].interval, None);

        let mut current = vec![row("a", "shop", 1_001, 5_001.0)];
        attach_intervals(&previous, &mut current, Duration::from_millis(5));
        assert_eq!(current[0].interval, None);
    }

    #[test]
    fn idle_statements_have_a_zero_rate() {
        let previous = vec![row("a", "shop", 30, 1_800_000.0)];
        let mut current = previous.clone();
        attach_intervals(&previous, &mut current, Duration::from_secs(10));
        let interval = current[0].interval.unwrap();
        assert_eq!(interval.calls_per_sec(), 0.0);
        assert_eq!(interval.time_per_sec(), 0.0);
    }
}
