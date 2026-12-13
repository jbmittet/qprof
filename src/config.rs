use crate::history_store;
use crate::store;
use crate::tab::Tab;
use anyhow::{Context, Result, bail};
use db_tools_core::model::{
    ColumnLabels, ColumnWeights, SortColumn, SortSpec, sanitize_hidden, sanitize_sticky,
    sanitize_weights,
};
use db_tools_db as db;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_FILE: &str = "db_tools.toml";
pub const DEFAULT_REFRESH_SECS: u64 = 10;
pub const DEFAULT_HISTORY_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_HISTORY_PLAN_CHECK_SECS: u64 = 300;
pub const DEFAULT_HISTORY_RETENTION_DAYS: u32 = 30;

/// Template written by “flush settings”: the shipped sample, embedded at build
/// time so resetting always restores the built-in defaults, even after the
/// live file has been edited.
pub const DEFAULT_CONFIG_TEMPLATE: &str = include_str!("../db_tools.toml.sample");

/// Settings file schema. Missing sections/keys fall back to these defaults.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Config {
    refresh: RefreshConfig,
    queries: QueriesConfig,
    fetch: FetchConfig,
    store: StoreConfig,
    explain: ExplainConfig,
    history: HistoryConfig,
    startup: StartupConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct HistoryConfig {
    enabled: bool,
    path: PathBuf,
    interval_secs: u64,
    plan_check_secs: u64,
    retention_days: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: PathBuf::from(history_store::DEFAULT_HISTORY_FILE),
            interval_secs: DEFAULT_HISTORY_INTERVAL_SECS,
            plan_check_secs: DEFAULT_HISTORY_PLAN_CHECK_SECS,
            retention_days: DEFAULT_HISTORY_RETENTION_DAYS,
        }
    }
}

/// Resolved history-tracking settings shared across CLI, config, and TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySettings {
    pub enabled: bool,
    pub path: PathBuf,
    pub interval_secs: u64,
    pub plan_check_secs: u64,
    pub retention_days: u32,
}

