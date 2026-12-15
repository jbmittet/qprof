use crate::{QueryBatch, QuerySource};
use crate::postgres::postgres_json_plan_report;
use anyhow::Result;
use chrono::{Duration, Utc};
use qprof_core::history::{
    CounterDelta, DigestIdentity, MetricSegment, PlanSignature, PlanSource, PlanStep,
};
use qprof_core::model::{
    ColumnSchema, Engine, IndexSchema, PlanReport, QueryRow, SessionRow, TableSchema,
};
use qprof_core::sql::{
    extract_tables, normalize_for_explain, replace_mysql_placeholders, replace_pg_placeholders,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Synthetic source used by `--demo` (and by the tests) so the TUI can be
/// exercised without a live database. It deliberately mixes MySQL-only and
/// PostgreSQL-only metrics to show how unavailable values are rendered.
pub struct DemoSource {
    tick: u64,
    /// Counters grow with wall time since this instant, so rates (which use
    /// the real time between refreshes) are stable whatever the interval.
    started: std::time::Instant,
}

impl DemoSource {
    pub fn new() -> Self {
        Self {
            tick: 0,
            started: std::time::Instant::now(),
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
                    blocks_touched: blocks,
                    shared_blks_hit,
                    shared_blks_read,
                    temp_blks_written: if i % 3 == 0 {
                        Some(q.tmp_disk_tables.unwrap_or(0) * 64)
                    } else {
                        None
                    },
                    cache_hit_pct,
                    first_seen: Some(now - Duration::days(7)),
                    last_seen: Some(now - Duration::seconds((i as i64) * 37)),
                    sample_query: None,
                    interval: None,
                }
            })
            .collect();
        rows.push(long_demo_row(now, self.tick));
        Ok(QueryBatch {
            rows,
            truncated: false,
        })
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
        s.sample_count = samples;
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

fn demo_node(
    kind: &str,
    total_cost: f64,
    rows: u64,
    children: Vec<Value>,
    extra: Vec<(&str, Value)>,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("Node Type".to_string(), json!(kind));
    map.insert("Startup Cost".to_string(), json!(0.0));
    map.insert("Total Cost".to_string(), json!(total_cost));
    map.insert("Plan Rows".to_string(), json!(rows));
    map.insert("Plan Width".to_string(), json!(64));
    for (key, value) in extra {
        map.insert(key.to_string(), value);
    }
    if !children.is_empty() {
        map.insert("Plans".to_string(), Value::Array(children));
    }
    Value::Object(map)
}

fn demo_total(node: &Value) -> f64 {
    node.get("Total Cost")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn demo_rows(node: &Value) -> u64 {
    node.get("Plan Rows")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1)
}

fn demo_scan_node(
    kind: &str,
    table: &str,
    total_cost: f64,
    rows: u64,
    index: Option<String>,
    index_cond: Option<String>,
    filter: Option<String>,
) -> Value {
    let mut extra = vec![("Relation Name", json!(table)), ("Alias", json!(table))];
    if let Some(index) = index {
        extra.push(("Index Name", json!(index)));
    }
    if let Some(condition) = index_cond {
        extra.push(("Index Cond", json!(condition)));
    }
    if let Some(filter) = filter {
        extra.push(("Filter", json!(format!("({filter})"))));
    }
    demo_node(kind, total_cost, rows, Vec::new(), extra)
}

fn demo_bitmap_scan(table: &str, total_cost: f64, rows: u64, filter: &str) -> Value {
    let index = demo_scan_node(
        "Bitmap Index Scan",
        table,
        (total_cost * 0.25).max(1.0),
        rows,
        Some(format!("idx_{}_lookup", table.replace('.', "_"))),
        None,
        None,
    );
    demo_node(
        "Bitmap Heap Scan",
        total_cost,
        rows,
        vec![index],
        vec![
            ("Relation Name", json!(table)),
            ("Alias", json!(table)),
            ("Filter", json!(format!("({filter})"))),
        ],
    )
}

fn demo_write_operation(query: &str) -> Option<&'static str> {
    let first = query.split_whitespace().next()?.to_ascii_uppercase();
    match first.as_str() {
        "INSERT" | "REPLACE" => Some("Insert"),
        "UPDATE" => Some("Update"),
        "DELETE" => Some("Delete"),
        _ => None,
    }
}

fn demo_clause_list(query: &str, clause: &str) -> Vec<String> {
    let upper = query.to_ascii_uppercase();
    let Some(start) = upper.find(clause) else {
        return Vec::new();
    };
    let start = start + clause.len();
    let rest = &query[start..];
    let upper_rest = &upper[start..];
    let mut end = rest.len();
    for marker in [" LIMIT ", " OFFSET ", " RETURNING ", " WINDOW ", " FOR "] {
        if let Some(position) = upper_rest.find(marker) {
            end = end.min(position);
        }
    }
    rest[..end]
        .split(',')
        .map(|value| value.trim().trim_end_matches(';').to_string())
        .filter(|value| !value.is_empty())
        .take(4)
        .collect()
}

