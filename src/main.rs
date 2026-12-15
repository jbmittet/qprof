mod app;
mod cli;
mod clipboard;
mod config;
mod detail;
mod palette;
mod store;
mod tab;
mod terminal;
#[cfg(test)]
mod test_util;
mod ui;

use anyhow::{Context, Result};
use app::App;
use chrono::Utc;
use clap::Parser;
use cli::{Cli, Command};
use qprof_core::model::{Engine, SourceProfile};
use qprof_db as db;
use std::path::Path;
use store::Store;

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Settings commands do not need a connection or to open the views store.
    // Flush deliberately skips config loading so it can rescue an invalid file.
    if let Some(Command::Settings { cmd }) = &cli.command {
        return cli::run_settings(&cli, cmd);
    }

    let command = cli.command;
    let loaded = config::load(cli.config.as_deref()).context("loading settings")?;
    let settings = loaded.resolve(&config::Overrides {
        store: cli.store.clone(),
        refresh_secs: cli.refresh_secs,
        max_rows: cli.max_rows,
    })?;
    let config_path = loaded
        .path()
        .map(Path::to_path_buf)
        .unwrap_or_else(config::default_config_write_path);

    if let Some(Command::Views { cmd }) = command {
        let mut store = Store::open(&settings.store_path)?;
        return cli::run_views(&mut store, cmd);
    }
    if let Some(Command::History { cmd }) = command {
        let mut store = Store::open(&settings.store_path)?;
        return cli::run_history(&mut store, cmd);
    }

    // `--demo`, `--engine demo` and a `demo` URL select the synthetic dataset,
    // which is not a server engine.
    let engine_arg = cli.engine.as_deref();
    let demo_mode = cli.demo
        || engine_arg.is_some_and(|e| e.eq_ignore_ascii_case("demo"))
        || (engine_arg.is_none() && cli.url.as_deref().is_some_and(db::is_demo_url));
    let mut store = if demo_mode && cli.store.is_none() {
        // Keep `--demo` completely self-contained unless `--store` was explicitly passed.
        Store::open_in_memory()?
    } else {
        Store::open(&settings.store_path)?
    };
    let (source, profile, connection_label, target_key) = if demo_mode {
        let source: Box<dyn db::QuerySource> =
            Box::new(db::demo::DemoSource::with_max_rows(settings.max_rows));
        if cli.store.is_some() {
            store.enable_demo_history()?;
        }
        let now_ts = Utc::now().timestamp();
        let tid = store.ensure_target("demo", None, "synthetic demo dataset", now_ts)?;
        store.seed_demo(tid, &db::demo::demo_seed_history(now_ts), now_ts)?;
        (
            source,
            SourceProfile::DEMO,
            "synthetic demo dataset".to_string(),
            "demo".to_string(),
        )
    } else {
        let url = cli.url.clone().context(
            "a connection URL is required (or pass --demo)\n\
                      Example: qprof --url postgres://user:pass@host:5432/db",
        )?;
        let engine = match engine_arg {
            Some(s) => Engine::from_id(s)
                .with_context(|| format!("unknown engine {s:?}; use mysql, postgres or demo"))?,
            None => db::detect_engine(&url)?,
        };
        // Connect up front so connection errors abort before the TUI starts.
        let source = db::connect(&url, engine, settings.max_rows)?;
        let target_key = db::target_key(&url, engine);
        (
            source,
            SourceProfile::server(engine),
            db::redact_url(&url),
            target_key,
        )
    };

    // All later database work runs on the worker thread.
    let db = db::worker::DbHandle::spawn(source)?;
    let startup = app::StartupSettings {
        tab: settings.startup_tab,
        sort: settings.sort,
        column_labels: settings.column_labels,
        sticky_columns: settings.sticky_columns,
        hidden_columns: settings.hidden_columns,
        column_weights: settings.column_weights,
        auto_refresh: settings.refresh_enabled,
        refresh_secs: settings.refresh_secs,
        max_rows: settings.max_rows,
        explain_query_position: settings.explain_query_position,
        history: settings.history,
        target_key,
        config_path,
    };
    let mut app = App::new(db, store, profile, connection_label, startup);
    terminal::run(&mut app)
}
