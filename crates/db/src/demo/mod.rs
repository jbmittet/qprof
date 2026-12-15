mod plan;
mod schemas;
#[cfg(test)]
mod tests;

use crate::pg_plan::postgres_json_plan_report;
use crate::{DEFAULT_MAX_ROWS, QueryBatch, QuerySource};
use anyhow::Result;
use chrono::{Duration, Utc};
use plan::{demo_short_plan, long_demo_plan, long_demo_row};
use qprof_core::history::{
    CounterDelta, DigestIdentity, MetricSegment, PlanSignature, PlanSource, PlanStep,
};
use qprof_core::model::{Engine, PlanReport, QueryRow, SessionRow, TableSchema};
use qprof_core::sql::{extract_tables, normalize_for_explain};
use schemas::demo_table_schema;
use std::collections::BTreeSet;

/// Synthetic source used by `--demo` (and by the tests) so the TUI can be
/// exercised without a live database. It deliberately mixes MySQL-only and
/// PostgreSQL-only metrics to show how unavailable values are rendered.
pub struct DemoSource {
    tick: u64,
    /// Counters grow with wall time since this instant, so rates (which use
    /// the real time between refreshes) are stable whatever the interval.
    started: std::time::Instant,
    max_rows: usize,
}

impl DemoSource {
    pub fn new() -> Self {
        Self::with_max_rows(DEFAULT_MAX_ROWS)
    }

    pub fn with_max_rows(max_rows: usize) -> Self {
        Self {
            tick: 0,
            started: std::time::Instant::now(),
            max_rows,
        }
    }
}

