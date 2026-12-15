mod plan;

pub use plan::{
    mysql_json_plan_report, mysql_json_plan_signature, mysql_plan_report, mysql_tree_plan_report,
};

use crate::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT, DEFAULT_KEEPALIVE_IDLE,
    DEFAULT_STATEMENT_TIMEOUT_MS, QueryBatch, QuerySource, Reconnectable, with_reconnect_retry,
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder, Row, Value};
use qprof_core::history::PlanSource;
use qprof_core::model::{
    ColumnSchema, Engine, IndexSchema, PlanReport, QueryRow, SessionRow, TableSchema,
};
use qprof_core::sql::{
    extract_tables, first_keyword, is_truncated_digest, normalize_for_explain,
    replace_mysql_placeholders,
};

pub struct MySqlSource {
    opts: Opts,
    conn: Conn,
    max_rows: usize,
    /// Database selected by the URL, restored after EXPLAIN switches schemas.
    initial_db: Option<String>,
    /// True on MySQL 8.0+ where `events_statements_summary_by_digest` exposes
    /// `QUERY_SAMPLE_TEXT` (used in memory for EXPLAIN; never persisted).
    has_sample_text: bool,
}

#[derive(Debug, Clone, Copy)]
enum MySqlExplainFormat {
    Tree,
    Json,
    Traditional,
}

impl MySqlSource {
    pub fn connect(url: &str, max_rows: usize) -> Result<Self> {
        // The driver only knows the mysql:// scheme; MariaDB is wire-compatible.
        let normalized = if url.to_ascii_lowercase().starts_with("mariadb://") {
            format!("mysql://{}", &url["mariadb://".len()..])
        } else {
            url.to_string()
        };
        let parsed =
            Opts::from_url(&normalized).map_err(|e| anyhow!("invalid MySQL URL: {e}"))?;
        let opts = apply_default_timeouts(parsed);
        let mut conn = Conn::new(opts.clone())
            .context("connecting to MySQL (check host, credentials and TLS settings)")?;
        apply_statement_timeout(&mut conn);
        let initial_db = query_current_db(&mut conn);
        let has_sample_text = detect_query_sample_text(&mut conn);
        Ok(Self {
            opts,
            conn,
            max_rows,
            initial_db,
            has_sample_text,
        })
    }

    fn reconnect_inner(&mut self) -> Result<()> {
        self.conn = Conn::new(self.opts.clone()).context("reconnecting to MySQL")?;
        apply_statement_timeout(&mut self.conn);
        self.initial_db = query_current_db(&mut self.conn);
        self.has_sample_text = detect_query_sample_text(&mut self.conn);
        Ok(())
    }

    /// Restore the session's initial database after `select_db` for EXPLAIN.
    /// When connected without a default database (`initial_db == None`), resets
    /// the connection so the EXPLAINed schema never leaks into subsequent calls.
    fn restore_initial_db(&mut self, switched: bool) {
        if !switched {
            return;
        }
        let restored = match self.initial_db.as_deref() {
            Some(db) => self.conn.select_db(db).is_ok(),
            None => self.conn.reset().is_ok(),
        };
        if !restored {
            let _ = self.reconnect_inner();
        }
    }

