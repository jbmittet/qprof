mod conn;
mod plan;

pub use plan::{
    mysql_json_plan_report, mysql_json_plan_signature, mysql_plan_report, mysql_tree_plan_report,
};

use crate::{QueryBatch, QuerySource, Reconnectable, with_reconnect_retry};
use conn::{
    apply_default_timeouts, apply_statement_timeout, as_f64, as_string, as_timestamp, as_u64,
    detect_query_sample_text, is_mysql_driver_transport_error, mysql_note, mysql_rows_text,
    prepare_mysql_explain_sql, query_current_db, row_cell, should_fallback_mysql_explain_format,
    split_requested,
};
use anyhow::{Context, Result, anyhow, bail};
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, Row};
use qprof_core::model::{
    ColumnSchema, IndexSchema, PlanReport, QueryRow, SessionRow, TableSchema,
};
use qprof_core::sql::extract_tables;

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
pub(super) enum MySqlExplainFormat {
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

