//! PostgreSQL connection setup, libpq-style URL sanitization, default socket
//! timeouts/keepalives, and multi-certificate PEM `sslrootcert` parsing.

use crate::{DEFAULT_CONNECT_TIMEOUT, DEFAULT_KEEPALIVE_IDLE, DEFAULT_STATEMENT_TIMEOUT_MS};
use anyhow::{Context, Result, bail};
use postgres::Client;
use postgres_native_tls::MakeTlsConnector;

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
pub(super) fn connect_client(url: &str) -> Result<Client> {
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
