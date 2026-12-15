mod app;
mod clipboard;
mod config;
mod detail;
mod history_store;
mod palette;
mod store;
mod tab;
mod ui;
mod ui_history;

use anyhow::{Context, Result, bail};
use app::App;
use chrono::Utc;
use clap::{Parser, Subcommand};
use crossterm::event::{self, Event};
use qprof_core::model::{Engine, SourceProfile};
use qprof_db as db;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use store::Store;

#[derive(Parser, Debug)]
#[command(
    name = "qprof",
    version,
    about = "TUI query-performance profiler and explorer for MySQL (performance_schema) and PostgreSQL (pg_stat_statements)",
    after_help = "Connection examples (quote URLs: they often contain ? and &):\n  qprof --url 'mysql://user:pass@127.0.0.1:3306/app'\n  qprof --url 'postgres://user:pass@127.0.0.1:5432/app'\n  DATABASE_URL='postgres://user:pass@db.internal:5432/app' qprof\n  qprof --url 'postgres://db/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem'\n  qprof --url 'mysql://db/app?root_cert_path=%2Fetc%2Fca.pem'\n  qprof --demo\n\nSettings (XDG default ~/.config/qprof/config.toml, or project-local ./qprof.toml):\n  use --config PATH (env QPROF_CONFIG) to pick a specific file\n  qprof settings save     # write the effective settings to the file\n  qprof settings flush    # restore the commented default template\n  (--config, --store, --refresh-secs and --max-rows work after subcommands too)\n\nSaved views & history:\n  qprof views export --out team-views.json\n  qprof views import team-views.json\n  qprof history clear     # delete recorded history & plans (preserves saved views)\n\nServer-side grants and settings are listed in README.md."
)]
struct Cli {
    /// Connection URL. Also read from DATABASE_URL.
    #[arg(long, short = 'u', env = "DATABASE_URL", value_name = "URL")]
    url: Option<String>,

    /// Force the engine instead of detecting it from the URL scheme.
    #[arg(long, value_name = "mysql|postgres|demo")]
    engine: Option<String>,

    /// TOML settings file (default: ./qprof.toml if present, else ~/.config/qprof/config.toml).
    #[arg(long, env = "QPROF_CONFIG", value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// SQLite file holding saved views, query history and plans (default: config or ~/.local/share/qprof/qprof.sqlite3).
    #[arg(long, value_name = "PATH", global = true)]
    store: Option<PathBuf>,

    /// Run against a synthetic dataset (no database required).
    #[arg(long)]
    demo: bool,

    /// Auto-refresh interval in seconds; 0 disables (default: config or 10).
    #[arg(long, value_name = "SECS", global = true)]
    refresh_secs: Option<u64>,

    /// Maximum number of aggregates fetched per refresh (default: config or 5000).
    #[arg(long, value_name = "N", global = true)]
    max_rows: Option<usize>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Manage saved views without starting the TUI.
    Views {
        #[command(subcommand)]
        cmd: ViewsCmd,
    },
    /// Manage recorded query performance history without starting the TUI.
    History {
        #[command(subcommand)]
        cmd: HistoryCmd,
    },
    /// Save or reset the TOML settings file without starting the TUI.
    Settings {
        #[command(subcommand)]
        cmd: SettingsCmd,
    },
}