    fn fetch_queries_inner(&mut self) -> Result<QueryBatch> {
        let sample_col = if self.has_sample_text {
            ", QUERY_SAMPLE_TEXT"
        } else {
            ""
        };
        let fetch_limit = self.max_rows.saturating_add(1);
        let sql = format!(
            "SELECT SCHEMA_NAME, DIGEST, DIGEST_TEXT, COUNT_STAR, SUM_TIMER_WAIT,
                    SUM_ROWS_SENT, SUM_ROWS_EXAMINED, SUM_NO_INDEX_USED,
                    SUM_NO_GOOD_INDEX_USED, SUM_CREATED_TMP_DISK_TABLES,
                    SUM_SORT_MERGE_PASSES,
                    UNIX_TIMESTAMP(FIRST_SEEN), UNIX_TIMESTAMP(LAST_SEEN){sample_col}
             FROM performance_schema.events_statements_summary_by_digest
             WHERE DIGEST IS NOT NULL AND DIGEST_TEXT IS NOT NULL
             ORDER BY SUM_TIMER_WAIT DESC
             LIMIT {fetch_limit}"
        );
        let rows: Vec<Row> = self.conn.query(sql).context(
            "reading performance_schema.events_statements_summary_by_digest \
                      (is performance_schema enabled and do you have SELECT on it?)",
        )?;

        let truncated = rows.len() > self.max_rows;
        let mut out = Vec::with_capacity(rows.len().min(self.max_rows));
        for row in rows.into_iter().take(self.max_rows) {
            let v = row.unwrap();
            let ctx = "reading digest summary";
            let query = as_string(row_cell(&v, 2, ctx)?).unwrap_or_default();
            if query.trim().is_empty() {
                continue;
            }
            let calls = as_u64(row_cell(&v, 3, ctx)?).unwrap_or(0);
            let total_ms = as_f64(row_cell(&v, 4, ctx)?).unwrap_or(0.0) / 1_000_000_000.0;
            let rows_examined = as_u64(row_cell(&v, 6, ctx)?);
            let no_index = match (
                as_u64(row_cell(&v, 7, ctx)?),
                as_u64(row_cell(&v, 8, ctx)?),
            ) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            };
            let sample_query = if self.has_sample_text {
                v.get(13)
                    .and_then(as_string)
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            out.push(QueryRow {
                digest: as_string(row_cell(&v, 1, ctx)?).unwrap_or_default(),
                tables: extract_tables(&query),
                query,
                schema: as_string(row_cell(&v, 0, ctx)?),
                database: None,
                // MySQL's digest aggregates are not broken down per user.
                user: None,
                calls,
                total_time_ms: total_ms,
                mean_time_ms: if calls == 0 {
                    0.0
                } else {
                    total_ms / calls as f64
                },
                max_time_ms: None,
                rows_examined,
                rows_sent: as_u64(row_cell(&v, 5, ctx)?),
                no_index_used: no_index,
                tmp_disk_tables: as_u64(row_cell(&v, 9, ctx)?),
                sort_merge_passes: as_u64(row_cell(&v, 10, ctx)?),
                blocks_touched: None,
                shared_blks_hit: None,
                shared_blks_read: None,
                temp_blks_written: None,
                cache_hit_pct: None,
                first_seen: as_timestamp(row_cell(&v, 11, ctx)?),
                last_seen: as_timestamp(row_cell(&v, 12, ctx)?),
                sample_query,
                interval: None,
            });
        }
        Ok(QueryBatch {
            rows: out,
            truncated,
        })
    }

