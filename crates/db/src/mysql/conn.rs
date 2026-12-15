//! MySQL / MariaDB connection timeouts, transport-vs-SQL error classification,
//! EXPLAIN SQL preparation/notes, and typed cell conversion helpers.

use super::MySqlExplainFormat;
use crate::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT, DEFAULT_KEEPALIVE_IDLE,
    DEFAULT_STATEMENT_TIMEOUT_MS,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder, Row, Value};
use qprof_core::history::PlanSource;
use qprof_core::model::{Engine, QueryRow};
use qprof_core::sql::{
    first_keyword, is_truncated_digest, normalize_for_explain, replace_mysql_placeholders,
};

pub(super) fn query_current_db(conn: &mut Conn) -> Option<String> {
    conn.query::<Row, _>("SELECT DATABASE()")
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|row| row.unwrap().first().and_then(as_string))
}

pub(super) fn row_cell<'a>(v: &'a [Value], idx: usize, ctx: &str) -> Result<&'a Value> {
    v.get(idx).with_context(|| {
        format!(
            "unexpected MySQL row shape while {ctx}: missing column {idx} (got {} column(s))",
            v.len()
        )
    })
}

pub(super) fn detect_query_sample_text(conn: &mut Conn) -> bool {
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

pub(super) fn prepare_mysql_explain_sql(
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

pub(super) fn mysql_rows_text(rows: Vec<Row>) -> String {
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

pub(super) fn mysql_note(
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

pub(super) fn apply_default_timeouts(opts: Opts) -> Opts {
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

pub(super) fn apply_statement_timeout(conn: &mut Conn) {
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

pub(super) fn is_mysql_driver_transport_error(err: &mysql::Error) -> bool {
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
pub(super) fn should_fallback_mysql_explain_format(err: &mysql::Error) -> bool {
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


pub(super) fn split_requested(requested: &str, default_schema: Option<&str>) -> (Option<String>, String) {
    match requested.split_once('.') {
        Some((schema, table)) if !schema.is_empty() && !table.is_empty() => {
            (Some(schema.to_string()), table.to_string())
        }
        _ => (default_schema.map(str::to_string), requested.to_string()),
    }
}

pub(super) fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Int(i) => u64::try_from(*i).ok(),
        Value::UInt(u) => Some(*u),
        Value::Float(f) if *f >= 0.0 => Some(*f as u64),
        Value::Double(f) if *f >= 0.0 => Some(*f as u64),
        Value::Bytes(b) => std::str::from_utf8(b).ok()?.trim().parse().ok(),
        _ => None,
    }
}

pub(super) fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::UInt(u) => Some(*u as f64),
        Value::Float(f) => Some(*f as f64),
        Value::Double(f) => Some(*f),
        Value::Bytes(b) => std::str::from_utf8(b).ok()?.trim().parse().ok(),
        _ => None,
    }
}

pub(super) fn as_string(v: &Value) -> Option<String> {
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
pub(super) fn as_timestamp(v: &Value) -> Option<DateTime<Utc>> {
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
