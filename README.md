# qprof — query performance profiler & explorer (TUI)

A terminal UI for finding and comparing slow SQL queries on **MySQL** (via
`performance_schema`) and **PostgreSQL** (via `pg_stat_statements`). One
engine-neutral set of columns, filters and sort criteria, a live sessions view,
and reusable filter views that can be shared as JSON.

```
┌ performance explorer ────────────────────────────────────────────────────────┐
│ qprof — query performance   MySQL   mysql://app:***@db.internal/app          │
│  1 Queries   2 Sessions   3 Saved views   4 History                          │
│ Filters: none   Sort: Total time ▼   21 / 21 rows   auto 10s                 │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Queries · 21 matches of 21 · Total time ▼ ───────────────────────────────────┐
│ Query text              │ Calls  │ Total time │ Mean time │ Rows examined  … │
│─────────────────────────┼────────┼────────────┼───────────┼──────────────────│
│▸ SELECT o.id, o.total … │ 18.4K  │ 16.4 min   │ 53.3 ms   │ 41.23M         … │
└──────────────────────────────────────────────────────────────────────────────┘
 21 query digests loaded in 4 ms  ·  refreshed 14:31:07
 1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit
 Queries: s sort · f filter · c clear · Ctrl+S save view · y copy SQL
```

## How it works

1. **Startup.** The CLI parses the connection URL, opens the SQLite store for
   saved views, and connects to the server. The engine is detected from the URL
   scheme (`mysql://`, `mariadb://`, `postgres://`, `postgresql://`) or forced
   with `--engine`. TLS is configured from URL parameters. The connection is
   opened before the full-screen TUI starts, so connection errors abort
   immediately. The first batch of query aggregates then loads in the
   background (the status line shows “Loading…”); query/permission errors
   appear in the TUI status line.
2. **Fetch.** The tool issues one aggregate `SELECT` per refresh:
   - MySQL: `performance_schema.events_statements_summary_by_digest`, ordered by
     `SUM_TIMER_WAIT`, limited to `--max-rows` (default 5000).
   - PostgreSQL: `pg_stat_statements`, ordered by `total_exec_time` (or
     `total_time` before PostgreSQL 13), limited to `--max-rows`.
   Each row is mapped to a common `QueryRow` (engine-neutral fields). Missing
   engine-specific metrics stay empty and are rendered as `—`.
3. **Local processing.** Table names are extracted heuristically from the
   normalized SQL text (`FROM`, `JOIN`, `UPDATE`, `INTO`, `ALTER/CREATE TABLE`;
   CTE names, aliases and table-valued functions are handled). Your filters and
   sort column are then applied **in memory** over the fetched rows, so the
   ordering is exact across everything fetched. Query filters and sorting are
   never pushed to the server.
4. **Render.** The TUI (ratatui + crossterm) draws the query table, a live
   sessions table and the saved-views table. All database work (refreshes,
   sessions, table metadata, EXPLAIN) runs on a background worker thread that
   owns the connection, so the screen stays responsive while the server is
   slow; requests run one at a time, in order, and results are drawn as they
   arrive. A refresh requested while one is still running is skipped. Auto-refresh
   re-runs step 2 every `--refresh-secs` seconds (or the delay set with `I` in
   the TUI) on the Queries or Sessions tab (paused while a popup is open).
5. **Details and diagnosis.** `Enter` opens the full statement, the metrics
   relevant to the connected engine, a heuristic **Diagnosis** section
   (counters + SQL patterns), and—for the tables
   referenced by the query—lazily loaded columns and indexes from the catalogs
   (`information_schema` on MySQL, `pg_catalog`/`pg_index` on PostgreSQL),
   cached for the session. Press `x` inside an open query detail to run plain
   `EXPLAIN` and open a separate scrollable plan popup with plan warnings, an
   estimated-cost breakdown of the plan nodes, and a best-effort step-colored
   query attribution (below the plan by default; see
   `[explain] query_position`). The detail stays usable while EXPLAIN runs;
   closing it discards the plan when it arrives. The plan is cached for that
   detail: `Esc` returns to the detail and `x` reopens the plan without
   recalculating it.
   EXPLAIN only plans; it never executes the statement.
6. **Sessions.** The Sessions tab is loaded lazily the first time you open it,
   then refreshed on demand or by auto-refresh. MySQL uses
   `performance_schema.threads`; PostgreSQL uses `pg_stat_activity`.
7. **Saved views.** A view stores the filter set and sort column/direction in a
   local SQLite file (`--store` or `[store].path`, default
   `$XDG_DATA_HOME/qprof/qprof.sqlite3` / `~/.local/share/qprof/qprof.sqlite3`,
   WAL mode) alongside recorded query performance history.
   Views can be exported/imported as JSON from the TUI or the `views`
   subcommands, so two people can exchange them over Slack/Teams.

The tool only issues read-only statements (`SELECT`/catalog queries and plain
`EXPLAIN`) against the monitored server: it never resets counters, writes data,
changes configuration, or uses `EXPLAIN ANALYZE`/`ANALYZE`.