    fn fetch_sessions_inner(&mut self) -> Result<Vec<SessionRow>> {
        let sql = "SELECT t.PROCESSLIST_ID, t.PROCESSLIST_USER,
                          CONCAT(t.PROCESSLIST_HOST, ':', t.PROCESSLIST_PORT),
                          t.PROCESSLIST_DB, t.PROCESSLIST_COMMAND,
                          t.PROCESSLIST_STATE, t.PROCESSLIST_TIME, t.PROCESSLIST_INFO
                   FROM performance_schema.threads t
                   WHERE t.PROCESSLIST_ID IS NOT NULL
                     AND t.PROCESSLIST_USER IS NOT NULL
                   ORDER BY t.PROCESSLIST_TIME DESC
                   LIMIT 500";
        let rows: Vec<Row> = self
            .conn
            .query(sql)
            .context("reading performance_schema.threads")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let v = row.unwrap();
            let ctx = "reading sessions";
            let command = as_string(row_cell(&v, 4, ctx)?);
            let state = as_string(row_cell(&v, 5, ctx)?);
            let state = match (command, state) {
                (Some(cmd), Some(st)) if cmd.eq_ignore_ascii_case("query") => Some(st),
                (Some(cmd), _) => Some(cmd),
                (None, st) => st,
            };
            out.push(SessionRow {
                id: as_string(row_cell(&v, 0, ctx)?).unwrap_or_default(),
                user: as_string(row_cell(&v, 1, ctx)?),
                host: as_string(row_cell(&v, 2, ctx)?),
                database: as_string(row_cell(&v, 3, ctx)?),
                state,
                duration_ms: as_u64(row_cell(&v, 6, ctx)?).map(|s| s as f64 * 1000.0),
                query: as_string(row_cell(&v, 7, ctx)?),
            });
        }
        Ok(out)
    }

    fn fetch_table_schemas_inner(
        &mut self,
        tables: &[String],
        default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>> {
        let mut current_schema = default_schema.map(str::to_string);
        if current_schema.is_none() {
            let rows: Vec<Row> = self.conn.query("SELECT DATABASE()")?;
            if let Some(row) = rows.into_iter().next() {
                let v = row.unwrap();
                current_schema = v.first().and_then(as_string);
            }
        }

        let mut out = Vec::with_capacity(tables.len());
        for requested in tables {
            let (schema, name) = split_requested(requested, current_schema.as_deref());
            let Some(schema) = schema else {
                out.push(TableSchema {
                    schema: String::new(),
                    name: name.clone(),
                    kind: None,
                    row_estimate: None,
                    size_bytes: None,
                    columns: Vec::new(),
                    indexes: Vec::new(),
                    note: Some(
                        "no schema: the query does not name one and no default schema is known"
                            .to_string(),
                    ),
                });
                continue;
            };

            let info: Vec<Row> = self
                .conn
                .exec(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, ENGINE,
                            TABLE_ROWS,
                            COALESCE(DATA_LENGTH, 0) + COALESCE(INDEX_LENGTH, 0)
                     FROM information_schema.TABLES
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                    (schema.as_str(), name.as_str()),
                )
                .with_context(|| format!("reading information_schema.TABLES for {requested}"))?;
            let Some(row) = info.into_iter().next() else {
                out.push(TableSchema {
                    schema,
                    name,
                    kind: None,
                    row_estimate: None,
                    size_bytes: None,
                    columns: Vec::new(),
                    indexes: Vec::new(),
                    note: Some(
                        "not found in information_schema.TABLES (check the schema and identifier case)"
                            .to_string(),
                    ),
                });
                continue;
            };
            let v = row.unwrap();
            let ctx = "reading information_schema.TABLES";
            let actual_schema = as_string(row_cell(&v, 0, ctx)?).unwrap_or(schema);
            let actual_name = as_string(row_cell(&v, 1, ctx)?).unwrap_or(name);
            let table_type = as_string(row_cell(&v, 2, ctx)?);
            let engine = as_string(row_cell(&v, 3, ctx)?).filter(|s| !s.is_empty());
            let kind = engine.or(table_type);
            let row_estimate = as_u64(row_cell(&v, 4, ctx)?);
            let size_bytes = as_u64(row_cell(&v, 5, ctx)?);

            let column_rows: Vec<Row> = self
                .conn
                .exec(
                    "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY,
                            COLUMN_DEFAULT, EXTRA
                     FROM information_schema.COLUMNS
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                     ORDER BY ORDINAL_POSITION",
                    (actual_schema.as_str(), actual_name.as_str()),
                )
                .with_context(|| format!("reading information_schema.COLUMNS for {requested}"))?;
            let mut columns = Vec::with_capacity(column_rows.len());
            for row in column_rows {
                let v = row.unwrap();
                let ctx = "reading information_schema.COLUMNS";
                columns.push(ColumnSchema {
                    name: as_string(row_cell(&v, 0, ctx)?).unwrap_or_default(),
                    data_type: as_string(row_cell(&v, 1, ctx)?).unwrap_or_default(),
                    nullable: as_string(row_cell(&v, 2, ctx)?)
                        .is_some_and(|s| s.eq_ignore_ascii_case("YES")),
                    key: as_string(row_cell(&v, 3, ctx)?).filter(|s| !s.is_empty()),
                    default: as_string(row_cell(&v, 4, ctx)?),
                    extra: as_string(row_cell(&v, 5, ctx)?).filter(|s| !s.is_empty()),
                });
            }

            let index_rows: Vec<Row> = self
                .conn
                .exec(
                    "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE
                     FROM information_schema.STATISTICS
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                     ORDER BY INDEX_NAME, SEQ_IN_INDEX",
                    (actual_schema.as_str(), actual_name.as_str()),
                )
                .with_context(|| {
                    format!("reading information_schema.STATISTICS for {requested}")
                })?;
            let mut indexes: Vec<IndexSchema> = Vec::new();
            for row in index_rows {
                let v = row.unwrap();
                let ctx = "reading information_schema.STATISTICS";
                let index_name = as_string(row_cell(&v, 0, ctx)?).unwrap_or_default();
                let unique = as_u64(row_cell(&v, 1, ctx)?) == Some(0);
                let column = as_string(row_cell(&v, 2, ctx)?).unwrap_or_default();
                let kind = as_string(row_cell(&v, 3, ctx)?);
                if let Some(existing) = indexes.iter_mut().find(|i| i.name == index_name) {
                    if !column.is_empty() {
                        existing.columns.push(column);
                    }
                } else {
                    indexes.push(IndexSchema {
                        name: index_name,
                        columns: if column.is_empty() {
                            Vec::new()
                        } else {
                            vec![column]
                        },
                        unique,
                        kind,
                        definition: None,
                        size_bytes: None,
                    });
                }
            }

            out.push(TableSchema {
                schema: actual_schema,
                name: actual_name,
                kind,
                row_estimate,
                size_bytes,
                columns,
                indexes,
                note: None,
            });
        }
        Ok(out)
    }

    fn explain_any_format(&mut self, sql: &str) -> Result<(PlanReport, MySqlExplainFormat)> {
        let tree = match self
            .conn
            .query::<Row, _>(format!("EXPLAIN FORMAT=TREE {sql}"))
        {
            Ok(rows) => mysql_tree_plan_report(&mysql_rows_text(rows)).ok(),
            Err(error) => {
                if !should_fallback_mysql_explain_format(&error) {
                    return Err(error).context("running EXPLAIN (the statement was not executed)");
                }
                None
            }
        };
        if let Some(report) = &tree
            && report.cost_basis.is_some()
        {
            return Ok((report.clone(), MySqlExplainFormat::Tree));
        }

        let json = match self
            .conn
            .query::<Row, _>(format!("EXPLAIN FORMAT=JSON {sql}"))
        {
            Ok(rows) => mysql_json_plan_report(&mysql_rows_text(rows)).ok(),
            Err(error) => {
                if !should_fallback_mysql_explain_format(&error) {
                    return Err(error).context("running EXPLAIN (the statement was not executed)");
                }
                None
            }
        };
        if let Some(report) = json
            && report.cost_basis.is_some()
        {
            return Ok((report, MySqlExplainFormat::Json));
        }
        if let Some(report) = tree {
            return Ok((report, MySqlExplainFormat::Tree));
        }

        let rows: Vec<Row> = self
            .conn
            .query(format!("EXPLAIN {sql}"))
            .context("running traditional EXPLAIN (TREE/JSON fallbacks also failed)")?;
        if rows.is_empty() {
            bail!("EXPLAIN returned no rows");
        }
        let columns: Vec<String> = rows[0]
            .columns_ref()
            .iter()
            .map(|column| column.name_str().into_owned())
            .collect();
        let lower: Vec<String> = columns.iter().map(|c| c.to_ascii_lowercase()).collect();
        if !lower.iter().any(|c| c == "id") || !lower.iter().any(|c| c == "table") {
            bail!(
                "unexpected EXPLAIN output (missing id/table columns); the server may be \
                 configured for JSON EXPLAIN format"
            );
        }
        let data: Vec<Vec<Option<String>>> = rows
            .into_iter()
            .map(|row| {
                let values = row.unwrap();
                (0..columns.len())
                    .map(|i| values.get(i).and_then(as_string))
                    .collect()
            })
            .collect();
        let report = mysql_plan_report(&columns, &data);
        Ok((report, MySqlExplainFormat::Traditional))
    }

    /// Temporarily switch to `schema` (if provided) for an EXPLAIN call,
    /// always restoring the session's initial database afterwards.
    fn with_explain_schema<T>(
        &mut self,
        schema: Option<&str>,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let mut switched = false;
        if let Some(schema) = schema.filter(|s| !s.is_empty()) {
            self.conn
                .select_db(schema)
                .with_context(|| format!("selecting schema {schema:?} for EXPLAIN"))?;
            switched = true;
        }
        let result = f(self);
        self.restore_initial_db(switched);
        result
    }

    fn explain_query_inner(&mut self, row: &QueryRow) -> Result<PlanReport> {
        let (sql, params, plan_source) = prepare_mysql_explain_sql(row, false)?;

        let (mut report, format) = self.with_explain_schema(row.schema.as_deref(), |this| {
            let (mut report, format) = this.explain_any_format(&sql)?;
            // When TREE succeeded, also fetch the lightweight JSON signature so
            // plan hashes match background history checks 100% consistently.
            // Surface transport errors instead of swallowing them so reconnect-retry
            // runs and the connection is never left out of sync.
            if report.signature.is_none() {
                match this
                    .conn
                    .query::<Row, _>(format!("EXPLAIN FORMAT=JSON {sql}"))
                {
                    Ok(rows) => {
                        report.signature =
                            mysql_json_plan_signature(&mysql_rows_text(rows)).ok();
                    }
                    Err(err) if is_mysql_driver_transport_error(&err) => {
                        return Err(err).context("fetching EXPLAIN FORMAT=JSON signature");
                    }
                    Err(_) => {}
                }
            }
            Ok((report, format))
        })?;
        report.plan_source = plan_source;
        report.note = Some(mysql_note(
            format,
            params,
            plan_source,
            report.cost_basis.is_some(),
        ));
        Ok(report)
    }

    fn explain_for_history_inner(&mut self, row: &QueryRow) -> Result<PlanReport> {
        let (sql, params, plan_source) = prepare_mysql_explain_sql(row, true)?;
        let mut report = self.with_explain_schema(row.schema.as_deref(), |this| {
            this.conn
                .query::<Row, _>(format!("EXPLAIN FORMAT=JSON {sql}"))
                .context("running EXPLAIN FORMAT=JSON for plan tracking")
                .and_then(|rows| mysql_json_plan_report(&mysql_rows_text(rows)))
        })?;
        report.plan_source = plan_source;
        report.note = Some(mysql_note(
            MySqlExplainFormat::Json,
            params,
            plan_source,
            report.cost_basis.is_some(),
        ));
        Ok(report)
    }
}