fn demo_short_plan(row: &QueryRow, full_scan: bool) -> Value {
    let tables: Vec<String> = row.tables.iter().take(4).cloned().collect();
    if tables.is_empty() {
        return json!([{
            "Plan": demo_node("Result", 5.0, 1, Vec::new(), Vec::new())
        }]);
    }

    let query_upper = row.query.to_ascii_uppercase();
    let filter = demo_filter(&row.query);
    let order_keys = demo_clause_list(&row.query, "ORDER BY");
    let group_keys = demo_clause_list(&row.query, "GROUP BY");
    let has_group = !group_keys.is_empty()
        || ["COUNT(", "SUM(", "AVG(", "MIN(", "MAX("]
            .iter()
            .any(|marker| query_upper.contains(marker));
    let has_order = !order_keys.is_empty();
    let has_limit = query_upper.contains(" LIMIT ");
    let base_rows = row.rows_examined.unwrap_or(1_000).max(1);

    let mut table_nodes = Vec::new();
    for (index, table) in tables.iter().enumerate() {
        let is_full = full_scan && index == 0;
        let base_cost = if is_full {
            420.0
        } else {
            110.0 + index as f64 * 25.0
        };
        let rows = base_rows / (index as u64 + 1);
        let filter_here = if index == 0 { filter.clone() } else { None };
        let node = if is_full && tables.len() == 1 {
            demo_scan_node(
                "Parallel Seq Scan",
                table,
                base_cost,
                rows,
                None,
                None,
                filter_here,
            )
        } else if is_full {
            demo_scan_node("Seq Scan", table, base_cost, rows, None, None, filter_here)
        } else if index == 0 && filter_here.is_some() {
            demo_bitmap_scan(
                table,
                base_cost,
                rows,
                filter_here.as_deref().unwrap_or_default(),
            )
        } else {
            demo_scan_node(
                "Index Scan",
                table,
                base_cost,
                rows,
                Some(format!("idx_{}_lookup", table.replace('.', "_"))),
                None,
                filter_here,
            )
        };
        let node = if index > 0 {
            let total = demo_total(&node) * 1.12;
            let rows = demo_rows(&node);
            demo_node("Hash", total, rows, vec![node], Vec::new())
        } else {
            node
        };
        table_nodes.push(node);
    }

    let single_full_scan = tables.len() == 1 && full_scan;
    let mut current = if single_full_scan {
        let child = table_nodes
            .pop()
            .unwrap_or_else(|| demo_node("Result", 1.0, 1, Vec::new(), Vec::new()));
        let total = demo_total(&child) * 1.08;
        let rows = demo_rows(&child);
        demo_node(
            "Gather",
            total,
            rows,
            vec![child],
            vec![("Workers Planned", json!(4))],
        )
    } else if table_nodes.len() == 1 {
        table_nodes.pop().unwrap()
    } else {
        let mut children = table_nodes.into_iter();
        let mut current = children.next().unwrap();
        for (join_index, child) in (1usize..).zip(children) {
            let total = demo_total(&current) + demo_total(&child) + 90.0;
            let rows = demo_rows(&current).min(demo_rows(&child));
            current = demo_node(
                "Hash Join",
                total,
                rows,
                vec![current, child],
                vec![
                    ("Join Type", json!("Inner")),
                    (
                        "Hash Cond",
                        json!(format!(
                            "(t{}.id = t{}.join_key)",
                            join_index - 1,
                            join_index
                        )),
                    ),
                ],
            );
        }
        current
    };

    if has_group {
        let total = demo_total(&current) * 1.18;
        let rows = (demo_rows(&current) / 10).max(1);
        let keys = if group_keys.is_empty() {
            vec!["grouped columns".to_string()]
        } else {
            group_keys
        };
        current = demo_node(
            "HashAggregate",
            total,
            rows,
            vec![current],
            vec![("Group Key", json!(keys))],
        );
    }
    if has_order {
        let total = demo_total(&current) * 1.12;
        let rows = demo_rows(&current);
        current = demo_node(
            "Sort",
            total,
            rows,
            vec![current],
            vec![("Sort Key", json!(order_keys))],
        );
    }
    if has_limit {
        let total = demo_total(&current) * 1.02;
        let rows = demo_rows(&current).min(1_000);
        current = demo_node("Limit", total, rows, vec![current], Vec::new());
    }
    if let Some(operation) = demo_write_operation(&row.query) {
        let total = demo_total(&current) * 1.15;
        let rows = demo_rows(&current);
        let table = tables.first().cloned().unwrap_or_default();
        current = demo_node(
            operation,
            total,
            rows,
            vec![current],
            vec![("Relation Name", json!(table)), ("Alias", json!(table))],
        );
    }

    json!([{ "Plan": current }])
}