**Time window:** `Calls` and `Total` are cumulative counters, not values for the
refresh interval. `Calls/s` and `Time/s` show recent activity instead, computed
from the last two refreshes. See [What is measured](#what-is-measured) for the
exact per-engine window and how rates are computed.

## Install and run

### Homebrew (macOS & Linux)

```sh
brew install jbmittet/tap/qprof
```

To upgrade later:

```sh
brew upgrade qprof
```

### Prebuilt binaries

Download a `.tar.gz` archive (macOS arm64/x86_64 or Linux x86_64/arm64) and
`SHA256SUMS.txt` from the
[GitHub Releases](https://github.com/jbmittet/qprof/releases) page, extract
`qprof`, and place it on your `PATH`.

### Build from source

Requires Rust 1.88 or newer (edition 2024 and let-chains); developed and tested
with Rust 1.99+.

```sh
cargo build --release
# Binary is at ./target/release/qprof (or install into ~/.cargo/bin with `cargo install --path .`)
```

### Quick start

```sh
# Try it right away (no database required):
qprof --demo

# Connect to MySQL or PostgreSQL:
qprof --url 'mysql://user:pass@127.0.0.1:3306/app'
qprof --url 'postgres://user:pass@127.0.0.1:5432/app'
```

The demo’s counters grow while it runs (some statements idle, one recently
slowed down), so `Calls/s` and `Time/s` show activity from the second refresh.
The demo’s normal plans contain several cost-bearing nodes (scans, joins,
sorts, aggregates and limits), so the estimated-cost breakdown has multiple
contributors. It also includes an intentionally huge query (second row when
sorted by total time): `warehouse.fact_sales` joined to seven dimensions, with
a long SQL statement, wide table metadata, large indexes and a long synthetic
EXPLAIN plan. Use it to exercise scroll up/down in both the query detail and
plan modals.

The engine is detected from the URL scheme; use `--engine` when the scheme is
not one of the recognized ones. `DATABASE_URL` is read automatically (see
[Using password managers](#using-password-managers) for 1Password, Bitwarden,
LastPass, and OS keychain examples):

```sh
DATABASE_URL='postgres://user:pass@db.internal:5432/app' qprof
```

## Connecting to a real server

### CLI options

| Option | Meaning |
| --- | --- |
| `-u, --url <URL>` | Connection URL; also read from `DATABASE_URL` |
| `--engine <mysql\|postgres\|demo>` | Force the engine instead of URL detection |
| `--config <PATH>` | TOML settings file (default: `./qprof.toml` if present, else `$XDG_CONFIG_HOME/qprof/config.toml` / `~/.config/qprof/config.toml`; env `QPROF_CONFIG`) |
| `--store <PATH>` | SQLite file for saved views, query history and plans (default: config or `$XDG_DATA_HOME/qprof/qprof.sqlite3` / `~/.local/share/qprof/qprof.sqlite3`) |
| `--refresh-secs <SECS>` | Auto-refresh interval; `0` disables (default: config or 10) |
| `--max-rows <N>` | Aggregates fetched per refresh (default: config or 5000) |
| `--demo` | Synthetic dataset; no server needed |
| `-h, --help` / `-V, --version` | Help / version |

Headless subcommands:

```sh
qprof views list [--json]
qprof views export --out FILE [--name NAME]
qprof views import FILE [--overwrite]
qprof history clear [--target TARGET]
qprof settings save
qprof settings flush
```

`--config`, `--store`, `--refresh-secs` and `--max-rows` are global options, so
they may appear before or after the subcommand
(`qprof views list --config team.toml`).

### Using password managers

Because `qprof` intentionally never stores credentials in `qprof.toml`, you can
interpolate passwords at launch time from any password manager CLI or OS
keychain. Prefer `DATABASE_URL="..." qprof` over `--url "..."` to keep the
resolved password out of `ps` process arguments.

**1Password CLI (`op`):**

```sh
qprof --url "mysql://user:$(op read 'op://engineering/mysql_prod_ro/password')@123.234.33.22:3306/app"

# Via DATABASE_URL, or with `op run` if the full URL is stored in a field:
DATABASE_URL="mysql://user:$(op read 'op://engineering/mysql_prod_ro/password')@123.234.33.22:3306/app" qprof
DATABASE_URL="op://engineering/mysql_prod_ro/url" op run -- qprof
```

**Bitwarden CLI (`bw`):**

```sh
DATABASE_URL="mysql://user:$(bw get password mysql_prod_ro)@123.234.33.22:3306/app" qprof
```

**LastPass CLI (`lpass`):**

```sh
DATABASE_URL="mysql://user:$(lpass show --password mysql_prod_ro)@123.234.33.22:3306/app" qprof
```

**macOS Keychain (`security`):**

```sh
# Store once (prompts for the password):
security add-generic-password -a user -s qprof-mysql-prod -w

# Connect:
DATABASE_URL="mysql://user:$(security find-generic-password -a user -s qprof-mysql-prod -w)@123.234.33.22:3306/app" qprof
```

**Linux Secret Service / GNOME Keyring (`secret-tool`):**

```sh
# Store once (prompts for the password):
secret-tool store --label="qprof mysql prod" service qprof-mysql-prod username user

# Connect:
DATABASE_URL="mysql://user:$(secret-tool lookup service qprof-mysql-prod username user)@123.234.33.22:3306/app" qprof
```

> **Special characters in passwords:** If a generated password contains
> URL-reserved characters (`@`, `/`, `:`, `?`, `#`, `%`), percent-encode it
> inline before interpolating (stripping any trailing newline first), e.g.:
>
> ```sh
> DATABASE_URL="mysql://user:$(op read 'op://engineering/mysql_prod_ro/password' | tr -d '\r\n' | jq -sRr @uri)@123.234.33.22:3306/app" qprof
> ```

### Configuration

Settings follow the XDG Base Directory specification by default, with a
project-local override:

1. `--config PATH` or `QPROF_CONFIG` (explicit)
2. `./qprof.toml` if present in the current directory
3. `$XDG_CONFIG_HOME/qprof/config.toml` (fallback: `~/.config/qprof/config.toml`,
   or `%APPDATA%\qprof\config.toml` on Windows)
4. Built-in defaults (no file is required)

An explicitly requested file, or an existing `./qprof.toml` / XDG config file,
must be valid — errors abort startup with the file path and TOML location.
Unknown keys are rejected, so typos and accidental credential sections fail
loudly. Connection URLs/passwords are intentionally not config keys; keep using
`--url`/`DATABASE_URL`.

```toml
[refresh]
enabled = true
seconds = 10          # must be > 0 even when enabled = false

[queries]
sort_by = "total_time" # total_time, mean_time, max_time, calls, rows_examined,
                       # rows_returned, no_index_used, blocks_touched,
                       # cache_hit, user, schema, tables, query, last_seen,
                       # calls_per_sec, time_per_sec
descending = true
# Column names in the table header and sort popup: "full" (default) or
# "compact" (abbreviated, so more columns fit).
column_labels = "full"
# Columns pinned left of the sliding window (Query is always pinned).
sticky_columns = ["calls", "total_time"]
# Columns omitted from the table; a red warning shows while any are hidden.
hidden_columns = []
# Optional display weights (higher = further left, 0/missing = default):
# [queries.column_weights]
# total_time = 10
# calls = 1
# schema = -5

[fetch]
max_rows = 5000

[store]
# Omit to use the XDG data default ($XDG_DATA_HOME/qprof/qprof.sqlite3,
# fallback ~/.local/share/qprof/qprof.sqlite3). A relative path resolves
# against this config file's directory.
# path = "qprof.sqlite3"

[explain]
# Where the step-colored query appears: "after" the execution plan (default),
# or "first" above the cost breakdown.
query_position = "after"

[history]
enabled = true
interval_secs = 30                # throttle TUI history writes
plan_check_secs = 300             # background EXPLAIN cadence for active watched queries
retention_days = 30               # prune older segments on startup (0 keeps forever)

[startup]
tab = "queries"       # queries, sessions, views, history
```

Precedence is **CLI flags > settings file > built-in defaults**:

| Setting | Config key | CLI override |
| --- | --- | --- |
| Auto-refresh enabled | `refresh.enabled` | `--refresh-secs N` enables when N > 0; `--refresh-secs 0` disables; `A` toggles in the TUI |
| Auto-refresh interval | `refresh.seconds` | `--refresh-secs N` or the `I` popup |
| Default query order | `queries.sort_by`, `queries.descending` | none (use `s` in the TUI) |
| Column name style | `queries.column_labels` | none (use `L`, then `W`) |
| Sticky table columns | `queries.sticky_columns` | none (use `Space` + `W` in the sort popup) |
| Hidden table columns | `queries.hidden_columns` | none (use `h` + `W` in the sort popup) |
| Column display weights | `queries.column_weights` | none (use `+` / `-` / `0`-`9` and `W` in the sort popup) |
| Fetch limit | `fetch.max_rows` | `--max-rows N` |
| Saved-views SQLite path | `store.path` | `--store PATH` |
| Step-colored query position | `explain.query_position` | none (TOML setting) |
| Startup tab | `startup.tab` | none |

> In the TUI, `W` persists the current auto-refresh state and interval to the
> settings file; `I` changes the delay for the session and `W` then saves it.

Path rules:

- By default, SQLite data lives at `$XDG_DATA_HOME/qprof/qprof.sqlite3`
  (fallback `~/.local/share/qprof/qprof.sqlite3`, or
  `%LOCALAPPDATA%\qprof\qprof.sqlite3` on Windows). Parent directories are
  created automatically.
- A relative `[store].path` is resolved **against the settings file’s
  directory**, so a project-local config moved with its project keeps working.
  `--store` on the command line remains relative to the current working
  directory.
- When no explicit `--config`/`QPROF_CONFIG` is given, `./qprof.toml` takes
  precedence over `~/.config/qprof/config.toml` if present.

The repository ships `qprof.toml.sample`, a commented template containing the
built-in defaults. To create a personal or project-local config:

```sh
# Personal XDG config:
qprof settings flush
# Or a project-local override (git-ignored):
cp qprof.toml.sample qprof.toml
```

`W`/`settings save` rewrites the active file with the current effective values;
`settings flush` restores the commented default template.
`views list/export/import` also honor the config store path.

#### Saving and resetting settings

From the TUI:

- **`W`** writes the current settings to the active TOML file: current sort
  column/direction, auto-refresh on/off, current tab as the startup tab, plus
  the effective store path, max rows, refresh interval (also editable with
  `I`) and `explain.query_position`. CLI overrides are therefore persisted. It
  also works in read-only popups (help, sort picker, query/EXPLAIN detail,
  errors); in the sort picker the highlighted column and the direction
  previewed with `d` are applied before saving, so `A` then `W` saves both
  changes together. Saving the active column without a previewed direction
  keeps its current direction rather than flipping it.
- **`Ctrl+W`** asks for confirmation and then overwrites the file with the
  commented built-in defaults. The running session keeps its current values;
  restart the tool for the reset to take effect.
- Saving settings is separate from saving filter views (`Ctrl+S`).

Headless equivalents:

```sh
qprof settings save
qprof settings flush
```

- `settings save` writes the effective startup configuration (config + CLI
  overrides). It does not need a database connection and creates the file and
  parent directories if needed, including with `--config new.toml`.
- `settings flush` rewrites the active/default file with the commented defaults.
  It deliberately skips reading/validating the old file, so it can repair an
  invalid config.
- The active path is `--config`/`QPROF_CONFIG`, otherwise `./qprof.toml` if it
  exists, otherwise `~/.config/qprof/config.toml`.
- `[store].path` is omitted when it equals the default XDG store path; otherwise
  it is written relative to the config directory when inside it, or absolute, so
  a later load keeps pointing at the same SQLite file.

### URL formats and examples

Quote URLs in the shell: they usually contain `?` and `&`.

```sh
# MySQL (and MariaDB, wire-compatible)
qprof --url 'mysql://user:pass@db.internal:3306/app'
qprof --url 'mariadb://user:pass@db.internal:3306/app'

# PostgreSQL
qprof --url 'postgres://user:pass@db.internal:5432/app'
qprof --url 'postgresql://user:pass@db.internal:5432/app'

# Environment variable instead of --url
DATABASE_URL='postgres://user:pass@db.internal:5432/app' qprof

# Force the engine when the scheme is non-standard (keyword/value DSN)
qprof --engine postgres --url 'host=/var/run/postgresql user=me dbname=app'
```

More URL details:

- **Special characters** in passwords must be percent-encoded:
  `p@ss:w/rd` → `p%40ss%3Aw%2Frd`.
- **IPv6** hosts: `mysql://user:pass@[::1]:3306/app`.
- **MySQL Unix socket**:
  `mysql://user:pass@localhost/app?socket=%2Ftmp%2Fmysql.sock`
  (`prefer_socket` is true by default; add `&prefer_socket=false` to force TCP).
- **PostgreSQL Unix socket**:
  `postgres:///app?host=%2Fvar%2Frun%2Fpostgresql&user=me`, or the
  keyword/value DSN shown above.
- `--engine mysql` also works for MariaDB if you prefer not to use the
  `mariadb://` scheme.

### TLS

Both drivers are built with TLS support.

```sh
# PostgreSQL: verify the CA and the hostname
qprof --url 'postgres://user:pass@db:5432/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fssl%2Fca.pem'

# PostgreSQL: use the system trust store
qprof --url 'postgres://user:pass@db:5432/app?sslmode=require'

# MySQL: any SSL option enforces TLS; trust a private CA
qprof --url 'mysql://user:pass@db:3306/app?root_cert_path=%2Fetc%2Fssl%2Fca.pem'

# MySQL: enable TLS with the system trust store and normal hostname validation
qprof --url 'mysql://user:pass@db:3306/app?danger_skip_domain_validation=false'
```

- PostgreSQL accepts
  `sslmode=disable|allow|prefer|require|verify-ca|verify-full`. The underlying
  driver supports only `disable`/`prefer`/`require`; `allow` is treated as
  `prefer`, `verify-full` maps to `require` with full CA + hostname validation,
  and `verify-ca` validates the CA chain while skipping hostname validation
  (useful over SSH tunnels or raw IPs). `sslrootcert` adds every PEM
  certificate in a file or multi-certificate CA bundle (such as AWS RDS/Aurora
  `global-bundle.pem`) to the platform trust store. PEM client certificates
  (`sslcert`/`sslkey`) are not supported by native-tls and produce a clear
  error.
- MySQL is **unencrypted unless the URL contains an SSL option**. Any SSL
  parameter enables TLS:
  - `root_cert_path` adds a PEM/DER CA bundle (multiple PEM certificates
    allowed) to the platform trust store; use this for a private CA.
  - `danger_skip_domain_validation=false` enables TLS with the system roots and
    keeps normal hostname validation (the parameter name is unfortunate).
  - `pkcs12_path` + `pkcs12_pass` supply a client identity.
  - `danger_skip_domain_validation=true` / `danger_accept_invalid_certs=true`
    disable checks and are for testing only.
  A server with `require_secure_transport=ON` therefore needs one of these
  parameters.
- Cloud providers usually publish the CA to download; either point
  `sslrootcert` (PostgreSQL) / `root_cert_path` (MySQL) at it, or rely on public
  roots with `sslmode=require` / the MySQL validation parameter above.

### Server-side setup

**MySQL**

```sql
SHOW VARIABLES LIKE 'performance_schema';           -- must be ON
SELECT NAME, ENABLED
FROM performance_schema.setup_consumers
WHERE NAME LIKE 'statements%';                      -- statements_digest must be ON

CREATE USER 'qprof'@'%' IDENTIFIED BY '…';
GRANT SELECT ON performance_schema.* TO 'qprof'@'%';
GRANT SELECT ON `app`.* TO 'qprof'@'%';             -- table metadata + EXPLAIN
```

Use a dedicated read-only monitoring account. `SELECT` on the application
schemas is what makes table columns/indexes visible in the detail popup;
`information_schema` visibility follows those grants. If other users' sessions
are not visible in the Sessions tab, the account may additionally need the
`PROCESS` privilege.

**PostgreSQL**

```sql
ALTER SYSTEM SET shared_preload_libraries = 'pg_stat_statements';
-- restart PostgreSQL

CREATE EXTENSION IF NOT EXISTS pg_stat_statements;  -- in the database you connect to
CREATE ROLE qprof LOGIN PASSWORD '…';
GRANT CONNECT ON DATABASE app TO qprof;
GRANT pg_monitor TO qprof;                          -- all sessions + unmasked SQL
```

The extension must exist in the database named in the URL; the counters are
cluster-wide, but the `pg_stat_statements` view is created per database. Create
the extension there with a superuser (or your provider's admin mechanism).
`pg_monitor` includes `pg_read_all_stats`, which is normally required to see
other sessions and unmasked statement text. Nested statements are only tracked
when `pg_stat_statements.track = all` is set. EXPLAIN additionally requires the
privilege to run the statement (for a SELECT, `SELECT` on the referenced
tables; for DML, the corresponding write privilege—even though EXPLAIN does not
execute it).

### Verifying and troubleshooting

```sql
-- MySQL
SELECT COUNT(*) FROM performance_schema.events_statements_summary_by_digest;
SELECT COUNT(*) FROM performance_schema.threads WHERE PROCESSLIST_ID IS NOT NULL;

-- PostgreSQL
SHOW shared_preload_libraries;
SELECT COUNT(*) FROM pg_stat_statements;
SELECT COUNT(*) FROM pg_stat_activity;
```

Common errors:

| Symptom | Likely cause |
| --- | --- |
| `cannot detect database engine from URL` | URL scheme not recognized; prefix it or pass `--engine` |
| `Connection refused` | host/port wrong, firewall, or missing SSH tunnel/cloud proxy |
| MySQL TLS/`require_secure_transport` error | add `root_cert_path` (or another SSL option) to the URL |
| MySQL empty Queries tab / permission error | `performance_schema` off or account lacks `SELECT` on it |
| `relation "pg_stat_statements" does not exist` | extension not created in the connected database |
| PostgreSQL query text masked / sessions missing | grant `pg_monitor`/`pg_read_all_stats` |
| PostgreSQL TLS verification failure | wrong `sslrootcert`, hostname mismatch, or use `sslmode=require` |

## What is measured

The same column names are used for both engines. A dash means the engine does
not expose that metric; engine-specific source names are noted in the UI sort
popup and below.

| UI name | MySQL (`events_statements_summary_by_digest`) | PostgreSQL (`pg_stat_statements`) |
| --- | --- | --- |
| Calls | `COUNT_STAR` | `calls` |
| Total time | `SUM_TIMER_WAIT / 1e9` (ps → ms) | `total_exec_time` (PG < 13: `total_time`) |
| Mean time | total / calls | total / calls |
| Max time | — | `max_exec_time` (PG < 13: `max_time`) |
| Rows examined | `SUM_ROWS_EXAMINED` | — (not tracked) |
| Rows returned | `SUM_ROWS_SENT` | `rows` |
| No index used | `SUM_NO_INDEX_USED + SUM_NO_GOOD_INDEX_USED` | — |
| Disk temp tables | `SUM_CREATED_TMP_DISK_TABLES` | — |
| Blocks touched | — | `shared_blks_hit + shared_blks_read` |
| Cache hit % | — | `shared_blks_hit / (hit + read)` |
| User | — (see below) | `rolname` |
| Schema / database | `SCHEMA_NAME` | database name (`datname`) |
| Table | parsed from query text | parsed from query text |
| First seen | `FIRST_SEEN` | — |
| Last seen | `LAST_SEEN` | — |

Notes:

- **Engine-specific detail rows.** The query detail popup only renders what the
  connected engine exposes. MySQL hides PostgreSQL-only rows (User, Max time,
  Blocks touched, Cache hit); PostgreSQL hides MySQL-only rows (Rows examined,
  No index used, Disk temp, First seen, Last seen). Common rows (Calls, Total,
  Mean time, Rows returned, Schema / database, Table) remain. Demo mode keeps both families
  visible.
- **MySQL user attribution**: digest statistics aggregate by schema and digest,
  not by account. The User column is therefore `—` for MySQL; use the
  **Sessions** tab (`performance_schema.threads`) to see users. Filtering the
  Queries tab by user on MySQL returns no rows.
- **PostgreSQL rows examined**: `pg_stat_statements` does not track tuples read.
  Use *Blocks touched* or *Rows returned* as a proxy. Sorting by *Rows examined*
  on PostgreSQL has no effect on the ordering (all values are empty; ties fall
  back to total time), and a minimum *Rows examined* filter cannot exclude
  anything because the metric is unavailable.
- **Table** is a best-effort extraction of table references from the normalized
  SQL text. Schema-qualified and quoted names work; CTE names, subquery aliases
  and table-valued functions are handled heuristically.
- **Only the top `--max-rows` aggregates by total time are fetched.** Filtering
  and sorting happen over that set; whenever the server has more digests than
  the limit, the Queries header displays `⚠ capped at N (--max-rows)`. If you
  need statements with a small total time but many calls, raise `--max-rows`.

### What “Calls” and “Total time” cover

There is **no fixed time window**. Both are cumulative counters:

- **MySQL**: accumulation starts when the digest row is created — i.e. after the
  server starts or the performance_schema digest table is reset. The detail
  popup shows `FIRST_SEEN` and `LAST_SEEN` for the row.
- **PostgreSQL**: accumulation starts when `pg_stat_statements` statistics were
  last reset, when the extension was loaded, or when the server restarted.
  PostgreSQL 14+ exposes `stats_since`, but this tool does not display it.
- **Mean time** is derived as `Total / Calls` over the same cumulative period.
- `--refresh-secs` (and the TUI `I` delay) only re-reads the counters; it never
  resets them. Recent activity is shown separately as rates (below).
- `Total` is the sum of execution durations across calls. With concurrent
  executions it can exceed wall-clock elapsed time; summing it across digests is
  not a measure of wall-clock time.

To measure a specific interval, reset the statistics (careful: this affects
everyone using them):

```sql
-- MySQL
TRUNCATE TABLE performance_schema.events_statements_summary_by_digest;
-- or: CALL sys.ps_truncate_all_tables(FALSE);

-- PostgreSQL
SELECT pg_stat_statements_reset();
```

Then observe. Usually you do not need to: the rate columns below show recent
activity without touching the server's statistics.

### Recent activity: “Calls/s” and “Time/s”

Each refresh is compared with the previous one, statement by statement, so you
can see what is busy **now** rather than over the whole cumulative period:

- **Calls/s**: calls since the previous refresh, divided by the elapsed time.
- **Time/s**: execution time since the previous refresh, divided by the elapsed
  time. `2.31 s` means the statement kept about 2.3 connections busy on
  average; `4.00 ms` means it used 0.4% of one connection. Sort by it to find
  what is loading the server right now.

The divisor is the **real time between the two snapshots**, not the configured
interval, so rates stay comparable after a manual refresh (`r`), a pause (popup
open, auto-refresh off) or a change of interval with `I`. The header shows the
window (`rates over last 10.2 s`) and the query detail shows the statement's
rates. Statements are matched across refreshes by digest/query id, schema,
database and user.

A rate shows `—` when it cannot be computed: on the first snapshot (the header
says `rates after next refresh`), for a statement that just entered the top
`--max-rows`, and when a counter went down because statistics were reset on the
server.

## Queries view layout

The principal table shows a pinned **Query** column followed by a sliding
window of metric columns:

`Query │ Calls · Total time · Mean time · Rows examined · Schema / database · Table · Calls/s · Time/s · Rows returned · User · Max time · No index used · Blocks touched · Cache hit % · Last seen`

- Columns are separated by a muted vertical rule with one blank cell on each
  side, and a muted horizontal rule closes the header row. The wider gap makes
  wide tables easier to scan, but fewer columns fit per window.
- **Schema / database** is the digest schema on MySQL and the database name on
  PostgreSQL. The per-table schema appears in the detail popup after metadata is
  loaded.
- **Table** shows the first referenced table (plus a `+N` count of the rest).
  Names are unqualified when they match Schema / database; tables from another schema
  stay qualified, so cross-schema joins remain readable.
- The window only renders the columns that fit. Press `←` / `→` to slide it;
  **Query** and any pinned columns never move. When something is off-screen the
  title shows the position (`cols 3-9/13 ◀▶`) and the footer advertises
  `←→ cols`. On a wide terminal everything fits, so those hints disappear and
  the keys have nothing to do.
- **Sticky columns** are always visible while the rest slides. `Calls` and
  `Total time` are pinned by default; `Space` in the sort popup (`s`) pins or
  unpins the highlighted column and `W` saves the set to
  `[queries] sticky_columns` in `config.toml` / `qprof.toml`. At the left edge the sticky
  columns sit immediately after Query. The **active sort column is always the
  first sticky column** — sorting by an unpinned column pins it first for the
  session without changing `sticky_columns`.
- **Column weights** reorder columns within the pinned group and within the
  sliding window; weights never move an unpinned column ahead of a pinned one.
  Higher is further left, `0`/missing keeps the default position, and negative
  moves right. Ties follow the built-in order, so an empty weight set restores
  the default layout exactly. The active sort key still stays first, and
  `Query` cannot be weighted. Edit weights with `+`/`-` in the sort popup
  (`=`/`_` work too), or press a digit `0`-`9` to set the highlighted column's
  weight directly; `W` saves them to `[queries.column_weights]`.
- **Column names** can be full (`Total time`, `Rows examined`, default) or
  compact (`Total`, `Rows exam`) with `L`; `W` saves the choice to
  `[queries] column_labels`. The table widens columns as needed so a full name
  and its sort arrow are never truncated, which reduces how many columns fit.
- **Hidden columns** are removed from the table with `h` in the sort popup;
  `H` hides every hideable column, or shows them all again when every one is
  already hidden. While any column is hidden, the table border and title turn
  red and show `⚠ N hidden` so the state cannot be missed; with none hidden
  there is no warning at all. `W` saves the set to `[queries] hidden_columns`.
  Pinned columns and the active sort column cannot be hidden (unpin or sort by
  another column first), and `Query` is always visible.
- Columns an engine cannot populate are hidden from the table and sort popup:
  MySQL omits **Blocks touched** and **Cache hit %**; PostgreSQL omits
  **Rows examined**, **No index used** and **Last seen**. `User` and
  `Max time` stay selectable on MySQL and
  render `—`.
- Minimum comfortable terminal size is about 95×28.

## Keys

| Key | Action |
| --- | --- |
| `1` `2` `3` `4`, `Tab` / `Shift+Tab` | Queries / Sessions / Saved views / History |
| `j` `k`, `↑` `↓`, `PgUp` `PgDn`, `Home` `End` (`g`/`G`) | move the selection / scroll a modal |
| `←` `→` | slide the Queries column window; Query and sticky columns stay visible |
| Mouse wheel | scroll long detail/EXPLAIN/help popups, or move the Queries/Sessions/Saved views selection |
| `Enter` | query details (metrics, diagnosis, table schema/indexes) or session details; apply a saved view |
| `y` | copy the relevant text: selected SQL on Queries/Sessions, SQL in a query detail, or the plain body of a plan/session/error popup |
| `Y` | in a query/plan/session detail, copy the whole panel (metadata, diagnosis, schema and SQL), not only the SQL |
| `x` | inside an open query detail: run/reopen EXPLAIN (cached until the detail closes); on History tab or timeline: capture/check live EXPLAIN plan |
| `w` | watch/unwatch a query (tracks coalesced metrics + automatic background EXPLAIN plan checks; marked with `★`) |
| `t` | open the Query timeline chart & plan-change log (from Queries, Query detail or History) |
| `Esc` | close/cancel the current popup; in EXPLAIN, return to the query detail (plan stays cached) |
| `s` | sort popup: choose a column (active sort key first, then pinned columns, then the rest, each group by weight; Query last); `d` previews/reorders with the highlighted direction; `Space` pins/unpins the highlighted column; `Enter` keeps it (or toggles the active column when `d` was not used); `Esc` restores the previous ordering; `A` and `W` still work |
| `+` / `-` (or `=` / `_`) in the sort popup | raise/lower the highlighted column's display weight; `0` restores the default position; `W` saves |
| `0`-`9` (in the sort popup) | set the highlighted column's display weight directly; `0` clears it and restores the default position; `W` saves |
| `h` (in the sort popup) | hide or show the highlighted column (pinned columns and the active sort column cannot be hidden); while any are hidden the table border/title turn red; `W` saves the set |
| `H` (in the sort popup) | hide all hideable columns, or show them all again when every one is already hidden; `W` saves the set |
| `L` | toggle compact / full column names in the table header and sort popup; `W` saves the choice to `[queries] column_labels` |
| `f` | filter form (`Tab`/`↑↓` move, `Space` toggles, `Enter` applies, `Esc` cancels) |
| `c` | clear all filters |
| `Ctrl+S` | save the current filters + ordering as a view (Queries/Views tabs) |
| `W` | save current settings (sort, pins, hidden columns, column weights, column name style, auto-refresh, current tab, effective limits) to the TOML file; if the sort popup is open, the highlighted column and previewed direction are applied first; works in read-only popups too |
| `Ctrl+W` | reset the TOML settings file to defaults (confirmation; restart to apply) |
| `r` / `R` | refresh current tab / everything (also clears the metadata cache) |
| `A` | toggle auto-refresh (also in read-only popups) |
| `I` | set the auto-refresh delay in seconds (`Enter` applies; `W` applies and saves; `Ctrl+U` clears the field) |
| `?` / `F1` | help |
| `q` / `Ctrl+C` | quit |

The footer’s first shortcut line is identical on every tab (movement, refresh,
auto-refresh, interval, settings save, help, quit); the second line shows the
active tab’s keys, or the open popup’s keys.

`d` in the sort popup selects the highlighted column and flips its direction
immediately, so the list reorders and that column moves to the first pinned
slot. Moving the highlight with `↑`/`↓` afterwards does **not** change the sort;
it only selects the row that `Space` (pin) or `h` (hide) acts on. `Enter` (or
`W`) applies the highlighted column when you are done, and `Esc` reverts the
sort chosen with `d`. Press `W` (or run `qprof settings save`) to persist
both the sort column and direction; they are stored as `[queries] sort_by` and
`descending`.

`Space` in the sort popup pins or unpins the highlighted column. Pins change the
table immediately but are session state until `W` saves them to
`[queries] sticky_columns`; `Esc` only reverts the sort preview, not the pins.
Pins an engine cannot populate are ignored for that session but stay in the
file.

`h` in the sort popup hides or shows the highlighted column (a red `✕` marks
hidden rows there); pinned columns and the active sort column cannot be hidden,
so unpin them with `Space` or sort by another column first. `H` hides every
hideable column, and if all of them are already hidden it shows them all again.
Like pins, the change is session state until `W` saves
`[queries] hidden_columns`. While any column is hidden the table border and
title are red with a `⚠ N hidden` reminder; when nothing is hidden, no warning
is shown.

`+` / `-` in the sort popup raise or lower the highlighted column's display
weight by one (`=`/`_` are accepted too), and a digit `0`-`9` sets it directly
(`0` clears the weight). The table reorders immediately, but
the change is session state until `W` saves `[queries.column_weights]`; `Esc`
does not revert weights. Reaching `0` removes the weight and restores the
column's default position. The popup lists the active sort column first
regardless of weight, followed by pinned columns and then the remaining
columns; each group follows weighted order with `COLUMN_ORDER` as the
tie-breaker. `Query` is listed last, or first when it is the sort column.

Long query-detail and EXPLAIN popups show a **vertical scrollbar** on the right
and a **scroll percentage** in the bottom border, so you can see where you are
in the document; they appear only when the content overflows. Scroll with the
arrow keys, `PgUp`/`PgDn`, `Home`/`End` (or `g`/`G`), or the **mouse wheel**.

The mouse wheel also moves the highlighted row in the Queries, Sessions and
Saved views lists (3 rows per notch), with the same batching/throttling as the
modal scroll.

**Copying text.** `y` copies plain text (no colors/escape codes):

- Queries/Sessions lists: the selected SQL statement.
- Query detail: the SQL statement.
- EXPLAIN plan, session detail or error popup: the plain popup body.
- Saved views: there is no SQL to copy.

Inside a query detail, **`Y`** copies the complete panel — metrics, diagnosis,
table schema/indexes and the SQL — as plain text. In a plan or session detail,
`Y` copies the same plain body as `y`. The query-detail footer shows
`Y panel` to distinguish it from `y SQL`; the plan/session footers show only
`y copy` because both keys copy the same body there.

Copying first tries a native clipboard command:

- macOS: `pbcopy`.
- Windows: `clip`.
- Linux: `wl-copy` (Wayland), then `xclip -selection clipboard -in` and
  `xsel --clipboard --input` (X11). Install `wl-clipboard` on Wayland or
  `xclip`/`xsel` on X11.

It also writes the terminal **OSC 52** sequence, which is what makes copying
work over SSH. Some terminals or multiplexers ignore OSC 52; Ubuntu's default
GNOME Terminal/VTE is one, so install the native tools there:

```sh
sudo apt install wl-clipboard   # Wayland
sudo apt install xclip          # X11 (or xsel)
```

If only OSC 52 is available on Linux, the status line warns that paste may be
empty and suggests those packages. For tmux, enable `set-clipboard on`. Over
SSH, native tools run on the remote/forwarded display; use an OSC 52-capable
local terminal, X forwarding, or an appropriate clipboard tool on the remote.
There is no arbitrary drag-selection inside the TUI; terminal-native
Shift/Option+drag selection remains available. Paste behavior is unchanged.

Available sort columns: `total_time`, `mean_time`, `max_time`, `calls`,
`rows_examined`, `rows_returned`, `no_index_used`, `blocks_touched`,
`cache_hit`, `user`, `schema`, `tables`, `query`, `last_seen`,
`calls_per_sec`, `time_per_sec`. The sort popup
offers only the columns the connected engine can populate; use `←` / `→` in the
table to reach a column that is off-screen.

## Table metadata in query details

`Enter` on a query opens the detail view. Besides metrics and the full
statement, it loads the columns, indexes, row estimate and size of up to eight
referenced tables:

- **MySQL**: `information_schema.TABLES`, `.COLUMNS`, `.STATISTICS`
- **PostgreSQL**: `pg_class`, `pg_attribute`, `pg_attrdef`, `pg_index`, plus
  `pg_get_indexdef()` and `pg_relation_size(indexrelid)` for definitions and
  real index sizes

Metadata is fetched only when the popup opens and is cached for the session
(`R` clears the cache). It is rendered below the SQL text; the summary near the
top (“Schema objects”) shows each table's column/index counts. Unqualified names
use the digest schema on MySQL; PostgreSQL resolves them through `search_path`.
Columns/indexes are capped at 80/40 per table in the popup; the summary shows
the full counts. If a table cannot be resolved or the catalog is not readable,
the popup shows a note instead of failing.

The **demo dataset deliberately includes several very large tables** (hundreds
of millions to billions of rows, some over a terabyte) with large composite or
full-text indexes; demo index lines also carry synthetic sizes. On live
PostgreSQL, index sizes are real (`pg_relation_size(indexrelid)`), shown when
the role has `SELECT` on the table (the same privilege EXPLAIN needs); MySQL's
`information_schema.STATISTICS` has no per-index size, so MySQL index lines omit
it. This makes the demo useful for exercising long/large metadata and plans.

Catalog visibility: MySQL's `information_schema` only exposes objects the
account has privileges on. PostgreSQL's `pg_catalog` views are readable by any
role, so metadata can appear for tables outside the role's grants; statement
text exposure is still controlled by `pg_read_all_stats`/`pg_monitor`.

## Diagnosis and EXPLAIN

The query detail popup always includes a **Diagnosis** section. It is heuristic;
use `x` to confirm it with the real plan.

Counter-based findings (only from metrics the engine exposes):

- MySQL: share of executions that reported no index use, rows examined vs rows
  returned and per execution, on-disk temporary tables, and wide mean-vs-max
  variation.
- PostgreSQL: low shared-buffer cache hit ratio, blocks touched per execution,
  rows returned per execution, and wide mean-vs-max variation.
- Both: an average execution time above one second.

Static SQL findings, limited to predicate regions (`WHERE`/`ON`/`HAVING`) plus
a few statement-wide checks:

- leading-wildcard `LIKE '%…'` / `ILIKE '%…'`
- functions wrapping a column (`DATE(...)`, `LOWER(...)`, `CAST(...)`,
  `DATE_FORMAT(...)`, `EXTRACT(...)`, …)
- `OR`, `NOT IN`, `<>`/`!=`
- subqueries in predicates
- `SELECT *` and `OFFSET`

All of these are phrased as possibilities. They cannot prove a plan problem and
are never a substitute for EXPLAIN.

### Running EXPLAIN

Press `x` inside an open query detail (the query-list view has no EXPLAIN key).
A separate popup opens once the server answers (the detail stays open and
responsive meanwhile; closing it discards the pending plan) with plan warnings,
a fidelity note, an estimated-cost
breakdown when the server provides planner costs, and the plan itself. `Esc`
(or `q`/`Enter`) in that popup returns to the query detail; press `x` from the
detail again to reopen the **cached** plan without another database round-trip.
The cache lives until the query detail is closed (or another detail is opened),
and the plan's scroll position is preserved. The tool runs **plain EXPLAIN
only**:

- MySQL: `EXPLAIN FORMAT=TREE <statement>` when the server supports it
  (MySQL 8.0.16+; cost annotations on later 8.0 releases). `?` is replaced with
  `1`. If TREE is unavailable or has no cost annotations, it falls back to
  `EXPLAIN FORMAT=JSON` for table-level cost estimates (including MariaDB), and
  finally to traditional `EXPLAIN` with no cost breakdown.
- PostgreSQL: `EXPLAIN (FORMAT JSON) <statement>` after replacing every `$n`
  placeholder with `NULL`. If JSON is unavailable or cannot be parsed, it falls
  back to `EXPLAIN (FORMAT TEXT)` without a cost breakdown. The driver's Parse
  step rejects multi-statement text, so only one statement reaches the server;
  the plan is approximate because parameter values are absent.

The plan popup also contains an **estimated cost breakdown** when the server
provides planner costs:

- Each contributor is a plan node's **self cost** (its inclusive estimated
  cost minus its children's subtree costs), divided by the root total.
- Percentages are planner cost shares, not elapsed time and not milliseconds.
- MySQL TREE gives per-iterator estimates; the JSON fallback gives table-level
  estimates plus derived unattributed/optimizer overhead.
- PostgreSQL JSON gives per-node estimates.
- Missing cost fields suppress percentages, and shares may not sum exactly to
  100% because of rounding or unavailable estimates.

#### Query step coloring (best effort)

When the plan has per-node cost shares, the popup shows the normalized SQL with
table references and top-level clauses colored by **plan step**. This is
**attribution, not per-fragment time**:

- Steps are numbered in plan order (root first) and every positive-cost node
  gets a color. The execution plan prefixes each step line with a colored `▌N`
  marker, the top-contributor list marks each displayed contributor the same
  way, and the execution-plan section includes a `Step colors` legend mapping
  `▌N` to the node label and its estimated share.
- Table/alias references and top-level `JOIN ... ON`, `WHERE`, `GROUP BY`,
  `HAVING`, `ORDER BY`, `LIMIT` and `OFFSET` are considered.
- A table reference uses the access step: the deepest matching scan node. For
  example, when a Bitmap Heap Scan has a Bitmap Index Scan child, the table name
  gets the index step's color. A clause uses its highest-share associated node,
  so `WHERE` gets the heap/filter step's color.
- A fragment can be influenced by several steps. The attribution entries list
  each association separately as a colored `[N kind pct%]` tag; the color on
  the SQL text is the region's primary step. A table entry also shows the sum of
  its associated steps (`~x% total`).
- A plan node can cover several SQL fragments, and scan-filter cost is part of
  the scan node's cost. A colored clause therefore shows the step it is
  associated with, not an exact cost of the predicate text.
- Colors identify steps only; standalone percentage labels are plain text, not
  cost-band colors (the percentage inside a step tag is part of that step's
  colored tag). Step numbers remain visible, so color is never the only cue. The
  12-color palette repeats after 12 steps; the numbers disambiguate them.
- The displayed text is the database's normalized digest (`?`/`$n`
  placeholders), not the literal original statement. CTEs, subqueries, aliases
  and quoted/case variations can leave parts uncolored.
- Plans without per-node costs (traditional EXPLAIN or the PostgreSQL text
  fallback) show the query uncolored with an explicit note.

By default the step-colored query is **below** the execution plan. Set:

```toml
[explain]
query_position = "first"
```

to put it above the cost breakdown and plan. `W`/`settings save` preserves the
setting; it is not available as a CLI flag.

Only data statements are accepted. `SELECT` and `WITH` are allowed on both
engines; MySQL additionally accepts `INSERT`/`UPDATE`/`DELETE`/`REPLACE`, and
PostgreSQL accepts `INSERT`/`UPDATE`/`DELETE`/`MERGE`. DDL, utility statements,
multiple statements, and text that already starts with `EXPLAIN` are rejected.
The tool never uses `EXPLAIN ANALYZE`, so the statement is **not executed** and
no actual timing/disk figures are produced—only estimates. The cost
percentages are planner estimates, not measurements.

Caveats:

- MySQL TREE availability and cost annotations depend on the server version;
  MariaDB/older MySQL use the JSON table-level fallback, and servers supporting
  neither format show no percentages.
- PostgreSQL normally supports JSON EXPLAIN; the text fallback preserves the
  plan but has no cost breakdown.
- Step coloring is approximate: it associates table references and top-level
  clauses with plan nodes; it cannot give exact per-token or per-predicate
  timing. Tables use the deepest matching scan and clauses use the highest-share
  node, so a fragment with one associated step shares that step's color.
  Normalized/truncated SQL and complex CTE/subquery/alias cases may be partially
  unattributed.
- Placeholder values affect selectivity and plan shape; treat the plan as a
  strong hint, not ground truth.
- MySQL EXPLAIN uses the digest schema; PostgreSQL cannot recover the original
  session's `search_path`, so unqualified names resolve in the tool connection.
- MySQL digest text that is truncated (ends with `...`) is not EXPLAINed: the
  missing tail could change the plan, so the tool refuses rather than guessing.
- PostgreSQL refuses to EXPLAIN a digest that belongs to a different database;
  connect to that database instead.
- EXPLAIN needs privileges on the queried objects (and DML may require the
  corresponding write privilege even though it does not execute). A stats-only
  account may get a permission error; it is shown in the status line and the
  detail stays open so the cache/back behavior is unaffected.
- Long plans are capped in the popup; the scrollbar and bottom-border percentage
  show the current position, and the footer shows how to scroll.

## Query performance history and plan tracking

While the TUI is running, refreshes automatically record coalesced per-digest
metric history into the unified local SQLite database (`[store].path`, default
`~/.local/share/qprof/qprof.sqlite3`, or `--store`).

- **Change-based coalescing**: consecutive refreshes with steady performance
  are folded into a single segment by summing exact counter deltas (exact
  weighted means, with an anchor check to detect gradual drift). Meaningful
  shifts in latency, rows/blocks per call, no-index share, cache hit %, disk
  temp/sort spills, plan changes, counter resets, or gaps over 30 minutes start
  a new segment.
- **Watch & plan tracking (`w`)**: press `w` on Queries (or inside a query
  detail) to mark a digest with `★`. Watched queries run background
  `EXPLAIN FORMAT=JSON` checks whenever their metric regime shifts or after
  `[history].plan_check_secs` while active; manual `x` EXPLAINs also record
  plan versions. Only structural plan changes (tables, join order, access type,
  chosen index, key parts, filesort/temp/join-buffer flags) create a new plan
  version — volatile cost and row estimates are ignored.
- **Privacy**: on MySQL 8.0+, `QUERY_SAMPLE_TEXT` is used strictly in memory
  for more accurate `EXPLAIN` plans; only normalized `DIGEST_TEXT`, numeric
  segments, and literal-free structural plans are written to SQLite.
- **History tab (`4`) and Timeline (`t` / `Enter`)**: lists tracked queries
  with segment/plan counts, trend deltas, and inline sparklines. Opening a
  query's timeline displays a Braille step chart with plan-change (`P1`, `P2`, …)
  and counter-reset (`R`) markers, engine-filtered metric switching
  (`←`/`→`/`m`), time-window selection (`[`/`]`), and inspectable plan diffs
  (`Tab` switches between Plan changes and Segments; `Enter` opens the stored
  plan and diff from the previous version).
- **Demo mode (`--demo`)** seeds an in-memory multi-day history (including an
  index-added improvement, a counter reset, and a regression) so you can try
  the History tab and timeline without connecting to a server.
- **Clearing history**: run `qprof history clear` to wipe all recorded targets,
  tracked queries, segments, and plan versions and compact (`VACUUM`) the
  SQLite database while preserving your saved views. Pass `--target <KEY>`
  (for example `qprof history clear --target postgres://db.internal:5432/app`)
  to clear history for a single database target only.

For diagrams of the coalescing pipeline, structural plan hashing, and SQLite
schema, see [ARCHITECTURE.md](ARCHITECTURE.md).

## Saved views and JSON sharing

A saved view stores the filter set **and** the sort column/direction. In the
**Saved views** tab:

- `Enter` applies the highlighted view and jumps back to Queries.
- `n` saves the current filters and ordering as a new view (also `Ctrl+S` on the
  Queries or Views tabs; on Sessions it shows a hint instead).
- `d` deletes (with confirmation).
- `e` exports the highlighted view, `E` exports all views.
- `i` imports a JSON file. Existing names are preserved; clashes are renamed to
  `name (imported)`, `name (imported 2)`, … . The headless
  `views import --overwrite` updates same-named views instead.

Headless equivalents:

```sh
qprof views export --out slow-queries.json
qprof views export --name "slow reads" --out slow-reads.json
qprof views import slow-queries.json
qprof views import slow-queries.json --overwrite
qprof views list
qprof views list --json
```

File format (version 1); legacy `"db-tools-views"` envelopes, a bare array of
views, or a single view object are also accepted on import:

```json
{
  "format": "qprof-views",
  "version": 1,
  "exported_at": "2026-10-27T11:18:01Z",
  "views": [
    {
      "name": "slow reads",
      "description": "",
      "engine": "postgres",
      "filters": {
        "query_contains": "",
        "schema": "shop",
        "table": "orders",
        "user": "alice",
        "min_calls": 100,
        "min_total_ms": 500.0,
        "min_mean_ms": 100.0,
        "min_rows_examined": null,
        "min_rows_returned": null,
        "only_no_index": false,
        "only_tmp_disk": false
      },
      "sort": { "column": "mean_time", "desc": true },
      "created_at": "2026-10-27T11:18:01Z",
      "updated_at": "2026-10-27T11:18:01Z"
    }
  ]
}
```

`engine` is optional; `null`/absent means the view applies to every engine. It
is informational — the TUI still applies a view saved for another engine and
notes it in the status line. Views never contain credentials.

## Limitations and design notes

- **Single-threaded refresh.** A refresh blocks the event loop; if the
  connection has died, it is reopened once and the query retried. Long catalog
  lookups when opening details also block briefly.
- **Top-N fetch.** Only the top `--max-rows` aggregates by total time are
  fetched from the server (default 5000; `[fetch].max_rows`). Filtering and
  sorting happen over that set, and `--demo` applies the same cap to its
  21-row dataset so you can test `--max-rows` and the `⚠ capped` badge locally.
  The Sessions tab is separately capped at 500 rows, and saved views are not
  capped.
- **Rates need two snapshots.** `Calls/s` and `Time/s` are empty until the
  second refresh, and they cover only the last interval; there is no longer
  history of rates.
- **Heuristic table extraction.** Very dynamic SQL (CTEs, function calls,
  unusual quoting) may not resolve every table for filtering or metadata.
- **Diagnosis is heuristic.** Counter thresholds and SQL-pattern checks only
  suggest possible problems; `x`/EXPLAIN is the confirmation step.
- **EXPLAIN approximation.** Placeholder values are substituted (MySQL `?`→`1`,
  PostgreSQL `$n`→NULL); plans can differ from production. Only plain EXPLAIN
  is used, so there are no actual timings or disk-spill figures. Cost-share
  percentages are planner estimates (self cost / root cost), not elapsed time.
- **MySQL plan-format variability.** TREE gives per-iterator estimates; MariaDB
  and older MySQL use a JSON table-level fallback with derived overhead, and
  servers without cost-bearing formats show no percentages.
- **Step coloring is heuristic.** It colors table references and top-level
  clauses, not individual predicates or tokens; one plan step can underlie
  several SQL fragments. Tables use the deepest matching scan and clauses use
  the highest-share node, so a fragment with one associated step shares that
  step's color. The query text is the normalized digest, so literals, comments
  and original formatting are unavailable.
- **EXPLAIN privileges.** A monitoring account that can read performance
  statistics may still lack rights on the queried tables; EXPLAIN then fails
  with a permission error. See the grants section.
- **MySQL per-user metrics are unavailable** in digest statistics.
- **PostgreSQL does not track rows examined** per statement.
- **Connection handling is CLI-only.** There is no in-TUI connection dialog,
  password prompt, `.pgpass`/`.my.cnf` support, or built-in SSH tunnel. Use a
  proxy or local port-forward for private networks.
- **Credentials** are visible in shell history and the process list. The header
  redacts passwords in `scheme://user:pass@host` URLs, secret query parameters,
  and keyword/value DSNs (`password=` / `sslpassword=`). Saved views never store
  credentials; prefer a dedicated read-only account and `DATABASE_URL`.
- **TLS:** native-tls is used; on Linux this generally needs the platform
  OpenSSL libraries. PEM client certificates are not supported for PostgreSQL.
- **Store:** `rusqlite` with bundled SQLite, WAL mode. A `--store` path is
  relative to the current working directory unless absolute; a `[store].path`
  from the settings file is relative to that file's directory.

## Project layout

Cargo workspace; the crate boundaries keep the layering one-way
(`qprof_core` ← `qprof_db` ← `qprof`). See
[ARCHITECTURE.md](ARCHITECTURE.md) for architecture diagrams and the history
storage schema.

```
crates/core/      qprof_core: no terminal or database-driver dependencies
  model/          engine-neutral rows, Interval, columns/sorting, filters/views, PlanReport, PlanSignature/diffs
  rates.rs        per-refresh interval deltas (Calls/s, Time/s)
  history/        counter deltas and coalesced metric segments
  sha256.rs       pure-Rust SHA-256 helper
  fmt.rs          number/duration/byte/cost formatting
  sql/            SQL lexing helpers, EXPLAIN validation, placeholders,
                  heuristic table extraction (sql/tables.rs)
  diagnose.rs     counter and SQL-pattern heuristics
  attribution/    SQL span scanning, table/clause attribution, highlighted segments
crates/db/        qprof_db: query-performance sources
  lib.rs          QuerySource trait, URL detection/redaction, target_key
  worker.rs       background DB thread (DbHandle) used by the TUI
  plan_common.rs  shared EXPLAIN cost roll-up / JSON helpers
  pg_plan.rs      driver-free PostgreSQL JSON/TEXT EXPLAIN parser (shared by postgres and demo)
  mysql/          performance_schema provider (mod, conn, plan/{mod,json})
  postgres/       pg_stat_statements provider (mod, tls)
  demo/           synthetic dataset, schemas, EXPLAIN generator, and seeded history for --demo and tests
src/              qprof binary (TUI)
  main.rs         startup orchestration (config resolution, connection, app wiring)
  cli.rs          CLI arguments and non-interactive subcommands (views, history, settings)
  terminal.rs     RAII terminal lifecycle, mouse-wheel reporting, and TUI event loop
  app/            application state split by concern (mod, ports, input, columns,
                  views, details, history, settings)
  ui/             ratatui rendering split by concern (mod, tables, popups,
                  history + HistoryChartModel, tests)
  palette.rs      terminal colors for plan-step attribution
  tab.rs          top-level tabs
  clipboard.rs    OSC 52 / native clipboard copy
  config.rs       TOML schema, XDG + local loading, validation, save/reset, CLI precedence
  store/          unified SQLite database (mod: saved views + JSON import/export;
                  history: coalesced metric segments & structural plan versions)
ARCHITECTURE.md   workspace layering, coalescing pipeline & SQLite ER diagrams
qprof.toml.sample committed settings template (all defaults)
qprof.toml        optional project-local settings override (git-ignored)
```

## License

Copyright (C) 2026 Jean-Baptiste Mittet

This project is licensed under the [GNU General Public License v3.0](./LICENSE) (`GPL-3.0-only`).

- **Use & contributions:** Free to use (including at work), modify, and share under GPLv3. Contributors agree to our [Individual CLA](./CLA.md) (or [Entity CLA](./CLA-ENTITY.md) for corporate contributions).
- **Commercial licensing:** To use this code in a proprietary/closed-source product, contact `licensing@qprof.dev` for a commercial license.