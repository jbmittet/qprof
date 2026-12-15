mod plan;
mod tls;

pub use plan::{postgres_json_plan_report, postgres_plan_report};

use crate::{QueryBatch, QuerySource, Reconnectable, with_reconnect_retry};
use anyhow::{Context, Result, bail};
use postgres::{Client, IsolationLevel, Row};
use tls::connect_client;
use qprof_core::history::PlanSource;
use qprof_core::model::{
    ColumnSchema, Engine, IndexSchema, PlanReport, QueryRow, SessionRow, TableSchema,
};
use qprof_core::sql::{
    extract_tables, first_keyword, normalize_for_explain, replace_pg_placeholders,
};

pub struct PostgresSource {
    url: String,
    client: Client,
    max_rows: usize,
    /// PostgreSQL 13 renamed `total_time`/`max_time` to
    /// `total_exec_time`/`max_exec_time`.
    modern_timing: bool,
    current_db: Option<String>,
}

impl PostgresSource {
    pub fn connect(url: &str, max_rows: usize) -> Result<Self> {
        let mut client = connect_client(url)?;
        let modern_timing = detect_modern_timing(&mut client);
        let current_db = current_database(&mut client);
        Ok(Self {
            url: url.to_string(),
            client,
            max_rows,
            modern_timing,
            current_db,
        })
    }

    fn reconnect_inner(&mut self) -> Result<()> {
        self.client = connect_client(&self.url).context("reconnecting to PostgreSQL")?;
        self.modern_timing = detect_modern_timing(&mut self.client);
        self.current_db = current_database(&mut self.client);
        Ok(())
    }

    fn fetch_queries_inner(&mut self) -> Result<QueryBatch> {
        let (total, max) = if self.modern_timing {
            ("total_exec_time", "max_exec_time")
        } else {
            ("total_time", "max_time")
        };
        let sql = format!(
            "SELECT COALESCE(s.queryid::text, ''), s.query,
                    COALESCE(r.rolname, s.userid::text),
                    d.datname,
                    s.calls::bigint,
                    s.{total}::float8,
                    s.{max}::float8,
                    s.rows::bigint,
                    s.shared_blks_hit::bigint,
                    s.shared_blks_read::bigint,
                    s.temp_blks_written::bigint
             FROM pg_stat_statements s
             LEFT JOIN pg_roles r ON r.oid = s.userid
             LEFT JOIN pg_database d ON d.oid = s.dbid
             ORDER BY s.{total} DESC
             LIMIT $1"
        );
        let fetch_limit = i64::try_from(self.max_rows.saturating_add(1)).unwrap_or(i64::MAX);
        let rows = self
            .client
            .query(&sql, &[&fetch_limit])
            .context(
                "reading pg_stat_statements (install it with CREATE EXTENSION pg_stat_statements, \
             and make sure it is in shared_preload_libraries)",
            )?;

        let truncated = rows.len() > self.max_rows;
        let mut out = Vec::with_capacity(rows.len().min(self.max_rows));
        for row in rows.into_iter().take(self.max_rows) {
            let query = opt_string(&row, 1).unwrap_or_default();
            if query.trim().is_empty() {
                continue;
            }
            let calls = opt_i64(&row, 4).unwrap_or(0).max(0) as u64;
            let total_ms = opt_f64(&row, 5).unwrap_or(0.0);
            let hit = opt_i64(&row, 8).unwrap_or(0).max(0);
            let read = opt_i64(&row, 9).unwrap_or(0).max(0);
            let cache_hit_pct = if hit + read > 0 {
                Some(hit as f64 * 100.0 / (hit + read) as f64)
            } else {
                None
            };
            out.push(QueryRow {
                digest: opt_string(&row, 0).unwrap_or_default(),
                tables: extract_tables(&query),
                query,
                schema: None,
                database: opt_string(&row, 3),
                user: opt_string(&row, 2),
                calls,
                total_time_ms: total_ms,
                mean_time_ms: if calls == 0 {
                    0.0
                } else {
                    total_ms / calls as f64
                },
                max_time_ms: opt_f64(&row, 6),
                rows_examined: None,
                rows_sent: opt_i64(&row, 7).map(|v| v.max(0) as u64),
                no_index_used: None,
                tmp_disk_tables: None,
                sort_merge_passes: None,
                blocks_touched: Some((hit + read) as u64),
                shared_blks_hit: Some(hit as u64),
                shared_blks_read: Some(read as u64),
                temp_blks_written: opt_i64(&row, 10).map(|v| v.max(0) as u64),
                cache_hit_pct,
                first_seen: None,
                last_seen: None,
                sample_query: None,
                interval: None,
            });
        }
        Ok(QueryBatch {
            rows: out,
            truncated,
        })
    }

