//! CLI argument definitions and non-interactive subcommands (`views`,
//! `history`, `settings`).

use crate::config;
use crate::store::{self, Store};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(
    name = "qprof",
    version,
    about = "TUI query-performance profiler and explorer for MySQL (performance_schema) and PostgreSQL (pg_stat_statements)",
    after_help = "Connection examples (quote URLs: they often contain ? and &):\n  qprof --url 'mysql://user:pass@127.0.0.1:3306/app'\n  qprof --url 'postgres://user:pass@127.0.0.1:5432/app'\n  DATABASE_URL='postgres://user:pass@db.internal:5432/app' qprof\n  qprof --url 'postgres://db/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem'\n  qprof --url 'mysql://db/app?root_cert_path=%2Fetc%2Fca.pem'\n  qprof --demo\n\nSettings (XDG default ~/.config/qprof/config.toml, or project-local ./qprof.toml):\n  use --config PATH (env QPROF_CONFIG) to pick a specific file\n  qprof settings save     # write the effective settings to the file\n  qprof settings flush    # restore the commented default template\n  (--config, --store, --refresh-secs and --max-rows work after subcommands too)\n\nSaved views & history:\n  qprof views export --out team-views.json\n  qprof views import team-views.json\n  qprof history clear     # delete recorded history & plans (preserves saved views)\n\nServer-side grants and settings are listed in README.md."
)]
pub struct Cli {
    /// Connection URL. Also read from DATABASE_URL.
    #[arg(long, short = 'u', env = "DATABASE_URL", value_name = "URL")]
    pub url: Option<String>,

    /// Force the engine instead of detecting it from the URL scheme.
    #[arg(long, value_name = "mysql|postgres|demo")]
    pub engine: Option<String>,

    /// TOML settings file (default: ./qprof.toml if present, else ~/.config/qprof/config.toml).
    #[arg(long, env = "QPROF_CONFIG", value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,

    /// SQLite file holding saved views, query history and plans (default: config or ~/.local/share/qprof/qprof.sqlite3).
    #[arg(long, value_name = "PATH", global = true)]
    pub store: Option<PathBuf>,

    /// Run against a synthetic dataset (no database required).
    #[arg(long)]
    pub demo: bool,

    /// Auto-refresh interval in seconds; 0 disables (default: config or 10).
    #[arg(long, value_name = "SECS", global = true)]
    pub refresh_secs: Option<u64>,

    /// Maximum number of aggregates fetched per refresh (default: config or 5000).
    #[arg(long, value_name = "N", global = true)]
    pub max_rows: Option<usize>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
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
pub enum HistoryCmd {
    /// Delete recorded query history and plan versions (preserves saved views) and compact the database.
    Clear {
        /// Only clear history for a single target key (e.g. postgres://host:5432/db).
        #[arg(long, value_name = "TARGET")]
        target: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SettingsCmd {
    /// Write the effective settings to the active/default TOML file.
    Save,
    /// Overwrite the active/default TOML file with the built-in defaults.
    Flush,
}

#[derive(Subcommand, Debug)]
pub enum ViewsCmd {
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

pub fn run_settings(cli: &Cli, cmd: &SettingsCmd) -> Result<()> {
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
            let path = config::write_settings(&target, &settings)?;
            println!("Saved settings to {}", path.display());
        }
    }
    Ok(())
}

pub fn run_history(store: &mut Store, cmd: HistoryCmd) -> Result<()> {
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

pub fn run_views(store: &mut Store, cmd: ViewsCmd) -> Result<()> {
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
