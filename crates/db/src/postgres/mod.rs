mod plan;

pub use plan::{postgres_json_plan_report, postgres_json_plan_signature, postgres_plan_report};

use crate::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_KEEPALIVE_IDLE, DEFAULT_STATEMENT_TIMEOUT_MS, QueryBatch,
    QuerySource, Reconnectable, with_reconnect_retry,
};
use anyhow::{Context, Result, bail};
use postgres::{Client, IsolationLevel, Row};
use postgres_native_tls::MakeTlsConnector;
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
        _default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>> {
        if tables.is_empty() {
            return Ok(Vec::new());
        }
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
                     ORDER BY pg_table_is_visible(c.oid) DESC,
                              (n.nspname = 'public') DESC
                     LIMIT 1",
                    &[&name, &schema_opt],
                )
                .with_context(|| format!("reading pg_class for {requested}"))?;
            let Some(row) = info.first() else {
                out.push(TableSchema {
                    schema: schema_opt.unwrap_or_default(),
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
                    && let Ok(mut report) = postgres_json_plan_report(&value, params > 0)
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
        let mut report = postgres_plan_report(&lines, params > 0);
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

fn pg_index_schema(
    name: Option<String>,
    definition: Option<String>,
    unique: Option<bool>,
    size: Option<i64>,
) -> IndexSchema {
    IndexSchema {
        name: name.unwrap_or_default(),
        columns: Vec::new(),
        unique: unique.unwrap_or(false),
        kind: None,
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

#[derive(Debug, Default, PartialEq, Eq)]
struct TlsOptions {
    root_cert: Option<String>,
    /// `sslmode=verify-ca` checks the CA chain without requiring the server
    /// hostname to match (useful over SSH tunnels or raw IPs).
    skip_hostname_verification: bool,
}

/// tokio-postgres only understands `sslmode=disable|prefer|require` and errors
/// on libpq-only parameters such as `sslrootcert`. We therefore translate the
/// URL ourselves, keep TLS options for the native-tls connector, and hand the
/// driver a sanitized connection string. native-tls always validates the
/// certificate chain, and validates the hostname unless `sslmode=verify-ca`
/// was explicitly requested.
fn connect_client(url: &str) -> Result<Client> {
    let (sanitized, tls) = sanitize_url(url)?;
    let mut config: postgres::Config = sanitized
        .parse()
        .context("invalid PostgreSQL connection string")?;
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(DEFAULT_CONNECT_TIMEOUT);
    }
    config.keepalives(true);
    if config.get_keepalives_idle() == std::time::Duration::from_secs(7200) {
        config.keepalives_idle(DEFAULT_KEEPALIVE_IDLE);
    }
    let mut client = config
        .connect(tls_connector(&tls)?)
        .context("connecting to PostgreSQL (check host, credentials and sslmode)")?;
    // Best-effort session statement timeout so a locked catalog or runaway
    // query cannot wedge `db-worker` indefinitely.
    let _ = client.batch_execute(&format!(
        "SET statement_timeout = '{DEFAULT_STATEMENT_TIMEOUT_MS}ms'"
    ));
    Ok(client)
}

fn tls_connector(tls: &TlsOptions) -> Result<MakeTlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();
    if tls.skip_hostname_verification {
        builder.danger_accept_invalid_hostnames(true);
    }
    if let Some(path) = tls.root_cert.as_deref() {
        let pem = std::fs::read(path).with_context(|| format!("reading sslrootcert {path:?}"))?;
        let certs = parse_pem_certificates(&pem)
            .with_context(|| format!("parsing sslrootcert {path:?} as PEM"))?;
        for cert in certs {
            builder.add_root_certificate(cert);
        }
    }
    let connector = builder
        .build()
        .context("initializing the platform TLS stack")?;
    Ok(MakeTlsConnector::new(connector))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Split a PEM bundle (such as AWS RDS/Aurora's `global-bundle.pem`) into
/// individual `CERTIFICATE` blocks and parse each with `native_tls`.
/// Calling `Certificate::from_pem` once on the whole file only reads the first
/// certificate.
fn parse_pem_certificates(pem: &[u8]) -> Result<Vec<native_tls::Certificate>> {
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const END: &[u8] = b"-----END CERTIFICATE-----";

    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(start) = find_bytes(rest, BEGIN) {
        let after_begin = &rest[start..];
        let Some(end_rel) = find_bytes(after_begin, END) else {
            bail!("unterminated PEM certificate block (missing END CERTIFICATE)");
        };
        let end = end_rel + END.len();
        let block = &after_begin[..end];
        let mut owned = Vec::with_capacity(block.len() + 1);
        owned.extend_from_slice(block);
        owned.push(b'\n');
        let idx = certs.len() + 1;
        let cert = native_tls::Certificate::from_pem(&owned)
            .with_context(|| format!("invalid PEM certificate #{idx}"))?;
        certs.push(cert);
        rest = &after_begin[end..];
    }
    if certs.is_empty() {
        bail!("no PEM certificate blocks found");
    }
    Ok(certs)
}

fn sanitize_url(url: &str) -> Result<(String, TlsOptions)> {
    let Some((scheme, _)) = url.split_once("://") else {
        // Keyword/value DSN: leave it to the driver.
        return Ok((url.to_string(), TlsOptions::default()));
    };
    if !(scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql")) {
        return Ok((url.to_string(), TlsOptions::default()));
    }
    // Strip any URL #fragment before inspecting query parameters so it does not
    // contaminate the last query value (e.g. `sslmode=verify-ca#frag`).
    let without_fragment = url.split_once('#').map_or(url, |(head, _)| head);
    let Some((base, query)) = without_fragment.split_once('?') else {
        return Ok((without_fragment.to_string(), TlsOptions::default()));
    };
    let mut kept = Vec::new();
    let mut tls = TlsOptions::default();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key.to_ascii_lowercase().as_str() {
            "sslrootcert" => {
                let path = percent_decode(value);
                if !path.is_empty() && !path.eq_ignore_ascii_case("system") {
                    tls.root_cert = Some(path);
                }
            }
            "sslmode" => {
                let mode = percent_decode(value).to_ascii_lowercase();
                let mapped = match mode.as_str() {
                    "disable" => "disable",
                    "allow" | "prefer" => "prefer",
                    "require" | "verify-ca" | "verify-full" => "require",
                    other => bail!(
                        "unsupported sslmode {other:?}; use disable, prefer, require, \
                         verify-ca or verify-full"
                    ),
                };
                tls.skip_hostname_verification = mode == "verify-ca";
                kept.push(format!("sslmode={mapped}"));
            }
            // PEM client certificates are not supported by native-tls.
            "sslcert" | "sslkey" => bail!(
                "sslcert/sslkey are not supported; install the client certificate in the \
                 platform keychain instead"
            ),
            "sslcrl" | "sslcrldir" => {}
            _ => kept.push(pair.to_string()),
        }
    }
    let sanitized = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    Ok((sanitized, tls))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
    fn parses_documented_connection_forms() {
        let (url, tls) =
            sanitize_url("postgres:///app?host=%2Fvar%2Frun%2Fpostgresql&user=me").unwrap();
        assert_eq!(tls, TlsOptions::default());
        let config: postgres::Config = url.parse().expect("Unix-socket URL");
        let debug = format!("{config:?}");
        assert!(debug.contains("app") && debug.contains("me"));

        let (url, tls) = sanitize_url("host=/var/run/postgresql user=me dbname=app").unwrap();
        assert_eq!(tls, TlsOptions::default());
        assert_eq!(url, "host=/var/run/postgresql user=me dbname=app");
        let _config: postgres::Config = url.parse().expect("keyword/value DSN");
    }

    #[test]
    fn sanitizes_tls_url_parameters() {
        let (url, tls) = sanitize_url(
            "postgres://u:p@h:5432/db?sslmode=verify-ca&sslrootcert=%2Ftmp%2Fca.pem&application_name=x",
        )
        .unwrap();
        assert_eq!(tls.root_cert.as_deref(), Some("/tmp/ca.pem"));
        assert!(tls.skip_hostname_verification);
        assert_eq!(
            url,
            "postgres://u:p@h:5432/db?sslmode=require&application_name=x"
        );

        let (url, tls) =
            sanitize_url("postgres://h/db?sslmode=verify-full&SSLROOTCERT=/etc/ca.pem").unwrap();
        assert_eq!(tls.root_cert.as_deref(), Some("/etc/ca.pem"));
        assert!(!tls.skip_hostname_verification);
        assert_eq!(url, "postgres://h/db?sslmode=require");

        let (url, tls) = sanitize_url("postgres://h/db?SSLROOTCERT=/etc/ca.pem").unwrap();
        assert_eq!(tls.root_cert.as_deref(), Some("/etc/ca.pem"));
        assert!(!tls.skip_hostname_verification);
        assert_eq!(url, "postgres://h/db");

        let (url, tls) = sanitize_url("postgres://h/db?sslmode=require").unwrap();
        assert_eq!(tls, TlsOptions::default());
        assert_eq!(url, "postgres://h/db?sslmode=require");

        assert!(sanitize_url("postgres://h/db?sslcert=a.pem").is_err());
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
    }

    #[test]
    fn parses_multi_cert_pem_bundle_and_rejects_malformed_input() {
        // Two self-signed synthetic test CA certs with text headers between them,
        // matching cloud CA bundles like AWS RDS/Aurora global-bundle.pem.
        let bundle = concat!(
            "Subject: CN=test-ca-1\n",
            "-----BEGIN CERTIFICATE-----\n",
            "MIIBXTCCAQKgAwIBAgIUcI32jJ4u++D2yUrMAA5V6CEzWRcwCgYIKoZIzj0EAwIw\n",
            "FDESMBAGA1UEAwwJdGVzdC1jYS0xMB4XDTI2MTIxNDIzNDUyNFoXDTM2MTIxMTIz\n",
            "NDUyNFowFDESMBAGA1UEAwwJdGVzdC1jYS0xMFkwEwYHKoZIzj0CAQYIKoZIzj0D\n",
            "AQcDQgAEUdXJSobuQBYL52SN/OVmoajLUtbIi6YotJ7j3k0joUWx7fHQrGTR1xbf\n",
            "/TfQXgESW+SOq7s/ZpS9wVeM2cPgS6MyMDAwHQYDVR0OBBYEFOCU1TAm0pVwEZi3\n",
            "fKo9ar7865FbMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSQAwRgIhAIY9\n",
            "dp0g4eqYhxmUGRcy7IjvkvLGjeh31ung7lRiCgzRAiEAqdlyBwmEyomH3i583Pq5\n",
            "2kBAHwhqhGMr94mFmTzlBzk=\n",
            "-----END CERTIFICATE-----\r\n",
            "\r\n",
            "Subject: CN=test-ca-2\r\n",
            "-----BEGIN CERTIFICATE-----\r\n",
            "MIIBWzCCAQKgAwIBAgIUCzSMcwGBMxo7YcsBFGno1Ax16OgwCgYIKoZIzj0EAwIw\r\n",
            "FDESMBAGA1UEAwwJdGVzdC1jYS0yMB4XDTI2MTIxNDIzNDUyNFoXDTM2MTIxMTIz\r\n",
            "NDUyNFowFDESMBAGA1UEAwwJdGVzdC1jYS0yMFkwEwYHKoZIzj0CAQYIKoZIzj0D\r\n",
            "AQcDQgAEdaSGdiOsUCY/AbeSe9Uo8ETwLSfHI60ZeC+cp9e6JBBxEjmR1NZdbV4x\r\n",
            "B2E1o1VM1/WTZLVnsIziNUDpWYgFq6MyMDAwHQYDVR0OBBYEFE/hAPuzeemNi3TK\r\n",
            "DQNRTUaJyI+QMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDRwAwRAIgbiHd\r\n",
            "7GB3gXOkhfhqFYjdbj+eOzGCQYk3a3uwigGCtp8CIFHsLLQydySynQGCykiqzYFR\r\n",
            "jbHaTYzSOt82RKnUweT3\r\n",
            "-----END CERTIFICATE-----",
        );

        let certs = parse_pem_certificates(bundle.as_bytes()).unwrap();
        assert_eq!(certs.len(), 2);

        // End-to-end check that tls_connector loads every cert from a file.
        let tmp = std::env::temp_dir().join(format!(
            "qprof_pg_pem_test_{}.pem",
            std::process::id()
        ));
        std::fs::write(&tmp, bundle).unwrap();
        let conn_result = tls_connector(&TlsOptions {
            root_cert: Some(tmp.to_string_lossy().into_owned()),
            skip_hostname_verification: true,
        });
        let _ = std::fs::remove_file(&tmp);
        assert!(conn_result.is_ok());

        // Rejects empty/non-PEM content, unterminated blocks, and bad certs.
        assert!(parse_pem_certificates(b"not a cert").is_err());
        assert!(parse_pem_certificates(b"-----BEGIN CERTIFICATE-----\nAAAA").is_err());
        let bad = "-----BEGIN CERTIFICATE-----\nnot-base64!!\n-----END CERTIFICATE-----\n";
        assert!(parse_pem_certificates(bad.as_bytes()).is_err());
    }

    #[test]
    fn pg_index_metadata_maps_uniqueness_and_size() {
        let index = pg_index_schema(
            Some("orders_pkey".into()),
            Some("CREATE UNIQUE INDEX orders_pkey ON public.orders USING btree (id)".into()),
            Some(true),
            Some(123_456_789),
        );
        assert_eq!(index.name, "orders_pkey");
        assert!(index.unique);
        assert_eq!(index.size_bytes, Some(123_456_789));
        assert!(index.definition.is_some());

        let partitioned = pg_index_schema(Some("idx".into()), None, Some(false), Some(0));
        assert_eq!(partitioned.size_bytes, None);
        assert!(!partitioned.unique);
    }

    #[test]
    fn cache_hit_formula_is_sane() {
        let hit = 900i64;
        let read = 100i64;
        let pct = hit as f64 * 100.0 / (hit + read) as f64;
        assert!((pct - 90.0).abs() < f64::EPSILON);
    }

    #[test]
    fn sanitize_url_handles_uppercase_scheme_and_fragment() {
        let (clean, tls) = sanitize_url(
            "POSTGRES://u:p@host:5432/db?sslmode=verify-ca&sslrootcert=/ca.pem#section",
        )
        .unwrap();
        assert_eq!(clean, "POSTGRES://u:p@host:5432/db?sslmode=require");
        assert!(tls.skip_hostname_verification);
        assert_eq!(tls.root_cert.as_deref(), Some("/ca.pem"));

        let (no_query, _) = sanitize_url("PostgreSQL://u:p@host/db#frag").unwrap();
        assert_eq!(no_query, "PostgreSQL://u:p@host/db");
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
