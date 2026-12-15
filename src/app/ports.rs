//! Dependency-inversion ports for `App`'s external I/O and ambient clocks.
//!
//! Production code uses the default implementations (`DbHandle`, `Store`,
//! `SystemClipboard`, `FsConfigWriter`, `SystemClock`). Tests can inject
//! deterministic fakes without touching the OS clipboard, filesystem, or
//! wall-clock sleep timers.

use crate::clipboard::{self, CopyOutcome};
use crate::config;
use crate::history_store::{
    PlanRecordOutcome, QueryHistory, RefreshRecordResult, TrackedQuerySummary,
};
use crate::store::{self, Store};
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use qprof_core::history::{DigestIdentity, PlanSignature, PlanSource};
use qprof_core::model::{Engine, QueryRow, SavedView};
use qprof_db::worker::{DbHandle, DbRequest, DbResponse, RequestId};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Asynchronous database worker port used by `App`.
pub trait DbClient {
    fn send(&mut self, request: DbRequest) -> RequestId;
    fn try_recv(&mut self) -> Option<DbResponse>;
}

impl DbClient for DbHandle {
    fn send(&mut self, request: DbRequest) -> RequestId {
        DbHandle::send(self, request)
    }

    fn try_recv(&mut self) -> Option<DbResponse> {
        DbHandle::try_recv(self)
    }
}

/// Persistence port for saved views.
pub trait ViewStore {
    fn path(&self) -> &Path;
    fn list_views(&self) -> Result<Vec<SavedView>>;
    fn find_by_name(&self, name: &str) -> Result<Option<SavedView>>;
    fn save_view(&self, view: &SavedView) -> Result<SavedView>;
    fn delete_view(&self, id: i64) -> Result<bool>;
    fn import_views(&mut self, views: Vec<SavedView>, overwrite: bool) -> Result<Vec<SavedView>>;
}

/// Persistence port for query performance history and structural plan versions.
pub trait HistoryStore {
    fn history_path(&self) -> Option<&Path>;
    fn ensure_target(
        &self,
        target_key: &str,
        engine: Option<Engine>,
        label: &str,
        now_ts: i64,
    ) -> Result<i64>;
    fn prune_older_than(&mut self, retention_days: u32, now_ts: i64) -> Result<usize>;
    fn list_summaries(&self, target_id: i64) -> Result<Vec<TrackedQuerySummary>>;
    fn record_refresh(
        &mut self,
        target_id: i64,
        rows: &[QueryRow],
        now_ts: i64,
        plan_check_secs: i64,
    ) -> Result<RefreshRecordResult>;
    fn record_plan(
        &mut self,
        query_id: i64,
        signature: &PlanSignature,
        plan_source: PlanSource,
        rendered_plan: &str,
        now_ts: i64,
    ) -> Result<PlanRecordOutcome>;
    fn set_watched(
        &self,
        target_id: i64,
        row: &QueryRow,
        watched: bool,
        now_ts: i64,
    ) -> Result<i64>;
    fn set_watched_by_id(&self, query_id: i64, watched: bool, now_ts: i64) -> Result<()>;
    fn find_query_id(&self, target_id: i64, identity: &DigestIdentity) -> Result<Option<i64>>;
    fn ensure_query(&self, target_id: i64, row: &QueryRow, now_ts: i64) -> Result<i64>;
    fn load_history(&self, query_id: i64, since_ts: Option<i64>) -> Result<Option<QueryHistory>>;
    fn delete_query_history(&self, query_id: i64) -> Result<()>;
}

/// Unified persistence port owned by `App`.
pub trait AppStore: ViewStore + HistoryStore {}

impl<T: ViewStore + HistoryStore> AppStore for T {}

impl ViewStore for Store {
    fn path(&self) -> &Path {
        Store::path(self)
    }

    fn list_views(&self) -> Result<Vec<SavedView>> {
        Store::list_views(self)
    }

    fn find_by_name(&self, name: &str) -> Result<Option<SavedView>> {
        Store::find_by_name(self, name)
    }

    fn save_view(&self, view: &SavedView) -> Result<SavedView> {
        Store::save_view(self, view)
    }

    fn delete_view(&self, id: i64) -> Result<bool> {
        Store::delete_view(self, id)
    }

    fn import_views(&mut self, views: Vec<SavedView>, overwrite: bool) -> Result<Vec<SavedView>> {
        store::import_views(self, views, overwrite)
    }
}

