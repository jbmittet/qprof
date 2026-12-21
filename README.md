# qprof — query performance profiler & explorer (TUI)

A terminal UI for finding and comparing slow SQL queries on **MySQL** (via
`performance_schema`) and **PostgreSQL** (via `pg_stat_statements`). One
engine-neutral set of columns, filters and sort criteria, a live sessions view,
and reusable filter views that can be shared as JSON.

Queries view (captured from `qprof --demo`):

```
┌ performance explorer ──────────────────────────────────────────────────────────────────────────────────────┐
│qprof — query performance    Demo   synthetic demo dataset                                                  │
│ 1 Queries   2 Sessions   3 Saved views   4 History                                                         │
│Filters: none   Sort: Total time ▼   21 / 21 rows · rates after next refresh   auto 10s                     │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
┌ Queries · 21 matches of 21 · Total time ▼ · cols 1-3/13 ▶ ─────────────────────────────────────────────────┐
│  Query text            │ Total time ▼ │   Calls │ Mean time │ Rows examined │ Schema / database            │
│────────────────────────┼──────────────┼─────────┼───────────┼───────────────┼──────────────────────────────│
│▸ ★ SELECT o.id, o.tota │     16.4 min │   18.4K │   53.3 ms │        41.23M │ shop                         │
│  /* Demo: intentionall │     15.8 min │      42 │   22.62 s │         8.80B │ warehouse                    │
│  ★ SELECT * FROM analy │     12.4 min │     921 │  805.9 ms │       188.00M │ analytics                    │
│  SELECT id FROM jobs.q │      6.9 min │   4.88M │   0.08 ms │         4.88M │ jobs                         │
│  UPDATE billing.invoic │      5.5 min │  512.0K │   0.65 ms │        512.0K │ billing                      │
│  SELECT p.*, s.qty FRO │      3.7 min │   66.2K │   3.35 ms │        14.88M │ warehouse                    │
│  SELECT count(*) FROM  │      1.6 min │   88.0K │   1.12 ms │         88.0K │ support                      │
│  INSERT INTO audit.log │      1.5 min │   1.00M │   0.09 ms │             0 │ audit                        │
│  SELECT c.id, count(o. │      1.4 min │    2.0K │   41.9 ms │         6.00M │ crm                          │
│  SELECT m.id, m.subjec │      1.0 min │   44.9K │   1.36 ms │         3.00M │ mail                         │
│  SELECT * FROM payment │      51.00 s │   71.3K │   0.72 ms │         8.00M │ payments                     │
│  DELETE FROM sessions. │      40.88 s │    8.8K │   4.64 ms │          8.8K │ sessions                     │
│  UPDATE warehouse.stoc │      33.12 s │  221.0K │   0.15 ms │        221.0K │ warehouse                    │
│  SELECT * FROM invento │      28.44 s │    3.0K │   9.47 ms │        903.0K │ inventory                    │
│  SELECT u.id FROM auth │      19.00 s │   2.88M │   0.01 ms │         2.88M │ auth                         │
│  WITH recent AS (SELEC │      17.88 s │     442 │   40.5 ms │        12.88M │ sales                        │
│  SELECT * FROM search. │      15.00 s │    9.1K │   1.65 ms │         1.88M │ search                       │
│  SELECT * FROM logs.ht │      12.00 s │  122.0K │   0.10 ms │         4.88M │ logs                         │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
21 query digests loaded in 3 ms  ·  refreshed 21:46:01
1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit
Queries: s sort · ←→ cols · f filter · c clear · w watch · t timeline · Ctrl+S view · y SQL
```

Sessions view:

```
┌ performance explorer ──────────────────────────────────────────────────────────────────────────────────────┐
│qprof — query performance    Demo   synthetic demo dataset                                                  │
│ 1 Queries   2 Sessions   3 Saved views   4 History                                                         │
│Filters: none   Sort: Total time ▼   10 sessions   auto 10s                                                 │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
┌ Sessions · live connections and current statements ────────────────────────────────────────────────────────┐
│  PID      User         Host              Database     State            Duration Query                      │
│▸ 48211    app_rw       10.0.3.14:52344   shop         Query             12.7 ms SELECT o.id, o.total FROM s│
│  48212    bi_reader    10.0.7.9:61022    analytics    Query            812.2 ms SELECT * FROM analytics.eve│
│  48213    app_rw       10.0.3.14:52350   billing      Sleep             0.45 ms (idle)                     │
│  48214    queue_worker 10.0.9.2:44012    jobs         Query             34.4 ms SELECT id FROM jobs.queue W│
│  48215    auth_svc     10.0.4.8:39002    auth         Query             1.35 ms SELECT u.id FROM auth.users│
│  48216    migrator     10.0.1.5:55210    billing      Query            420.9 ms ALTER TABLE billing.invoice│
│  48217    monitor      10.0.1.9:22002                 Sleep              8.40 s (idle)                     │
│  48218    shop_api     10.0.6.21:48771   warehouse    Query             2.55 ms SELECT p.*, s.qty FROM ware│
│  48219    app_rw       10.0.3.14:52360   support      Query             89.2 ms SELECT count(*) FROM suppor│
│  48220    obs_svc      10.0.8.4:60011    logs         Query             5.65 ms SELECT * FROM logs.http_req│
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
10 sessions loaded in 0 ms  ·  refreshed 21:46:05
1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit
Sessions: Enter full statement · y copy statement
```