fn query_current_db(conn: &mut Conn) -> Option<String> {
    conn.query::<Row, _>("SELECT DATABASE()")
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|row| row.unwrap().first().and_then(as_string))
}

fn row_cell<'a>(v: &'a [Value], idx: usize, ctx: &str) -> Result<&'a Value> {
    v.get(idx).with_context(|| {
        format!(
            "unexpected MySQL row shape while {ctx}: missing column {idx} (got {} column(s))",
            v.len()
        )
    })
}

fn detect_query_sample_text(conn: &mut Conn) -> bool {
    conn.query::<Row, _>(
        "SELECT 1 FROM information_schema.COLUMNS
         WHERE TABLE_SCHEMA = 'performance_schema'
           AND TABLE_NAME = 'events_statements_summary_by_digest'
           AND COLUMN_NAME = 'QUERY_SAMPLE_TEXT'
         LIMIT 1",
    )
    .map(|rows| !rows.is_empty())
    .unwrap_or(false)
}

fn prepare_mysql_explain_sql(
    row: &QueryRow,
    read_only_only: bool,
) -> Result<(String, usize, PlanSource)> {
    // Prefer MySQL 8.0+ QUERY_SAMPLE_TEXT when available and safe (never
    // persisted to SQLite). Fall back to placeholder-replaced DIGEST_TEXT.
    if let Some(sample) = row.sample_query.as_deref()
        && !sample.trim().is_empty()
        && !is_truncated_digest(sample)
        && (!read_only_only || matches!(first_keyword(sample).as_deref(), Some("SELECT" | "WITH")))
        && let Ok(sql) = normalize_for_explain(sample, Engine::MySql)
    {
        return Ok((sql, 0, PlanSource::SampleText));
    }

    if is_truncated_digest(&row.query) {
        bail!("the digest text is truncated (ends with ...), so it cannot be EXPLAINed safely");
    }
    if read_only_only && !matches!(first_keyword(&row.query).as_deref(), Some("SELECT" | "WITH")) {
        bail!("automatic plan tracking only explains SELECT/WITH statements");
    }
    let (rewritten, params) = replace_mysql_placeholders(&row.query);
    let sql = normalize_for_explain(&rewritten, Engine::MySql)?;
    Ok((sql, params, PlanSource::DigestApprox))
}