#[derive(Subcommand, Debug)]
enum HistoryCmd {
    /// Delete recorded query history and plan versions (preserves saved views) and compact the database.
    Clear {
        /// Only clear history for a single target key (e.g. postgres://host:5432/db).
        #[arg(long, value_name = "TARGET")]
        target: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SettingsCmd {
    /// Write the effective settings to the active/default TOML file.
    Save,
    /// Overwrite the active/default TOML file with the built-in defaults.
    Flush,
}

#[derive(Subcommand, Debug)]
enum ViewsCmd {
    /// List saved views.
    List {
        /// Emit the shareable JSON envelope instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Export one view (--name) or all views to JSON.
    Export {
        #[arg(long, short = 'o', value_name = "FILE")]
        out: PathBuf,
        #[arg(long, short = 'n', value_name = "NAME")]
        name: Option<String>,
    },
    /// Import views from JSON. Name clashes are renamed unless --overwrite.
    Import {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        #[arg(long)]
        overwrite: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Settings commands do not need a connection or to open the views store.
    // Flush deliberately skips config loading so it can rescue an invalid file.
    if let Some(Command::Settings { cmd }) = &cli.command {
        return run_settings(&cli, cmd);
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
    let mut store = Store::open(&settings.store_path)?;

    if let Some(Command::Views { cmd }) = command {
        return run_views(&mut store, cmd);
    }
    if let Some(Command::History { cmd }) = command {
        return run_history(&mut store, cmd);
    }

    // `--demo`, `--engine demo` and a `demo` URL select the synthetic dataset,
    // which is not a server engine.
    let engine_arg = cli.engine.as_deref();
    let demo_mode = cli.demo
        || engine_arg.is_some_and(|e| e.eq_ignore_ascii_case("demo"))
        || (engine_arg.is_none() && cli.url.as_deref().is_some_and(db::is_demo_url));
    let (source, profile, connection_label, target_key) = if demo_mode {
        let source: Box<dyn db::QuerySource> = Box::new(db::demo::DemoSource::new());
        store.enable_demo_history()?;
        let now_ts = Utc::now().timestamp();
        let tid = store.ensure_target("demo", None, "synthetic demo dataset", now_ts)?;
        let _ = store.seed_demo(tid, &db::demo::demo_seed_history(now_ts), now_ts);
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

    let mut terminal = ratatui::init();
    // Enable wheel events. The ratatui panic hook restores the screen; wrap it
    // so a panic also turns mouse reporting off before exiting.
    let _ = enable_mouse_wheel();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_mouse_wheel();
        previous_hook(info);
    }));

    let result = run_loop(&mut terminal, &mut app);
    let _ = disable_mouse_wheel();
    ratatui::restore();
    result
}

/// Only wheel/button events are needed. crossterm's `EnableMouseCapture` also
/// enables `?1002h`/`?1003h` (drag and all motion), which floods the event
/// loop on trackpads and made scrolling burn CPU. On Unix we request normal
/// button tracking + SGR coordinates explicitly.
#[cfg(not(windows))]
fn enable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(
        std::io::stdout(),
        crossterm::style::Print("\x1b[?1000h\x1b[?1006h")
    )
}

#[cfg(not(windows))]
fn disable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(
        std::io::stdout(),
        crossterm::style::Print("\x1b[?1006l\x1b[?1000l")
    )
}

#[cfg(windows)]
fn enable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)
}

#[cfg(windows)]
fn disable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    const FRAME: Duration = Duration::from_millis(16);
    const DB_POLL: Duration = Duration::from_millis(30);
    let mut view = ui::ViewState::default();
    let mut needs_draw = true;
    let mut last_draw = Instant::now() - FRAME;
    loop {
        if needs_draw && last_draw.elapsed() >= FRAME {
            let mut clamped = ui::Clamped::default();
            terminal.draw(|frame| clamped = ui::draw(frame, app, &mut view))?;
            app.apply_clamped(clamped);
            needs_draw = false;
            last_draw = Instant::now();
        }

        // If a redraw is pending but throttled, wake in time to draw it. While
        // database work is in flight, wake often enough to show results promptly.
        let timeout = if needs_draw {
            FRAME
                .saturating_sub(last_draw.elapsed())
                .max(Duration::from_millis(1))
        } else if app.has_pending() {
            DB_POLL
        } else {
            Duration::from_millis(250)
        };
        if event::poll(timeout)? {
            // Drain a burst of input (a trackpad can emit many wheel events per
            // frame) and redraw once at the end. The cap prevents starvation if
            // the terminal never stops producing events.
            let mut processed = 0usize;
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        app.handle_key(key);
                        needs_draw = true;
                    }
                    Event::Mouse(mouse) => {
                        needs_draw |= app.handle_mouse(mouse);
                    }
                    Event::Resize(_, _) => needs_draw = true,
                    _ => {}
                }
                processed += 1;
                if processed >= 128 || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }

        needs_draw |= app.poll_db();
        if app.tick() {
            needs_draw = true;
        }
        if app.quit {
            break;
        }
    }
    Ok(())
}

fn run_settings(cli: &Cli, cmd: &SettingsCmd) -> Result<()> {
    let explicit = cli
        .config
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty());
    match cmd {
        SettingsCmd::Flush => {
            let target = explicit
                .map(Path::to_path_buf)
                .unwrap_or_else(config::default_config_write_path);
            let path = config::write_default_settings(&target)?;
            println!("Reset settings to defaults at {}", path.display());
        }
        SettingsCmd::Save => {
            let loaded = config::load_for_write(explicit)?;
            let settings = loaded.resolve(&config::Overrides {
                store: cli.store.clone(),
                refresh_secs: cli.refresh_secs,
                max_rows: cli.max_rows,
            })?;
            let target = loaded
                .path()
                .map(Path::to_path_buf)
                .unwrap_or_else(config::default_config_write_path);
            let path = config::write_settings(
                &target,
                &config::PersistedSettings {
                    refresh_enabled: settings.refresh_enabled,
                    refresh_secs: settings.refresh_secs,
                    sort: settings.sort,
                    column_labels: settings.column_labels,
                    sticky_columns: settings.sticky_columns,
                    hidden_columns: settings.hidden_columns,
                    column_weights: settings.column_weights,
                    max_rows: settings.max_rows,
                    store_path: settings.store_path,
                    history: settings.history,
                    startup_tab: settings.startup_tab,
                    explain_query_position: settings.explain_query_position,
                },
            )?;
            println!("Saved settings to {}", path.display());
        }
    }
    Ok(())
}

