//! Query-performance sources: MySQL (performance_schema), PostgreSQL
//! (pg_stat_statements) and a synthetic demo dataset.

pub mod demo;
pub mod mysql;
pub(crate) mod pg_plan;
pub(crate) mod plan_common;
pub mod postgres;
pub mod worker;

use anyhow::{Context, Result, bail};
use qprof_core::model::{Engine, PlanReport, QueryRow, SessionRow, TableSchema};
use std::time::Duration;

/// Maximum number of aggregate rows pulled per refresh. Sorting and filtering
/// happen client-side so that ordering is exact across all fetched rows.
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// Default connection, I/O, keepalive, and server-side statement timeouts so a
/// silent network partition or locked catalog fails fast instead of hanging
/// `db-worker` forever.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 15_000;

pub(crate) trait Reconnectable {
    /// Whether `err` indicates a broken transport/connection (eligible for a
    /// single reconnect-and-retry) rather than a deterministic SQL, permission,
    /// or local validation error.
    fn is_transport_error(&self, err: &anyhow::Error) -> bool;
    fn reconnect(&mut self) -> Result<()>;
}

/// Run a database operation, reconnecting and retrying once ONLY when the
/// failure indicates a broken transport/connection.
pub(crate) fn with_reconnect_retry<S, T>(
    source: &mut S,
    op_name: &str,
    mut f: impl FnMut(&mut S) -> Result<T>,
) -> Result<T>
where
    S: Reconnectable,
{
    match f(source) {
        Ok(v) => Ok(v),
        Err(first) if source.is_transport_error(&first) => {
            source
                .reconnect()
                .with_context(|| format!("{op_name} failed ({first:#}) and reconnect failed"))?;
            f(source)
                .with_context(|| format!("{op_name} failed after reconnect (first error: {first:#})"))
        }
        Err(first) => Err(first),
    }
}

/// One fetched snapshot of aggregated query rows plus whether the server had
/// additional rows beyond `max_rows`.
#[derive(Debug, Clone, Default)]
pub struct QueryBatch {
    pub rows: Vec<QueryRow>,
    pub truncated: bool,
}

/// A connected database that can expose query-performance aggregates and live
/// sessions. `Send` so it can be moved to the background worker
/// (see [`worker::DbHandle`]).
pub trait QuerySource: Send {
    /// Aggregated statement statistics. MySQL:
    /// `performance_schema.events_statements_summary_by_digest`;
    /// PostgreSQL: `pg_stat_statements`.
    fn fetch_queries(&mut self) -> Result<QueryBatch>;

    /// Live sessions. MySQL: `performance_schema.threads`;
    /// PostgreSQL: `pg_stat_activity`.
    fn fetch_sessions(&mut self) -> Result<Vec<SessionRow>>;

    /// Columns and indexes for tables referenced by a query. The result is
    /// positionally aligned with `tables` (one entry per requested name, with
    /// a `note` when a table cannot be resolved). `default_schema` resolves
    /// unqualified names when provided (PostgreSQL falls back to `search_path`
    /// when `None` or if the table is not in `default_schema`).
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

    /// Plan a read-only statement in JSON format for structural plan-change
    /// tracking. Never executes the statement; defaults to `explain_query`.
    fn explain_for_history(&mut self, row: &QueryRow) -> Result<PlanReport> {
        self.explain_query(row)
    }
}

/// Connect to a MySQL or PostgreSQL server. The synthetic demo source is
/// not a server: build it with [`demo::DemoSource::new`].
pub fn connect(url: &str, engine: Engine, max_rows: usize) -> Result<Box<dyn QuerySource>> {
    match engine {
        Engine::MySql => Ok(Box::new(mysql::MySqlSource::connect(url, max_rows)?)),
        Engine::Postgres => Ok(Box::new(postgres::PostgresSource::connect(url, max_rows)?)),
    }
}

/// The server engine named by a connection URL's scheme.
pub fn detect_engine(url: &str) -> Result<Engine> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        Ok(Engine::MySql)
    } else if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        Ok(Engine::Postgres)
    } else {
        bail!(
            "cannot detect database engine from URL; use mysql://… or postgres://…, \
             pass --engine, or use --demo"
        )
    }
}

/// Whether a "URL" asks for the synthetic demo dataset (`demo` or `demo://…`).
pub fn is_demo_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower == "demo" || lower.starts_with("demo://")
}

/// Query parameters whose values are secrets (PostgreSQL accepts both).
const SECRET_PARAMS: &[&str] = &["password", "sslpassword"];

/// Split the `userinfo` before `@` from the remainder of a URL's `rest`
/// (everything after `scheme://`).
///
/// The drivers disagree on where credentials end when passwords contain raw `@`
/// or `/`:
/// - MySQL (`url` crate): at the last `@` before the host ends (`/`, `?`, `#`);
/// - PostgreSQL (`rust-postgres`): at the first `@` anywhere.
///
/// We take the later of the two so nothing either driver treats as a password
/// leaks past the credential boundary.
fn split_url_credentials(rest: &str) -> (Option<&str>, &str) {
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let mysql_at = rest[..authority_end].rfind('@');
    let postgres_at = rest.find('@');
    match mysql_at.max(postgres_at) {
        Some(at) => (Some(&rest[..at]), &rest[at + 1..]),
        None => (None, rest),
    }
}

