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

## Features

- Aggregated query statistics from the server, with the same columns for both
  engines (`Calls`, `Total time`, `Mean time`, rows, cache hit, …) plus recent
  activity rates (`Calls/s`, `Time/s`).
- Filters, sorting and a configurable column layout, applied in memory.
- Query details with table schemas/indexes, a heuristic diagnosis and plain
  `EXPLAIN` with a cost breakdown (never `EXPLAIN ANALYZE`).
- Live sessions view.
- Local query-performance history, watched queries and plan-change tracking.
- Saved filter views, shareable as JSON.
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