    fn fetch_sessions_inner(&mut self) -> Result<Vec<SessionRow>> {
        let rows = self
            .client
            .query(
                "SELECT s.pid::text,
                        s.usename,
                        COALESCE(s.client_addr::text, ''),
                        s.datname,
                        trim(COALESCE(s.state, '') ||
                             COALESCE(' / ' || s.wait_event_type, '')),
                        (EXTRACT(EPOCH FROM (now() - COALESCE(s.query_start, s.backend_start))) * 1000.0)::float8,
                        s.query
                 FROM pg_stat_activity s
                 WHERE s.pid <> pg_backend_pid()
                 ORDER BY COALESCE(s.query_start, s.backend_start) ASC
                 LIMIT 500",
                &[],
            )
            .context("reading pg_stat_activity")?;
        Ok(rows
            .iter()
            .map(|row| SessionRow {
                id: opt_string(row, 0).unwrap_or_default(),
                user: opt_string(row, 1),
                host: opt_string(row, 2).filter(|s| !s.is_empty()),
                database: opt_string(row, 3),
                state: opt_string(row, 4).filter(|s| !s.is_empty()),
                duration_ms: opt_f64(row, 5),
                query: opt_string(row, 6).filter(|s| !s.trim().is_empty()),
            })
            .collect())
    }

