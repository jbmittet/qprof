# Architecture

`qprof` is a three-crate Rust workspace with strict one-way dependencies so
domain logic stays pure and unit-testable without a database or terminal.

## Workspace layering & runtime

```mermaid
flowchart LR
    CORE["qprof_core\n(model, rates, history, sql,\ndiagnose, attribution, fmt)"]
    DB["qprof_db\n(MySQL, PostgreSQL, Demo,\nEXPLAIN parsers, DbHandle worker)"]
    BIN["qprof\n(CLI, config, Store,\nApp state, ratatui UI)"]

    BIN --> DB
    BIN --> CORE
    DB --> CORE
```

At runtime the TUI keeps rendering responsive by isolating every database call
on a single background thread (`qprof_db::worker::DbHandle`):

```mermaid
flowchart LR
    UI["Main thread\n(crossterm input + ratatui draw\n+ App state)"]
    W["db-worker thread\n(owns QuerySource connection)"]
    SRV["MySQL / PostgreSQL\n(read-only SELECT + plain EXPLAIN)"]
    SDB["qprof.sqlite3\n(saved views, coalesced segments & plans, WAL)"]

    UI -->|"DbRequest (mpsc)"| W
    W -->|"DbResponse (mpsc)"| UI
    W <--> SRV
    UI <--> SDB
```

- Requests run one at a time in submission order; stale responses (for example
  an `EXPLAIN` whose detail popup was already closed) are matched by
  `RequestId` / sequence number and discarded.
- Tests use `DbHandle::inline(...)` to execute requests deterministically on the
  calling thread without spawning a background worker.
- Background plan checks for watched queries are queued (`pending_plan_queue`)
  and dispatched at most one at a time (`DbRequest::ExplainForHistory`) so they
  never starve interactive refreshes or popups.

## Query performance history & plan-change tracking

Database counters (`performance_schema.events_statements_summary_by_digest` on
MySQL, `pg_stat_statements` on PostgreSQL) are cumulative and only reset on a
server restart or manual truncate. Recording every 30-second poll verbatim
would bloat local storage with identical steady-state rows.

Instead, `qprof` diffs consecutive raw snapshots and **coalesces steady-state
intervals** into exact weighted-mean segments, splitting into a new segment
only when behavior actually changes, a structural plan change is observed, a
counter reset occurs, or a long idle gap passes.

### Refresh, coalescing & plan-change pipeline

```mermaid
flowchart TD
    R["TUI Refresh (MySQL / PostgreSQL)"] --> D["diff_counters(prev_raw, curr_raw)"]
    D -->|"calls unchanged"| IDLE["Idle: update last_raw_at only"]
    D -->|"counter dropped"| RESET["Insert Reset marker (R) & reset baseline"]
    D -->|"calls grew (delta)"| CMP{"should_merge_segment?\n(within ±20% of mean & anchor,\nno plan change, gap <= 30m)"}

    CMP -->|"Yes (steady state)"| MERGE["UPDATE open MetricSegment\n(sum exact deltas -> exact weighted mean)"]
    CMP -->|"No (regime shifted)"| SPLIT["INSERT new MetricSegment\n(new anchor baseline)"]

    SPLIT --> WATCH{"Query watched (★)?"}
    MERGE --> WATCH_DUE{"Watched & plan_check_secs elapsed?"}
    RESET --> WATCH

    WATCH -->|"Yes"| EXP["Background EXPLAIN FORMAT=JSON\n(uses MySQL QUERY_SAMPLE_TEXT in memory only)"]
    WATCH_DUE -->|"Yes"| EXP
    MAN["Manual 'x' EXPLAIN in detail"] --> EXP

    EXP --> SIG["Extract PlanSignature\n(strip costs, row estimates & literals)"]
    SIG --> HASH{"SHA-256 != latest plan_hash?"}
    HASH -->|"No"| SKIP["Unchanged: update last_plan_check_at only"]
    HASH -->|"Yes"| SAVE["INSERT plan_versions\n(hash, diff_summary, rendered_plan)"]
```

### Why delta-summed coalescing is exact

Each `MetricSegment` stores the summed counter deltas (`calls`, `time_ms`,
`rows_examined`, `rows_sent`, `no_index_used`, `tmp_disk_tables`,
`sort_merge_passes`, `shared_blks_hit`, `shared_blks_read`,
`temp_blks_written`, `elapsed_secs`) across `[started_at, ended_at]`, rather
than averaging per-interval ratios:

- Every derived metric (`time_ms / calls`, `rows_examined / rows_sent`,
  `no_index_used / calls`, `shared_blks_hit / (hit + read)`) is therefore the
  exact weighted mean over the whole steady-state window, with zero
  average-of-averages distortion.
- Each segment also stores its first interval's `anchor_mean_ms` and
  `anchor_work_per_call`. Incoming intervals are checked against **both** the
  running mean and the anchor, so slow gradual degradation ("boiling frog")
  still splits into a new segment instead of merging indefinitely.
- Idle intervals (`delta.calls == 0`) do not distort latency or ratio charts.
- Counter drops (`curr < prev`) emit an explicit `is_reset = 1` marker rendered
  on the timeline so restarts and cold-cache spikes remain visible.