fn mysql_rows_text(rows: Vec<Row>) -> String {
    let mut out = Vec::new();
    for row in rows {
        for value in row.unwrap() {
            if let Some(text) = as_string(&value) {
                out.push(text);
            }
        }
    }
    out.join("\n")
}

fn mysql_note(
    format: MySqlExplainFormat,
    params: usize,
    source: PlanSource,
    has_costs: bool,
) -> String {
    let mut note = String::from("EXPLAIN only; the statement was not executed.");
    if source == PlanSource::SampleText {
        note.push_str(
            " Planned from MySQL's in-memory QUERY_SAMPLE_TEXT (literals are not saved to disk).",
        );
    } else if params > 0 {
        note.push_str(&format!(
            " {params} '?' placeholder(s) were replaced with 1, so the plan is approximate."
        ));
    }
    match format {
        MySqlExplainFormat::Tree if has_costs => note.push_str(
            " Cost shares use MySQL per-iterator estimated costs from EXPLAIN FORMAT=TREE; \
             they are not measured time.",
        ),
        MySqlExplainFormat::Tree => {
            note.push_str(" This server supplied a TREE plan but no cost estimates.");
        }
        MySqlExplainFormat::Json => note.push_str(
            " TREE costs were unavailable; cost shares use table-level estimates from \
             EXPLAIN FORMAT=JSON, not measured time.",
        ),
        MySqlExplainFormat::Traditional => {
            note.push_str(" Estimated-cost shares are unavailable on this server.");
        }
    }
    note
}