/// Canonical target identifier for local history storage, stripped of
/// credentials and query parameters so different logins or TLS flags to the
/// same database share history while different hosts/databases stay isolated.
pub fn target_key(url: &str, engine: Engine) -> String {
    let trimmed = url.trim();
    if let Some(scheme_end) = trimmed.find("://") {
        let rest = &trimmed[scheme_end + 3..];
        let (_userinfo, after_creds) = split_url_credentials(rest);
        let host_and_path = after_creds
            .split(['?', '#'])
            .next()
            .unwrap_or(after_creds)
            .trim_end_matches('/');
        return format!("{}://{}", engine.id(), host_and_path);
    }
    // Keyword/value DSN (e.g. `host=/var/run/postgresql user=me dbname=app`):
    // keep only host, port, and dbname so credentials are never stored.
    let mut host = None;
    let mut port = None;
    let mut dbname = None;
    for part in trimmed.split_whitespace() {
        if let Some((k, v)) = part.split_once('=') {
            match k.to_ascii_lowercase().as_str() {
                "host" => host = Some(v),
                "port" => port = Some(v),
                "dbname" | "database" => dbname = Some(v),
                _ => {}
            }
        }
    }
    let host = host.unwrap_or("local");
    let db = dbname.unwrap_or("");
    match port {
        Some(p) => format!("{}://{host}:{p}/{db}", engine.id()),
        None => format!("{}://{host}/{db}", engine.id()),
    }
}

/// Redact passwords in a connection URL or libpq keyword/value DSN for display.
///
/// Secret query parameters (`password=`, `sslpassword=`) and keyword/value DSN
/// password pairs (`password=secret`, `password='my pass'`) are masked too.
pub fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return redact_keyword_dsn(url);
    };
    let (scheme, rest) = (&url[..scheme_end], &url[scheme_end + 3..]);

    let (userinfo, after) = split_url_credentials(rest);
    let credentials = match userinfo {
        Some(userinfo) => match userinfo.split_once(':') {
            Some((user, _password)) => format!("{user}:***@"),
            None => format!("{userinfo}@"),
        },
        None => String::new(),
    };
    format!("{scheme}://{credentials}{}", redact_query(after))
}

/// Mask `SECRET_PARAMS` values inside a libpq-style keyword/value DSN such as
/// `host=db.internal user=app password='my \'pass\'' dbname=shop`.
fn redact_keyword_dsn(dsn: &str) -> String {
    if !dsn.contains('=') {
        return dsn.to_string();
    }
    let bytes = dsn.as_bytes();
    let mut out = String::with_capacity(dsn.len());
    let mut i = 0;
    while i < bytes.len() {
        let ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&dsn[ws_start..i]);
        if i >= bytes.len() {
            break;
        }

        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &dsn[key_start..i];

        let pre_eq = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            out.push_str(&dsn[key_start..pre_eq]);
            i = pre_eq;
            continue;
        }
        i += 1; // consume '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let val_start = i;
        if i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }

        if SECRET_PARAMS.contains(&key.to_ascii_lowercase().as_str()) {
            out.push_str(&dsn[key_start..val_start]);
            out.push_str("***");
        } else {
            out.push_str(&dsn[key_start..i]);
        }
    }
    out
}