    fn fetch_table_schemas_inner(
        &mut self,
        tables: &[String],
        default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>> {
        if tables.is_empty() {
            return Ok(Vec::new());
        }
        let preferred_schema = default_schema.map(str::trim).filter(|s| !s.is_empty());
        // Snapshot all catalog lookups in a single REPEATABLE READ READ ONLY
        // transaction and resolve columns/indexes by `c.oid` so concurrent DDL
        // cannot produce torn metadata across queries.
        let mut tx = self
            .client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .context("starting read-only catalog transaction")?;
        let mut out = Vec::with_capacity(tables.len());
        for requested in tables {
            let (schema_opt, name) = split_pg_name(requested);
            let info = tx
                .query(
                    "SELECT c.oid, n.nspname, c.relname, c.relkind::text,
                            c.reltuples::bigint,
                            (CASE WHEN c.relkind IN ('r', 'p', 'm', 'f')
                                  THEN pg_total_relation_size(c.oid)
                                  ELSE 0 END)::bigint
                     FROM pg_class c
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE c.relname = $1
                       AND ($2::text IS NULL OR n.nspname = $2)
                       AND c.relkind IN ('r', 'p', 'm', 'v', 'f')
                     ORDER BY ($3::text IS NOT NULL AND n.nspname = $3) DESC,
                              pg_table_is_visible(c.oid) DESC,
                              (n.nspname = 'public') DESC
                     LIMIT 1",
                    &[&name, &schema_opt, &preferred_schema],
                )
                .with_context(|| format!("reading pg_class for {requested}"))?;
            let Some(row) = info.first() else {
                out.push(TableSchema {
                    schema: schema_opt
                        .or_else(|| preferred_schema.map(str::to_string))
                        .unwrap_or_default(),
                    name,
                    kind: None,
                    row_estimate: None,
                    size_bytes: None,
                    columns: Vec::new(),
                    indexes: Vec::new(),
                    note: Some(format!(
                        "no visible relation named {requested:?}; pg_class was searched using search_path"
                    )),
                });
                continue;
            };
            let rel_oid: u32 = row
                .try_get(0)
                .with_context(|| format!("reading pg_class.oid for {requested}"))?;
            let schema = opt_string(row, 1).unwrap_or_default();
            let actual_name = opt_string(row, 2).unwrap_or(name);
            let relkind = opt_string(row, 3).unwrap_or_default();
            let row_estimate = opt_i64(row, 4).filter(|v| *v >= 0).map(|v| v as u64);
            let size_bytes = opt_i64(row, 5).filter(|v| *v >= 0).map(|v| v as u64);
            let kind = Some(
                match relkind.as_str() {
                    "r" => "table",
                    "p" => "partitioned table",
                    "m" => "materialized view",
                    "v" => "view",
                    "f" => "foreign table",
                    _ => "relation",
                }
                .to_string(),
            );

            let column_rows = tx
                .query(
                    "SELECT a.attname,
                            format_type(a.atttypid, a.atttypmod),
                            NOT a.attnotnull,
                            COALESCE(pg_get_expr(d.adbin, d.adrelid), '')
                     FROM pg_attribute a
                     LEFT JOIN pg_attrdef d
                            ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                     WHERE a.attrelid = $1
                       AND a.attnum > 0 AND NOT a.attisdropped
                     ORDER BY a.attnum",
                    &[&rel_oid],
                )
                .with_context(|| format!("reading pg_attribute for {requested}"))?;
            let columns = column_rows
                .iter()
                .map(|row| ColumnSchema {
                    name: opt_string(row, 0).unwrap_or_default(),
                    data_type: opt_string(row, 1).unwrap_or_default(),
                    nullable: opt_bool(row, 2).unwrap_or(true),
                    key: None,
                    default: opt_string(row, 3).filter(|s| !s.is_empty()),
                    extra: None,
                })
                .collect();

            let index_rows = tx
                .query(
                    "SELECT i.relname,
                            pg_get_indexdef(i.oid),
                            ix.indisunique,
                            (CASE WHEN has_table_privilege(ix.indrelid, 'SELECT')
                                  THEN pg_relation_size(i.oid)
                                  ELSE NULL END)::bigint
                     FROM pg_index ix
                     JOIN pg_class i ON i.oid = ix.indexrelid
                     WHERE ix.indrelid = $1
                     ORDER BY i.relname",
                    &[&rel_oid],
                )
                .with_context(|| format!("reading pg_index/pg_class for {requested}"))?;
            let indexes = index_rows
                .iter()
                .map(|row| {
                    pg_index_schema(
                        opt_string(row, 0),
                        opt_string(row, 1),
                        opt_bool(row, 2),
                        opt_i64(row, 3),
                    )
                })
                .collect();

            out.push(TableSchema {
                schema,
                name: actual_name,
                kind,
                row_estimate,
                size_bytes,
                columns,
                indexes,
                note: None,
            });
        }
        tx.commit().context("closing read-only catalog transaction")?;
        Ok(out)
    }

    fn explain_query_inner(&mut self, row: &QueryRow, read_only_only: bool) -> Result<PlanReport> {
        if let Some(digest_db) = row.database.as_deref() {
            match self.current_db.as_deref() {
                Some(current) if digest_db.eq_ignore_ascii_case(current) => {}
                Some(current) => bail!(
                    "this query ran in database {digest_db:?}; connect to that database to EXPLAIN \
                     it (current database: {current:?})"
                ),
                None => bail!(
                    "cannot verify current database before EXPLAINing query from database \
                     {digest_db:?}"
                ),
            }
        }
        if read_only_only
            && !matches!(first_keyword(&row.query).as_deref(), Some("SELECT" | "WITH"))
        {
            bail!("automatic plan tracking only explains SELECT/WITH statements");
        }

        // The driver's Parse step rejects multi-statement text, so replacing
        // placeholders and sending a single EXPLAIN is safe.
        let (rewritten, params) = replace_pg_placeholders(&row.query);
        let sql = normalize_for_explain(&rewritten, Engine::Postgres)?;

        match self
            .client
            .query(&format!("EXPLAIN (FORMAT JSON) {sql}"), &[])
        {
            Ok(rows) => {
                if let Some(row) = rows.first()
                    && let Ok(value) = row.try_get::<usize, serde_json::Value>(0)
                    && let Ok(mut report) = postgres_json_plan_report(&value)
                {
                    report.plan_source = PlanSource::DigestApprox;
                    report.note = Some(postgres_note(params, true, report.cost_basis.is_some()));
                    return Ok(report);
                }
            }
            Err(error) => {
                // Only fall back to FORMAT TEXT when the server explicitly
                // rejects JSON format (`0A000` feature_not_supported). On
                // transport, permission, missing-table, timeout, or SQL syntax
                // errors, return immediately without a wasted second round-trip.
                let is_unsupported_format = error
                    .as_db_error()
                    .is_some_and(|db| db.code().code() == "0A000");
                if !is_unsupported_format {
                    return Err(error)
                        .context("running EXPLAIN (the statement was not executed)");
                }
            }
        }

        let rows = self
            .client
            .query(&format!("EXPLAIN (FORMAT TEXT) {sql}"), &[])
            .context("running EXPLAIN (the statement was not executed)")?;
        let lines = plan_text_rows(&rows);
        let mut report = postgres_plan_report(&lines);
        report.plan_source = PlanSource::DigestApprox;
        report.note = Some(postgres_note(params, false, false));
        Ok(report)
    }
}

fn postgres_note(params: usize, json: bool, has_costs: bool) -> String {
    let mut note = String::from("EXPLAIN only; the statement was not executed.");
    if params > 0 {
        note.push_str(&format!(
            " {params} parameter(s) were replaced with NULL, so the plan is approximate;"
        ));
    } else {
        note.push_str(" Plan rows are estimates (no ANALYZE);");
    }
    note.push_str(" unqualified names use this connection's search_path.");
    if json {
        if has_costs {
            note.push_str(
                " Cost shares are planner estimates from EXPLAIN (FORMAT JSON), not measured \
                 time.",
            );
        } else {
            note.push_str(" The JSON plan contained no usable cost estimates.");
        }
    } else {
        note.push_str(" The JSON plan was unavailable, so no cost breakdown is shown.");
    }
    note
}

fn split_pg_name(requested: &str) -> (Option<String>, String) {
    match requested.rsplit_once('.') {
        Some((schema, table)) if !schema.is_empty() && !table.is_empty() => {
            (Some(schema.to_string()), table.to_string())
        }
        _ => (None, requested.to_string()),
    }
}

fn is_pg_driver_transport_error(err: &postgres::Error) -> bool {
    if err.is_closed() {
        return true;
    }
    match err.as_db_error() {
        Some(db) => {
            let code = db.code().code();
            // Class 08 = connection exception, 57P = admin/crash shutdown.
            code.starts_with("08") || code.starts_with("57P")
        }
        None => true,
    }
}

impl Reconnectable for PostgresSource {
    fn is_transport_error(&self, err: &anyhow::Error) -> bool {
        if self.client.is_closed() {
            return true;
        }
        err.chain().any(|cause| {
            cause
                .downcast_ref::<postgres::Error>()
                .is_some_and(is_pg_driver_transport_error)
                || cause.downcast_ref::<std::io::Error>().is_some()
        })
    }