impl Default for DemoSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Current activity per demo statement, cycled by index: (calls per second,
/// slowdown of each new call relative to its historical mean). The mix
/// includes idle statements and one that got slower "just now", so sorting
/// by Time/s differs visibly from sorting by Total time.
const DEMO_ACTIVITY: &[(f64, f64)] = &[
    (4.0, 1.0),
    (0.0, 1.0),
    (25.0, 1.0),
    (0.5, 1.0),
    (60.0, 1.0),
    (8.0, 6.0),
    (0.0, 1.0),
    (1.5, 1.0),
];

/// Upper bound on any demo statement's current load (execution s per s), so
/// growth does not reshuffle the Total time order within a typical session.
const MAX_DEMO_LOAD: f64 = 0.25;

struct DemoStat {
    query: &'static str,
    schema: &'static str,
    user: &'static str,
    digest: &'static str,
    calls: u64,
    total_ms: f64,
    max_ms: Option<f64>,
    rows_examined: Option<u64>,
    rows_sent: Option<u64>,
    no_index_used: Option<u64>,
    tmp_disk_tables: Option<u64>,
}

const DEMO_QUERIES: &[DemoStat] = &[
    DemoStat {
        query: "SELECT o.id, o.total, c.name FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id WHERE o.created_at > ? ORDER BY o.created_at DESC LIMIT ?",
        schema: "shop",
        user: "app_rw",
        digest: "a1b2c3",
        calls: 18_422,
        total_ms: 982_344.2,
        max_ms: Some(2_312.7),
        rows_examined: Some(41_233_901),
        rows_sent: Some(1_284_402),
        no_index_used: Some(12_004),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT * FROM analytics.events WHERE tenant_id = ? AND occurred_at BETWEEN ? AND ?",
        schema: "analytics",
        user: "bi_reader",
        digest: "d4e5f6",
        calls: 921,
        total_ms: 742_190.8,
        max_ms: Some(9_880.1),
        rows_examined: Some(188_002_441),
        rows_sent: Some(9_221_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(77),
    },
    DemoStat {
        query: "UPDATE billing.invoices SET status = ? WHERE id = ?",
        schema: "billing",
        user: "app_rw",
        digest: "g7h8i9",
        calls: 512_004,
        total_ms: 331_002.9,
        max_ms: Some(48.2),
        rows_examined: Some(512_004),
        rows_sent: Some(512_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT p.*, s.qty FROM warehouse.products p LEFT JOIN warehouse.stock s ON s.product_id = p.id WHERE p.category = ?",
        schema: "warehouse",
        user: "shop_api",
        digest: "j1k2l3",
        calls: 66_211,
        total_ms: 221_887.4,
        max_ms: Some(510.3),
        rows_examined: Some(14_882_001),
        rows_sent: Some(662_110),
        no_index_used: Some(4_400),
        tmp_disk_tables: Some(3),
    },
    DemoStat {
        query: "SELECT count(*) FROM support.tickets WHERE status = ? AND assigned_to IS NULL",
        schema: "support",
        user: "app_rw",
        digest: "m4n5o6",
        calls: 88_004,
        total_ms: 98_443.1,
        max_ms: Some(44.0),
        rows_examined: Some(88_004),
        rows_sent: Some(88_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "INSERT INTO audit.log (actor_id, action, payload) VALUES (?, ?, ?)",
        schema: "audit",
        user: "app_rw",
        digest: "p7q8r9",
        calls: 1_002_441,
        total_ms: 88_120.9,
        max_ms: Some(12.4),
        rows_examined: Some(0),
        rows_sent: Some(1_002_441),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT m.id, m.subject FROM mail.messages m WHERE m.mailbox_id = ? ORDER BY m.received_at DESC LIMIT ?",
        schema: "mail",
        user: "mail_worker",
        digest: "s1t2u3",
        calls: 44_882,
        total_ms: 61_002.3,
        max_ms: Some(280.9),
        rows_examined: Some(3_002_441),
        rows_sent: Some(44_882),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "DELETE FROM sessions.session_store WHERE expires_at < ?",
        schema: "sessions",
        user: "auth_svc",
        digest: "v4w5x6",
        calls: 8_812,
        total_ms: 40_881.2,
        max_ms: Some(190.4),
        rows_examined: Some(8_812),
        rows_sent: Some(8_812),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT * FROM inventory.items WHERE sku LIKE ?",
        schema: "inventory",
        user: "shop_api",
        digest: "y7z8a9",
        calls: 3_004,
        total_ms: 28_441.8,
        max_ms: Some(9.5),
        rows_examined: Some(903_004),
        rows_sent: Some(3_004),
        no_index_used: Some(3_004),
        tmp_disk_tables: Some(2),
    },
    DemoStat {
        query: "SELECT u.id FROM auth.users u WHERE u.email = ?",
        schema: "auth",
        user: "auth_svc",
        digest: "b1c2d3",
        calls: 2_881_004,
        total_ms: 19_002.4,
        max_ms: Some(0.42),
        rows_examined: Some(2_881_004),
        rows_sent: Some(2_881_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "WITH recent AS (SELECT * FROM sales.orders WHERE created_at > ?) SELECT * FROM recent JOIN sales.lines ON lines.order_id = recent.id",
        schema: "sales",
        user: "bi_reader",
        digest: "e4f5g6",
        calls: 442,
        total_ms: 17_884.2,
        max_ms: Some(4_400.1),
        rows_examined: Some(12_882_004),
        rows_sent: Some(44_200),
        no_index_used: Some(0),
        tmp_disk_tables: Some(11),
    },
    DemoStat {
        query: "SELECT * FROM search.documents WHERE to_tsvector(body) @@ plainto_tsquery(?)",
        schema: "search",
        user: "search_api",
        digest: "h7i8j9",
        calls: 9_112,
        total_ms: 15_002.7,
        max_ms: Some(3_201.5),
        rows_examined: Some(1_882_004),
        rows_sent: Some(91_120),
        no_index_used: Some(8_001),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT 1",
        schema: "",
        user: "monitor",
        digest: "k1l2m3",
        calls: 18_882_004,
        total_ms: 6_884.1,
        max_ms: Some(0.12),
        rows_examined: Some(0),
        rows_sent: Some(18_882_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT table_name, table_rows FROM information_schema.tables WHERE table_schema = ?",
        schema: "information_schema",
        user: "app_rw",
        digest: "n4o5p6",
        calls: 2_204,
        total_ms: 5_880.2,
        max_ms: Some(2.7),
        rows_examined: Some(4_408_000),
        rows_sent: Some(2_204),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT * FROM payments.charges WHERE customer_id = ? AND created_at > ?",
        schema: "payments",
        user: "billing_svc",
        digest: "q7r8s9",
        calls: 71_332,
        total_ms: 51_004.9,
        max_ms: Some(120.1),
        rows_examined: Some(8_004_001),
        rows_sent: Some(713_320),
        no_index_used: Some(1_004),
        tmp_disk_tables: Some(4),
    },
    DemoStat {
        query: "UPDATE warehouse.stock SET qty = qty - ? WHERE product_id = ?",
        schema: "warehouse",
        user: "shop_api",
        digest: "t1u2v3",
        calls: 221_004,
        total_ms: 33_120.3,
        max_ms: Some(18.9),
        rows_examined: Some(221_004),
        rows_sent: Some(221_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "SELECT id FROM jobs.queue WHERE status = ? AND run_after <= ? ORDER BY priority DESC LIMIT ? FOR UPDATE SKIP LOCKED",
        schema: "jobs",
        user: "queue_worker",
        digest: "w4x5y6",
        calls: 4_881_002,
        total_ms: 412_881.4,
        max_ms: Some(4.2),
        rows_examined: Some(4_881_002),
        rows_sent: Some(4_881_002),
        no_index_used: Some(0),
        tmp_disk_tables: Some(2),
    },
    DemoStat {
        query: "SELECT c.id, count(o.id) FROM crm.contacts c LEFT JOIN crm.opportunities o ON o.contact_id = c.id GROUP BY c.id",
        schema: "crm",
        user: "sales_app",
        digest: "z7a8b9",
        calls: 2_004,
        total_ms: 84_002.8,
        max_ms: Some(1_204.4),
        rows_examined: Some(6_004_001),
        rows_sent: Some(2_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(9),
    },
    DemoStat {
        query: "SELECT * FROM logs.http_requests WHERE path = ? AND ts > now() - interval '1 hour'",
        schema: "logs",
        user: "obs_svc",
        digest: "c1d2e3",
        calls: 122_004,
        total_ms: 12_004.4,
        max_ms: Some(0.98),
        rows_examined: Some(4_880_004),
        rows_sent: Some(122_004),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
    DemoStat {
        query: "ALTER TABLE billing.invoices ADD COLUMN paid_at timestamp",
        schema: "billing",
        user: "migrator",
        digest: "f4g5h6",
        calls: 1,
        total_ms: 8_002.2,
        max_ms: Some(8_002.2),
        rows_examined: Some(0),
        rows_sent: Some(0),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
    },
];

impl QuerySource for DemoSource {
    fn fetch_queries(&mut self) -> Result<QueryBatch> {
        self.tick = self.tick.wrapping_add(1);
        let now = Utc::now();
        let running_secs = self.started.elapsed().as_secs_f64();
        let mut rows: Vec<QueryRow> = DEMO_QUERIES
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let (per_sec, slowdown) = DEMO_ACTIVITY[i % DEMO_ACTIVITY.len()];
                let historical_mean = q.total_ms / q.calls.max(1) as f64;
                let call_secs = historical_mean * slowdown / 1_000.0;
                let per_sec = per_sec.min(MAX_DEMO_LOAD / call_secs.max(f64::EPSILON));
                let new_calls = (per_sec * running_secs) as u64;
                let calls = q.calls + new_calls;
                let total = q.total_ms + new_calls as f64 * historical_mean * slowdown;
                let blocks = if i % 3 == 0 {
                    Some(q.rows_examined.unwrap_or(0) / 8 + 12)
                } else {
                    None
                };
                let cache_hit_pct = if i % 3 == 0 {
                    Some(88.0 + (i as f64 % 11.0))
                } else {
                    None
                };
                let (shared_blks_hit, shared_blks_read) = match (blocks, cache_hit_pct) {
                    (Some(b), Some(pct)) => {
                        let hit = (b as f64 * pct / 100.0).round() as u64;
                        (Some(hit), Some(b.saturating_sub(hit)))
                    }
                    _ => (None, None),
                };
                QueryRow {
                    digest: q.digest.to_string(),
                    query: q.query.to_string(),
                    schema: if q.schema.is_empty() {
                        None
                    } else {
                        Some(q.schema.to_string())
                    },
                    database: if q.schema.is_empty() {
                        None
                    } else {
                        Some(q.schema.to_string())
                    },
                    user: Some(q.user.to_string()),
                    tables: extract_tables(q.query),
                    calls,
                    total_time_ms: total,
                    mean_time_ms: total / calls.max(1) as f64,
                    max_time_ms: q.max_ms,
                    rows_examined: q.rows_examined,
                    rows_sent: q.rows_sent,
                    no_index_used: q.no_index_used,
                    tmp_disk_tables: q.tmp_disk_tables,
                    sort_merge_passes: Some(if q.tmp_disk_tables.unwrap_or(0) > 0 { 14 } else { 0 }),
                    // Alternate which engine-specific metric block is present
                    // so both MySQL-only and PostgreSQL-only columns are shown.
                    shared_blks_hit,
                    shared_blks_read,
                    temp_blks_written: if i % 3 == 0 {
                        Some(q.tmp_disk_tables.unwrap_or(0) * 64)
                    } else {
                        None
                    },
                    first_seen: Some(now - Duration::days(7)),
                    last_seen: Some(now - Duration::seconds((i as i64) * 37)),
                    sample_query: None,
                    interval: None,
                }
            })
            .collect();
        rows.push(long_demo_row(now, self.tick));
        let truncated = rows.len() > self.max_rows;
        if truncated {
            rows.sort_by(|a, b| b.total_time_ms.total_cmp(&a.total_time_ms));
            rows.truncate(self.max_rows);
        }
        Ok(QueryBatch { rows, truncated })
    }

    fn fetch_sessions(&mut self) -> Result<Vec<SessionRow>> {
        let entries = [
            (
                "48211",
                "app_rw",
                "10.0.3.14:52344",
                "shop",
                "Query",
                12.4,
                "SELECT o.id, o.total FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id WHERE o.created_at > '2026-10-20'",
            ),
            (
                "48212",
                "bi_reader",
                "10.0.7.9:61022",
                "analytics",
                "Query",
                812.0,
                "SELECT * FROM analytics.events WHERE tenant_id = 42 AND occurred_at BETWEEN '2026-10-01' AND '2026-10-27'",
            ),
            (
                "48213",
                "app_rw",
                "10.0.3.14:52350",
                "billing",
                "Sleep",
                0.2,
                "",
            ),
            (
                "48214",
                "queue_worker",
                "10.0.9.2:44012",
                "jobs",
                "Query",
                34.1,
                "SELECT id FROM jobs.queue WHERE status = 'queued' AND run_after <= now() ORDER BY priority DESC LIMIT 20 FOR UPDATE SKIP LOCKED",
            ),
            (
                "48215",
                "auth_svc",
                "10.0.4.8:39002",
                "auth",
                "Query",
                1.1,
                "SELECT u.id FROM auth.users u WHERE u.email = 'x@example.com'",
            ),
            (
                "48216",
                "migrator",
                "10.0.1.5:55210",
                "billing",
                "Query",
                420.7,
                "ALTER TABLE billing.invoices ADD COLUMN paid_at timestamp",
            ),
            (
                "48217",
                "monitor",
                "10.0.1.9:22002",
                "",
                "Sleep",
                8_400.0,
                "",
            ),
            (
                "48218",
                "shop_api",
                "10.0.6.21:48771",
                "warehouse",
                "Query",
                2.3,
                "SELECT p.*, s.qty FROM warehouse.products p LEFT JOIN warehouse.stock s ON s.product_id = p.id WHERE p.category = 'tools'",
            ),
            (
                "48219",
                "app_rw",
                "10.0.3.14:52360",
                "support",
                "Query",
                88.9,
                "SELECT count(*) FROM support.tickets WHERE status = 'open' AND assigned_to IS NULL",
            ),
            (
                "48220",
                "obs_svc",
                "10.0.8.4:60011",
                "logs",
                "Query",
                5.4,
                "SELECT * FROM logs.http_requests WHERE path = '/health' AND ts > now() - interval '1 hour'",
            ),
        ];
        let tick = self.tick as f64;
        let rows = entries
            .iter()
            .map(|e| SessionRow {
                id: e.0.to_string(),
                user: Some(e.1.to_string()),
                host: Some(e.2.to_string()),
                database: Some(e.3.to_string()),
                state: Some(e.4.to_string()),
                duration_ms: Some(e.5 + tick * 0.25),
                query: if e.6.is_empty() {
                    None
                } else {
                    Some(e.6.to_string())
                },
            })
            .collect();
        Ok(rows)
    }

    fn fetch_table_schemas(
        &mut self,
        tables: &[String],
        default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>> {
        Ok(tables
            .iter()
            .map(|t| demo_table_schema(t, default_schema))
            .collect())
    }

    fn explain_query(&mut self, row: &QueryRow) -> Result<PlanReport> {
        // The demo has no dialect: accept what either server would plan.
        normalize_for_explain(&row.query, Engine::MySql)
            .or_else(|_| normalize_for_explain(&row.query, Engine::Postgres))?;
        if row.query.contains("warehouse.fact_sales") {
            return long_demo_plan(row);
        }
        let full_scan = row.no_index_used.unwrap_or(0) > 0
            || row
                .rows_examined
                .zip(row.rows_sent)
                .is_some_and(|(examined, sent)| sent > 0 && examined / sent.max(1) >= 100);
        let plan = demo_short_plan(row, full_scan);
        let mut report = postgres_json_plan_report(&plan)?;
        report.plan_source = PlanSource::Demo;
        report.note = Some(
            "Demo plan — no database was contacted. Costs and parameters are synthetic \
             estimates, not measured time."
                .to_string(),
        );
        Ok(report)
    }

    fn explain_for_history(&mut self, row: &QueryRow) -> Result<PlanReport> {
        if !matches!(
            qprof_core::sql::first_keyword(&row.query).as_deref(),
            Some("SELECT" | "WITH")
        ) {
            anyhow::bail!("automatic plan tracking only explains SELECT/WITH statements");
        }
        self.explain_query(row)
    }
}

/// Seed data for one demo query's synthetic multi-day history, used when
/// running `--demo` so the History tab, charts, plan-change markers and plan
/// diffs can be explored immediately without waiting for live traffic.
pub struct DemoHistorySeed {
    pub identity: DigestIdentity,
    pub digest_text: String,
    pub watched: bool,
    pub segments: Vec<MetricSegment>,
    pub plans: Vec<(i64, PlanSignature, PlanSource, String)>,
}

pub fn demo_seed_history(now_ts: i64) -> Vec<DemoHistorySeed> {
    let h = 3_600i64;

    // 1. shop.orders join customers: started with a full table scan (50k rows/call,
    //    ~145 ms), saw a server restart, then an index was added and rows/call fell
    //    from 50k to 14 while latency dropped to ~1.9 ms.
    let orders_before_sig = PlanSignature {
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
                table: Some("shop.orders".into()),
                access: Some("ALL".into()),
                index: None,
                key_parts: vec![],
                flags: BTreeSet::new(),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("shop.customers".into()),
                access: Some("eq_ref".into()),
                index: Some("PRIMARY".into()),
                key_parts: vec!["id".into()],
                flags: BTreeSet::new(),
            },
        ],
    };
    let orders_after_sig = PlanSignature {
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
                table: Some("shop.orders".into()),
                access: Some("range".into()),
                index: Some("idx_orders_created_at".into()),
                key_parts: vec!["created_at".into()],
                flags: BTreeSet::new(),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("shop.customers".into()),
                access: Some("eq_ref".into()),
                index: Some("PRIMARY".into()),
                key_parts: vec!["id".into()],
                flags: BTreeSet::new(),
            },
        ],
    };

    let seg = |start: i64,
               end: i64,
               samples: u64,
               calls: u64,
               mean_ms: f64,
               exam_per_call: u64,
               sent_per_call: u64,
               no_idx_pct: f64,
               tmp: u64,
               sort_m: u64,
               blks_per_call: u64,
               hit_pct: f64| {
        let total_blks = blks_per_call * calls;
        let hit = (total_blks as f64 * hit_pct / 100.0).round() as u64;
        let mut s = MetricSegment::from_delta(
            start,
            end,
            &CounterDelta {
                elapsed_secs: (end - start).max(30) as f64,
                calls,
                time_ms: mean_ms * calls as f64,
                rows_examined: Some(exam_per_call * calls),
                rows_sent: Some(sent_per_call * calls),
                no_index_used: Some((calls as f64 * no_idx_pct / 100.0).round() as u64),
                tmp_disk_tables: Some(tmp),
                sort_merge_passes: Some(sort_m),
                shared_blks_hit: Some(hit),
                shared_blks_read: Some(total_blks.saturating_sub(hit)),
                temp_blks_written: Some(tmp * 32),
            },
        );
        if let Some(active) = s.active_mut() {
            active.sample_count = samples;
        }
        s
    };

    let orders_seed = DemoHistorySeed {
        identity: DigestIdentity {
            digest: "a1b2c3".into(),
            schema: Some("shop".into()),
            database: Some("shop".into()),
            user: Some("app_rw".into()),
        },
        digest_text: DEMO_QUERIES[0].query.to_string(),
        watched: true,
        segments: vec![
            seg(now_ts - 36 * h, now_ts - 26 * h, 42, 4_200, 142.0, 50_400, 70, 98.0, 0, 18, 6_300, 86.0),
            seg(now_ts - 26 * h, now_ts - 18 * h, 30, 3_100, 158.0, 52_100, 70, 100.0, 0, 22, 6_500, 84.5),
            MetricSegment::reset_marker(now_ts - 17 * h),
            seg(now_ts - 16 * h, now_ts - 10 * h, 24, 2_400, 195.0, 52_800, 70, 100.0, 0, 24, 6_600, 78.0),
            // Index idx_orders_created_at deployed at now_ts - 9h:
            seg(now_ts - 9 * h, now_ts - 4 * h, 28, 3_600, 2.4, 18, 15, 0.0, 0, 0, 12, 99.1),
            seg(now_ts - 4 * h, now_ts - 60, 19, 2_900, 1.8, 14, 14, 0.0, 0, 0, 10, 99.5),
        ],
        plans: vec![
            (
                now_ts - 36 * h,
                orders_before_sig,
                PlanSource::Demo,
                "->  Nested loop (Using filesort)\n  ->  Table scan on shop.orders  (cost=128400.00 rows=51200)\n  ->  eq_ref access on shop.customers using PRIMARY  (cost=0.35 rows=1)".into(),
            ),
            (
                now_ts - 9 * h,
                orders_after_sig,
                PlanSource::Demo,
                "->  Nested loop\n  ->  range access on shop.orders using idx_orders_created_at  (cost=4.80 rows=15)\n  ->  eq_ref access on shop.customers using PRIMARY  (cost=0.35 rows=1)".into(),
            ),
        ],
    };

    // 2. analytics.events: started healthy on composite index, then regressed
    //    after a table growth / stats shift caused temporary table & filesort.
    let events_good_sig = PlanSignature {
        steps: vec![PlanStep {
            depth: 0,
            op: "table".into(),
            table: Some("analytics.events".into()),
            access: Some("range".into()),
            index: Some("idx_tenant_occurred".into()),
            key_parts: vec!["tenant_id".into(), "occurred_at".into()],
            flags: BTreeSet::new(),
        }],
    };
    let events_bad_sig = PlanSignature {
        steps: vec![PlanStep {
            depth: 0,
            op: "table".into(),
            table: Some("analytics.events".into()),
            access: Some("ref".into()),
            index: Some("idx_tenant".into()),
            key_parts: vec!["tenant_id".into()],
            flags: BTreeSet::from(["filesort".into(), "temporary_table".into()]),
        }],
    };
    let events_seed = DemoHistorySeed {
        identity: DigestIdentity {
            digest: "d4e5f6".into(),
            schema: Some("analytics".into()),
            database: Some("analytics".into()),
            user: Some("bi_reader".into()),
        },
        digest_text: DEMO_QUERIES[1].query.to_string(),
        watched: true,
        segments: vec![
            seg(now_ts - 24 * h, now_ts - 12 * h, 18, 320, 62.0, 12_000, 10_000, 0.0, 0, 0, 1_500, 96.5),
            seg(now_ts - 11 * h, now_ts - 5 * h, 14, 240, 410.0, 185_000, 10_000, 0.0, 28, 34, 23_000, 82.0),
            seg(now_ts - 5 * h, now_ts - 120, 16, 290, 790.0, 210_000, 10_000, 0.0, 44, 52, 26_000, 76.5),
        ],
        plans: vec![
            (
                now_ts - 24 * h,
                events_good_sig,
                PlanSource::Demo,
                "->  range access on analytics.events using idx_tenant_occurred  (cost=1840.00 rows=11500)".into(),
            ),
            (
                now_ts - 11 * h,
                events_bad_sig,
                PlanSource::Demo,
                "->  ref access on analytics.events using idx_tenant  (cost=48920.00 rows=205000)\n  Using temporary; Using filesort".into(),
            ),
        ],
    };

    vec![orders_seed, events_seed]
}