fn apply_default_timeouts(opts: Opts) -> Opts {
    let mut builder = OptsBuilder::from_opts(opts.clone());
    if opts.get_tcp_connect_timeout().is_none() {
        builder = builder.tcp_connect_timeout(Some(DEFAULT_CONNECT_TIMEOUT));
    }
    if opts.get_read_timeout().is_none() {
        builder = builder.read_timeout(Some(DEFAULT_IO_TIMEOUT));
    }
    if opts.get_write_timeout().is_none() {
        builder = builder.write_timeout(Some(DEFAULT_IO_TIMEOUT));
    }
    if opts.get_tcp_keepalive_time_ms().is_none() {
        builder = builder.tcp_keepalive_time_ms(Some(DEFAULT_KEEPALIVE_IDLE.as_millis() as u32));
    }
    Opts::from(builder)
}

fn apply_statement_timeout(conn: &mut Conn) {
    // MySQL 5.7+ uses `max_execution_time` (ms); MariaDB uses
    // `max_statement_time` (seconds). Best-effort so proxies/older servers
    // without either variable still connect cleanly.
    if conn
        .query_drop(format!(
            "SET SESSION max_execution_time = {DEFAULT_STATEMENT_TIMEOUT_MS}"
        ))
        .is_err()
    {
        let secs = DEFAULT_STATEMENT_TIMEOUT_MS as f64 / 1000.0;
        let _ = conn.query_drop(format!("SET SESSION max_statement_time = {secs}"));
    }
}

