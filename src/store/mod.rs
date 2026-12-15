mod history;

pub use history::{
    PlanRecordOutcome, QueryHistory, RefreshRecordResult, TrackedQuerySummary,
};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use qprof_core::model::{Engine, FilterSet, SavedView, SortSpec};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_STORE_FILE: &str = "qprof.sqlite3";
pub const EXPORT_FORMAT: &str = "qprof-views";
const LEGACY_EXPORT_FORMAT: &str = "db-tools-views";
pub const EXPORT_VERSION: u32 = 1;
const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Unified local SQLite persistence for saved filter views, coalesced query
/// performance history, and structural EXPLAIN plan versions.
pub struct Store {
    conn: Connection,
    /// In `--demo` mode, synthetic history lives in an ephemeral in-memory
    /// database so demo runs never pollute the real SQLite file on disk.
    demo_history: Option<Connection>,
    path: PathBuf,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut conn = Connection::open(&path)
            .with_context(|| format!("opening database {}", path.display()))?;
        init_unified_schema(&mut conn)?;
        Ok(Self {
            conn,
            demo_history: None,
            path,
        })
    }

    /// Ephemeral in-memory unified database (used in `--demo` mode and tests).
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory().context("opening in-memory database")?;
        init_unified_schema(&mut conn)?;
        Ok(Self {
            conn,
            demo_history: None,
            path: PathBuf::from(":memory:"),
        })
    }

    /// Route history reads/writes to a fresh in-memory database while keeping
    /// saved views backed by the real store (used by `--demo`).
    pub fn enable_demo_history(&mut self) -> Result<()> {
        let conn = Connection::open_in_memory().context("opening in-memory demo history")?;
        configure_pragmas(&conn)?;
        history::init_history_tables(&conn)?;
        self.demo_history = Some(conn);
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path shown in the History tab header (`None` when using in-memory demo history).
    pub fn history_path(&self) -> Option<&Path> {
        if self.demo_history.is_some() || self.path == Path::new(":memory:") {
            None
        } else {
            Some(&self.path)
        }
    }

    fn history_conn(&self) -> &Connection {
        self.demo_history.as_ref().unwrap_or(&self.conn)
    }

    fn history_conn_mut(&mut self) -> &mut Connection {
        self.demo_history.as_mut().unwrap_or(&mut self.conn)
    }

    pub fn list_views(&self) -> Result<Vec<SavedView>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, description, engine, filters_json, sort_json,
                    created_at, updated_at
             FROM saved_views ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: Option<i64> = row.get(0)?;
            let name: String = row.get(1)?;
            let description: String = row.get(2)?;
            let engine: Option<String> = row.get(3)?;
            let filters_json: String = row.get(4)?;
            let sort_json: String = row.get(5)?;
            let created_at: String = row.get(6)?;
            let updated_at: String = row.get(7)?;
            Ok((
                id,
                name,
                description,
                engine,
                filters_json,
                sort_json,
                created_at,
                updated_at,
            ))
        })?;
        let mut views = Vec::new();
        for row in rows {
            let (id, name, description, engine, filters_json, sort_json, created_at, updated_at) =
                row?;
            let filters: FilterSet = serde_json::from_str(&filters_json)
                .with_context(|| format!("corrupted filters_json for saved view {name:?}"))?;
            let sort: SortSpec = serde_json::from_str(&sort_json)
                .with_context(|| format!("corrupted sort_json for saved view {name:?}"))?;
            views.push(SavedView {
                id,
                name,
                description,
                engine: engine.as_deref().and_then(Engine::from_id),
                filters,
                sort,
                created_at,
                updated_at,
            });
        }
        Ok(views)
    }

    pub fn find_by_name(&self, name: &str) -> Result<Option<SavedView>> {
        Ok(self
            .list_views()?
            .into_iter()
            .find(|v| v.name.eq_ignore_ascii_case(name.trim())))
    }

    /// Insert or update (matched by name, case-insensitively).
    pub fn save_view(&self, view: &SavedView) -> Result<SavedView> {
        save_view_on(&self.conn, view)
    }

    pub fn delete_view(&self, id: i64) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM saved_views WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }
}