fn run_history(store: &mut Store, cmd: HistoryCmd) -> Result<()> {
    match cmd {
        HistoryCmd::Clear { target } => {
            let stats = store.clear_history(target.as_deref())?;
            if stats.targets == 0 {
                if let Some(key) = target {
                    bail!(
                        "no recorded history for target {key:?} in {}",
                        store.path().display()
                    );
                }
                println!(
                    "No recorded history in {} (saved views untouched).",
                    store.path().display()
                );
            } else {
                let compaction = if stats.compacted {
                    "database compacted"
                } else {
                    "skipped compaction (database in use by another process)"
                };
                println!(
                    "Cleared history in {} (saved views preserved): {} target(s), {} query digest(s), {} segment(s), {} plan version(s) removed; {compaction}.",
                    store.path().display(),
                    stats.targets,
                    stats.queries,
                    stats.segments,
                    stats.plans,
                );
            }
        }
    }
    Ok(())
}

fn run_views(store: &mut Store, cmd: ViewsCmd) -> Result<()> {
    match cmd {
        ViewsCmd::List { json } => {
            let views = store.list_views()?;
            if json {
                println!("{}", store::export_to_string(&views)?);
            } else if views.is_empty() {
                println!("No saved views in {}.", store.path().display());
            } else {
                println!(
                    "{:<28} {:<11} {:<20} {:<50} UPDATED",
                    "NAME", "ENGINE", "SORT", "FILTERS"
                );
                for v in views {
                    println!(
                        "{:<28} {:<11} {:<20} {:<50} {}",
                        v.name,
                        v.engine.map(|e| e.label()).unwrap_or("any"),
                        v.sort.summary(),
                        v.filters.summary(),
                        v.updated_at
                    );
                }
            }
        }
        ViewsCmd::Export { out, name } => {
            let views = match name {
                Some(name) => {
                    let view = store
                        .find_by_name(&name)?
                        .with_context(|| format!("no saved view named {name:?}"))?;
                    vec![view]
                }
                None => store.list_views()?,
            };
            if views.is_empty() {
                bail!("no saved views to export");
            }
            let path = store::export_to_file(&out, &views)?;
            println!("Exported {} view(s) to {}", views.len(), path.display());
        }
        ViewsCmd::Import { file, overwrite } => {
            let views = store::import_from_file(&file)?;
            let count = views.len();
            let imported = store::import_views(store, views, overwrite)?;
            println!("Imported {count} view(s):");
            for v in imported {
                println!("  - {}", v.name);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn optional_cli_values_default_to_none() {
        let cli = Cli::try_parse_from(["qprof", "--demo"]).unwrap();
        assert!(cli.store.is_none());
        assert!(cli.refresh_secs.is_none());
        assert!(cli.max_rows.is_none());
    }

    #[test]
    fn cli_accepts_settings_overrides() {
        let cli = Cli::try_parse_from([
            "qprof",
            "--demo",
            "--config",
            "custom.toml",
            "--store",
            "custom.sqlite3",
            "--refresh-secs",
            "0",
            "--max-rows",
            "10",
        ])
        .unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("custom.toml")));
        assert_eq!(cli.store, Some(PathBuf::from("custom.sqlite3")));
        assert_eq!(cli.refresh_secs, Some(0));
        assert_eq!(cli.max_rows, Some(10));
    }
}

#[cfg(test)]
mod settings_cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_settings_subcommands() {
        let cli = Cli::try_parse_from(["qprof", "settings", "save"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Settings {
                cmd: SettingsCmd::Save
            })
        ));

        let cli =
            Cli::try_parse_from(["qprof", "--config", "x.toml", "settings", "flush"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Settings {
                cmd: SettingsCmd::Flush
            })
        ));
        assert_eq!(cli.config, Some(PathBuf::from("x.toml")));

        // Global settings flags are accepted after the subcommand as well.
        let cli =
            Cli::try_parse_from(["qprof", "settings", "save", "--config", "y.toml"]).unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("y.toml")));
        assert!(matches!(
            cli.command,
            Some(Command::Settings {
                cmd: SettingsCmd::Save
            })
        ));
    }

    #[test]
    fn parses_history_clear_subcommand() {
        let cli = Cli::try_parse_from(["qprof", "history", "clear"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::History {
                cmd: HistoryCmd::Clear { target: None }
            })
        ));

        let cli = Cli::try_parse_from([
            "qprof",
            "history",
            "clear",
            "--target",
            "postgres://db:5432/app",
            "--store",
            "custom.sqlite3",
        ])
        .unwrap();
        assert_eq!(cli.store, Some(PathBuf::from("custom.sqlite3")));
        match cli.command {
            Some(Command::History {
                cmd: HistoryCmd::Clear { target },
            }) => assert_eq!(target.as_deref(), Some("postgres://db:5432/app")),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