### Structural plan hashing & privacy boundary

- **MySQL**: `mysql_json_plan_signature` extracts a deterministic structural
  tree from `EXPLAIN FORMAT=JSON` (tables, join order, `access_type`, `key`,
  `used_key_parts`, `using_filesort`, `using_temporary_table`,
  `using_join_buffer`, `using_index`, subqueries) and drops `cost_info`, row
  estimates, `filtered`, and `attached_condition` expressions.
- **PostgreSQL**: `postgres_json_plan_signature` extracts `Node Type`,
  `Join Type`/`Strategy`, `Relation Name`/`CTE Name`, `Index Name`, child
  order, and spill/parallel flags (`Parallel Aware`, `Sort Space Type = Disk`,
  `Hash Batches > 1`), dropping costs, `Plan Rows`, `Plan Width`, and filter
  expressions.
- **MySQL `QUERY_SAMPLE_TEXT`**: detected automatically on MySQL 8.0+ and kept
  strictly in memory (`QueryRow.sample_query`) so `EXPLAIN` reflects real
  parameter shapes (such as large vs single-element `IN (...)` lists). Raw
  sample text and literal filter predicates are **never** written to SQLite —
  only the normalized `DIGEST_TEXT`, numeric counter segments, and the
  literal-free structural plan signature are persisted.
- **Canonical SHA-256 hash**: a new row is inserted into `plan_versions` only
  when `PlanSignature::hash()` differs from the latest stored version for that
  digest, alongside a human-readable `diff_summary` (e.g.
  `orders: ALL → range (idx_orders_created_at [created_at]); - filesort`).

### Local SQLite schema (`qprof.sqlite3`)

Saved views, coalesced performance segments, and structural plan versions all
live in one WAL-mode SQLite database (`[store].path`, default
`$XDG_DATA_HOME/qprof/qprof.sqlite3` / `~/.local/share/qprof/qprof.sqlite3`;
`--demo` routes synthetic history to an ephemeral in-memory connection so demo
runs never pollute the on-disk file). History data is scoped by a
credential-free `target_key` (`engine://host:port/db`), preventing digest
collisions across environments.

```mermaid
erDiagram
    targets ||--o{ tracked_queries : "scopes (no credentials)"
    tracked_queries ||--o{ metric_segments : "coalesced intervals & resets"
    tracked_queries ||--o{ plan_versions : "stored only on hash change"

    saved_views {
        int id PK
        text name UK
        text description
        text engine
        text filters_json
        text sort_json
        text created_at
        text updated_at
    }

    targets {
        int id PK
        text target_key UK "engine://host:port/db"
        text engine
        text label
        int created_at
    }

    tracked_queries {
        int id PK
        int target_id FK
        text digest
        text schema_name
        text db_name
        text user_name
        text digest_text "normalized SQL only (no literals)"
        int watched "0 or 1"
        int last_raw_at
        int last_calls "plus last_* cumulative counters"
        int last_plan_check_at
    }

    metric_segments {
        int id PK
        int query_id FK
        int started_at
        int ended_at
        int is_reset "1 = server restart / truncate"
        int sample_count
        real elapsed_secs
        int calls "exact summed deltas"
        real time_ms
        int rows_examined "MySQL counters..."
        int shared_blks_hit "PostgreSQL counters..."
        real anchor_mean_ms "drift guard"
        real anchor_work_per_call "drift guard"
    }

    plan_versions {
        int id PK
        int query_id FK
        text plan_hash "SHA-256 of PlanSignature"
        int captured_at
        text plan_source "sample_text | digest_approx | demo"
        text summary
        text canonical_json "cost-free & literal-free"
        text rendered_plan
        text diff_summary
    }
```

### Derived metrics by engine

| Timeline metric | MySQL (`performance_schema`) | PostgreSQL (`pg_stat_statements`) |
| --- | --- | --- |
| Mean latency | `SUM_TIMER_WAIT / COUNT_STAR` | `total_exec_time / calls` |
| Calls / s | `ΔCOUNT_STAR / elapsed_secs` | `Δcalls / elapsed_secs` |
| Rows exam / call | `ΔSUM_ROWS_EXAMINED / ΔCOUNT_STAR` | — |
| Rows exam / sent | `ΔSUM_ROWS_EXAMINED / ΔSUM_ROWS_SENT` (when sent > 0) | — |
| No-index % | `(ΔSUM_NO_INDEX_USED + ΔSUM_NO_GOOD_INDEX_USED) / ΔCOUNT_STAR` | — |
| Tmp disk / call | `ΔSUM_CREATED_TMP_DISK_TABLES / ΔCOUNT_STAR` | — |
| Sort merges / call | `ΔSUM_SORT_MERGE_PASSES / ΔCOUNT_STAR` | — |
| Blocks / call | — | `(Δshared_blks_hit + Δshared_blks_read) / Δcalls` |
| Cache hit % | — | `Δshared_blks_hit / (Δhit + Δread)` |
| Temp blks / call | — | `Δtemp_blks_written / Δcalls` |
