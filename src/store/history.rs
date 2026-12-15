//! Query performance history and structural plan versions stored inside the
//! unified [`Store`] SQLite database.
//!
//! Only normalized digest text, aggregated numeric counter segments, and
//! literal-free structural plan signatures are stored on disk — never raw
//! `QUERY_SAMPLE_TEXT` literals or connection credentials.

use super::Store;
use anyhow::{Context, Result};
use qprof_core::history::{
    ActiveSegment, DeltaOutcome, DigestIdentity, MAX_COALESCE_GAP_SECS, MetricSegment,
    PlanSignature, PlanSource, PlanVersion, RawCounters, SegmentKind, diff_counters,
    diff_signatures, should_merge_segment,
};
use qprof_core::model::{Engine, QueryRow};
use qprof_db::demo::DemoHistorySeed;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

const SEGMENT_COLUMNS: &str = "id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
    calls, time_ms, rows_examined, rows_sent, no_index_used,
    tmp_disk_tables, sort_merge_passes, shared_blks_hit,
    shared_blks_read, temp_blks_written, anchor_mean_ms,
    anchor_work_per_call";

/// Summary of what a single TUI refresh scheduled for follow-up.
#[derive(Debug, Default, Clone)]
pub struct RefreshRecordResult {
    /// Watched queries that are due for a background EXPLAIN check (either a
    /// new metric segment just started, no plan exists yet, or
    /// `plan_check_secs` elapsed since the last check), ordered with
    /// regime-changed queries first. Elements are `(query_id, index_in_rows)`.
    pub plan_check_candidates: Vec<(i64, usize)>,
}

/// Outcome of recording a structural plan signature for a query.
#[derive(Debug, Clone)]
pub enum PlanRecordOutcome {
    Unchanged,
    Initial,
    Changed(PlanVersion),
}

/// Summary row displayed on the History tab.
#[derive(Debug, Clone)]
pub struct TrackedQuerySummary {
    pub query_id: i64,
    pub identity: DigestIdentity,
    pub digest_text: String,
    pub watched: bool,
    pub segment_count: usize,
    pub plan_count: usize,
    pub latest_mean_ms: Option<f64>,
    pub prev_mean_ms: Option<f64>,
    pub latest_rows_exam_per_call: Option<f64>,
    pub latest_blocks_per_call: Option<f64>,
    pub last_plan_at: Option<i64>,
    /// Mean latency values across active segments in chronological order for
    /// rendering an inline sparkline.
    pub sparkline_means: Vec<f64>,
}

/// Full history payload loaded for the Query History & Graph popup.
#[derive(Debug, Clone)]
pub struct QueryHistory {
    pub identity: DigestIdentity,
    pub digest_text: String,
    pub watched: bool,
    pub segments: Vec<MetricSegment>,
    pub plans: Vec<PlanVersion>,
}

/// Counts of history rows removed by [`Store::clear_history`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryClearStats {
    pub targets: usize,
    pub queries: usize,
    pub segments: usize,
    pub plans: usize,
    pub compacted: bool,
}

struct StoredQueryRow {
    id: i64,
    watched: bool,
    last_raw: Option<RawCounters>,
    last_plan_check_at: Option<i64>,
}