impl Default for HistorySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            path: PathBuf::from(history_store::DEFAULT_HISTORY_FILE),
            interval_secs: DEFAULT_HISTORY_INTERVAL_SECS,
            plan_check_secs: DEFAULT_HISTORY_PLAN_CHECK_SECS,
            retention_days: DEFAULT_HISTORY_RETENTION_DAYS,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainQueryPosition {
    #[default]
    After,
    First,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ExplainConfig {
    query_position: ExplainQueryPosition,
}

impl Default for ExplainConfig {
    fn default() -> Self {
        Self {
            query_position: ExplainQueryPosition::After,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct RefreshConfig {
    enabled: bool,
    seconds: u64,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            seconds: DEFAULT_REFRESH_SECS,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct QueriesConfig {
    sort_by: SortColumn,
    descending: bool,
    column_labels: ColumnLabels,
    sticky_columns: Vec<SortColumn>,
    hidden_columns: Vec<SortColumn>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    column_weights: BTreeMap<SortColumn, i32>,
}

impl Default for QueriesConfig {
    fn default() -> Self {
        let sort = SortSpec::default();
        Self {
            sort_by: sort.column,
            descending: sort.desc,
            column_labels: ColumnLabels::default(),
            sticky_columns: vec![SortColumn::Calls, SortColumn::TotalTime],
            hidden_columns: Vec::new(),
            column_weights: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct FetchConfig {
    max_rows: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            max_rows: db::DEFAULT_MAX_ROWS,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct StoreConfig {
    path: PathBuf,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from(store::DEFAULT_STORE_FILE),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct StartupConfig {
    tab: Tab,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self { tab: Tab::Queries }
    }
}

impl Config {
    fn validate(&self) -> Result<()> {
        if self.refresh.seconds == 0 {
            bail!(
                "refresh.seconds must be at least 1 (set refresh.enabled = false to \
                 disable auto-refresh)"
            );
        }
        if self.fetch.max_rows == 0 {
            bail!("fetch.max_rows must be at least 1");
        }
        if self.store.path.as_os_str().is_empty() {
            bail!("store.path must not be empty");
        }
        if self.history.path.as_os_str().is_empty() {
            bail!("history.path must not be empty");
        }
        if self.history.interval_secs == 0 {
            bail!("history.interval_secs must be at least 1");
        }
        if self.history.plan_check_secs == 0 {
            bail!("history.plan_check_secs must be at least 1");
        }
        Ok(())
    }
}

/// A loaded config plus the directory against which its relative paths resolve.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    config: Config,
    path: Option<PathBuf>,
    base_dir: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub store: Option<PathBuf>,
    pub history_store: Option<PathBuf>,
    pub refresh_secs: Option<u64>,
    pub max_rows: Option<usize>,
}

/// Values after applying CLI overrides and path resolution, ready for `main`.
#[derive(Debug, Clone)]
pub struct Settings {
    pub refresh_enabled: bool,
    pub refresh_secs: u64,
    pub sort: SortSpec,
    /// Whether column names use the compact or full spelling.
    pub column_labels: ColumnLabels,
    /// Columns pinned left of the sliding column window, ordered and deduped.
    pub sticky_columns: Vec<SortColumn>,
    /// Columns omitted from the table.
    pub hidden_columns: Vec<SortColumn>,
    /// Display-order weights; higher moves a column further left.
    pub column_weights: ColumnWeights,
    pub max_rows: usize,
    pub store_path: PathBuf,
    pub history: HistorySettings,
    pub startup_tab: Tab,
    pub explain_query_position: ExplainQueryPosition,
}

impl LoadedConfig {
    pub fn resolve(&self, overrides: &Overrides) -> Result<Settings> {
        let max_rows = overrides.max_rows.unwrap_or(self.config.fetch.max_rows);
        if max_rows == 0 {
            bail!("max rows must be at least 1");
        }

        let store_path = match &overrides.store {
            Some(path) => path.clone(),
            None => {
                let path = &self.config.store.path;
                if path.as_os_str().is_empty() {
                    bail!("store.path must not be empty");
                }
                if path.is_absolute() || self.base_dir == Path::new(".") {
                    path.clone()
                } else {
                    self.base_dir.join(path)
                }
            }
        };
        if store_path.as_os_str().is_empty() {
            bail!("store path must not be empty");
        }

        let history_path = match &overrides.history_store {
            Some(path) => path.clone(),
            None => {
                let path = &self.config.history.path;
                if path.as_os_str().is_empty() {
                    bail!("history.path must not be empty");
                }
                if path.is_absolute() || self.base_dir == Path::new(".") {
                    path.clone()
                } else {
                    self.base_dir.join(path)
                }
            }
        };
        if history_path.as_os_str().is_empty() {
            bail!("history store path must not be empty");
        }
        if self.config.history.interval_secs == 0 {
            bail!("history.interval_secs must be at least 1");
        }
        if self.config.history.plan_check_secs == 0 {
            bail!("history.plan_check_secs must be at least 1");
        }

        let (refresh_enabled, refresh_secs) = match overrides.refresh_secs {
            // --refresh-secs 0 disables, but keep a sane interval so that the
            // `A` toggle can re-enable refresh later.
            Some(0) => (false, self.config.refresh.seconds),
            Some(seconds) => (true, seconds),
            None => (self.config.refresh.enabled, self.config.refresh.seconds),
        };
        if refresh_secs == 0 {
            bail!("refresh interval must be at least 1 second");
        }

        let column_weights = sanitize_weights(&self.config.queries.column_weights);
        let sticky_columns = sanitize_sticky(&self.config.queries.sticky_columns, &column_weights);
        // A pinned column stays visible even if the file lists it as hidden.
        let hidden_columns = sanitize_hidden(&self.config.queries.hidden_columns, &column_weights)
            .into_iter()
            .filter(|column| {
                !sticky_columns.contains(column) && *column != self.config.queries.sort_by
            })
            .collect();

        Ok(Settings {
            refresh_enabled,
            refresh_secs,
            sort: SortSpec {
                column: self.config.queries.sort_by,
                desc: self.config.queries.descending,
            },
            column_labels: self.config.queries.column_labels,
            sticky_columns,
            hidden_columns,
            column_weights,
            max_rows,
            store_path,
            history: HistorySettings {
                enabled: self.config.history.enabled,
                path: history_path,
                interval_secs: self.config.history.interval_secs,
                plan_check_secs: self.config.history.plan_check_secs,
                retention_days: self.config.history.retention_days,
            },
            startup_tab: self.config.startup.tab,
            explain_query_position: self.config.explain.query_position,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// Values written back to the TOML file by the save action.
#[derive(Debug, Clone)]
pub struct PersistedSettings {
    pub refresh_enabled: bool,
    pub refresh_secs: u64,
    pub sort: SortSpec,
    pub column_labels: ColumnLabels,
    pub sticky_columns: Vec<SortColumn>,
    pub hidden_columns: Vec<SortColumn>,
    pub column_weights: ColumnWeights,
    pub max_rows: usize,
    pub store_path: PathBuf,
    pub history: HistorySettings,
    pub startup_tab: Tab,
    pub explain_query_position: ExplainQueryPosition,
}

/// Save settings to `path`, creating parent directories if needed. The store
/// path is rewritten relative to the config directory when possible so that a
/// subsequent load resolves to the same place.
pub fn write_settings(path: impl AsRef<Path>, values: &PersistedSettings) -> Result<PathBuf> {
    let path = path.as_ref();
    if values.refresh_secs == 0 {
        bail!("refresh interval must be at least 1 second");
    }
    if values.max_rows == 0 {
        bail!("max rows must be at least 1");
    }
    if values.store_path.as_os_str().is_empty() {
        bail!("store path must not be empty");
    }
    let column_weights = sanitize_weights(&values.column_weights);
    let config = Config {
        refresh: RefreshConfig {
            enabled: values.refresh_enabled,
            seconds: values.refresh_secs,
        },
        queries: QueriesConfig {
            sort_by: values.sort.column,
            descending: values.sort.desc,
            column_labels: values.column_labels,
            sticky_columns: sanitize_sticky(&values.sticky_columns, &column_weights),
            hidden_columns: sanitize_hidden(&values.hidden_columns, &column_weights),
            column_weights,
        },
        fetch: FetchConfig {
            max_rows: values.max_rows,
        },
        store: StoreConfig {
            path: store_path_for_config(path, &values.store_path),
        },
        explain: ExplainConfig {
            query_position: values.explain_query_position,
        },
        history: HistoryConfig {
            enabled: values.history.enabled,
            path: store_path_for_config(path, &values.history.path),
            interval_secs: values.history.interval_secs.max(1),
            plan_check_secs: values.history.plan_check_secs.max(1),
            retention_days: values.history.retention_days,
        },
        startup: StartupConfig {
            tab: values.startup_tab,
        },
    };
    let text = format!(
        "# db_tools settings (written by db_tools)\n{}",
        toml::to_string_pretty(&config).context("serializing settings")?
    );
    write_text(path, &text)
}

/// Reset the settings file to the commented built-in template.
pub fn write_default_settings(path: impl AsRef<Path>) -> Result<PathBuf> {
    write_text(path.as_ref(), DEFAULT_CONFIG_TEMPLATE)
}

fn write_text(path: &Path, text: &str) -> Result<PathBuf> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, text)
        .with_context(|| format!("writing settings file {}", path.display()))?;
    Ok(path.to_path_buf())
}

fn store_path_for_config(config_path: &Path, store_path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let base = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let base_abs = if base.is_absolute() {
        base
    } else {
        cwd.join(base)
    };
    let store_abs = if store_path.is_absolute() {
        store_path.to_path_buf()
    } else {
        cwd.join(store_path)
    };
    match store_abs.strip_prefix(&base_abs) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.to_path_buf(),
        _ => store_abs,
    }
}

/// Load `--config` (required if given), else `./db_tools.toml` if present, else
/// built-in defaults. An existing but invalid config is always a fatal error.
pub fn load(explicit: Option<&Path>) -> Result<LoadedConfig> {
    load_with(explicit, Path::new(DEFAULT_CONFIG_FILE), false)
}

/// Like `load`, but an explicitly named missing file is treated as built-in
/// defaults. Needed by `settings save`, which may create a new file.
pub fn load_for_write(explicit: Option<&Path>) -> Result<LoadedConfig> {
    load_with(explicit, Path::new(DEFAULT_CONFIG_FILE), true)
}

fn load_with(
    explicit: Option<&Path>,
    default_path: &Path,
    allow_missing_explicit: bool,
) -> Result<LoadedConfig> {
    let explicit = explicit.filter(|path| !path.as_os_str().is_empty());
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None if default_path.exists() => Some(default_path.to_path_buf()),
        None => None,
    };
    let Some(path) = path else {
        return Ok(LoadedConfig {
            config: Config::default(),
            path: None,
            base_dir: PathBuf::from("."),
        });
    };
    if !path.is_file() {
        if allow_missing_explicit && explicit.is_some() && !path.exists() {
            return Ok(LoadedConfig {
                config: Config::default(),
                path: Some(path.clone()),
                base_dir: base_dir_for(&path),
            });
        }
        bail!("config file {} is not a file", path.display());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let config: Config =
        toml::from_str(&text).with_context(|| format!("parsing config file {}", path.display()))?;
    config
        .validate()
        .with_context(|| format!("invalid config file {}", path.display()))?;
    let base_dir = base_dir_for(&path);
    Ok(LoadedConfig {
        config,
        path: Some(path),
        base_dir,
    })
}

fn base_dir_for(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "{prefix}-{}-{}-{seq}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn parse(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn defaults_match_current_behavior() {
        let config = Config::default();
        config.validate().unwrap();
        let settings = LoadedConfig {
            config,
            path: None,
            base_dir: PathBuf::from("."),
        }
        .resolve(&Overrides::default())
        .unwrap();
        assert!(settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 10);
        assert_eq!(settings.sort.column, SortColumn::TotalTime);
        assert!(settings.sort.desc);
        assert_eq!(settings.column_labels, ColumnLabels::Full);
        assert_eq!(
            settings.sticky_columns,
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );
        assert!(settings.hidden_columns.is_empty());
        assert!(settings.column_weights.is_empty());
        assert_eq!(settings.max_rows, db::DEFAULT_MAX_ROWS);
        assert_eq!(
            settings.store_path,
            PathBuf::from(store::DEFAULT_STORE_FILE)
        );
        assert_eq!(settings.startup_tab, Tab::Queries);
        assert_eq!(settings.explain_query_position, ExplainQueryPosition::After);
    }

    #[test]
    fn partial_and_empty_files_use_section_defaults() {
        let config = parse("");
        config.validate().unwrap();
        assert!(config.refresh.enabled);
        assert_eq!(config.refresh.seconds, 10);

        let config = parse(
            "[queries]\nsort_by = \"calls\"\ndescending = false\n\
             [startup]\ntab = \"sessions\"\n",
        );
        assert_eq!(config.queries.sort_by, SortColumn::Calls);
        assert!(!config.queries.descending);
        // An absent key falls back to the section default.
        assert_eq!(
            config.queries.sticky_columns,
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );

        // Column labels default to full and can be switched to compact.
        assert_eq!(config.queries.column_labels, ColumnLabels::Full);
        let compact = parse("[queries]\ncolumn_labels = \"compact\"\n");
        assert_eq!(compact.queries.column_labels, ColumnLabels::Compact);
        let bad_labels = toml::from_str::<Config>("[queries]\ncolumn_labels = \"tiny\"\n");
        assert!(bad_labels.is_err());

        // An explicit empty list keeps no pins.
        let no_pins = parse("[queries]\nsticky_columns = []\n");
        assert!(no_pins.queries.sticky_columns.is_empty());

        // Hidden columns default to none and can be listed explicitly.
        assert!(config.queries.hidden_columns.is_empty());
        // Weights default to none; an explicit table can be provided.
        assert!(config.queries.column_weights.is_empty());
        let weighted = parse("[queries.column_weights]\ntotal_time = 10\ncalls = 1\n");
        assert_eq!(weighted.queries.column_weights.len(), 2);
        assert_eq!(
            weighted.queries.column_weights.get(&SortColumn::TotalTime),
            Some(&10)
        );
        let hidden = parse("[queries]\nhidden_columns = [\"last_seen\", \"calls\"]\n");
        assert_eq!(
            hidden.queries.hidden_columns,
            vec![SortColumn::LastSeen, SortColumn::Calls]
        );

        assert_eq!(config.startup.tab, Tab::Sessions);
        assert_eq!(config.fetch.max_rows, db::DEFAULT_MAX_ROWS);
    }

    #[test]
    fn pinned_columns_are_not_treated_as_hidden() {
        let config = parse(
            "[queries]\nsticky_columns = [\"calls\"]\n\
             hidden_columns = [\"calls\", \"last_seen\"]\n",
        );
        let settings = LoadedConfig {
            config,
            path: None,
            base_dir: PathBuf::from("."),
        }
        .resolve(&Overrides::default())
        .unwrap();
        assert_eq!(settings.sticky_columns, vec![SortColumn::Calls]);
        assert_eq!(settings.hidden_columns, vec![SortColumn::LastSeen]);
    }

    #[test]
    fn shipped_sample_is_valid_and_holds_the_defaults() {
        let config: Config = toml::from_str(DEFAULT_CONFIG_TEMPLATE).unwrap();
        config.validate().unwrap();
        assert!(config.refresh.enabled);
        assert_eq!(config.refresh.seconds, DEFAULT_REFRESH_SECS);
        assert_eq!(config.queries.sort_by, SortColumn::TotalTime);
        assert!(config.queries.descending);
        assert_eq!(config.queries.column_labels, ColumnLabels::default());
        assert_eq!(
            config.queries.sticky_columns,
            vec![SortColumn::Calls, SortColumn::TotalTime]
        );
        assert!(config.queries.hidden_columns.is_empty());
        assert!(config.queries.column_weights.is_empty());
        assert_eq!(config.fetch.max_rows, db::DEFAULT_MAX_ROWS);
        assert_eq!(config.store.path, PathBuf::from(store::DEFAULT_STORE_FILE));
        assert_eq!(config.startup.tab, Tab::Queries);
        assert_eq!(config.explain.query_position, ExplainQueryPosition::After);
    }

    /// Every setting the code reads must be documented in the shipped sample,
    /// either set or as a commented-out example, so a new key cannot be added
    /// without telling users about it.
    #[test]
    fn shipped_sample_documents_every_setting() {
        // Fill optional maps so every key is serialized.
        let mut config = Config::default();
        config.queries.column_weights.insert(SortColumn::Calls, 1);
        let all: toml::Table = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();

        let documented: Vec<&str> = DEFAULT_CONFIG_TEMPLATE
            .lines()
            .map(|line| line.trim_start_matches('#').trim())
            .collect();
        let mentions_key = |section: &str, key: &str| {
            documented.iter().any(|line| {
                line.starts_with(&format!("{key} =")) || *line == format!("[{section}.{key}]")
            })
        };
        let mut missing = Vec::new();
        for (section, keys) in &all {
            if !documented.contains(&format!("[{section}]").as_str()) {
                missing.push(format!("[{section}]"));
            }
            for key in keys
                .as_table()
                .expect("top-level entries are sections")
                .keys()
            {
                if !mentions_key(section, key) {
                    missing.push(format!("{section}.{key}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "missing from db_tools.toml.sample: {missing:?}"
        );
        assert_eq!(all.len(), 7, "sections checked");
    }

    #[test]
    fn rejects_invalid_values_and_unknown_keys() {
        let bad_sort = toml::from_str::<Config>("[queries]\nsort_by = \"bogus\"\n");
        assert!(bad_sort.is_err());

        let bad_sticky = toml::from_str::<Config>("[queries]\nsticky_columns = [\"bogus\"]\n");
        assert!(bad_sticky.is_err());

        let bad_weight_column = toml::from_str::<Config>("[queries.column_weights]\nbogus = 1\n");
        assert!(bad_weight_column.is_err());

        let bad_weight_value =
            toml::from_str::<Config>("[queries.column_weights]\ncalls = \"high\"\n");
        assert!(bad_weight_value.is_err());

        let bad_tab = toml::from_str::<Config>("[startup]\ntab = \"bogus\"\n");
        assert!(bad_tab.is_err());

        let credentials =
            toml::from_str::<Config>("[connection]\nurl = \"postgres://user:pass@host/db\"\n");
        assert!(credentials.is_err());

        let zero_refresh = parse("[refresh]\nseconds = 0\n");
        assert!(zero_refresh.validate().is_err());

        let zero_rows = parse("[fetch]\nmax_rows = 0\n");
        assert!(zero_rows.validate().is_err());

        let bad_position = toml::from_str::<Config>("[explain]\nquery_position = \"later\"\n");
        assert!(bad_position.is_err());

        let explained = parse("[explain]\nquery_position = \"first\"\n");
        assert_eq!(
            explained.explain.query_position,
            ExplainQueryPosition::First
        );

        let empty_store = parse("[store]\npath = \"\"\n");
        assert!(empty_store.validate().is_err());
    }

    #[test]
    fn loads_missing_and_explicit_config_files() {
        let dir = TempDir::new("db_tools_config_load");
        let missing = dir.path().join("missing.toml");

        let loaded = load_with(None, &missing, false).unwrap();
        assert!(
            loaded
                .resolve(&Overrides::default())
                .unwrap()
                .refresh_enabled
        );

        let loaded = load_with(Some(&missing), &missing, false);
        assert!(loaded.is_err(), "explicit missing config must be an error");

        let path = dir.write(
            "db_tools.toml",
            "[refresh]\nenabled = false\nseconds = 20\n",
        );
        let loaded = load_with(None, &path, false).unwrap();
        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert!(!settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 20);
    }

    #[test]
    fn relative_store_path_uses_config_directory() {
        let dir = TempDir::new("db_tools_config_store");
        let path = dir.write("db_tools.toml", "[store]\npath = \"views.sqlite3\"\n");
        let loaded = load_with(None, &path, false).unwrap();

        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert_eq!(settings.store_path, dir.path().join("views.sqlite3"));

        let absolute = dir.path().join("absolute.sqlite3");
        let config = parse(&format!("[store]\npath = {:?}\n", absolute));
        let settings = LoadedConfig {
            config,
            path: None,
            base_dir: dir.path().to_path_buf(),
        }
        .resolve(&Overrides::default())
        .unwrap();
        assert_eq!(settings.store_path, absolute);

        let settings = loaded
            .resolve(&Overrides {
                store: Some(PathBuf::from("override.sqlite3")),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(settings.store_path, PathBuf::from("override.sqlite3"));
    }

    #[test]
    fn refresh_and_max_rows_overrides_win() {
        let config = parse("[refresh]\nenabled = true\nseconds = 20\n[fetch]\nmax_rows = 100\n");
        let loaded = LoadedConfig {
            config,
            path: None,
            base_dir: PathBuf::from("."),
        };

        let settings = loaded
            .resolve(&Overrides {
                refresh_secs: Some(0),
                ..Default::default()
            })
            .unwrap();
        assert!(!settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 20);

        let settings = loaded
            .resolve(&Overrides {
                refresh_secs: Some(5),
                max_rows: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert!(settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 5);
        assert_eq!(settings.max_rows, 1);

        assert!(
            loaded
                .resolve(&Overrides {
                    max_rows: Some(0),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn sort_and_startup_tab_are_mapped() {
        let config = parse(
            "[queries]\nsort_by = \"mean_time\"\ndescending = false\n\
             [startup]\ntab = \"views\"\n",
        );
        let settings = LoadedConfig {
            config,
            path: None,
            base_dir: PathBuf::from("."),
        }
        .resolve(&Overrides::default())
        .unwrap();
        assert_eq!(settings.sort.column, SortColumn::MeanTime);
        assert!(!settings.sort.desc);
        assert_eq!(settings.startup_tab, Tab::Views);
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "{prefix}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_save_round_trip() {
        let dir = TempDir::new("db_tools_settings_write");
        let config_path = dir.path().join("db_tools.toml");
        let store_path = dir.path().join("views.sqlite3");
        let values = PersistedSettings {
            refresh_enabled: false,
            refresh_secs: 7,
            sort: SortSpec {
                column: SortColumn::MeanTime,
                desc: false,
            },
            column_labels: ColumnLabels::Compact,
            sticky_columns: vec![SortColumn::Schema, SortColumn::Tables],
            hidden_columns: vec![SortColumn::LastSeen],
            column_weights: BTreeMap::from([(SortColumn::TotalTime, 10), (SortColumn::Calls, 1)]),
            max_rows: 123,
            store_path: store_path.clone(),
            history: HistorySettings::default(),
            startup_tab: Tab::Views,
            explain_query_position: ExplainQueryPosition::First,
        };
        let saved = write_settings(&config_path, &values).unwrap();
        assert_eq!(saved, config_path);
        let text = std::fs::read_to_string(&saved).unwrap();
        assert!(text.contains("[queries.column_weights]"));
        assert!(text.contains("total_time = 10"));

        let loaded = load(Some(&saved)).unwrap();
        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert!(!settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 7);
        assert_eq!(settings.sort.column, SortColumn::MeanTime);
        assert!(!settings.sort.desc);
        assert_eq!(settings.column_labels, ColumnLabels::Compact);
        assert_eq!(
            settings.sticky_columns,
            vec![SortColumn::Schema, SortColumn::Tables]
        );
        assert_eq!(settings.hidden_columns, vec![SortColumn::LastSeen]);
        assert_eq!(
            settings.column_weights,
            BTreeMap::from([(SortColumn::TotalTime, 10), (SortColumn::Calls, 1)])
        );
        assert_eq!(settings.max_rows, 123);
        assert_eq!(settings.store_path, store_path);
        assert_eq!(settings.startup_tab, Tab::Views);
        assert_eq!(settings.explain_query_position, ExplainQueryPosition::First);
    }

    #[test]
    fn settings_flush_writes_the_default_template() {
        let dir = TempDir::new("db_tools_settings_flush");
        let config_path = dir.path().join("db_tools.toml");
        std::fs::write(
            &config_path,
            "[refresh]\nenabled = false\nseconds = 99\n[queries]\nsort_by = \"calls\"\n",
        )
        .unwrap();
        write_default_settings(&config_path).unwrap();
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert_eq!(text, DEFAULT_CONFIG_TEMPLATE);
        let loaded = load(Some(&config_path)).unwrap();
        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert!(settings.refresh_enabled);
        assert_eq!(settings.refresh_secs, 10);
        assert_eq!(settings.sort.column, SortColumn::TotalTime);
        assert!(settings.sort.desc);
        assert_eq!(
            settings.store_path,
            dir.path().join("db_tools_views.sqlite3")
        );
        assert_eq!(settings.startup_tab, Tab::Queries);
    }

    #[test]
    fn save_can_create_a_missing_explicit_file() {
        let dir = TempDir::new("db_tools_settings_new");
        let config_path = dir.path().join("nested").join("db_tools.toml");
        let loaded = load_for_write(Some(&config_path)).unwrap();
        assert_eq!(loaded.path(), Some(config_path.as_path()));
        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert_eq!(
            settings.store_path,
            dir.path().join("nested").join("db_tools_views.sqlite3")
        );

        let values = PersistedSettings {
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
        };
        write_settings(&config_path, &values).unwrap();
        assert!(config_path.is_file());
    }

    #[test]
    fn store_path_outside_config_dir_is_saved_absolute() {
        let config_dir = TempDir::new("db_tools_settings_rel");
        let other_dir = TempDir::new("db_tools_settings_abs");
        let config_path = config_dir.path().join("db_tools.toml");
        let store_path = other_dir.path().join("views.sqlite3");
        let values = PersistedSettings {
            refresh_enabled: true,
            refresh_secs: 10,
            sort: SortSpec::default(),
            column_labels: ColumnLabels::default(),
            sticky_columns: Vec::new(),
            hidden_columns: Vec::new(),
            column_weights: BTreeMap::new(),
            max_rows: 10,
            store_path: store_path.clone(),
            history: HistorySettings::default(),
            startup_tab: Tab::Queries,
            explain_query_position: ExplainQueryPosition::After,
        };
        write_settings(&config_path, &values).unwrap();
        let loaded = load(Some(&config_path)).unwrap();
        let settings = loaded.resolve(&Overrides::default()).unwrap();
        assert_eq!(settings.store_path, store_path);
    }

    #[test]
    fn weights_parse_and_are_sanitized_on_resolve() {
        let config: Config = toml::from_str(
            "[queries]\nsort_by = \"calls\"\n\
             [queries.column_weights]\n\
             total_time = 10\ncalls = 0\nquery = 5\nblocks_touched = -2\n",
        )
        .unwrap();
        let settings = LoadedConfig {
            config,
            path: None,
            base_dir: PathBuf::from("."),
        }
        .resolve(&Overrides::default())
        .unwrap();
        assert_eq!(
            settings.column_weights,
            BTreeMap::from([(SortColumn::TotalTime, 10), (SortColumn::BlocksTouched, -2),])
        );
    }

    #[test]
    fn empty_weights_are_omitted_from_saved_toml() {
        let dir = TempDir::new("db_tools_settings_weights_empty");
        let config_path = dir.path().join("db_tools.toml");
        let values = PersistedSettings {
            refresh_enabled: true,
            refresh_secs: 10,
            sort: SortSpec::default(),
            column_labels: ColumnLabels::default(),
            sticky_columns: Vec::new(),
            hidden_columns: Vec::new(),
            column_weights: BTreeMap::new(),
            max_rows: 10,
            store_path: dir.path().join("views.sqlite3"),
            history: HistorySettings::default(),
            startup_tab: Tab::Queries,
            explain_query_position: ExplainQueryPosition::After,
        };
        write_settings(&config_path, &values).unwrap();
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(!text.contains("column_weights"));
    }
}