History view (watched queries, plan changes and trends):

```
┌ performance explorer ──────────────────────────────────────────────────────────────────────────────────────┐
│qprof — query performance    Demo   synthetic demo dataset                                                  │
│ 1 Queries   2 Sessions   3 Saved views   4 History                                                         │
│Filters: none   Sort: Total time ▼   2 tracked (2 ★)   auto 10s                                             │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
┌ History · 2 tracked (2 ★ watched) · in-memory (demo) ──────────────────────────────────────────────────────┐
│  ★  Query                          Segs Plans Latest mean      Trend  Work/call Latency    Last plan       │
│▸ ★  SELECT o.id, o.total, c.name      5     2     1.80 ms      ▼ 25%         14 ▆▇█▁▁      2026-12-20 12:46│
│  ★  SELECT * FROM analytics.event     3     2    790.0 ms     ▲ +93%     210.0K ▁▄█        2026-12-20 10:46│
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
10 sessions loaded in 0 ms  ·  refreshed 21:46:05
1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit
History: Enter timeline · w watch · x check plan · d delete · y copy SQL
```

Query timeline (`Enter` on a history row):

```
┌ Query timeline · ★ Watched · digest a1b2c3 ─────────────────────────────────────────────────────────┐   │
│SELECT o.id, o.total, c.name FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id WHER…  │   │
│Metric:  Latency   Exam/call   Exam/sent   No-idx %   Tmp disk   Sort mrg   Blks/call   Cache %   Tmp│   │
│Window:  1h   6h   24h   7d   30d   All    ━━ selected  ── metric  │ plan  │ reset                   │───┘
│┌ Mean latency · 5 segment(s) · 2 plan(s) · ▸ P2 (2026-12-20 14:17) · mean 160.2 ms → 2.13 ms · rows┐│───┐
││237.9 ms  │  P1                                          R                ▸P2                      ││   │
││          │   ⡇                                          ⣀⠤⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⢲  ⡇                       ││:17│
││          │   ⡇                     ⢠⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠒⠉⡇               ⡇ ⡇                       ││:17│
││          │   ⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉⠉                    ⡇               ⢱ ⡇                       ││   │
││119.0 ms  │   ⡇                                          ⡇               ⠘⡄⡇                       ││   │
││          │   ⡇                                          ⡇                ⢇⡇                       ││   │
││          │   ⡇                                          ⡇                ⢸⡇                       ││   │
││0 ms      │   ⡇                                          ⡇                ▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀⠄   ││   │
││          └────────────────────────────────────────────────────────────────────────────────────────││   │
││12-19 11:17                                      12-20 05:17                            12-20 23:16││   │
│└───────────────────────────────────────────────────────────────────────────────────────────────────┘│   │
│┌  Plan changes (2)   Segments (6)   Tab switch · Enter inspect plan ───────────────────────────────┐│   │
││  P1  2026-12-19 11:17 [demo] shop.orders: ALL → shop.customers: eq_ref (PRIMARY) · filesort       ││   │
││▸ P2  2026-12-20 14:17 [demo] shop.orders: ALL → range (idx_orders_created_at [created_at]); - file││   │
││                                                                                                   ││   │
││                                                                                                   ││   │
││                                                                                                   ││   │
││                                                                                                   ││   │
││                                                                                                   ││   │
││                                                                                                   ││   │
│└───────────────────────────────────────────────────────────────────────────────────────────────────┘│───┘
└──────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

> Read more in the wiki: [History and plan tracking](https://github.com/jbmittet/qprof/wiki/History-and-Plan-Tracking) · [Queries table and columns](https://github.com/jbmittet/qprof/wiki/Queries-Table-and-Columns) · [Demo mode](https://github.com/jbmittet/qprof/wiki/Demo-Mode)

## Features

- Aggregated query statistics from the server, with the same columns for both
  engines (`Calls`, `Total time`, `Mean time`, rows, cache hit, …) plus recent
  activity rates (`Calls/s`, `Time/s`).
  [Metrics](https://github.com/jbmittet/qprof/wiki/Metrics) · [How it works](https://github.com/jbmittet/qprof/wiki/How-It-Works)
- Filters, sorting and a configurable column layout, applied in memory.
  [Queries table and columns](https://github.com/jbmittet/qprof/wiki/Queries-Table-and-Columns)
- Query details with table schemas/indexes, a heuristic diagnosis and plain
  `EXPLAIN` with a cost breakdown (never `EXPLAIN ANALYZE`).
  [Query details](https://github.com/jbmittet/qprof/wiki/Query-Details-and-Table-Metadata) · [Diagnosis and EXPLAIN](https://github.com/jbmittet/qprof/wiki/Diagnosis-and-EXPLAIN)
- Live sessions view.
- Local query-performance history, watched queries and plan-change tracking.
  [History and plan tracking](https://github.com/jbmittet/qprof/wiki/History-and-Plan-Tracking)
- Saved filter views, shareable as JSON. [Saved views](https://github.com/jbmittet/qprof/wiki/Saved-Views)
- Try it without a database: [Demo mode](https://github.com/jbmittet/qprof/wiki/Demo-Mode).
- **Read-only**: only `SELECT`/catalog queries and plain `EXPLAIN` are issued;
  counters are never reset and nothing is written to the monitored server.

## Install

### Homebrew (macOS & Linux)

```sh
brew install jbmittet/tap/qprof
brew upgrade qprof   # to upgrade later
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