impl Store {
    pub fn ensure_target(
        &self,
        target_key: &str,
        engine: Option<Engine>,
        label: &str,
        now_ts: i64,
    ) -> Result<i64> {
        let conn = self.history_conn();
        let engine_id = engine.map(Engine::id);
        let id: i64 = conn.query_row(
            "INSERT INTO targets (target_key, engine, label, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(target_key) DO UPDATE SET
               engine = COALESCE(excluded.engine, targets.engine),
               label  = excluded.label
             RETURNING id",
            params![target_key, engine_id, label, now_ts],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    pub fn find_query_id(
        &self,
        target_id: i64,
        identity: &DigestIdentity,
    ) -> Result<Option<i64>> {
        let id = self
            .history_conn()
            .query_row(
                "SELECT id FROM tracked_queries
                 WHERE target_id = ?1 AND digest = ?2
                   AND schema_name = ?3 AND db_name = ?4 AND user_name = ?5",
                params![
                    target_id,
                    identity.digest,
                    identity.schema.as_deref().unwrap_or(""),
                    identity.database.as_deref().unwrap_or(""),
                    identity.user.as_deref().unwrap_or(""),
                ],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Ensure a `tracked_queries` row exists for `row` and return its id.
    /// Never persists `row.sample_query`.
    pub fn ensure_query(&self, target_id: i64, row: &QueryRow, now_ts: i64) -> Result<i64> {
        let conn = self.history_conn();
        let schema = row.schema.as_deref().unwrap_or("");
        let db = row.database.as_deref().unwrap_or("");
        let user = row.user.as_deref().unwrap_or("");
        let id: i64 = conn.query_row(
            "INSERT INTO tracked_queries
                (target_id, digest, schema_name, db_name, user_name, digest_text,
                 watched, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)
             ON CONFLICT(target_id, digest, schema_name, db_name, user_name) DO UPDATE SET
                digest_text = excluded.digest_text,
                updated_at  = excluded.updated_at
             RETURNING id",
            params![target_id, row.digest, schema, db, user, row.query, now_ts],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    pub fn set_watched(
        &self,
        target_id: i64,
        row: &QueryRow,
        watched: bool,
        now_ts: i64,
    ) -> Result<i64> {
        let conn = self.history_conn();
        let schema = row.schema.as_deref().unwrap_or("");
        let db = row.database.as_deref().unwrap_or("");
        let user = row.user.as_deref().unwrap_or("");
        let id: i64 = conn.query_row(
            "INSERT INTO tracked_queries
                (target_id, digest, schema_name, db_name, user_name, digest_text,
                 watched, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(target_id, digest, schema_name, db_name, user_name) DO UPDATE SET
                digest_text = excluded.digest_text,
                watched     = excluded.watched,
                updated_at  = excluded.updated_at
             RETURNING id",
            params![
                target_id,
                row.digest,
                schema,
                db,
                user,
                row.query,
                i64::from(watched),
                now_ts,
            ],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    pub fn set_watched_by_id(&self, query_id: i64, watched: bool, now_ts: i64) -> Result<()> {
        self.history_conn().execute(
            "UPDATE tracked_queries SET watched = ?1, updated_at = ?2 WHERE id = ?3",
            params![i64::from(watched), now_ts, query_id],
        )?;
        Ok(())
    }

    /// Record a batch of freshly fetched `QueryRow`s in one SQLite transaction,
    /// coalescing steady-state intervals into exact weighted-mean segments and
    /// splitting whenever metrics change meaningfully or a reset occurs.
    pub fn record_refresh(
        &mut self,
        target_id: i64,
        rows: &[QueryRow],
        now_ts: i64,
        plan_check_secs: i64,
    ) -> Result<RefreshRecordResult> {
        let tx = self
            .history_conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut prioritized_candidates: Vec<(i64, usize, bool)> = Vec::new();

        for (idx, row) in rows.iter().enumerate() {
            if row.digest.trim().is_empty() {
                continue;
            }
            let curr = RawCounters::from_row(row, now_ts);
            let existing = load_stored_query(&tx, target_id, row)?;
            let Some(stored) = existing else {
                insert_query_with_baseline(&tx, target_id, row, &curr)?;
                continue;
            };

            let mut regime_changed = false;
            let mut active_now = false;

            if let Some(prev) = stored.last_raw {
                // Ignore stale or clock-skewed snapshots older than the stored
                // baseline so out-of-order writers / NTP step-backs never emit
                // phantom resets or inverted segments.
                if now_ts < prev.captured_at {
                    continue;
                }
                // After an unobserved gap longer than MAX_COALESCE_GAP_SECS
                // (e.g. app closed overnight, network partition, or top-N
                // eviction), re-baseline `last_raw` rather than smearing an
                // hours-long delta into a flat segment with misleading rates.
                if now_ts.saturating_sub(prev.captured_at) > MAX_COALESCE_GAP_SECS {
                    update_last_raw(&tx, stored.id, row, &curr)?;
                    if curr.calls != prev.calls {
                        active_now = true;
                    }
                } else {
                    match diff_counters(&prev, &curr) {
                        DeltaOutcome::Idle => {
                            update_last_raw(&tx, stored.id, row, &curr)?;
                        }
                        DeltaOutcome::Reset => {
                            insert_segment(&tx, stored.id, &MetricSegment::reset_marker(now_ts))?;
                            update_last_raw(&tx, stored.id, row, &curr)?;
                            regime_changed = true;
                        }
                        DeltaOutcome::Active(delta) => {
                            active_now = true;
                            let latest_seg = load_latest_segment(&tx, stored.id)?;
                            let latest_plan_ts: Option<i64> = tx
                                .query_row(
                                    "SELECT MAX(captured_at) FROM plan_versions WHERE query_id = ?1",
                                    params![stored.id],
                                    |r| r.get(0),
                                )
                                .optional()?
                                .flatten();

                            if let Some(mut open) = latest_seg {
                                let plan_changed_since = latest_plan_ts
                                    .is_some_and(|pt| pt > open.started_at && pt >= open.ended_at);
                                if should_merge_segment(&open, &delta, now_ts, plan_changed_since) {
                                    open.merge_delta(&delta, now_ts);
                                    update_segment(&tx, &open)?;
                                } else {
                                    let seg =
                                        MetricSegment::from_delta(prev.captured_at, now_ts, &delta);
                                    insert_segment(&tx, stored.id, &seg)?;
                                    regime_changed = true;
                                }
                            } else {
                                let seg =
                                    MetricSegment::from_delta(prev.captured_at, now_ts, &delta);
                                insert_segment(&tx, stored.id, &seg)?;
                                regime_changed = true;
                            }
                            update_last_raw(&tx, stored.id, row, &curr)?;
                        }
                    }
                }
            } else {
                update_last_raw(&tx, stored.id, row, &curr)?;
            }

            if stored.watched {
                let due_for_check = match stored.last_plan_check_at {
                    None => true,
                    Some(_) if regime_changed => true,
                    Some(last) if active_now && now_ts - last >= plan_check_secs => true,
                    _ => false,
                };
                if due_for_check {
                    prioritized_candidates.push((stored.id, idx, regime_changed));
                }
            }
        }

        tx.commit()?;
        // Prioritize queries whose metric regime just shifted so their plan is
        // checked first.
        prioritized_candidates.sort_by_key(|(_, _, changed)| !*changed);
        Ok(RefreshRecordResult {
            plan_check_candidates: prioritized_candidates
                .into_iter()
                .map(|(id, idx, _)| (id, idx))
                .collect(),
        })
    }

    /// Persist a structural plan atomically in a `BEGIN IMMEDIATE` transaction
    /// only if its hash differs from the most recent stored version for
    /// `query_id`.
    pub fn record_plan(
        &mut self,
        query_id: i64,
        signature: &PlanSignature,
        plan_source: PlanSource,
        rendered_plan: &str,
        now_ts: i64,
    ) -> Result<PlanRecordOutcome> {
        let tx = self
            .history_conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE tracked_queries SET last_plan_check_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now_ts, query_id],
        )?;

        if signature.is_empty() {
            tx.commit()?;
            return Ok(PlanRecordOutcome::Unchanged);
        }
        let plan_hash = signature.hash();
        let prev: Option<(String, String)> = tx
            .query_row(
                "SELECT plan_hash, canonical_json FROM plan_versions
                 WHERE query_id = ?1
                 ORDER BY id DESC
                 LIMIT 1",
                params![query_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        if let Some((prev_hash, _)) = &prev
            && *prev_hash == plan_hash
        {
            tx.commit()?;
            return Ok(PlanRecordOutcome::Unchanged);
        }

        let is_initial = prev.is_none();
        let diff_summary = match prev {
            Some((_, prev_json)) => serde_json::from_str::<PlanSignature>(&prev_json)
                .ok()
                .map(|old| diff_signatures(&old, signature).join("; "))
                .unwrap_or_default(),
            None => "initial plan".to_string(),
        };

        let summary = signature.summary();
        let canonical_json = serde_json::to_string(signature)?;
        let id: i64 = tx.query_row(
            "INSERT INTO plan_versions
                (query_id, plan_hash, captured_at, plan_source, summary,
                 canonical_json, rendered_plan, diff_summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             RETURNING id",
            params![
                query_id,
                plan_hash,
                now_ts,
                plan_source.id(),
                summary,
                canonical_json,
                rendered_plan,
                diff_summary,
            ],
            |r| r.get(0),
        )?;
        tx.commit()?;
        let version = PlanVersion {
            id,
            plan_hash,
            captured_at: now_ts,
            plan_source,
            summary,
            canonical_json,
            rendered_plan: rendered_plan.to_string(),
            diff_summary,
        };
        if is_initial {
            Ok(PlanRecordOutcome::Initial)
        } else {
            Ok(PlanRecordOutcome::Changed(version))
        }
    }

    /// Seed synthetic multi-day history (used by `--demo` on an in-memory store).
    pub fn seed_demo(
        &mut self,
        target_id: i64,
        seeds: &[DemoHistorySeed],
        now_ts: i64,
    ) -> Result<()> {
        let tx = self
            .history_conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for seed in seeds {
            let schema = seed.identity.schema.as_deref().unwrap_or("");
            let db = seed.identity.database.as_deref().unwrap_or("");
            let user = seed.identity.user.as_deref().unwrap_or("");
            tx.execute(
                "INSERT INTO tracked_queries
                    (target_id, digest, schema_name, db_name, user_name, digest_text,
                     watched, last_plan_check_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8)
                 ON CONFLICT(target_id, digest, schema_name, db_name, user_name) DO UPDATE SET
                    watched = excluded.watched,
                    updated_at = excluded.updated_at",
                params![
                    target_id,
                    seed.identity.digest,
                    schema,
                    db,
                    user,
                    seed.digest_text,
                    i64::from(seed.watched),
                    now_ts,
                ],
            )?;
            let query_id: i64 = tx.query_row(
                "SELECT id FROM tracked_queries
                 WHERE target_id = ?1 AND digest = ?2
                   AND schema_name = ?3 AND db_name = ?4 AND user_name = ?5",
                params![target_id, seed.identity.digest, schema, db, user],
                |r| r.get(0),
            )?;
            for seg in &seed.segments {
                insert_segment(&tx, query_id, seg)?;
            }
            let mut prev_sig: Option<&PlanSignature> = None;
            for (captured_at, sig, source, rendered) in &seed.plans {
                let diff_summary = match prev_sig {
                    Some(old) => diff_signatures(old, sig).join("; "),
                    None => "initial plan".to_string(),
                };
                tx.execute(
                    "INSERT INTO plan_versions
                        (query_id, plan_hash, captured_at, plan_source, summary,
                         canonical_json, rendered_plan, diff_summary)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        query_id,
                        sig.hash(),
                        captured_at,
                        source.id(),
                        sig.summary(),
                        serde_json::to_string(sig)?,
                        rendered,
                        diff_summary,
                    ],
                )?;
                prev_sig = Some(sig);
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// List all queries for `target_id` that are watched or have recorded
    /// metric segments / plan versions.
    pub fn list_summaries(&self, target_id: i64) -> Result<Vec<TrackedQuerySummary>> {
        with_read_snapshot(self.history_conn(), |conn| {
            let mut stmt = conn.prepare(
                "SELECT q.id, q.digest, q.schema_name, q.db_name, q.user_name,
                        q.digest_text, q.watched,
                        (SELECT COUNT(*) FROM metric_segments s WHERE s.query_id = q.id AND s.is_reset = 0) AS seg_cnt,
                        (SELECT COUNT(*) FROM plan_versions p WHERE p.query_id = q.id) AS plan_cnt,
                        (SELECT MAX(captured_at) FROM plan_versions p WHERE p.query_id = q.id) AS last_plan_at
                 FROM tracked_queries q
                 WHERE q.target_id = ?1
                   AND (q.watched = 1
                        OR EXISTS (SELECT 1 FROM metric_segments s WHERE s.query_id = q.id)
                        OR EXISTS (SELECT 1 FROM plan_versions p WHERE p.query_id = q.id))
                 ORDER BY q.watched DESC,
                          (CASE WHEN plan_cnt > 1 THEN 1 ELSE 0 END) DESC,
                          (CASE WHEN seg_cnt > 1 THEN 1 ELSE 0 END) DESC,
                          q.updated_at DESC",
            )?;

            let base_rows = stmt
                .query_map(params![target_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        DigestIdentity {
                            digest: r.get(1)?,
                            schema: non_empty(r.get(2)?),
                            database: non_empty(r.get(3)?),
                            user: non_empty(r.get(4)?),
                        },
                        r.get::<_, String>(5)?,
                        r.get::<_, i64>(6)? != 0,
                        r.get::<_, i64>(7)?.max(0) as usize,
                        r.get::<_, i64>(8)?.max(0) as usize,
                        r.get::<_, Option<i64>>(9)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut seg_stmt = conn.prepare(
                "SELECT calls, time_ms, rows_examined, shared_blks_hit, shared_blks_read
                 FROM metric_segments
                 WHERE query_id = ?1 AND is_reset = 0 AND calls > 0
                 ORDER BY started_at ASC, id ASC",
            )?;

            let mut out = Vec::with_capacity(base_rows.len());
            for (
                query_id,
                identity,
                digest_text,
                watched,
                segment_count,
                plan_count,
                last_plan_at,
            ) in base_rows
            {
                let mut sparkline_means = Vec::new();
                let mut latest_rows_exam_per_call = None;
                let mut latest_blocks_per_call = None;
                let segs = seg_stmt.query_map(params![query_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as u64,
                        r.get::<_, f64>(1)?,
                        opt_u64(r.get::<_, Option<i64>>(2)?),
                        opt_u64(r.get::<_, Option<i64>>(3)?),
                        opt_u64(r.get::<_, Option<i64>>(4)?),
                    ))
                })?;
                for seg in segs {
                    let (calls, time_ms, rows_exam, hit, read) = seg?;
                    if calls > 0 {
                        sparkline_means.push(time_ms / calls as f64);
                        latest_rows_exam_per_call = rows_exam.map(|v| v as f64 / calls as f64);
                        latest_blocks_per_call = match (hit, read) {
                            (Some(h), Some(rd)) => Some(h.saturating_add(rd) as f64 / calls as f64),
                            _ => None,
                        };
                    }
                }
                let latest_mean_ms = sparkline_means.last().copied();
                let prev_mean_ms = sparkline_means
                    .len()
                    .checked_sub(2)
                    .map(|i| sparkline_means[i]);

                out.push(TrackedQuerySummary {
                    query_id,
                    identity,
                    digest_text,
                    watched,
                    segment_count,
                    plan_count,
                    latest_mean_ms,
                    prev_mean_ms,
                    latest_rows_exam_per_call,
                    latest_blocks_per_call,
                    last_plan_at,
                    sparkline_means,
                });
            }
            Ok(out)
        })
    }

    /// Load segments and plan versions for one query, optionally filtered to
    /// entries at or after `since_ts`.
    pub fn load_history(
        &self,
        query_id: i64,
        since_ts: Option<i64>,
    ) -> Result<Option<QueryHistory>> {
        with_read_snapshot(self.history_conn(), |conn| {
            let info: Option<(DigestIdentity, String, bool)> = conn
                .query_row(
                    "SELECT digest, schema_name, db_name, user_name, digest_text, watched
                     FROM tracked_queries WHERE id = ?1",
                    params![query_id],
                    |r| {
                        Ok((
                            DigestIdentity {
                                digest: r.get(0)?,
                                schema: non_empty(r.get(1)?),
                                database: non_empty(r.get(2)?),
                                user: non_empty(r.get(3)?),
                            },
                            r.get(4)?,
                            r.get::<_, i64>(5)? != 0,
                        ))
                    },
                )
                .optional()?;
            let Some((identity, digest_text, watched)) = info else {
                return Ok(None);
            };

            let mut seg_stmt = conn.prepare(&format!(
                "SELECT {SEGMENT_COLUMNS}
                 FROM metric_segments
                 WHERE query_id = ?1 AND (?2 IS NULL OR ended_at >= ?2)
                 ORDER BY started_at ASC, id ASC"
            ))?;
            let segments = seg_stmt
                .query_map(params![query_id, since_ts], map_segment)?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut plan_stmt = conn.prepare(
                "SELECT id, plan_hash, captured_at, plan_source, summary,
                        canonical_json, rendered_plan, diff_summary
                 FROM plan_versions
                 WHERE query_id = ?1 AND (?2 IS NULL OR captured_at >= ?2)
                 ORDER BY captured_at ASC, id ASC",
            )?;
            let plans = plan_stmt
                .query_map(params![query_id, since_ts], map_plan)?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            Ok(Some(QueryHistory {
                identity,
                digest_text,
                watched,
                segments,
                plans,
            }))
        })
    }

    /// Delete recorded segments and plan versions for a query (and unwatch it).
    pub fn delete_query_history(&self, query_id: i64) -> Result<()> {
        self.history_conn().execute(
            "DELETE FROM tracked_queries WHERE id = ?1",
            params![query_id],
        )?;
        Ok(())
    }

    /// Prune metric segments older than `retention_days`, old non-latest plan
    /// versions (keeping the latest plan version for any query that still has
    /// segments or is watched), and stale unwatched queries with no remaining
    /// data, all inside one `BEGIN IMMEDIATE` transaction.
    pub fn prune_older_than(&mut self, retention_days: u32, now_ts: i64) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = now_ts - i64::from(retention_days) * 86_400;
        let tx = self
            .history_conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed_segments = tx.execute(
            "DELETE FROM metric_segments WHERE ended_at < ?1",
            params![cutoff],
        )?;
        // Prune expired plan versions while keeping the latest plan for any
        // query that is still watched or still has active metric segments.
        tx.execute(
            "DELETE FROM plan_versions
             WHERE captured_at < ?1
               AND NOT (
                   id = (
                       SELECT MAX(p2.id)
                       FROM plan_versions p2
                       WHERE p2.query_id = plan_versions.query_id
                   )
                   AND EXISTS (
                       SELECT 1 FROM tracked_queries q
                       WHERE q.id = plan_versions.query_id
                         AND (
                             q.watched = 1
                             OR EXISTS (SELECT 1 FROM metric_segments ms WHERE ms.query_id = q.id)
                         )
                   )
               )",
            params![cutoff],
        )?;
        // Remove stale, unwatched queries that have no remaining segments or plans.
        tx.execute(
            "DELETE FROM tracked_queries
             WHERE watched = 0
               AND updated_at < ?1
               AND NOT EXISTS (SELECT 1 FROM metric_segments ms WHERE ms.query_id = tracked_queries.id)
               AND NOT EXISTS (SELECT 1 FROM plan_versions pv WHERE pv.query_id = tracked_queries.id)",
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(removed_segments)
    }

    /// Delete recorded query performance history (targets, tracked queries,
    /// metric segments, and plan versions) while leaving `saved_views` intact,
    /// then best-effort `VACUUM` to reclaim disk space. When `target_key` is
    /// `Some`, only that target's history is removed.
    pub fn clear_history(&mut self, target_key: Option<&str>) -> Result<HistoryClearStats> {
        let mut stats = {
            let conn = self.history_conn_mut();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stats = match target_key {
                Some(key) => {
                    let target_id: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM targets WHERE target_key = ?1",
                            params![key],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let Some(target_id) = target_id else {
                        return Ok(HistoryClearStats::default());
                    };
                    let queries = count_rows(
                        &tx,
                        "SELECT COUNT(*) FROM tracked_queries WHERE target_id = ?1",
                        params![target_id],
                    )?;
                    let segments = count_rows(
                        &tx,
                        "SELECT COUNT(*) FROM metric_segments ms
                         JOIN tracked_queries q ON q.id = ms.query_id
                         WHERE q.target_id = ?1",
                        params![target_id],
                    )?;
                    let plans = count_rows(
                        &tx,
                        "SELECT COUNT(*) FROM plan_versions pv
                         JOIN tracked_queries q ON q.id = pv.query_id
                         WHERE q.target_id = ?1",
                        params![target_id],
                    )?;
                    tx.execute("DELETE FROM targets WHERE id = ?1", params![target_id])?;
                    HistoryClearStats {
                        targets: 1,
                        queries,
                        segments,
                        plans,
                        compacted: false,
                    }
                }
                None => {
                    let targets = count_rows(&tx, "SELECT COUNT(*) FROM targets", [])?;
                    let queries = count_rows(&tx, "SELECT COUNT(*) FROM tracked_queries", [])?;
                    let segments = count_rows(&tx, "SELECT COUNT(*) FROM metric_segments", [])?;
                    let plans = count_rows(&tx, "SELECT COUNT(*) FROM plan_versions", [])?;
                    tx.execute("DELETE FROM targets", [])?;
                    HistoryClearStats {
                        targets,
                        queries,
                        segments,
                        plans,
                        compacted: false,
                    }
                }
            };
            tx.commit()?;
            stats
        };

        if stats.targets > 0 {
            match self.history_conn().execute_batch("VACUUM;") {
                Ok(()) => stats.compacted = true,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    // Deletion already committed; skip compaction rather than
                    // failing with a misleading error while another qprof
                    // instance holds a read lock.
                    stats.compacted = false;
                }
                Err(err) => {
                    return Err(err).context("compacting SQLite database after clearing history");
                }
            }
        }
        Ok(stats)
    }
}

fn count_rows<P: rusqlite::Params>(tx: &Transaction<'_>, sql: &str, params: P) -> Result<usize> {
    let count: i64 = tx.query_row(sql, params, |r| r.get(0))?;
    Ok(count.max(0) as usize)
}

pub(super) fn init_history_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS targets (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             target_key TEXT NOT NULL UNIQUE,
             engine     TEXT,
             label      TEXT NOT NULL,
             created_at INTEGER NOT NULL
         );

         CREATE TABLE IF NOT EXISTS tracked_queries (
             id                     INTEGER PRIMARY KEY AUTOINCREMENT,
             target_id              INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
             digest                 TEXT NOT NULL,
             schema_name            TEXT NOT NULL DEFAULT '',
             db_name                TEXT NOT NULL DEFAULT '',
             user_name              TEXT NOT NULL DEFAULT '',
             digest_text            TEXT NOT NULL,
             watched                INTEGER NOT NULL DEFAULT 0,
             last_raw_at            INTEGER,
             last_calls             INTEGER,
             last_time_ms           REAL,
             last_rows_examined     INTEGER,
             last_rows_sent         INTEGER,
             last_no_index_used     INTEGER,
             last_tmp_disk_tables   INTEGER,
             last_sort_merge_passes INTEGER,
             last_shared_blks_hit   INTEGER,
             last_shared_blks_read  INTEGER,
             last_temp_blks_written INTEGER,
             last_plan_check_at     INTEGER,
             created_at             INTEGER NOT NULL,
             updated_at             INTEGER NOT NULL,
             UNIQUE(target_id, digest, schema_name, db_name, user_name)
         );

         CREATE TABLE IF NOT EXISTS metric_segments (
             id                   INTEGER PRIMARY KEY AUTOINCREMENT,
             query_id             INTEGER NOT NULL REFERENCES tracked_queries(id) ON DELETE CASCADE,
             started_at           INTEGER NOT NULL,
             ended_at             INTEGER NOT NULL CHECK (ended_at >= started_at),
             is_reset             INTEGER NOT NULL DEFAULT 0,
             sample_count         INTEGER NOT NULL CHECK (sample_count >= 0),
             elapsed_secs         REAL NOT NULL,
             calls                INTEGER NOT NULL CHECK (calls >= 0),
             time_ms              REAL NOT NULL,
             rows_examined        INTEGER,
             rows_sent            INTEGER,
             no_index_used        INTEGER,
             tmp_disk_tables      INTEGER,
             sort_merge_passes    INTEGER,
             shared_blks_hit      INTEGER,
             shared_blks_read     INTEGER,
             temp_blks_written    INTEGER,
             anchor_mean_ms       REAL NOT NULL,
             anchor_work_per_call REAL
         );
         CREATE INDEX IF NOT EXISTS idx_segments_query_time
             ON metric_segments(query_id, started_at);
         CREATE INDEX IF NOT EXISTS idx_segments_ended_at
             ON metric_segments(ended_at);

         CREATE TABLE IF NOT EXISTS plan_versions (
             id             INTEGER PRIMARY KEY AUTOINCREMENT,
             query_id       INTEGER NOT NULL REFERENCES tracked_queries(id) ON DELETE CASCADE,
             plan_hash      TEXT NOT NULL,
             captured_at    INTEGER NOT NULL,
             plan_source    TEXT NOT NULL,
             summary        TEXT NOT NULL,
             canonical_json TEXT NOT NULL,
             rendered_plan  TEXT NOT NULL,
             diff_summary   TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_plans_query_time
             ON plan_versions(query_id, captured_at);",
    )
    .context("initializing history database schema")?;
    Ok(())
}

/// Migrate a schema v1 database to v2 by rebuilding `metric_segments` with
/// `CHECK` constraints (`calls >= 0`, `sample_count >= 0`, `ended_at >= started_at`),
/// clamping any pre-existing out-of-range rows while preserving all history.
pub(super) fn migrate_v1_to_v2(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE metric_segments_v2 (
             id                   INTEGER PRIMARY KEY AUTOINCREMENT,
             query_id             INTEGER NOT NULL REFERENCES tracked_queries(id) ON DELETE CASCADE,
             started_at           INTEGER NOT NULL,
             ended_at             INTEGER NOT NULL CHECK (ended_at >= started_at),
             is_reset             INTEGER NOT NULL DEFAULT 0,
             sample_count         INTEGER NOT NULL CHECK (sample_count >= 0),
             elapsed_secs         REAL NOT NULL,
             calls                INTEGER NOT NULL CHECK (calls >= 0),
             time_ms              REAL NOT NULL,
             rows_examined        INTEGER,
             rows_sent            INTEGER,
             no_index_used        INTEGER,
             tmp_disk_tables      INTEGER,
             sort_merge_passes    INTEGER,
             shared_blks_hit      INTEGER,
             shared_blks_read     INTEGER,
             temp_blks_written    INTEGER,
             anchor_mean_ms       REAL NOT NULL,
             anchor_work_per_call REAL
         );
         INSERT INTO metric_segments_v2
             (id, query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
              calls, time_ms, rows_examined, rows_sent, no_index_used,
              tmp_disk_tables, sort_merge_passes, shared_blks_hit,
              shared_blks_read, temp_blks_written, anchor_mean_ms, anchor_work_per_call)
         SELECT
             id, query_id, started_at,
             CASE WHEN ended_at < started_at THEN started_at ELSE ended_at END,
             is_reset,
             CASE WHEN sample_count < 0 THEN 0 ELSE sample_count END,
             elapsed_secs,
             CASE WHEN calls < 0 THEN 0 ELSE calls END,
             time_ms, rows_examined, rows_sent, no_index_used,
             tmp_disk_tables, sort_merge_passes, shared_blks_hit,
             shared_blks_read, temp_blks_written, anchor_mean_ms, anchor_work_per_call
         FROM metric_segments;
         DROP TABLE metric_segments;
         ALTER TABLE metric_segments_v2 RENAME TO metric_segments;
         CREATE INDEX IF NOT EXISTS idx_segments_query_time
             ON metric_segments(query_id, started_at);
         CREATE INDEX IF NOT EXISTS idx_segments_ended_at
             ON metric_segments(ended_at);",
    )
    .context("migrating metric_segments to schema v2")?;
    Ok(())
}

/// Run multiple read queries inside a single SQLite read snapshot so concurrent
/// writers in another process cannot produce torn multi-query results.
fn with_read_snapshot<T, F>(conn: &Connection, f: F) -> Result<T>
where
    F: FnOnce(&Connection) -> Result<T>,
{
    conn.execute_batch("SAVEPOINT qprof_read;")?;
    match f(conn) {
        Ok(val) => {
            conn.execute_batch("RELEASE SAVEPOINT qprof_read;")?;
            Ok(val)
        }
        Err(err) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT qprof_read; RELEASE SAVEPOINT qprof_read;",
            );
            Err(err)
        }
    }
}

fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

fn opt_u64(v: Option<i64>) -> Option<u64> {
    v.map(|n| n.max(0) as u64)
}

fn to_opt_i64(v: Option<u64>) -> Option<i64> {
    v.map(|n| n.min(i64::MAX as u64) as i64)
}

fn load_stored_query(
    tx: &Transaction<'_>,
    target_id: i64,
    row: &QueryRow,
) -> Result<Option<StoredQueryRow>> {
    let schema = row.schema.as_deref().unwrap_or("");
    let db = row.database.as_deref().unwrap_or("");
    let user = row.user.as_deref().unwrap_or("");
    let res = tx
        .query_row(
            "SELECT id, watched, last_raw_at, last_calls, last_time_ms,
                    last_rows_examined, last_rows_sent, last_no_index_used,
                    last_tmp_disk_tables, last_sort_merge_passes,
                    last_shared_blks_hit, last_shared_blks_read,
                    last_temp_blks_written, last_plan_check_at
             FROM tracked_queries
             WHERE target_id = ?1 AND digest = ?2
               AND schema_name = ?3 AND db_name = ?4 AND user_name = ?5",
            params![target_id, row.digest, schema, db, user],
            |r| {
                let last_raw_at: Option<i64> = r.get(2)?;
                let last_calls: Option<i64> = r.get(3)?;
                let last_time_ms: Option<f64> = r.get(4)?;
                let last_raw = match (last_raw_at, last_calls, last_time_ms) {
                    (Some(captured_at), Some(calls), Some(total_time_ms)) => Some(RawCounters {
                        captured_at,
                        calls: calls.max(0) as u64,
                        total_time_ms,
                        rows_examined: opt_u64(r.get(5)?),
                        rows_sent: opt_u64(r.get(6)?),
                        no_index_used: opt_u64(r.get(7)?),
                        tmp_disk_tables: opt_u64(r.get(8)?),
                        sort_merge_passes: opt_u64(r.get(9)?),
                        shared_blks_hit: opt_u64(r.get(10)?),
                        shared_blks_read: opt_u64(r.get(11)?),
                        temp_blks_written: opt_u64(r.get(12)?),
                    }),
                    _ => None,
                };
                Ok(StoredQueryRow {
                    id: r.get(0)?,
                    watched: r.get::<_, i64>(1)? != 0,
                    last_raw,
                    last_plan_check_at: r.get(13)?,
                })
            },
        )
        .optional()?;
    Ok(res)
}

fn insert_query_with_baseline(
    tx: &Transaction<'_>,
    target_id: i64,
    row: &QueryRow,
    curr: &RawCounters,
) -> Result<()> {
    tx.execute(
        "INSERT INTO tracked_queries
            (target_id, digest, schema_name, db_name, user_name, digest_text, watched,
             last_raw_at, last_calls, last_time_ms, last_rows_examined, last_rows_sent,
             last_no_index_used, last_tmp_disk_tables, last_sort_merge_passes,
             last_shared_blks_hit, last_shared_blks_read, last_temp_blks_written,
             created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0,
                 ?7, ?8, ?9, ?10, ?11,
                 ?12, ?13, ?14,
                 ?15, ?16, ?17,
                 ?7, ?7)",
        params![
            target_id,
            row.digest,
            row.schema.as_deref().unwrap_or(""),
            row.database.as_deref().unwrap_or(""),
            row.user.as_deref().unwrap_or(""),
            row.query,
            curr.captured_at,
            curr.calls.min(i64::MAX as u64) as i64,
            curr.total_time_ms,
            to_opt_i64(curr.rows_examined),
            to_opt_i64(curr.rows_sent),
            to_opt_i64(curr.no_index_used),
            to_opt_i64(curr.tmp_disk_tables),
            to_opt_i64(curr.sort_merge_passes),
            to_opt_i64(curr.shared_blks_hit),
            to_opt_i64(curr.shared_blks_read),
            to_opt_i64(curr.temp_blks_written),
        ],
    )?;
    Ok(())
}

fn update_last_raw(
    tx: &Transaction<'_>,
    query_id: i64,
    row: &QueryRow,
    curr: &RawCounters,
) -> Result<()> {
    tx.execute(
        "UPDATE tracked_queries SET
            digest_text            = ?1,
            last_raw_at            = ?2,
            last_calls             = ?3,
            last_time_ms           = ?4,
            last_rows_examined     = ?5,
            last_rows_sent         = ?6,
            last_no_index_used     = ?7,
            last_tmp_disk_tables   = ?8,
            last_sort_merge_passes = ?9,
            last_shared_blks_hit   = ?10,
            last_shared_blks_read  = ?11,
            last_temp_blks_written = ?12,
            updated_at             = ?2
         WHERE id = ?13",
        params![
            row.query,
            curr.captured_at,
            curr.calls.min(i64::MAX as u64) as i64,
            curr.total_time_ms,
            to_opt_i64(curr.rows_examined),
            to_opt_i64(curr.rows_sent),
            to_opt_i64(curr.no_index_used),
            to_opt_i64(curr.tmp_disk_tables),
            to_opt_i64(curr.sort_merge_passes),
            to_opt_i64(curr.shared_blks_hit),
            to_opt_i64(curr.shared_blks_read),
            to_opt_i64(curr.temp_blks_written),
            query_id,
        ],
    )?;
    Ok(())
}

fn load_latest_segment(tx: &Transaction<'_>, query_id: i64) -> Result<Option<MetricSegment>> {
    let seg = tx
        .query_row(
            &format!(
                "SELECT {SEGMENT_COLUMNS}
                 FROM metric_segments
                 WHERE query_id = ?1
                 ORDER BY id DESC
                 LIMIT 1"
            ),
            params![query_id],
            map_segment,
        )
        .optional()?;
    Ok(seg)
}

fn insert_segment(tx: &Transaction<'_>, query_id: i64, seg: &MetricSegment) -> Result<i64> {
    let (
        is_reset,
        sample_count,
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
        anchor_mean_ms,
        anchor_work_per_call,
    ) = match &seg.kind {
        SegmentKind::Active(a) => (
            0i64,
            a.sample_count.min(i64::MAX as u64) as i64,
            a.elapsed_secs,
            a.calls.min(i64::MAX as u64) as i64,
            a.time_ms,
            to_opt_i64(a.rows_examined),
            to_opt_i64(a.rows_sent),
            to_opt_i64(a.no_index_used),
            to_opt_i64(a.tmp_disk_tables),
            to_opt_i64(a.sort_merge_passes),
            to_opt_i64(a.shared_blks_hit),
            to_opt_i64(a.shared_blks_read),
            to_opt_i64(a.temp_blks_written),
            a.anchor_mean_ms,
            a.anchor_work_per_call,
        ),
        SegmentKind::Reset => (
            1i64, 0, 0.0, 0, 0.0, None, None, None, None, None, None, None, None, 0.0, None,
        ),
    };
    tx.execute(
        "INSERT INTO metric_segments
            (query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
             calls, time_ms, rows_examined, rows_sent, no_index_used,
             tmp_disk_tables, sort_merge_passes, shared_blks_hit,
             shared_blks_read, temp_blks_written, anchor_mean_ms, anchor_work_per_call)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            query_id,
            seg.started_at,
            seg.ended_at,
            is_reset,
            sample_count,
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
            anchor_mean_ms,
            anchor_work_per_call,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn update_segment(tx: &Transaction<'_>, seg: &MetricSegment) -> Result<()> {
    let Some(a) = seg.active() else {
        debug_assert!(false, "cannot update counters on a reset marker");
        return Ok(());
    };
    tx.execute(
        "UPDATE metric_segments SET
            ended_at          = ?1,
            sample_count      = ?2,
            elapsed_secs      = ?3,
            calls             = ?4,
            time_ms           = ?5,
            rows_examined     = ?6,
            rows_sent         = ?7,
            no_index_used     = ?8,
            tmp_disk_tables   = ?9,
            sort_merge_passes = ?10,
            shared_blks_hit   = ?11,
            shared_blks_read  = ?12,
            temp_blks_written = ?13
         WHERE id = ?14",
        params![
            seg.ended_at,
            a.sample_count.min(i64::MAX as u64) as i64,
            a.elapsed_secs,
            a.calls.min(i64::MAX as u64) as i64,
            a.time_ms,
            to_opt_i64(a.rows_examined),
            to_opt_i64(a.rows_sent),
            to_opt_i64(a.no_index_used),
            to_opt_i64(a.tmp_disk_tables),
            to_opt_i64(a.sort_merge_passes),
            to_opt_i64(a.shared_blks_hit),
            to_opt_i64(a.shared_blks_read),
            to_opt_i64(a.temp_blks_written),
            seg.id,
        ],
    )?;
    Ok(())
}

fn map_segment(r: &rusqlite::Row<'_>) -> rusqlite::Result<MetricSegment> {
    let is_reset = r.get::<_, i64>(3)? != 0;
    let kind = if is_reset {
        SegmentKind::Reset
    } else {
        SegmentKind::Active(ActiveSegment {
            sample_count: r.get::<_, i64>(4)?.max(0) as u64,
            elapsed_secs: r.get(5)?,
            calls: r.get::<_, i64>(6)?.max(0) as u64,
            time_ms: r.get(7)?,
            rows_examined: opt_u64(r.get(8)?),
            rows_sent: opt_u64(r.get(9)?),
            no_index_used: opt_u64(r.get(10)?),
            tmp_disk_tables: opt_u64(r.get(11)?),
            sort_merge_passes: opt_u64(r.get(12)?),
            shared_blks_hit: opt_u64(r.get(13)?),
            shared_blks_read: opt_u64(r.get(14)?),
            temp_blks_written: opt_u64(r.get(15)?),
            anchor_mean_ms: r.get(16)?,
            anchor_work_per_call: r.get(17)?,
        })
    };
    Ok(MetricSegment {
        id: r.get(0)?,
        started_at: r.get(1)?,
        ended_at: r.get(2)?,
        kind,
    })
}

fn map_plan(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlanVersion> {
    let source: String = r.get(3)?;
    Ok(PlanVersion {
        id: r.get(0)?,
        plan_hash: r.get(1)?,
        captured_at: r.get(2)?,
        plan_source: PlanSource::from_id(&source),
        summary: r.get(4)?,
        canonical_json: r.get(5)?,
        rendered_plan: r.get(6)?,
        diff_summary: r.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use qprof_core::history::PlanStep;

    fn sample_row(calls: u64, total_ms: f64, exam: u64, sent: u64, no_idx: u64) -> QueryRow {
        QueryRow {
            digest: "abc123".into(),
            query: "SELECT * FROM orders WHERE created_at > ?".into(),
            schema: Some("shop".into()),
            calls,
            total_time_ms: total_ms,
            mean_time_ms: if calls > 0 { total_ms / calls as f64 } else { 0.0 },
            rows_examined: Some(exam),
            rows_sent: Some(sent),
            no_index_used: Some(no_idx),
            tmp_disk_tables: Some(0),
            sort_merge_passes: Some(0),
            sample_query: Some("SELECT * FROM orders WHERE created_at > '2026-01-01' AND secret = 'pii'".into()),
            ..Default::default()
        }
    }

    #[test]
    fn coalesces_steady_intervals_and_splits_when_performance_improves() {
        let mut store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();

        // Snapshot 0: baseline raw counters (no segment yet).
        let r0 = sample_row(100, 10_000.0, 5_000_000, 1_000, 100);
        store.record_refresh(target, &[r0], 1_000, 300).unwrap();
        let qid = store
            .find_query_id(target, &DigestIdentity::from_row(&sample_row(0, 0.0, 0, 0, 0)))
            .unwrap()
            .unwrap();
        assert!(store.load_history(qid, None).unwrap().unwrap().segments.is_empty());

        // Snapshot 1: +100 calls, 120ms/call, 50k rows/call -> creates segment 1.
        let r1 = sample_row(200, 22_000.0, 10_000_000, 2_000, 200);
        store.record_refresh(target, &[r1], 1_030, 300).unwrap();
        let h1 = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(h1.segments.len(), 1);
        assert_eq!(h1.segments[0].active().unwrap().sample_count, 1);

        // Snapshot 2: +100 calls, 125ms/call, 51k rows/call -> coalesces into segment 1!
        let r2 = sample_row(300, 34_500.0, 15_100_000, 3_000, 300);
        store
            .record_refresh(target, std::slice::from_ref(&r2), 1_060, 300)
            .unwrap();
        let h2 = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(h2.segments.len(), 1);
        assert_eq!(h2.segments[0].active().unwrap().sample_count, 2);

        // Snapshot 3: idle (same counters) -> does not touch segments.
        store
            .record_refresh(target, std::slice::from_ref(&r2), 1_090, 300)
            .unwrap();
        let h3 = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(h3.segments.len(), 1);
        assert_eq!(h3.segments[0].active().unwrap().sample_count, 2);

        // Snapshot 4: index added! +100 calls, 2ms/call, 12 rows/call -> splits into segment 2!
        let r4 = sample_row(400, 34_700.0, 15_101_200, 4_000, 300);
        store.record_refresh(target, &[r4], 1_120, 300).unwrap();
        assert_eq!(store.load_history(qid, None).unwrap().unwrap().segments.len(), 2);

        // Snapshot 5: server restarted (counters dropped) -> records reset marker!
        let r5 = sample_row(5, 10.0, 60, 50, 0);
        store.record_refresh(target, &[r5], 1_150, 300).unwrap();

        let history = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(history.segments.len(), 3);
        assert_eq!(history.segments[0].active().unwrap().sample_count, 2);
        assert!((history.segments[0].mean_latency_ms().unwrap() - 122.5).abs() < 1e-6);
        assert_eq!(history.segments[1].active().unwrap().sample_count, 1);
        assert!((history.segments[1].mean_latency_ms().unwrap() - 2.0).abs() < 1e-6);
        assert!((history.segments[1].rows_examined_per_call().unwrap() - 12.0).abs() < 1e-6);
        assert!(history.segments[2].is_reset());

        // Verify sample_query literals were never stored in SQLite.
        assert!(!history.digest_text.contains("pii"));
    }

    #[test]
    fn stores_new_plan_version_only_when_structural_hash_changes() {
        let mut store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();
        let row = sample_row(100, 10_000.0, 5_000_000, 1_000, 100);
        let qid = store.ensure_query(target, &row, 1_000).unwrap();

        let full_scan = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("ALL".into()),
                index: None,
                key_parts: vec![],
                flags: std::collections::BTreeSet::new(),
            }],
        };
        let idx_scan = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("range".into()),
                index: Some("idx_created".into()),
                key_parts: vec!["created_at".into()],
                flags: std::collections::BTreeSet::new(),
            }],
        };

        assert!(matches!(
            store
                .record_plan(qid, &full_scan, PlanSource::SampleText, "ALL", 1_000)
                .unwrap(),
            PlanRecordOutcome::Initial
        ));
        assert!(matches!(
            store
                .record_plan(qid, &full_scan, PlanSource::SampleText, "ALL", 1_300)
                .unwrap(),
            PlanRecordOutcome::Unchanged
        ));
        let changed = store
            .record_plan(qid, &idx_scan, PlanSource::SampleText, "range", 1_600)
            .unwrap();
        let PlanRecordOutcome::Changed(v) = changed else {
            panic!("expected plan change");
        };
        assert!(v.diff_summary.contains("orders: ALL → range (idx_created"));

        let history = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(history.plans.len(), 2);
    }

    #[test]
    fn views_and_history_share_one_sqlite_database_and_demo_history_is_isolated() {
        let mut store = Store::open_in_memory().unwrap();
        let view = crate::store::make_view(
            "slow",
            "desc",
            Some(Engine::MySql),
            qprof_core::model::FilterSet::default(),
            qprof_core::model::SortSpec::default(),
        );
        store.save_view(&view).unwrap();
        let target = store
            .ensure_target("mysql://db/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();
        let row = sample_row(10, 100.0, 5_000, 10, 10);
        store.set_watched(target, &row, true, 1_000).unwrap();

        assert_eq!(store.list_views().unwrap().len(), 1);
        assert_eq!(store.list_summaries(target).unwrap().len(), 1);

        // Enabling demo history isolates synthetic history without losing saved views.
        store.enable_demo_history().unwrap();
        assert_eq!(store.list_views().unwrap().len(), 1);
        assert!(store.history_path().is_none());
    }

    #[test]
    fn clear_history_removes_only_history_and_supports_single_target() {
        let mut store = Store::open_in_memory().unwrap();
        let view = crate::store::make_view(
            "slow",
            "keep me",
            Some(Engine::MySql),
            qprof_core::model::FilterSet::default(),
            qprof_core::model::SortSpec::default(),
        );
        store.save_view(&view).unwrap();

        let t1 = store
            .ensure_target("mysql://db1:3306/shop", Some(Engine::MySql), "db1", 1_000)
            .unwrap();
        let t2 = store
            .ensure_target("postgres://db2:5432/app", Some(Engine::Postgres), "db2", 1_000)
            .unwrap();

        let r1 = sample_row(100, 1_000.0, 10_000, 100, 0);
        let r2 = sample_row(200, 2_000.0, 20_000, 200, 0);
        store
            .record_refresh(t1, std::slice::from_ref(&r1), 1_000, 300)
            .unwrap();
        store
            .record_refresh(t1, std::slice::from_ref(&r2), 1_030, 300)
            .unwrap();
        store.record_refresh(t2, &[r1], 1_000, 300).unwrap();
        store.record_refresh(t2, &[r2], 1_030, 300).unwrap();

        let q1 = store.list_summaries(t1).unwrap()[0].query_id;
        let sig = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("ALL".into()),
                index: None,
                key_parts: vec![],
                flags: std::collections::BTreeSet::new(),
            }],
        };
        store
            .record_plan(q1, &sig, PlanSource::SampleText, "ALL", 1_030)
            .unwrap();

        // Unknown target clears nothing.
        let none = store.clear_history(Some("mysql://missing/db")).unwrap();
        assert_eq!(none, HistoryClearStats::default());

        // Clearing one target leaves the other target and saved views intact.
        let one = store.clear_history(Some("mysql://db1:3306/shop")).unwrap();
        assert_eq!(
            one,
            HistoryClearStats {
                targets: 1,
                queries: 1,
                segments: 1,
                plans: 1,
                compacted: true,
            }
        );
        assert!(store.list_summaries(t1).unwrap().is_empty());
        assert_eq!(store.list_summaries(t2).unwrap().len(), 1);
        assert_eq!(store.list_views().unwrap().len(), 1);

        // Clearing all remaining history preserves saved views.
        let rest = store.clear_history(None).unwrap();
        assert_eq!(
            rest,
            HistoryClearStats {
                targets: 1,
                queries: 1,
                segments: 1,
                plans: 0,
                compacted: true,
            }
        );
        assert!(store.list_summaries(t2).unwrap().is_empty());
        assert_eq!(store.list_views().unwrap().len(), 1);
        assert_eq!(store.list_views().unwrap()[0].name, "slow");
    }

    #[test]
    fn record_refresh_ignores_out_of_order_timestamps_without_phantom_reset() {
        let mut store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();
        let r1 = sample_row(100, 1_000.0, 10_000, 100, 0);
        let r2 = sample_row(200, 2_000.0, 20_000, 200, 0);
        store
            .record_refresh(target, std::slice::from_ref(&r1), 1_000, 300)
            .unwrap();
        store
            .record_refresh(target, std::slice::from_ref(&r2), 1_060, 300)
            .unwrap();

        // A stale/clock-skewed snapshot with an older timestamp and lower calls
        // must be ignored rather than emitting a Reset marker.
        let stale = sample_row(150, 1_500.0, 15_000, 150, 0);
        store.record_refresh(target, &[stale], 1_030, 300).unwrap();

        let qid = store.list_summaries(target).unwrap()[0].query_id;
        let hist = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(hist.segments.len(), 1);
        assert!(!hist.segments[0].is_reset());
    }

    #[test]
    fn prune_older_than_cleans_old_plans_and_orphans_while_keeping_watched_latest_plan() {
        let mut store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();

        let watched_row = sample_row(100, 1_000.0, 10_000, 100, 0);
        let mut orphan_row = sample_row(100, 1_000.0, 10_000, 100, 0);
        orphan_row.digest = "deadbeef".into();

        let q_watched = store.set_watched(target, &watched_row, true, 1_000).unwrap();
        let q_orphan = store.ensure_query(target, &orphan_row, 1_000).unwrap();

        let sig1 = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("ALL".into()),
                index: None,
                key_parts: vec![],
                flags: std::collections::BTreeSet::new(),
            }],
        };
        let sig2 = PlanSignature {
            steps: vec![PlanStep {
                depth: 0,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("range".into()),
                index: Some("idx_id".into()),
                key_parts: vec!["id".into()],
                flags: std::collections::BTreeSet::new(),
            }],
        };
        store
            .record_plan(q_watched, &sig1, PlanSource::SampleText, "ALL", 1_000)
            .unwrap();
        store
            .record_plan(q_watched, &sig2, PlanSource::SampleText, "range", 1_100)
            .unwrap();
        store
            .record_plan(q_orphan, &sig1, PlanSource::SampleText, "ALL", 1_000)
            .unwrap();

        // Prune with 30-day retention 60 days later.
        let now = 1_000 + 60 * 86_400;
        store.prune_older_than(30, now).unwrap();

        // Watched query keeps ONLY its latest plan version (sig2); old sig1 pruned.
        let w_hist = store.load_history(q_watched, None).unwrap().unwrap();
        assert_eq!(w_hist.plans.len(), 1);
        assert_eq!(w_hist.plans[0].rendered_plan, "range");

        // Unwatched orphan query and its old plan were completely pruned.
        assert!(store.load_history(q_orphan, None).unwrap().is_none());
    }

    #[test]
    fn record_refresh_rebaselines_after_long_unobserved_gap_without_smearing() {
        let mut store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();
        let r0 = sample_row(100, 1_000.0, 10_000, 100, 0);
        store.set_watched(target, &r0, true, 1_000).unwrap();
        store.record_refresh(target, &[r0], 1_000, 300).unwrap();

        // 4 hours later: counters grew heavily while unobserved; must re-baseline
        // instead of creating a 4-hour smeared segment, while still scheduling a
        // plan check for watched queries whose calls advanced.
        let r1 = sample_row(5_100, 501_000.0, 500_010_000, 5_100, 5_000);
        let after_gap = 1_000 + 4 * 3_600;
        let res = store.record_refresh(target, &[r1], after_gap, 300).unwrap();
        assert_eq!(res.plan_check_candidates.len(), 1);
        let qid = store.list_summaries(target).unwrap()[0].query_id;
        assert!(store.load_history(qid, None).unwrap().unwrap().segments.is_empty());

        // The next normal 30-second interval records cleanly from the new baseline.
        let r2 = sample_row(5_200, 502_000.0, 500_020_000, 5_200, 5_000);
        store
            .record_refresh(target, &[r2], after_gap + 30, 300)
            .unwrap();

        let hist = store.load_history(qid, None).unwrap().unwrap();
        assert_eq!(hist.segments.len(), 1);
        assert_eq!(hist.segments[0].started_at, after_gap);
        assert_eq!(hist.segments[0].ended_at, after_gap + 30);
        assert_eq!(hist.segments[0].active().unwrap().calls, 100);
    }

    #[test]
    fn metric_segments_check_constraints_reject_invalid_rows() {
        let store = Store::open_in_memory().unwrap();
        let target = store
            .ensure_target("mysql://db:3306/shop", Some(Engine::MySql), "shop", 1_000)
            .unwrap();
        let qid = store
            .ensure_query(target, &sample_row(10, 100.0, 100, 10, 0), 1_000)
            .unwrap();

        // Negative calls must fail CHECK (calls >= 0).
        let neg_calls = store.history_conn().execute(
            "INSERT INTO metric_segments
                (query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
                 calls, time_ms, anchor_mean_ms)
             VALUES (?1, 1000, 1030, 0, 1, 30.0, -5, 10.0, 1.0)",
            params![qid],
        );
        assert!(neg_calls.is_err(), "negative calls must violate CHECK");

        // Inverted bounds must fail CHECK (ended_at >= started_at).
        let inverted = store.history_conn().execute(
            "INSERT INTO metric_segments
                (query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
                 calls, time_ms, anchor_mean_ms)
             VALUES (?1, 1050, 1000, 0, 1, 30.0, 10, 10.0, 1.0)",
            params![qid],
        );
        assert!(inverted.is_err(), "ended_at < started_at must violate CHECK");
    }

    #[test]
    fn migrates_v1_database_to_v2_with_check_constraints_preserving_data() {
        let dir = crate::test_util::TempDir::new("qprof_v1_migrate");
        let path = dir.path().join("legacy.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 1;
                 CREATE TABLE saved_views (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     name TEXT NOT NULL COLLATE NOCASE UNIQUE,
                     description TEXT NOT NULL DEFAULT '',
                     engine TEXT,
                     filters_json TEXT NOT NULL,
                     sort_json TEXT NOT NULL,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE targets (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     target_key TEXT NOT NULL UNIQUE,
                     engine TEXT,
                     label TEXT NOT NULL,
                     created_at INTEGER NOT NULL
                 );
                 CREATE TABLE tracked_queries (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     target_id INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
                     digest TEXT NOT NULL,
                     schema_name TEXT NOT NULL DEFAULT '',
                     db_name TEXT NOT NULL DEFAULT '',
                     user_name TEXT NOT NULL DEFAULT '',
                     digest_text TEXT NOT NULL,
                     watched INTEGER NOT NULL DEFAULT 0,
                     last_raw_at INTEGER,
                     last_calls INTEGER,
                     last_time_ms REAL,
                     last_rows_examined INTEGER,
                     last_rows_sent INTEGER,
                     last_no_index_used INTEGER,
                     last_tmp_disk_tables INTEGER,
                     last_sort_merge_passes INTEGER,
                     last_shared_blks_hit INTEGER,
                     last_shared_blks_read INTEGER,
                     last_temp_blks_written INTEGER,
                     last_plan_check_at INTEGER,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     UNIQUE(target_id, digest, schema_name, db_name, user_name)
                 );
                 CREATE TABLE metric_segments (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     query_id INTEGER NOT NULL REFERENCES tracked_queries(id) ON DELETE CASCADE,
                     started_at INTEGER NOT NULL,
                     ended_at INTEGER NOT NULL,
                     is_reset INTEGER NOT NULL DEFAULT 0,
                     sample_count INTEGER NOT NULL,
                     elapsed_secs REAL NOT NULL,
                     calls INTEGER NOT NULL,
                     time_ms REAL NOT NULL,
                     rows_examined INTEGER,
                     rows_sent INTEGER,
                     no_index_used INTEGER,
                     tmp_disk_tables INTEGER,
                     sort_merge_passes INTEGER,
                     shared_blks_hit INTEGER,
                     shared_blks_read INTEGER,
                     temp_blks_written INTEGER,
                     anchor_mean_ms REAL NOT NULL,
                     anchor_work_per_call REAL
                 );
                 CREATE TABLE plan_versions (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     query_id INTEGER NOT NULL REFERENCES tracked_queries(id) ON DELETE CASCADE,
                     plan_hash TEXT NOT NULL,
                     captured_at INTEGER NOT NULL,
                     plan_source TEXT NOT NULL,
                     summary TEXT NOT NULL,
                     canonical_json TEXT NOT NULL,
                     rendered_plan TEXT NOT NULL,
                     diff_summary TEXT NOT NULL DEFAULT ''
                 );
                 INSERT INTO targets (id, target_key, engine, label, created_at)
                 VALUES (1, 'mysql://db:3306/shop', 'mysql', 'shop', 1000);
                 INSERT INTO tracked_queries (id, target_id, digest, digest_text, watched, created_at, updated_at)
                 VALUES (1, 1, 'd1', 'SELECT 1', 1, 1000, 1000);
                 INSERT INTO metric_segments
                     (id, query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
                      calls, time_ms, anchor_mean_ms)
                 VALUES (1, 1, 1000, 1060, 0, 2, 60.0, 50, 250.0, 5.0);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let ver: u32 = store
            .history_conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 2);

        let hist = store.load_history(1, None).unwrap().unwrap();
        assert_eq!(hist.segments.len(), 1);
        assert_eq!(hist.segments[0].active().unwrap().calls, 50);

        // Migrated table now enforces CHECK constraints.
        let bad = store.history_conn().execute(
            "INSERT INTO metric_segments
                (query_id, started_at, ended_at, is_reset, sample_count, elapsed_secs,
                 calls, time_ms, anchor_mean_ms)
             VALUES (1, 2000, 1900, 0, 1, 10.0, 5, 10.0, 2.0)",
            [],
        );
        assert!(bad.is_err());
    }
}