/// Build a synthetic Filter line from the real WHERE clause, so demo warnings/// reflect the query under inspection rather than a fixed example.
fn demo_filter(query: &str) -> Option<String> {
    let lower = query.to_ascii_lowercase();
    let start = find_word(&lower, "where")? + "where".len();
    let rest = &query[start..];
    let lower_rest = &lower[start..];
    let end = [
        " order ",
        " group ",
        " limit ",
        " offset ",
        " returning ",
        " window ",
        " for ",
    ]
    .iter()
    .filter_map(|stop| lower_rest.find(stop))
    .min()
    .unwrap_or(rest.len());
    let predicate = rest[..end].trim().trim_end_matches(';').trim();
    if predicate.is_empty() {
        return None;
    }
    let (predicate, _) = replace_mysql_placeholders(predicate);
    let (predicate, _) = replace_pg_placeholders(&predicate);
    Some(predicate)
}

fn find_word(haystack: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(word) {
        let pos = from + offset;
        let before = haystack[..pos].chars().next_back();
        let after = haystack[pos + word.len()..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if boundary(before) && boundary(after) {
            return Some(pos);
        }
        from = pos + word.len();
    }
    None
}

const GB: u64 = 1024 * 1024 * 1024;

/// A deliberately huge query used to exercise scrolling. It references eight
/// tables, each of which has a wide synthetic catalog entry, and produces a
/// long synthetic EXPLAIN plan.
fn long_demo_query() -> String {
    let mut sql = String::from(
        "/* Demo: intentionally long query — select this row (j, Enter) to test scrolling */\n\
         WITH recent_sales AS (\n    SELECT\n",
    );
    for i in 0..24 {
        sql.push_str(&format!("        f.metric_{i:02} AS metric_{i:02},\n"));
    }
    for column in [
        "f.id",
        "f.date_key",
        "f.store_id",
        "f.product_id",
        "f.customer_id",
        "f.channel_id",
        "f.region_id",
        "f.promotion_id",
        "f.order_id",
        "f.line_number",
        "f.quantity",
        "f.gross_amount",
        "f.discount_amount",
        "f.net_amount",
        "f.tax_amount",
        "f.cost_amount",
        "f.status",
        "f.currency",
        "f.created_at",
        "f.updated_at",
    ] {
        sql.push_str(&format!("        {column},\n"));
    }
    sql.push_str(
        "    FROM warehouse.fact_sales f\n    \
         WHERE f.date_key >= ? AND f.store_id = ?\n)\n\nSELECT\n",
    );
    for i in 0..18 {
        sql.push_str(&format!("    r.metric_{i:02},\n"));
    }
    sql.push_str(
        "    r.order_id,\n    r.line_number,\n    r.net_amount,\n    r.currency,\n    \
         p.name AS product_name,\n    p.category AS product_category,\n    \
         s.name AS store_name,\n    s.region_code,\n    c.name AS customer_name,\n    \
         d.year,\n    d.quarter,\n    d.month,\n    pr.name AS promotion_name,\n    \
         ch.name AS channel_name,\n    reg.name AS region_name\n\
         FROM recent_sales r\n",
    );
    for (alias, table, fk) in [
        ("p", "dim_product", "product_id"),
        ("s", "dim_store", "store_id"),
        ("c", "dim_customer", "customer_id"),
        ("d", "dim_date", "date_key"),
        ("pr", "dim_promotion", "promotion_id"),
        ("ch", "dim_channel", "channel_id"),
        ("reg", "dim_region", "region_id"),
    ] {
        sql.push_str(&format!(
            "JOIN warehouse.{table} {alias} ON {alias}.id = r.{fk}\n"
        ));
    }
    sql.push_str(
        "WHERE p.category = ?\n  AND s.region_code = ?\n  AND d.year = ?\n  \
         AND r.net_amount > ?\n  AND r.status IN (?, ?, ?)\n\
         GROUP BY p.category, s.region_code, d.year, d.quarter, d.month,\n         \
         p.name, s.name, c.name, pr.name, ch.name, reg.name, r.currency\n\
         ORDER BY r.net_amount DESC, d.year DESC, d.quarter DESC\n\
         LIMIT ?",
    );
    sql
}

fn long_demo_row(now: chrono::DateTime<Utc>, tick: u64) -> QueryRow {
    let query = long_demo_query();
    let calls = 42u64;
    let total = 950_000.0 + tick as f64 * 3.0;
    QueryRow {
        digest: "demo-long-modal".to_string(),
        tables: extract_tables(&query),
        query,
        schema: Some("warehouse".to_string()),
        database: Some("warehouse".to_string()),
        user: Some("bi_reader".to_string()),
        calls,
        total_time_ms: total,
        mean_time_ms: total / calls as f64,
        max_time_ms: Some(48_000.0),
        rows_examined: Some(8_800_000_000),
        rows_sent: Some(4_200_000),
        no_index_used: Some(0),
        tmp_disk_tables: Some(12),
        sort_merge_passes: Some(28),
        blocks_touched: Some(9_400_000),
        shared_blks_hit: Some(9_071_000),
        shared_blks_read: Some(329_000),
        temp_blks_written: Some(48_000),
        cache_hit_pct: Some(96.5),
        first_seen: Some(now - Duration::days(30)),
        last_seen: Some(now - Duration::seconds(12)),
        sample_query: None,
        interval: None,
    }
}

fn long_demo_plan(row: &QueryRow) -> Result<PlanReport> {
    let mut tables = Vec::new();
    for (i, table) in row.tables.iter().enumerate() {
        let node_type = if i == 0 { "Seq Scan" } else { "Index Scan" };
        let mut node = json!({
            "Node Type": node_type,
            "Relation Name": table,
            "Alias": table,
            "Startup Cost": 0.42,
            "Total Cost": 250_000.0 + i as f64 * 10_000.0,
            "Plan Rows": 8_400_000_000u64 / (i as u64 + 1),
            "Plan Width": 480
        });
        if i == 0 {
            node["Filter"] = json!("(date_key >= 1 AND store_id = 1)");
        }

        let mut hashes = Vec::new();
        for j in 0..5 {
            hashes.push(json!({
                "Node Type": "Hash",
                "Startup Cost": 10_000.0,
                "Total Cost": 10_000.0 + j as f64 * 100.0,
                "Plan Rows": 10_000,
                "Plan Width": 64,
                "Hash Cond": format!("(t{i}_{j}.id = r.key_{i}_{j})")
            }));
        }
        node["Plans"] = json!(hashes);
        tables.push(node);
    }

    let hash_aggregate = json!({
        "Node Type": "HashAggregate",
        "Startup Cost": 2_300_000.0,
        "Total Cost": 2_400_000.0,
        "Plan Rows": 400_000,
        "Plan Width": 512,
        "Group Key": [
            "p.category",
            "s.region_code",
            "d.year",
            "d.quarter",
            "d.month"
        ],
        "Plans": tables
    });
    let sort = json!({
        "Node Type": "Sort",
        "Startup Cost": 2_400_000.0,
        "Total Cost": 2_420_000.0,
        "Plan Rows": 200_000,
        "Plan Width": 512,
        "Sort Key": [
            "r.net_amount DESC",
            "d.year DESC",
            "d.quarter DESC"
        ],
        "Plans": [hash_aggregate]
    });
    let plan = json!([{ "Plan": sort }]);

    let mut report = postgres_json_plan_report(&plan)?;
    report.plan_source = PlanSource::Demo;
    report.note = Some(
        "Demo plan — no database was contacted. This is an intentionally long \
         synthetic plan with estimated costs, not measured time; use it to test \
         scroll up/down."
            .to_string(),
    );
    Ok(report)
}

fn demo_col(
    name: &str,
    data_type: &str,
    nullable: bool,
    key: Option<&str>,
    default: Option<&str>,
    extra: Option<&str>,
) -> ColumnSchema {
    ColumnSchema {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable,
        key: key.map(str::to_string),
        default: default.map(str::to_string),
        extra: extra.map(str::to_string),
    }
}

fn demo_idx(name: &str, columns: &[&str], unique: bool) -> IndexSchema {
    IndexSchema {
        name: name.to_string(),
        columns: columns.iter().map(|c| c.to_string()).collect(),
        unique,
        kind: Some("BTREE".to_string()),
        definition: None,
        size_bytes: None,
    }
}

fn demo_idx_sized(name: &str, columns: &[&str], unique: bool, size_bytes: u64) -> IndexSchema {
    let mut index = demo_idx(name, columns, unique);
    index.size_bytes = Some(size_bytes);
    index
}

fn demo_idx_fulltext(name: &str, column: &str, size_bytes: u64) -> IndexSchema {
    IndexSchema {
        name: name.to_string(),
        columns: vec![column.to_string()],
        unique: false,
        kind: Some("FULLTEXT".to_string()),
        definition: None,
        size_bytes: Some(size_bytes),
    }
}

fn demo_wide_fact_schema() -> (Vec<ColumnSchema>, Vec<IndexSchema>) {
    let mut columns = vec![
        demo_col(
            "id",
            "bigint unsigned",
            false,
            Some("PRI"),
            None,
            Some("auto_increment"),
        ),
        demo_col("date_key", "int", false, Some("MUL"), None, None),
        demo_col(
            "store_id",
            "bigint unsigned",
            false,
            Some("MUL"),
            None,
            None,
        ),
        demo_col(
            "product_id",
            "bigint unsigned",
            false,
            Some("MUL"),
            None,
            None,
        ),
        demo_col(
            "customer_id",
            "bigint unsigned",
            true,
            Some("MUL"),
            None,
            None,
        ),
        demo_col("channel_id", "int", false, None, None, None),
        demo_col("region_id", "int", false, None, None, None),
        demo_col("promotion_id", "int", true, None, None, None),
        demo_col("order_id", "char(36)", false, Some("MUL"), None, None),
        demo_col("line_number", "int", false, None, None, None),
        demo_col("quantity", "int", false, None, Some("0"), None),
        demo_col("unit_price", "decimal(12,4)", false, None, None, None),
        demo_col("gross_amount", "decimal(18,4)", false, None, None, None),
        demo_col(
            "discount_amount",
            "decimal(18,4)",
            false,
            None,
            Some("0.0000"),
            None,
        ),
        demo_col(
            "net_amount",
            "decimal(18,4)",
            false,
            Some("MUL"),
            None,
            None,
        ),
        demo_col("tax_amount", "decimal(18,4)", false, None, None, None),
        demo_col("cost_amount", "decimal(18,4)", true, None, None, None),
        demo_col("margin_amount", "decimal(18,4)", true, None, None, None),
        demo_col("currency", "char(3)", false, None, None, None),
        demo_col("status", "varchar(16)", false, Some("MUL"), None, None),
        demo_col("created_at", "datetime", false, None, None, None),
        demo_col("updated_at", "datetime", true, None, None, None),
    ];
    for i in 0..28 {
        let name = format!("metric_{i:02}");
        columns.push(demo_col(&name, "decimal(18,4)", true, None, None, None));
    }
    let indexes = vec![
        demo_idx_sized("PRIMARY", &["id"], true, 120 * GB),
        demo_idx_sized(
            "idx_fact_sales_date_store_product",
            &["date_key", "store_id", "product_id"],
            false,
            320 * GB,
        ),
        demo_idx_sized(
            "idx_fact_sales_customer_date",
            &["customer_id", "date_key"],
            false,
            280 * GB,
        ),
        demo_idx_sized(
            "idx_fact_sales_cover",
            &[
                "date_key",
                "store_id",
                "product_id",
                "channel_id",
                "region_id",
                "promotion_id",
                "net_amount",
                "currency",
            ],
            false,
            410 * GB,
        ),
        demo_idx_sized(
            "idx_fact_sales_status_created",
            &["status", "created_at"],
            false,
            90 * GB,
        ),
        demo_idx_sized(
            "uq_fact_sales_order_line",
            &["order_id", "line_number"],
            true,
            260 * GB,
        ),
        demo_idx_sized(
            "idx_fact_sales_promotion",
            &["promotion_id", "date_key"],
            false,
            70 * GB,
        ),
    ];
    (columns, indexes)
}

fn demo_wide_dim_schema(name: &str) -> (Vec<ColumnSchema>, Vec<IndexSchema>) {
    let mut columns = vec![
        demo_col(
            "id",
            "bigint unsigned",
            false,
            Some("PRI"),
            None,
            Some("auto_increment"),
        ),
        demo_col("code", "varchar(64)", false, Some("UNI"), None, None),
        demo_col("name", "varchar(255)", false, None, None, None),
        demo_col("description", "varchar(1024)", true, None, None, None),
        demo_col("category", "varchar(64)", false, Some("MUL"), None, None),
        demo_col("subcategory", "varchar(64)", true, None, None, None),
        demo_col("brand", "varchar(64)", true, Some("MUL"), None, None),
        demo_col("status", "varchar(16)", false, None, Some("active"), None),
        demo_col("is_active", "tinyint(1)", false, None, Some("1"), None),
        demo_col("created_at", "datetime", false, None, None, None),
        demo_col("updated_at", "datetime", true, None, None, None),
    ];
    for i in 0..14 {
        let attribute = format!("attribute_{i:02}");
        columns.push(demo_col(&attribute, "varchar(255)", true, None, None, None));
    }
    let category_idx = format!("idx_{name}_category_status");
    let brand_idx = format!("idx_{name}_brand");
    let attributes_idx = format!("idx_{name}_attributes");
    let created_idx = format!("idx_{name}_created");
    let attributes = [
        "attribute_00",
        "attribute_01",
        "attribute_02",
        "attribute_03",
        "attribute_04",
        "attribute_05",
    ];
    let indexes = vec![
        demo_idx_sized("PRIMARY", &["id"], true, 2 * GB),
        demo_idx_sized("uq_code", &["code"], true, 3 * GB),
        demo_idx_sized(&category_idx, &["category", "status"], false, GB),
        demo_idx_sized(&brand_idx, &["brand"], false, 2 * GB),
        demo_idx_sized(&attributes_idx, &attributes, false, 5 * GB),
        demo_idx_sized(&created_idx, &["created_at"], false, GB),
    ];
    (columns, indexes)
}

fn demo_table_schema(requested: &str, default_schema: Option<&str>) -> TableSchema {
    let (schema, name) = match requested.split_once('.') {
        Some((schema, name)) => (schema.to_string(), name.to_string()),
        None => (
            default_schema.unwrap_or("demo").to_string(),
            requested.to_string(),
        ),
    };
    let lower = name.to_ascii_lowercase();
    let (columns, indexes) = match lower.as_str() {
        "orders" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "customer_id",
                    "bigint unsigned",
                    false,
                    Some("MUL"),
                    None,
                    None,
                ),
                demo_col("total", "decimal(12,2)", false, None, None, None),
                demo_col("status", "varchar(24)", false, None, Some("new"), None),
                demo_col("created_at", "datetime", false, Some("MUL"), None, None),
                demo_col("paid_at", "datetime", true, None, None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 12 * GB),
                demo_idx_sized("idx_orders_customer", &["customer_id"], false, 18 * GB),
                demo_idx_sized("idx_orders_created", &["created_at"], false, 22 * GB),
            ],
        ),
        "customers" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col("name", "varchar(255)", false, None, None, None),
                demo_col("email", "varchar(320)", false, Some("UNI"), None, None),
                demo_col("created_at", "datetime", false, None, None, None),
            ],
            vec![
                demo_idx("PRIMARY", &["id"], true),
                demo_idx("uq_customers_email", &["email"], true),
            ],
        ),
        "products" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col("category", "varchar(64)", false, Some("MUL"), None, None),
                demo_col("name", "varchar(255)", false, None, None, None),
                demo_col("price", "decimal(10,2)", false, None, None, None),
                demo_col("created_at", "datetime", false, None, None, None),
            ],
            vec![
                demo_idx("PRIMARY", &["id"], true),
                demo_idx("idx_products_category", &["category"], false),
            ],
        ),
        "stock" => (
            vec![
                demo_col(
                    "product_id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    None,
                ),
                demo_col("qty", "int", false, None, Some("0"), None),
                demo_col("updated_at", "datetime", false, None, None, None),
            ],
            vec![demo_idx("PRIMARY", &["product_id"], true)],
        ),
        "queue" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "status",
                    "varchar(16)",
                    false,
                    Some("MUL"),
                    Some("queued"),
                    None,
                ),
                demo_col("run_after", "datetime", false, None, None, None),
                demo_col("priority", "int", false, None, Some("0"), None),
                demo_col("payload", "json", true, None, None, None),
            ],
            vec![
                demo_idx("PRIMARY", &["id"], true),
                demo_idx("idx_queue_status_priority", &["status", "priority"], false),
            ],
        ),
        "events" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "tenant_id",
                    "bigint unsigned",
                    false,
                    Some("MUL"),
                    None,
                    None,
                ),
                demo_col("event_type", "varchar(48)", false, Some("MUL"), None, None),
                demo_col("region", "varchar(16)", false, None, None, None),
                demo_col("source", "varchar(32)", false, None, None, None),
                demo_col("occurred_at", "datetime", false, Some("MUL"), None, None),
                demo_col("payload", "json", true, None, None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 24 * GB),
                demo_idx_sized(
                    "idx_events_tenant_type_time",
                    &["tenant_id", "event_type", "occurred_at"],
                    false,
                    180 * GB,
                ),
                demo_idx_sized(
                    "idx_events_cover",
                    &["tenant_id", "event_type", "region", "occurred_at", "source"],
                    false,
                    240 * GB,
                ),
            ],
        ),
        "http_requests" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col("path", "varchar(1024)", false, Some("MUL"), None, None),
                demo_col("method", "varchar(8)", false, None, None, None),
                demo_col("status", "smallint", false, Some("MUL"), None, None),
                demo_col("ts", "datetime(6)", false, Some("MUL"), None, None),
                demo_col("latency_ms", "int", false, None, None, None),
                demo_col("request_id", "char(36)", false, Some("UNI"), None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 48 * GB),
                demo_idx_sized(
                    "idx_http_requests_path_ts",
                    &["path", "ts"],
                    false,
                    260 * GB,
                ),
                demo_idx_sized(
                    "idx_http_requests_status_ts",
                    &["status", "ts"],
                    false,
                    90 * GB,
                ),
                demo_idx_sized("idx_http_requests_ts", &["ts"], false, 120 * GB),
            ],
        ),
        "documents" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "tenant_id",
                    "bigint unsigned",
                    false,
                    Some("MUL"),
                    None,
                    None,
                ),
                demo_col("title", "varchar(512)", false, None, None, None),
                demo_col("body", "longtext", false, None, None, None),
                demo_col("created_at", "datetime", false, Some("MUL"), None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 18 * GB),
                demo_idx_sized(
                    "idx_documents_tenant_created",
                    &["tenant_id", "created_at"],
                    false,
                    40 * GB,
                ),
                demo_idx_fulltext("idx_documents_body", "body", 260 * GB),
            ],
        ),
        "charges" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "customer_id",
                    "bigint unsigned",
                    false,
                    Some("MUL"),
                    None,
                    None,
                ),
                demo_col("amount", "decimal(12,2)", false, None, None, None),
                demo_col("status", "varchar(24)", false, None, None, None),
                demo_col("created_at", "datetime", false, Some("MUL"), None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 14 * GB),
                demo_idx_sized(
                    "idx_charges_customer_created",
                    &["customer_id", "created_at"],
                    false,
                    42 * GB,
                ),
            ],
        ),
        "log" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col(
                    "actor_id",
                    "bigint unsigned",
                    false,
                    Some("MUL"),
                    None,
                    None,
                ),
                demo_col("action", "varchar(64)", false, None, None, None),
                demo_col("payload", "json", true, None, None, None),
                demo_col("created_at", "datetime", false, Some("MUL"), None, None),
            ],
            vec![
                demo_idx_sized("PRIMARY", &["id"], true, 96 * GB),
                demo_idx_sized(
                    "idx_log_actor_action_time",
                    &["actor_id", "action", "created_at"],
                    false,
                    240 * GB,
                ),
                demo_idx_sized("idx_log_created", &["created_at"], false, 180 * GB),
            ],
        ),
        "tickets" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col("status", "varchar(24)", false, Some("MUL"), None, None),
                demo_col("assigned_to", "bigint unsigned", true, None, None, None),
                demo_col("created_at", "datetime", false, None, None, None),
            ],
            vec![
                demo_idx("PRIMARY", &["id"], true),
                demo_idx("idx_tickets_status", &["status"], false),
            ],
        ),
        "invoices" => (
            vec![
                demo_col(
                    "id",
                    "bigint unsigned",
                    false,
                    Some("PRI"),
                    None,
                    Some("auto_increment"),
                ),
                demo_col("status", "varchar(24)", false, Some("MUL"), None, None),
                demo_col("total", "decimal(12,2)", false, None, None, None),
                demo_col("created_at", "datetime", false, None, None, None),
                demo_col("paid_at", "datetime", true, None, None, None),
            ],
            vec![
                demo_idx("PRIMARY", &["id"], true),
                demo_idx("idx_invoices_status", &["status"], false),
            ],
        ),
        "fact_sales" => demo_wide_fact_schema(),
        "dim_product" | "dim_store" | "dim_customer" | "dim_date" | "dim_promotion"
        | "dim_channel" | "dim_region" => demo_wide_dim_schema(&lower),
        _ => {
            let idx_name = format!("idx_{}_created_at", lower.replace(['.', '-'], "_"));
            (
                vec![
                    demo_col(
                        "id",
                        "bigint unsigned",
                        false,
                        Some("PRI"),
                        None,
                        Some("auto_increment"),
                    ),
                    demo_col("name", "varchar(255)", false, None, None, None),
                    demo_col("status", "varchar(32)", false, None, None, None),
                    demo_col("created_at", "datetime", false, Some("MUL"), None, None),
                ],
                vec![
                    demo_idx("PRIMARY", &["id"], true),
                    demo_idx(&idx_name, &["created_at"], false),
                ],
            )
        }
    };

    let seed = lower
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    let default_rows = 1_000 + seed % 2_000_000;
    let default_size = default_rows * 128 + 16_384;
    let (mut row_estimate, mut size_bytes) = match lower.as_str() {
        "events" => (1_200_000_000, 900 * GB),
        "http_requests" => (2_400_000_000, 1_400 * GB),
        "documents" => (850_000_000, 700 * GB),
        "charges" => (620_000_000, 140 * GB),
        "log" => (5_000_000_000, 2_100 * GB),
        "orders" => (480_000_000, 180 * GB),
        "fact_sales" => (8_400_000_000, 4_800 * GB),
        _ => (default_rows, default_size),
    };
    if lower.starts_with("dim_") {
        row_estimate = 5_000_000;
        size_bytes = 12 * GB;
    }

    TableSchema {
        schema,
        name,
        kind: Some("InnoDB".to_string()),
        row_estimate: Some(row_estimate),
        size_bytes: Some(size_bytes),
        columns,
        indexes,
        note: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_schemas_are_positionally_aligned() {
        let mut source = DemoSource::new();
        let schemas = source
            .fetch_table_schemas(
                &["shop.orders".into(), "shop.customers".into()],
                Some("shop"),
            )
            .unwrap();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0].qualified_name(), "shop.orders");
        assert_eq!(schemas[1].qualified_name(), "shop.customers");
        assert!(schemas[0].columns.iter().any(|c| c.name == "customer_id"));
        assert!(schemas[0].indexes.iter().any(|i| i.name == "PRIMARY"));
        assert!(schemas[1].indexes.iter().any(|i| i.unique));
    }

    #[test]
    fn demo_explain_accepts_select_and_rejects_ddl() {
        let mut source = DemoSource::new();
        let rows = source.fetch_queries().unwrap().rows;
        let select = rows
            .iter()
            .find(|r| r.query.starts_with("SELECT"))
            .cloned()
            .unwrap();
        let report = source.explain_query(&select).unwrap();
        assert!(!report.lines.is_empty());
        assert!(report.note.as_deref().unwrap().contains("Demo plan"));
        assert!(report.cost_basis.is_some());
        assert!(
            report.nodes.len() >= 4,
            "short demo plans should have several cost nodes: {:?}",
            report.lines
        );
        assert!(report.hotspots(4).len() >= 4);

        let alter = rows
            .iter()
            .find(|r| r.query.starts_with("ALTER"))
            .cloned()
            .unwrap();
        assert!(source.explain_query(&alter).is_err());
    }

    #[test]
    fn long_demo_plan_has_estimated_cost_breakdown() {
        let mut source = DemoSource::new();
        let rows = source.fetch_queries().unwrap().rows;
        let long = rows
            .iter()
            .find(|row| row.query.contains("warehouse.fact_sales"))
            .cloned()
            .unwrap();
        let report = source.explain_query(&long).unwrap();
        assert!(report.lines.len() > 80);
        assert!(report.cost_basis.is_some());
        assert!(report.hotspots(5).len() >= 2);
        assert!(
            report
                .nodes
                .iter()
                .filter(|node| node.percent.is_some())
                .count()
                > 10
        );
        assert!(
            report
                .hotspots(3)
                .iter()
                .all(|node| node.label.contains("Scan on")),
            "table scans should be the demo's top cost contributors"
        );
        assert!(report.note.as_deref().unwrap().contains("Demo plan"));
    }

    #[test]
    fn demo_has_large_tables_and_large_indexes() {
        let mut source = DemoSource::new();
        let schemas = source
            .fetch_table_schemas(
                &[
                    "analytics.events".into(),
                    "logs.http_requests".into(),
                    "search.documents".into(),
                ],
                None,
            )
            .unwrap();
        let events = &schemas[0];
        assert!(events.row_estimate.unwrap() > 1_000_000_000);
        assert!(events.size_bytes.unwrap() > 500 * GB);
        assert!(events.columns.len() >= 6);
        assert!(
            events
                .indexes
                .iter()
                .any(|i| i.size_bytes.unwrap_or(0) > 100 * GB && i.columns.len() >= 3),
            "expected a large composite index: {:?}",
            events.indexes
        );
        assert!(schemas[1].row_estimate.unwrap() > 2_000_000_000);
        assert!(
            schemas[1]
                .indexes
                .iter()
                .any(|i| i.size_bytes.unwrap_or(0) > 200 * GB)
        );
        assert!(
            schemas[2]
                .indexes
                .iter()
                .any(|i| i.kind.as_deref() == Some("FULLTEXT"))
        );
    }

    #[test]
    fn demo_plan_filter_reflects_the_query() {
        let mut source = DemoSource::new();
        let rows = source.fetch_queries().unwrap().rows;
        let payments = rows
            .iter()
            .find(|r| r.query.contains("payments.charges"))
            .cloned()
            .unwrap();
        let report = source.explain_query(&payments).unwrap();
        assert!(
            report.lines.iter().any(|l| l.contains("customer_id = 1")),
            "synthetic Filter should be derived from the real WHERE clause: {:?}",
            report.lines
        );
        assert!(
            !report.warnings.iter().any(|w| w.contains("function call")),
            "plain equality predicates must not produce a function warning: {:?}",
            report.warnings
        );
    }

    #[test]
    fn demo_counters_never_decrease_and_some_grow() {
        let mut source = DemoSource::new();
        let first = source.fetch_queries().unwrap().rows;
        std::thread::sleep(std::time::Duration::from_millis(400));
        let second = source.fetch_queries().unwrap().rows;
        assert_eq!(first.len(), second.len());
        for (a, b) in first.iter().zip(&second) {
            assert_eq!(a.digest, b.digest);
            assert!(b.calls >= a.calls && b.total_time_ms >= a.total_time_ms);
        }
        assert!(second.iter().zip(&first).any(|(b, a)| b.calls > a.calls));
    }

    #[test]
    fn demo_explain_for_history_rejects_dml_and_sets_demo_source() {
        let mut source = DemoSource::new();
        let dml = QueryRow {
            digest: "dml".into(),
            query: "DELETE FROM orders WHERE id = ?".into(),
            ..Default::default()
        };
        assert!(source.explain_for_history(&dml).is_err());

        let select = QueryRow {
            digest: "sel".into(),
            query: "SELECT id FROM orders WHERE id = ?".into(),
            ..Default::default()
        };
        let report = source.explain_for_history(&select).unwrap();
        assert_eq!(report.plan_source, PlanSource::Demo);
    }
}