fn is_mysql_driver_transport_error(err: &mysql::Error) -> bool {
    match err {
        mysql::Error::IoError(_) => true,
        mysql::Error::DriverError(
            mysql::DriverError::ConnectTimeout
            | mysql::DriverError::Timeout
            | mysql::DriverError::PacketOutOfSync,
        ) => true,
        mysql::Error::MySqlError(me) => matches!(me.code, 1053 | 2006 | 2013 | 4031),
        _ => false,
    }
}

/// Whether a `MySqlError` from `EXPLAIN FORMAT=TREE|JSON` might indicate an
/// unsupported format on an older MySQL/MariaDB server (worth trying a fallback
/// format) rather than a transport drop, permission denial, missing table, or
/// statement timeout (which must fail immediately without extra round-trips).
fn should_fallback_mysql_explain_format(err: &mysql::Error) -> bool {
    if is_mysql_driver_transport_error(err) {
        return false;
    }
    match err {
        mysql::Error::MySqlError(me) => {
            // 1064 = syntax error (MariaDB/old MySQL rejecting FORMAT=TREE),
            // 1235 = ER_NOT_SUPPORTED_YET, 1810/1818 or messages mentioning format/EXPLAIN.
            // Permission (1044/1045/1142/1143), missing DB/table/column (1049/1054/1146),
            // and timeouts (3024/1969) fail immediately without extra round-trips.
            if matches!(
                me.code,
                1044 | 1045 | 1049 | 1054 | 1142 | 1143 | 1146 | 1356 | 1969 | 3024
            ) {
                return false;
            }
            matches!(me.code, 1064 | 1235)
                || me.message.to_ascii_lowercase().contains("format")
                || me.message.to_ascii_lowercase().contains("explain")
        }
        _ => false,
    }
}

impl Reconnectable for MySqlSource {
    fn is_transport_error(&self, err: &anyhow::Error) -> bool {
        err.chain().any(|cause| {
            cause
                .downcast_ref::<mysql::Error>()
                .is_some_and(is_mysql_driver_transport_error)
                || cause.downcast_ref::<std::io::Error>().is_some()
        })
    }

    fn reconnect(&mut self) -> Result<()> {
        self.reconnect_inner()
    }
}

impl QuerySource for MySqlSource {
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
        with_reconnect_retry(self, "EXPLAIN", |s| s.explain_query_inner(row))
    }

    fn explain_for_history(&mut self, row: &QueryRow) -> Result<PlanReport> {
        with_reconnect_retry(self, "history EXPLAIN", |s| {
            s.explain_for_history_inner(row)
        })
    }
}

fn split_requested(requested: &str, default_schema: Option<&str>) -> (Option<String>, String) {
    match requested.split_once('.') {
        Some((schema, table)) if !schema.is_empty() && !table.is_empty() => {
            (Some(schema.to_string()), table.to_string())
        }
        _ => (default_schema.map(str::to_string), requested.to_string()),
    }
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Int(i) => u64::try_from(*i).ok(),
        Value::UInt(u) => Some(*u),
        Value::Float(f) if *f >= 0.0 => Some(*f as u64),
        Value::Double(f) if *f >= 0.0 => Some(*f as u64),
        Value::Bytes(b) => std::str::from_utf8(b).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::UInt(u) => Some(*u as f64),
        Value::Float(f) => Some(*f as f64),
        Value::Double(f) => Some(*f),
        Value::Bytes(b) => std::str::from_utf8(b).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::Int(i) => Some(i.to_string()),
        Value::UInt(u) => Some(u.to_string()),
        Value::Float(f) => Some(f.to_string()),
        Value::Double(f) => Some(f.to_string()),
        Value::Date(y, m, d, h, mi, s, _) => {
            Some(format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}"))
        }
        Value::Time(_, _, _, _, _, _) => Some(v.as_sql(true)),
    }
}

