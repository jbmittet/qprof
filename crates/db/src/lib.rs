//! Query-performance sources: MySQL (performance_schema), PostgreSQL
//! (pg_stat_statements) and a synthetic demo dataset.

pub mod demo;
pub mod mysql;
pub(crate) mod plan_common;
pub mod postgres;
pub mod worker;

use anyhow::{Result, bail};
use db_tools_core::model::{Engine, PlanReport, QueryRow, SessionRow, TableSchema};

/// Maximum number of aggregate rows pulled per refresh. Sorting and filtering
/// happen client-side so that ordering is exact across all fetched rows.
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// A connected database that can expose query-performance aggregates and live
/// sessions. `Send` so it can be moved to the background worker
/// (see [`worker::DbHandle`]).
pub trait QuerySource: Send {
    /// Aggregated statement statistics. MySQL:
    /// `performance_schema.events_statements_summary_by_digest`;
    /// PostgreSQL: `pg_stat_statements`.
    fn fetch_queries(&mut self) -> Result<Vec<QueryRow>>;

    /// Live sessions. MySQL: `performance_schema.threads`;
    /// PostgreSQL: `pg_stat_activity`.
    fn fetch_sessions(&mut self) -> Result<Vec<SessionRow>>;

    /// Columns and indexes for tables referenced by a query. The result is
    /// positionally aligned with `tables` (one entry per requested name, with
    /// a `note` when a table cannot be resolved). `default_schema` resolves
    /// unqualified names; PostgreSQL ignores it and uses `search_path`.
    fn fetch_table_schemas(
        &mut self,
        tables: &[String],
        default_schema: Option<&str>,
    ) -> Result<Vec<TableSchema>>;

    /// Plan a statement with plain EXPLAIN (never ANALYZE, so it is not
    /// executed). MySQL tries FORMAT=TREE, then FORMAT=JSON, then traditional
    /// EXPLAIN; PostgreSQL uses FORMAT=JSON with a FORMAT=TEXT fallback.
    /// Returned cost percentages are planner estimates, not measured time.
    /// Placeholders are approximated: MySQL `?` becomes `1`; PostgreSQL `$n`
    /// are replaced with NULL.
    fn explain_query(&mut self, row: &QueryRow) -> Result<PlanReport>;
}

pub fn connect(
    url: &str,
    engine_hint: Option<Engine>,
    max_rows: usize,
) -> Result<Box<dyn QuerySource>> {
    let engine = match engine_hint {
        Some(e) => e,
        None => detect_engine(url)?,
    };
    match engine {
        Engine::MySql => Ok(Box::new(mysql::MySqlSource::connect(url, max_rows)?)),
        Engine::Postgres => Ok(Box::new(postgres::PostgresSource::connect(url, max_rows)?)),
        Engine::Demo => Ok(Box::new(demo::DemoSource::new())),
    }
}

pub fn detect_engine(url: &str) -> Result<Engine> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        Ok(Engine::MySql)
    } else if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        Ok(Engine::Postgres)
    } else if lower == "demo" || lower.starts_with("demo://") {
        Ok(Engine::Demo)
    } else {
        bail!(
            "cannot detect database engine from URL; use mysql://… or postgres://…, or pass --engine"
        )
    }
}

/// Redact the password portion of a connection URL for display.
pub fn redact_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let rest = &url[scheme_end + 3..];
        if let Some(at) = rest.find('@') {
            let userinfo = &rest[..at];
            if let Some(colon) = userinfo.find(':') {
                return format!(
                    "{}://{}:***@{}",
                    &url[..scheme_end],
                    &userinfo[..colon],
                    &rest[at + 1..]
                );
            }
        }
    }
    url.to_string()
}