impl HistoryStore for Store {
    fn history_path(&self) -> Option<&Path> {
        Store::history_path(self)
    }

    fn ensure_target(
        &self,
        target_key: &str,
        engine: Option<Engine>,
        label: &str,
        now_ts: i64,
    ) -> Result<i64> {
        Store::ensure_target(self, target_key, engine, label, now_ts)
    }

    fn prune_older_than(&mut self, retention_days: u32, now_ts: i64) -> Result<usize> {
        Store::prune_older_than(self, retention_days, now_ts)
    }

    fn list_summaries(&self, target_id: i64) -> Result<Vec<TrackedQuerySummary>> {
        Store::list_summaries(self, target_id)
    }

    fn record_refresh(
        &mut self,
        target_id: i64,
        rows: &[QueryRow],
        now_ts: i64,
        plan_check_secs: i64,
    ) -> Result<RefreshRecordResult> {
        Store::record_refresh(self, target_id, rows, now_ts, plan_check_secs)
    }

    fn record_plan(
        &mut self,
        query_id: i64,
        signature: &PlanSignature,
        plan_source: PlanSource,
        rendered_plan: &str,
        now_ts: i64,
    ) -> Result<PlanRecordOutcome> {
        Store::record_plan(self, query_id, signature, plan_source, rendered_plan, now_ts)
    }

    fn set_watched(
        &self,
        target_id: i64,
        row: &QueryRow,
        watched: bool,
        now_ts: i64,
    ) -> Result<i64> {
        Store::set_watched(self, target_id, row, watched, now_ts)
    }

    fn set_watched_by_id(&self, query_id: i64, watched: bool, now_ts: i64) -> Result<()> {
        Store::set_watched_by_id(self, query_id, watched, now_ts)
    }

    fn find_query_id(&self, target_id: i64, identity: &DigestIdentity) -> Result<Option<i64>> {
        Store::find_query_id(self, target_id, identity)
    }

    fn ensure_query(&self, target_id: i64, row: &QueryRow, now_ts: i64) -> Result<i64> {
        Store::ensure_query(self, target_id, row, now_ts)
    }

    fn load_history(&self, query_id: i64, since_ts: Option<i64>) -> Result<Option<QueryHistory>> {
        Store::load_history(self, query_id, since_ts)
    }

    fn delete_query_history(&self, query_id: i64) -> Result<()> {
        Store::delete_query_history(self, query_id)
    }
}

/// Clipboard write port.
pub trait Clipboard {
    fn copy(&mut self, text: &str) -> Result<CopyOutcome>;
}

/// Production clipboard backed by OS native tools / OSC 52.
#[derive(Debug, Default)]
pub struct SystemClipboard;

impl Clipboard for SystemClipboard {
    fn copy(&mut self, text: &str) -> Result<CopyOutcome> {
        clipboard::copy(text)
    }
}

/// Settings file persistence port.
pub trait ConfigWriter {
    fn write_settings(&mut self, path: &Path, settings: &config::Settings) -> Result<PathBuf>;
    fn write_default_settings(&mut self, path: &Path) -> Result<PathBuf>;
}

/// Production settings writer backed by the local filesystem.
#[derive(Debug, Default)]
pub struct FsConfigWriter;

impl ConfigWriter for FsConfigWriter {
    fn write_settings(&mut self, path: &Path, settings: &config::Settings) -> Result<PathBuf> {
        config::write_settings(path, settings)
    }

    fn write_default_settings(&mut self, path: &Path) -> Result<PathBuf> {
        config::write_default_settings(path)
    }
}

/// Monotonic and wall-clock time source.
pub trait Clock {
    fn monotonic(&self) -> Instant;
    fn utc(&self) -> DateTime<Utc>;
    fn local(&self) -> DateTime<Local>;
}

/// Production system clock.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn monotonic(&self) -> Instant {
        Instant::now()
    }

    fn utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn local(&self) -> DateTime<Local> {
        Local::now()
    }
}

/// Side-effect ports injected into [`super::App`].
pub struct AppPorts {
    pub clipboard: Box<dyn Clipboard>,
    pub config: Box<dyn ConfigWriter>,
    pub clock: Box<dyn Clock>,
}

impl Default for AppPorts {
    fn default() -> Self {
        Self {
            clipboard: Box::new(SystemClipboard),
            config: Box::new(FsConfigWriter),
            clock: Box::new(SystemClock),
        }
    }
}