/// `UNIX_TIMESTAMP()` result (seconds, possibly fractional) to UTC.
fn as_timestamp(v: &Value) -> Option<DateTime<Utc>> {
    let secs = as_f64(v)?;
    if secs <= 0.0 {
        return None;
    }
    let whole = secs.floor() as i64;
    let nanos = ((secs - secs.floor()) * 1_000_000_000.0) as u32;
    DateTime::<Utc>::from_timestamp(whole, nanos.min(999_999_999))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_url_forms() {
        let opts = Opts::from_url("mysql://user:pass@localhost/app?socket=%2Ftmp%2Fmysql.sock")
            .expect("socket URL");
        assert_eq!(opts.get_socket(), Some("/tmp/mysql.sock"));
        assert_eq!(opts.get_db_name(), Some("app"));

        let opts = Opts::from_url("mysql://user:pass@[::1]:3306/app").expect("IPv6 URL");
        assert_eq!(opts.get_db_name(), Some("app"));

        let opts = Opts::from_url("mysql://u:p@h/app?root_cert_path=%2Fetc%2Fssl%2Fca.pem")
            .expect("TLS URL");
        assert!(opts.get_ssl_opts().is_some());

        let opts = Opts::from_url("mysql://u:p@h/app?danger_skip_domain_validation=false")
            .expect("system-TLS URL");
        assert!(opts.get_ssl_opts().is_some());
    }

    #[test]
    fn splits_qualified_and_unqualified_names() {
        assert_eq!(
            split_requested("shop.orders", None),
            (Some("shop".to_string()), "orders".to_string())
        );
        assert_eq!(
            split_requested("orders", Some("shop")),
            (Some("shop".to_string()), "orders".to_string())
        );
        assert_eq!(
            split_requested("Orders", None),
            (None, "Orders".to_string())
        );
    }

    #[test]
    fn default_timeouts_are_applied_and_error_classification_avoids_spurious_fallbacks() {
        let base = Opts::from_url("mysql://u:p@127.0.0.1:3306/app").unwrap();
        let with_defaults = apply_default_timeouts(base);
        assert_eq!(
            with_defaults.get_tcp_connect_timeout(),
            Some(DEFAULT_CONNECT_TIMEOUT)
        );
        assert_eq!(with_defaults.get_read_timeout(), Some(&DEFAULT_IO_TIMEOUT));
        assert_eq!(with_defaults.get_write_timeout(), Some(&DEFAULT_IO_TIMEOUT));

        // Transport errors trigger reconnect and do not fall back EXPLAIN formats.
        let closed = mysql::Error::DriverError(mysql::DriverError::Timeout);
        assert!(is_mysql_driver_transport_error(&closed));
        assert!(!should_fallback_mysql_explain_format(&closed));

        // Permission denied / missing table must fail immediately (no reconnect, no fallback).
        let denied = mysql::Error::MySqlError(mysql::MySqlError {
            state: "42000".into(),
            message: "SELECT command denied".into(),
            code: 1142,
        });
        assert!(!is_mysql_driver_transport_error(&denied));
        assert!(!should_fallback_mysql_explain_format(&denied));

        // Unsupported EXPLAIN format on older servers falls back cleanly.
        let unsupported = mysql::Error::MySqlError(mysql::MySqlError {
            state: "42000".into(),
            message: "This version of MySQL doesn't yet support 'EXPLAIN FORMAT=TREE'".into(),
            code: 1235,
        });
        assert!(!is_mysql_driver_transport_error(&unsupported));
        assert!(should_fallback_mysql_explain_format(&unsupported));
    }
}