fn save_view_on(conn: &Connection, view: &SavedView) -> Result<SavedView> {
    let name = view.name.trim();
    if name.is_empty() {
        bail!("a view needs a name");
    }
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let created = if view.created_at.trim().is_empty() {
        now.clone()
    } else {
        view.created_at.clone()
    };
    let filters = serde_json::to_string(&view.filters)?;
    let sort = serde_json::to_string(&view.sort)?;
    let engine = view.engine.map(|e| e.id());
    let (id, stored_created): (i64, String) = conn.query_row(
        "INSERT INTO saved_views
            (name, description, engine, filters_json, sort_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            description  = excluded.description,
            engine       = excluded.engine,
            filters_json = excluded.filters_json,
            sort_json    = excluded.sort_json,
            updated_at   = excluded.updated_at
         RETURNING id, created_at",
        params![name, view.description, engine, filters, sort, created, now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut saved = view.clone();
    saved.id = Some(id);
    saved.name = name.to_string();
    saved.created_at = stored_created;
    saved.updated_at = now;
    Ok(saved)
}

/// Configure SQLite connection PRAGMAs in the required order: set `busy_timeout`
/// BEFORE switching `journal_mode = WAL` (which requires a write lock).
fn configure_pragmas(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;",
    )
    .context("configuring SQLite PRAGMAs")?;
    Ok(())
}

fn init_unified_schema(conn: &mut Connection) -> Result<()> {
    configure_pragmas(conn)?;
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .context("reading SQLite schema version")?;
    if version > CURRENT_SCHEMA_VERSION {
        bail!(
            "database schema version {version} is newer than supported version \
             {CURRENT_SCHEMA_VERSION}; upgrade qprof"
        );
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS saved_views (
             id           INTEGER PRIMARY KEY AUTOINCREMENT,
             name         TEXT NOT NULL COLLATE NOCASE UNIQUE,
             description  TEXT NOT NULL DEFAULT '',
             engine       TEXT,
             filters_json TEXT NOT NULL,
             sort_json    TEXT NOT NULL,
             created_at   TEXT NOT NULL,
             updated_at   TEXT NOT NULL
         );",
    )
    .context("initializing saved-views schema")?;
    history::init_history_tables(&tx)?;
    if version < CURRENT_SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
            .context("updating SQLite schema version")?;
    }
    tx.commit()?;
    Ok(())
}

/// Atomically write `bytes` to `path` via a unique sibling temp file,
/// `sync_all()`, and `rename()`. On error, removes the temp file so `path` is
/// never left half-written.
pub(crate) fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("qprof");
    let pid = std::process::id();

    let (tmp_path, mut file) = loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("creating temp file for {}", path.display()));
            }
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

/// On-disk JSON envelope. Accepts a bare array of views as well, for
/// hand-written files.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExportDoc {
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub exported_at: String,
    pub views: Vec<SavedView>,
}

fn default_format() -> String {
    EXPORT_FORMAT.to_string()
}

fn default_version() -> u32 {
    EXPORT_VERSION
}

pub fn export_doc(views: &[SavedView]) -> ExportDoc {
    let mut views = views.to_vec();
    for v in &mut views {
        v.id = None;
    }
    ExportDoc {
        format: EXPORT_FORMAT.to_string(),
        version: EXPORT_VERSION,
        exported_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        views,
    }
}

pub fn export_to_string(views: &[SavedView]) -> Result<String> {
    Ok(serde_json::to_string_pretty(&export_doc(views))?)
}

pub fn export_to_file(path: impl AsRef<Path>, views: &[SavedView]) -> Result<PathBuf> {
    let path = path.as_ref().to_path_buf();
    let text = export_to_string(views)?;
    atomic_write_file(&path, text.as_bytes())?;
    Ok(path)
}