    fn reconnect(&mut self) -> Result<()> {
        self.reconnect_inner()
    }
}

impl QuerySource for PostgresSource {
    fn fetch_queries(&mut self) -> Result<QueryBatch> {
        with_reconnect_retry(self, "query refresh", Self::fetch_queries_inner)
    }

    fn fetch_sessions(&mut self) -> Result<Vec<SessionRow>> {
        with_reconnect_retry(self, "sessions refresh", Self::fetch_sessions_inner)
    }

    fn fetch_table_schemas(
        &mut self,
        tables: &[String],
        default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>> {
        with_reconnect_retry(self, "catalog query", |s| {
            s.fetch_table_schemas_inner(tables, default_schema)
        })
    }

    fn explain_query(&mut self, row: &QueryRow) -> Result<PlanReport> {
        with_reconnect_retry(self, "EXPLAIN", |s| s.explain_query_inner(row, false))
    }

    fn explain_for_history(&mut self, row: &QueryRow) -> Result<PlanReport> {
        with_reconnect_retry(self, "history EXPLAIN", |s| {
            s.explain_query_inner(row, true)
        })
    }
}

/// Extract `(access_method, key_columns)` from a PostgreSQL `pg_get_indexdef`
/// statement such as:
/// `CREATE UNIQUE INDEX idx ON public.orders USING btree (customer_id, created_at DESC) INCLUDE (status) WHERE (active)`
fn parse_pg_indexdef(definition: &str) -> (Option<String>, Vec<String>) {
    let upper = definition.to_ascii_uppercase();
    let Some(using_idx) = upper.find(" USING ") else {
        return (None, Vec::new());
    };
    let after_using = definition[using_idx + " USING ".len()..].trim_start();
    let Some(open_rel) = after_using.find('(') else {
        return (None, Vec::new());
    };
    let method_raw = after_using[..open_rel].trim();
    let kind = (!method_raw.is_empty()).then(|| method_raw.to_ascii_uppercase());
    let rest = &after_using[open_rel + 1..];

    // Walk balanced parentheses (respecting single/double-quoted literals) to
    // split top-level key expressions inside the index column list.
    let mut columns = Vec::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut start = 0usize;
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        let part = rest[start..i].trim();
                        if !part.is_empty() {
                            columns.push(part.to_string());
                        }
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => {
                    let part = rest[start..i].trim();
                    if !part.is_empty() {
                        columns.push(part.to_string());
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }

    (kind, columns)
}

fn pg_index_schema(
    name: Option<String>,
    definition: Option<String>,
    unique: Option<bool>,
    size: Option<i64>,
) -> IndexSchema {
    let (kind, columns) = definition
        .as_deref()
        .map(parse_pg_indexdef)
        .unwrap_or_default();
    IndexSchema {
        name: name.unwrap_or_default(),
        columns,
        unique: unique.unwrap_or(false),
        kind,
        definition,
        // Partitioned indexes report 0 for pg_relation_size on the parent;
        // omit the size instead of rendering "0 B".
        size_bytes: size.filter(|bytes| *bytes > 0).map(|bytes| bytes as u64),
    }
}

fn current_database(client: &mut Client) -> Option<String> {
    client
        .query_one("SELECT current_database()", &[])
        .ok()
        .and_then(|row| row.try_get::<usize, String>(0).ok())
}

fn plan_text_rows(rows: &[Row]) -> Vec<String> {
    let mut out = Vec::new();
    for row in rows {
        if let Ok(text) = row.try_get::<usize, String>(0) {
            out.extend(text.split('\n').map(str::to_string));
        }
    }
    out
}

fn detect_modern_timing(client: &mut Client) -> bool {
    client
        .query_one("SELECT current_setting('server_version_num')::int", &[])
        .ok()
        .and_then(|row| row.try_get::<usize, i32>(0).ok())
        .map(|v| v >= 130_000)
        .unwrap_or(true)
}

fn opt_string(row: &Row, idx: usize) -> Option<String> {
    row.try_get::<usize, Option<String>>(idx).ok().flatten()
}

fn opt_i64(row: &Row, idx: usize) -> Option<i64> {
    row.try_get::<usize, Option<i64>>(idx).ok().flatten()
}

fn opt_f64(row: &Row, idx: usize) -> Option<f64> {
    row.try_get::<usize, Option<f64>>(idx).ok().flatten()
}

fn opt_bool(row: &Row, idx: usize) -> Option<bool> {
    row.try_get::<usize, Option<bool>>(idx).ok().flatten()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_index_metadata_maps_uniqueness_size_kind_and_columns() {
        let index = pg_index_schema(
            Some("orders_pkey".into()),
            Some("CREATE UNIQUE INDEX orders_pkey ON public.orders USING btree (id)".into()),
            Some(true),
            Some(123_456_789),
        );
        assert_eq!(index.name, "orders_pkey");
        assert!(index.unique);
        assert_eq!(index.kind.as_deref(), Some("BTREE"));
        assert_eq!(index.columns, vec!["id"]);
        assert_eq!(index.size_bytes, Some(123_456_789));
        assert!(index.definition.is_some());

        let composite = pg_index_schema(
            Some("idx_orders_expr".into()),
            Some(
                "CREATE INDEX idx_orders_expr ON app.orders USING btree (customer_id, lower(email), created_at DESC) INCLUDE (status) WHERE (deleted_at IS NULL)"
                    .into(),
            ),
            Some(false),
            Some(4096),
        );
        assert_eq!(composite.kind.as_deref(), Some("BTREE"));
        assert_eq!(
            composite.columns,
            vec!["customer_id", "lower(email)", "created_at DESC"]
        );

        let gin = pg_index_schema(
            Some("idx_docs_body".into()),
            Some(
                "CREATE INDEX idx_docs_body ON search.docs USING gin (to_tsvector('english'::regconfig, body))"
                    .into(),
            ),
            Some(false),
            Some(8192),
        );
        assert_eq!(gin.kind.as_deref(), Some("GIN"));
        assert_eq!(
            gin.columns,
            vec!["to_tsvector('english'::regconfig, body)"]
        );

        let partitioned = pg_index_schema(Some("idx".into()), None, Some(false), Some(0));
        assert_eq!(partitioned.size_bytes, None);
        assert!(partitioned.columns.is_empty());
        assert_eq!(partitioned.kind, None);
        assert!(!partitioned.unique);
    }

    #[test]
    fn cache_hit_formula_is_sane() {
        let hit = 900i64;
        let read = 100i64;
        let pct = hit as f64 * 100.0 / (hit + read) as f64;
        assert!((pct - 90.0).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn splits_pg_relation_names() {
        assert_eq!(
            split_pg_name("public.orders"),
            (Some("public".to_string()), "orders".to_string())
        );
        assert_eq!(split_pg_name("orders"), (None, "orders".to_string()));
    }
}