/// Mask the values of `SECRET_PARAMS` in the query string of `rest`.
fn redact_query(rest: &str) -> String {
    let Some((head, tail)) = rest.split_once('?') else {
        return rest.to_string();
    };
    let (query, fragment) = match tail.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (tail, None),
    };
    let query = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if SECRET_PARAMS.contains(&key.to_ascii_lowercase().as_str()) => {
                format!("{key}=***")
            }
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    match fragment {
        Some(fragment) => format!("{head}?{query}#{fragment}"),
        None => format!("{head}?{query}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_a_simple_password() {
        assert_eq!(
            redact_url("mysql://app:secret@db.internal:3306/app"),
            "mysql://app:***@db.internal:3306/app"
        );
        assert_eq!(
            redact_url("postgres://app:secret@db/app?sslmode=require"),
            "postgres://app:***@db/app?sslmode=require"
        );
    }

    #[test]
    fn a_password_with_raw_at_signs_is_fully_hidden() {
        // Previously shown as `app:***@ss@db/app`, leaking part of the password.
        assert_eq!(
            redact_url("mysql://app:p@ss@db/app"),
            "mysql://app:***@db/app"
        );
        assert_eq!(
            redact_url("mysql://app:a@b@c@db:3306/app"),
            "mysql://app:***@db:3306/app"
        );
    }

    #[test]
    fn a_password_with_a_raw_slash_is_fully_hidden() {
        // rust-postgres ends the credentials at the first `@`, even after `/`.
        assert_eq!(
            redact_url("postgres://app:p/ss@db/app"),
            "postgres://app:***@db/app"
        );
    }

    #[test]
    fn at_signs_after_the_host_are_left_alone() {
        assert_eq!(
            redact_url("mysql://app:pw@db/app@prod"),
            "mysql://app:***@db/app@prod"
        );
        assert_eq!(
            redact_url("postgres://app@db/app?application_name=a@b"),
            "postgres://app@db/app?application_name=a@b"
        );
    }

    #[test]
    fn secret_query_parameters_are_masked() {
        assert_eq!(
            redact_url("postgres://app@db/app?sslmode=require&password=s3cret&PASSWORD=x"),
            "postgres://app@db/app?sslmode=require&password=***&PASSWORD=***"
        );
        assert_eq!(
            redact_url("postgres://db/app?sslpassword=k3y#frag"),
            "postgres://db/app?sslpassword=***#frag"
        );
    }

    #[test]
    fn keyword_value_dsn_passwords_are_redacted() {
        assert_eq!(
            redact_url("host=db.internal user=app password=s3cret dbname=shop"),
            "host=db.internal user=app password=*** dbname=shop"
        );
        assert_eq!(
            redact_url(
                r"host=db user=app password='my \'quoted\' pass' sslpassword=k3y dbname=app"
            ),
            "host=db user=app password=*** sslpassword=*** dbname=app"
        );
        assert_eq!(
            redact_url("host=db PASSWORD = secret dbname=app"),
            "host=db PASSWORD = *** dbname=app"
        );
        assert_eq!(
            redact_url("host=/var/run/postgresql user=me dbname=app"),
            "host=/var/run/postgresql user=me dbname=app"
        );
    }

    /// The driver behavior `redact_url` relies on: what each one treats as
    /// the password in the URLs above.
    #[test]
    fn drivers_split_credentials_as_redact_url_assumes() {
        let opts = ::mysql::Opts::from_url("mysql://app:p@ss@db/app").unwrap();
        assert_eq!(opts.get_pass(), Some("p@ss"));
        assert_eq!(opts.get_ip_or_hostname(), "db");

        let config: ::postgres::Config = "postgres://app:p/ss@db/app".parse().unwrap();
        assert_eq!(config.get_password(), Some(&b"p/ss"[..]));
    }

    #[test]
    fn urls_without_secrets_are_unchanged() {
        for url in [
            "postgres://app@db:5432/app",
            "postgres://db/app",
            "mysql://db/app?root_cert_path=%2Fetc%2Fca.pem",
            "demo",
        ] {
            assert_eq!(redact_url(url), url);
        }
        // Percent-encoded passwords are hidden like any other.
        assert_eq!(
            redact_url("mysql://app:p%40ss@db/app"),
            "mysql://app:***@db/app"
        );
    }

    #[test]
    fn target_key_strips_credentials_and_query_params() {
        assert_eq!(
            target_key(
                "mysql://alice:s3cret@db.internal:3306/app?root_cert_path=%2Fca.pem",
                Engine::MySql
            ),
            "mysql://db.internal:3306/app"
        );
        assert_eq!(
            target_key(
                "mariadb://bob:other@db.internal:3306/app",
                Engine::MySql
            ),
            "mysql://db.internal:3306/app"
        );
        assert_eq!(
            target_key(
                "postgres://u:p/ss@pg.internal:5432/shop?sslmode=require",
                Engine::Postgres
            ),
            "postgres://pg.internal:5432/shop"
        );
        assert_eq!(
            target_key(
                "host=/var/run/postgresql user=me password=secret dbname=app",
                Engine::Postgres
            ),
            "postgres:///var/run/postgresql/app"
        );
    }

    #[test]
    fn with_reconnect_retry_retries_only_transport_errors() {
        struct FakeSource {
            reconnects: usize,
            attempts: usize,
            transport: bool,
        }
        impl Reconnectable for FakeSource {
            fn is_transport_error(&self, _err: &anyhow::Error) -> bool {
                self.transport
            }
            fn reconnect(&mut self) -> Result<()> {
                self.reconnects += 1;
                Ok(())
            }
        }

        // Deterministic SQL error: zero reconnects, single attempt.
        let mut sql_err = FakeSource {
            reconnects: 0,
            attempts: 0,
            transport: false,
        };
        let res: Result<()> = with_reconnect_retry(&mut sql_err, "op", |s| {
            s.attempts += 1;
            bail!("permission denied")
        });
        assert!(res.is_err());
        assert_eq!(sql_err.attempts, 1);
        assert_eq!(sql_err.reconnects, 0);

        // Transport error: reconnects once and succeeds on retry.
        let mut io_err = FakeSource {
            reconnects: 0,
            attempts: 0,
            transport: true,
        };
        let res = with_reconnect_retry(&mut io_err, "op", |s| {
            s.attempts += 1;
            if s.attempts == 1 {
                bail!("connection reset")
            }
            Ok(42)
        });
        assert_eq!(res.unwrap(), 42);
        assert_eq!(io_err.attempts, 2);
        assert_eq!(io_err.reconnects, 1);
    }
}