## Quick start

```sh
# Try it right away (no database required):
qprof --demo

# Connect to MySQL or PostgreSQL:
qprof --url 'mysql://user:pass@127.0.0.1:3306/app'
qprof --url 'postgres://user:pass@127.0.0.1:5432/app'

# Or via the environment (keeps the password out of `ps`):
DATABASE_URL='postgres://user:pass@db.internal:5432/app' qprof
```

The engine is detected from the URL scheme (`mysql://`, `mariadb://`,
`postgres://`, `postgresql://`); use `--engine` otherwise. The monitoring
account needs a few grants and, on PostgreSQL, the `pg_stat_statements`
extension: see
[Server setup and permissions](https://github.com/jbmittet/qprof/wiki/Server-Setup-and-Permissions).

## Essential keys

| Key | Action |
| --- | --- |
| `1` `2` `3` `4` / `Tab` | Queries / Sessions / Saved views / History |
| `j` `k` / `↑` `↓` | move the selection |
| `Enter` | query details (metrics, diagnosis, table schema) |
| `x` | in a query detail: run EXPLAIN |
| `s` / `f` / `c` | sort / filter / clear filters |
| `r` / `A` / `I` | refresh / toggle auto-refresh / set delay |
| `W` | save settings |
| `?` | help |
| `q` | quit |

All shortcuts: [Keyboard shortcuts](https://github.com/jbmittet/qprof/wiki/Keyboard-Shortcuts) in the wiki.

## Documentation

Full documentation is in the **[wiki](https://github.com/jbmittet/qprof/wiki)**:

| Topic | Pages |
| --- | --- |
| Connecting | [URLs and TLS](https://github.com/jbmittet/qprof/wiki/Connection-URLs-and-TLS) · [Password managers](https://github.com/jbmittet/qprof/wiki/Credentials-and-Password-Managers) · [Server setup](https://github.com/jbmittet/qprof/wiki/Server-Setup-and-Permissions) · [Troubleshooting](https://github.com/jbmittet/qprof/wiki/Troubleshooting) |
| Using qprof | [How it works](https://github.com/jbmittet/qprof/wiki/How-It-Works) · [CLI reference](https://github.com/jbmittet/qprof/wiki/CLI-Reference) · [Configuration](https://github.com/jbmittet/qprof/wiki/Configuration) · [Keyboard shortcuts](https://github.com/jbmittet/qprof/wiki/Keyboard-Shortcuts) · [Columns](https://github.com/jbmittet/qprof/wiki/Queries-Table-and-Columns) · [Metrics](https://github.com/jbmittet/qprof/wiki/Metrics) |
| Features | [Query details](https://github.com/jbmittet/qprof/wiki/Query-Details-and-Table-Metadata) · [Diagnosis and EXPLAIN](https://github.com/jbmittet/qprof/wiki/Diagnosis-and-EXPLAIN) · [History](https://github.com/jbmittet/qprof/wiki/History-and-Plan-Tracking) · [Saved views](https://github.com/jbmittet/qprof/wiki/Saved-Views) · [Demo mode](https://github.com/jbmittet/qprof/wiki/Demo-Mode) |
| Reference | [Limitations](https://github.com/jbmittet/qprof/wiki/Limitations) · [Code layout](https://github.com/jbmittet/qprof/wiki/Code-Layout) · [ARCHITECTURE.md](ARCHITECTURE.md) |

`qprof --help` lists all options; `qprof.toml.sample` is a commented settings
template.

## License

Copyright (C) 2026 Jean-Baptiste Mittet

This project is licensed under the [GNU General Public License v3.0](./LICENSE) (`GPL-3.0-only`).

- **Use & contributions:** Free to use (including at work), modify, and share under GPLv3. Contributors agree to our [Individual CLA](./CLA.md) (or [Entity CLA](./CLA-ENTITY.md) for corporate contributions).
- **Commercial licensing:** To use this code in a proprietary/closed-source product, contact `licensing@qprof.dev` for a commercial license.