pub fn parse_export(text: &str) -> Result<Vec<SavedView>> {
    let value: serde_json::Value = serde_json::from_str(text).context("input is not valid JSON")?;
    let views: Vec<SavedView> = match value {
        serde_json::Value::Array(_) => {
            serde_json::from_value(value).context("expected an array of saved views")?
        }
        serde_json::Value::Object(ref map) if map.contains_key("views") => {
            let doc: ExportDoc =
                serde_json::from_value(value).context("invalid qprof views document")?;
            if doc.format != EXPORT_FORMAT && doc.format != LEGACY_EXPORT_FORMAT {
                bail!(
                    "unexpected format {:?} (expected {:?})",
                    doc.format,
                    EXPORT_FORMAT
                );
            }
            if doc.version > EXPORT_VERSION {
                bail!(
                    "document version {} is newer than supported version {}",
                    doc.version,
                    EXPORT_VERSION
                );
            }
            doc.views
        }
        serde_json::Value::Object(_) => {
            vec![serde_json::from_value(value).context("expected a single saved view")?]
        }
        _ => bail!("expected a saved-view object or array"),
    };
    for v in &views {
        if v.name.trim().is_empty() {
            bail!("every saved view needs a non-empty name");
        }
    }
    Ok(views)
}

pub fn import_from_file(path: impl AsRef<Path>) -> Result<Vec<SavedView>> {
    let path = path.as_ref();
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_export(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Import views atomically in a single `BEGIN IMMEDIATE` transaction, renaming
/// on conflict unless `overwrite` is set.
pub fn import_views(
    store: &mut Store,
    mut views: Vec<SavedView>,
    overwrite: bool,
) -> Result<Vec<SavedView>> {
    let tx = store
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut taken: Vec<String> = {
        let mut stmt = tx.prepare("SELECT name FROM saved_views")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut imported = Vec::with_capacity(views.len());
    for view in views.iter_mut() {
        view.id = None;
        view.name = view.name.trim().to_string();
        if !overwrite && taken.iter().any(|n| n.eq_ignore_ascii_case(&view.name)) {
            view.name = unique_name(&view.name, &taken);
        }
        let saved = save_view_on(&tx, view)?;
        taken.push(saved.name.clone());
        imported.push(saved);
    }
    tx.commit()?;
    Ok(imported)
}

fn unique_name(base: &str, taken: &[String]) -> String {
    let mut n = 1u32;
    loop {
        let candidate = if n == 1 {
            format!("{base} (imported)")
        } else {
            format!("{base} (imported {n})")
        };
        if !taken
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        n += 1;
    }
}

/// Build a view from the current UI state (helper used by CLI and TUI).
pub fn make_view(
    name: &str,
    description: &str,
    engine: Option<Engine>,
    filters: FilterSet,
    sort: SortSpec,
) -> SavedView {
    SavedView {
        id: None,
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        engine,
        filters,
        sort,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qprof_core::model::{SortColumn, SortSpec};

    fn tmp_store() -> (Store, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("qprof_store");
        let store = Store::open(dir.path().join("qprof.sqlite3")).unwrap();
        (store, dir)
    }

    mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);

        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn new(prefix: &str) -> Self {
                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                let p = std::env::temp_dir().join(format!(
                    "{prefix}-{}-{}-{seq}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
                std::fs::create_dir_all(&p).unwrap();
                Self(p)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn saves_lists_updates_and_deletes() {
        let (store, _d) = tmp_store();
        let mut v = make_view(
            "slow reads",
            "heavy selects",
            Some(Engine::MySql),
            FilterSet {
                min_mean_ms: Some(100.0),
                ..Default::default()
            },
            SortSpec {
                column: SortColumn::MeanTime,
                desc: true,
            },
        );
        let saved = store.save_view(&v).unwrap();
        assert!(saved.id.is_some());
        assert_eq!(store.list_views().unwrap().len(), 1);

        v.description = "updated".into();
        store.save_view(&v).unwrap();
        let all = store.list_views().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].description, "updated");

        store.delete_view(saved.id.unwrap()).unwrap();
        assert!(store.list_views().unwrap().is_empty());
    }

    #[test]
    fn json_round_trip_and_import_renames_conflicts() {
        let (mut store, _d) = tmp_store();
        let v1 = make_view(
            "v",
            "",
            None,
            FilterSet {
                user: "alice".into(),
                ..Default::default()
            },
            SortSpec::default(),
        );
        store.save_view(&v1).unwrap();
        let text = export_to_string(&store.list_views().unwrap()).unwrap();
        assert!(text.contains("qprof-views"));

        // Legacy db-tools-views exports remain importable.
        let legacy = text.replace("qprof-views", "db-tools-views");
        assert_eq!(parse_export(&legacy).unwrap().len(), 1);

        let parsed = parse_export(&text).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].filters.user, "alice");
        assert!(parsed[0].id.is_none());

        let imported = import_views(&mut store, parsed, false).unwrap();
        assert_eq!(imported[0].name, "v (imported)");
        assert_eq!(store.list_views().unwrap().len(), 2);

        let parsed_again = parse_export(&text).unwrap();
        let imported = import_views(&mut store, parsed_again, true).unwrap();
        assert_eq!(imported[0].name, "v");
        assert_eq!(store.list_views().unwrap().len(), 2);
    }

    #[test]
    fn view_names_are_unique_case_insensitively() {
        let (store, _d) = tmp_store();
        let mut v = make_view(
            "Daily slow",
            "first",
            None,
            FilterSet::default(),
            SortSpec::default(),
        );
        let first = store.save_view(&v).unwrap();
        v.name = "daily slow".into();
        v.description = "second".into();
        v.created_at = "2099-01-01T00:00:00Z".into();
        let second = store.save_view(&v).unwrap();
        // ON CONFLICT preserves the original created_at and RETURNING reports it accurately.
        assert_eq!(second.id, first.id);
        assert_eq!(second.created_at, first.created_at);
        let views = store.list_views().unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].description, "second");
    }

    #[test]
    fn duplicate_names_within_one_import_are_both_kept() {
        let (mut store, _d) = tmp_store();
        let json = r#"[
          {"name":"dup"},
          {"name":"dup"}
        ]"#;
        let views = parse_export(json).unwrap();
        let imported = import_views(&mut store, views, false).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0].name, "dup");
        assert_eq!(imported[1].name, "dup (imported)");
        assert_eq!(store.list_views().unwrap().len(), 2);
    }

    #[test]
    fn schema_version_is_recorded_and_future_versions_are_rejected() {
        let dir = tempdir::TempDir::new("schema_ver");
        let path = dir.path().join("qprof.sqlite3");
        {
            let store = Store::open(&path).unwrap();
            let ver: u32 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
            store
                .conn
                .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 10)
                .unwrap();
        }
        let err = Store::open(&path).err().expect("should reject newer schema");
        assert!(err.to_string().contains("newer than supported"));
    }

    #[test]
    fn import_views_rolls_back_atomically_on_invalid_entry() {
        let (mut store, _d) = tmp_store();
        let valid = make_view("good", "", None, FilterSet::default(), SortSpec::default());
        let invalid = make_view("", "", None, FilterSet::default(), SortSpec::default());
        assert!(import_views(&mut store, vec![valid, invalid], false).is_err());
        assert!(store.list_views().unwrap().is_empty());
    }

    #[test]
    fn accepts_bare_array_json() {
        let json = r#"[
          {"name":"a","filters":{"min_calls":3},"sort":{"column":"calls","desc":false}}
        ]"#;
        let views = parse_export(json).unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].filters.min_calls, Some(3));
        assert_eq!(views[0].sort.column, SortColumn::Calls);
        assert!(!views[0].sort.desc);
    }

    #[test]
    fn list_views_surfaces_corrupted_json_instead_of_silently_defaulting() {
        let (store, _d) = tmp_store();
        store
            .conn
            .execute(
                "INSERT INTO saved_views
                    (name, description, engine, filters_json, sort_json, created_at, updated_at)
                 VALUES ('broken', '', NULL, '{not json', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let err = store.list_views().unwrap_err();
        assert!(err.to_string().contains("corrupted filters_json"), "{err:#}");
    }
}
