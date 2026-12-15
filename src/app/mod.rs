use crate::config::{ExplainQueryPosition, HistorySettings};
use crate::detail::Doc;
use crate::store::{Store, TrackedQuerySummary};
use crate::tab::Tab;
use crate::ui::Clamped;
use chrono::{DateTime, Local};
use qprof_core::history::DigestIdentity;
use qprof_core::model::{
    ColumnLabels, ColumnWeights, FilterSet, QueryRow, SavedView, SessionRow, SortColumn, SortSpec,
    SourceProfile, TableSchema, sort_rows,
};
use qprof_core::rates;
use qprof_db::worker::{DbHandle, DbPayload, DbRequest, DbResponse, RequestId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod columns;
mod details;
mod history;
mod input;
pub mod ports;
mod settings;
mod views;

pub use columns::ColumnLayout;
pub use history::{HistoryPanel, HistoryViewState};
pub use ports::{AppPorts, AppStore, Clipboard, Clock, ConfigWriter, DbClient, HistoryStore, ViewStore};
pub use views::{FILTER_FIELDS, FilterForm};

/// Startup values resolved from the settings file and CLI overrides.
#[derive(Debug, Clone)]
pub struct StartupSettings {
    pub tab: Tab,
    pub sort: SortSpec,
    /// Compact or full column names in the table header and sort popup.
    pub column_labels: ColumnLabels,
    /// Columns pinned left of the sliding column window.
    pub sticky_columns: Vec<SortColumn>,
    /// Columns omitted from the table; hidden wins over pinned.
    pub hidden_columns: Vec<SortColumn>,
    /// Display-order weights; higher moves a column further left.
    pub column_weights: ColumnWeights,
    pub auto_refresh: bool,
    pub refresh_secs: u64,
    pub max_rows: usize,
    /// Where the colored query appears in the EXPLAIN popup.
    pub explain_query_position: ExplainQueryPosition,
    /// History recording & retention configuration.
    pub history: HistorySettings,
    /// Target key scoping local history rows to this database server.
    pub target_key: String,
    /// Target of the TUI "save settings" action.
    pub config_path: PathBuf,
}

impl Default for StartupSettings {
    fn default() -> Self {
        Self {
            tab: Tab::Queries,
            sort: SortSpec::default(),
            column_labels: ColumnLabels::default(),
            sticky_columns: vec![SortColumn::Calls, SortColumn::TotalTime],
            hidden_columns: Vec::new(),
            column_weights: ColumnWeights::new(),
            auto_refresh: true,
            refresh_secs: crate::config::DEFAULT_REFRESH_SECS,
            max_rows: qprof_db::DEFAULT_MAX_ROWS,
            explain_query_position: ExplainQueryPosition::After,
            history: HistorySettings::default(),
            target_key: "demo".to_string(),
            config_path: PathBuf::from(crate::config::LOCAL_CONFIG_FILE),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAction {
    ExportSelected,
    ExportAll,
    Import,
}

/// Rendered EXPLAIN kept for the lifetime of one query detail, so switching
/// detail ↔ plan does not hit the database again.
#[derive(Debug, Clone, Default)]
struct ExplainCache {
    plan: Doc,
    plan_scroll: u16,
}

#[derive(Debug, Clone)]
pub enum DetailKind {
    /// Query detail; `x` runs live EXPLAIN, `t` opens timeline, `w` toggles watch.
    Query(Box<QueryRow>),
    /// Live cached EXPLAIN plan opened from a Query detail.
    LivePlan,
    /// Stored historical plan version opened from `Popup::History`.
    HistoryPlan,
    /// Session or saved-view detail.
    Info,
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    OverwriteView { name: String },
    DeleteView { id: i64, name: String },
    DeleteHistory { query_id: i64, preview: String },
    ResetSettings { path: PathBuf },
}

impl ConfirmAction {
    pub fn title(&self) -> &'static str {
        match self {
            ConfirmAction::OverwriteView { .. } => " Overwrite view? ",
            ConfirmAction::DeleteView { .. } => " Delete view? ",
            ConfirmAction::DeleteHistory { .. } => " Delete query history? ",
            ConfirmAction::ResetSettings { .. } => " Reset settings? ",
        }
    }

    pub fn footer_hint(&self) -> &'static str {
        match self {
            ConfirmAction::OverwriteView { .. } => "y/Enter overwrite · n/Esc cancel",
            ConfirmAction::DeleteView { .. } => "y/Enter delete · n/Esc cancel",
            ConfirmAction::DeleteHistory { .. } => "y/Enter delete history · n/Esc cancel",
            ConfirmAction::ResetSettings { .. } => "y/Enter reset settings · n/Esc cancel",
        }
    }

    pub fn prompt_hint(&self) -> &'static str {
        match self {
            ConfirmAction::OverwriteView { .. } => "y/Enter overwrite · n/Esc cancel",
            ConfirmAction::DeleteView { .. } | ConfirmAction::DeleteHistory { .. } => {
                "y/Enter delete · n/Esc cancel"
            }
            ConfirmAction::ResetSettings { .. } => "y/Enter reset · n/Esc cancel",
        }
    }

    pub fn cancel_status(&self) -> &'static str {
        match self {
            ConfirmAction::OverwriteView { .. } => "Save cancelled",
            ConfirmAction::DeleteView { .. } | ConfirmAction::DeleteHistory { .. } => {
                "Delete cancelled"
            }
            ConfirmAction::ResetSettings { .. } => "Settings reset cancelled",
        }
    }
}

/// Shared single-line text editing for modal prompts: Backspace, Ctrl+U clear,
/// and character insertion (optionally restricted to ASCII digits).
pub(super) fn apply_text_edit(
    buf: &mut String,
    key: crossterm::event::KeyEvent,
    digits_only: bool,
) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    match key.code {
        KeyCode::Backspace => {
            buf.pop();
            true
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            buf.clear();
            true
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && (!digits_only || c.is_ascii_digit()) =>
        {
            buf.push(c);
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub enum Popup {
    Help {
        scroll: u16,
    },
    Sort {
        selected: usize,
        /// Direction chosen with `d` for the highlighted column. `None` keeps
        /// the existing Enter behavior (toggle the active column, otherwise use
        /// that column's default direction).
        direction: Option<bool>,
        /// Ordering to restore if the popup is cancelled after a live preview.
        original: SortSpec,
        /// Engine-filtered columns in popup order; `selected` indexes this list.
        columns: Vec<SortColumn>,
    },
    Filter(Box<FilterForm>),
    SaveView {
        name: String,
    },
    Confirm(ConfirmAction),
    /// Number of seconds between automatic refreshes. `error` is shown in the
    /// popup and keeps it open when the input cannot be applied.
    RefreshInterval {
        value: String,
        error: Option<String>,
    },
    Path {
        action: PathAction,
        value: String,
    },
    Detail {
        doc: Doc,
        scroll: u16,
        kind: DetailKind,
    },
    History(Box<HistoryViewState>),
    Error {
        title: String,
        body: String,
    },
}

/// Explicit outcome of handling a key event inside an open modal popup.
pub(super) enum PopupAction {
    /// Keep the popup open (or transition directly to the returned popup).
    Keep(Popup),
    /// Dismiss the popup and return to the main screen.
    Close,
    /// The handler already updated `self.modal.active` (e.g. opened an error,
    /// EXPLAIN, confirmation, or history modal); leave `self.modal.active` as-is.
    Replaced,
}

/// Tables whose catalog metadata is shown in a query detail.
const MAX_DETAIL_TABLES: usize = 8;
/// How long cached table metadata stays fresh before re-fetching from the catalog.
pub(super) const SCHEMA_CACHE_TTL: Duration = Duration::from_secs(300);
/// Upper bound on cached table metadata entries.
pub(super) const SCHEMA_CACHE_MAX: usize = 256;

/// Requests in flight on the database worker. A response is applied only if
/// its id still occupies the matching slot; anything else is stale.
#[derive(Default)]
struct Pending {
    queries: Option<RequestId>,
    sessions: Option<RequestId>,
    /// EXPLAIN for the query detail opened as `detail_seq`.
    explain: Option<(RequestId, u64)>,
    /// Background EXPLAIN FORMAT=JSON for history plan-change detection.
    history_plan: Option<(RequestId, i64)>,
    schemas: Option<SchemaRequest>,
}

/// Catalog lookup for the tables of the query detail opened as `seq`.
struct SchemaRequest {
    id: RequestId,
    seq: u64,
    row: QueryRow,
    default_schema: Option<String>,
    tables: Vec<String>,
    /// Shown in the detail once loading finishes (e.g. the table limit).
    note: Option<String>,
}

/// State for the Queries tab: snapshots, client-side filtering/sorting,
/// column layout, selection, and rate-window tracking.
pub struct QueriesState {
    pub all: Vec<QueryRow>,
    pub visible: Vec<QueryRow>,
    /// True when the latest snapshot hit `max_rows` and additional digests exist
    /// on the server beyond the fetched cap.
    pub truncated: bool,
    pub filter: FilterSet,
    pub sort: SortSpec,
    /// Label style, pinned/hidden columns, weights and window offset.
    pub columns: ColumnLayout,
    pub selected: usize,
    /// When the current query snapshot arrived.
    snapshot_at: Option<Instant>,
    /// Time covered by the rates in the current snapshot (`None` until the
    /// second snapshot).
    pub rate_window: Option<Duration>,
}

impl QueriesState {
    fn new(sort: SortSpec, columns: ColumnLayout) -> Self {
        Self {
            all: Vec::new(),
            visible: Vec::new(),
            truncated: false,
            filter: FilterSet::default(),
            sort,
            columns,
            selected: 0,
            snapshot_at: None,
            rate_window: None,
        }
    }

    pub fn selected_row(&self) -> Option<&QueryRow> {
        self.visible.get(self.selected)
    }

    pub fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
    }

    pub fn recompute(&mut self) {
        let mut rows: Vec<QueryRow> = self
            .all
            .iter()
            .filter(|r| self.filter.matches(r))
            .cloned()
            .collect();
        sort_rows(&mut rows, self.sort);
        self.visible = rows;
        self.clamp_selection();
    }

    fn apply_batch(&mut self, batch: qprof_db::QueryBatch, now: Instant) -> usize {
        let mut rows = batch.rows;
        self.truncated = batch.truncated;
        let n = rows.len();
        // Rates use the real time between snapshots, which differs from the
        // configured interval after `r` or a pause.
        if let Some(previous_at) = self.snapshot_at {
            let window = now - previous_at;
            rates::attach_intervals(&self.all, &mut rows, window);
            self.rate_window = Some(window);
        }
        self.snapshot_at = Some(now);
        self.all = rows;
        self.recompute();
        n
    }
}

/// State for the Sessions tab.
#[derive(Default)]
pub struct SessionsState {
    pub items: Vec<SessionRow>,
    pub selected: usize,
    pub loaded: bool,
}

impl SessionsState {
    pub fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }
}

/// State for the Saved Views tab.
#[derive(Default)]
pub struct ViewsState {
    pub items: Vec<SavedView>,
    pub selected: usize,
}

impl ViewsState {
    pub fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }
}

/// State for query history tracking, watch set, and background plan queue.
pub struct HistoryState {
    pub target_id: Option<i64>,
    pub settings: HistorySettings,
    pub items: Vec<TrackedQuerySummary>,
    pub watched_digests: HashSet<DigestIdentity>,
    pub selected: usize,
    /// Queue of watched queries awaiting a background EXPLAIN check.
    pub(super) pending_plan_queue: VecDeque<(i64, QueryRow)>,
    /// When we last wrote a history snapshot from the TUI.
    pub(super) last_record: Option<Instant>,
}

impl HistoryState {
    fn new(target_id: Option<i64>, settings: HistorySettings) -> Self {
        Self {
            target_id,
            settings,
            items: Vec::new(),
            watched_digests: HashSet::new(),
            selected: 0,
            pending_plan_queue: VecDeque::new(),
            last_record: None,
        }
    }

    pub fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }

    pub fn is_row_watched(&self, row: &QueryRow) -> bool {
        !self.watched_digests.is_empty()
            && self.watched_digests.iter().any(|id| id.matches_row(row))
    }
}

/// Active modal popup, back-navigation stack, and per-detail EXPLAIN cache.
#[derive(Default)]
pub struct ModalState {
    pub active: Option<Popup>,
    /// Incremented whenever a detail popup opens, so late responses can tell
    /// whether the detail that asked for them is still the one on screen.
    pub(super) detail_seq: u64,
    /// Plan and scroll position cached while the current query detail is open.
    explain_cache: Option<ExplainCache>,
    /// The query detail (or history view) to return to when a nested detail popup closes.
    pub(super) detail_back: Option<Box<Popup>>,
    /// The query detail to return to when the History popup closes.
    pub(super) history_back: Option<Box<Popup>>,
}

impl ModalState {
    pub(super) fn begin_detail(&mut self) -> u64 {
        self.explain_cache = None;
        self.detail_back = None;
        self.detail_seq += 1;
        self.detail_seq
    }

    pub(super) fn open_error(&mut self, title: impl Into<String>, body: String) {
        self.detail_back = None;
        self.history_back = None;
        self.active = Some(Popup::Error {
            title: title.into(),
            body,
        });
    }
}

/// Auto-refresh schedule, last completion timestamp, and staleness tracking.
pub struct RefreshSchedule {
    pub enabled: bool,
    pub interval_secs: u64,
    pub last_fetch: Instant,
    pub last_completed: Option<DateTime<Local>>,
    /// Set when a `Queries` or `Sessions` refresh fails, and cleared only once
    /// a subsequent refresh succeeds, so stale data stays visibly flagged.
    pub stale_since: Option<Instant>,
}

impl RefreshSchedule {
    fn new(enabled: bool, interval_secs: u64, now: Instant) -> Self {
        Self {
            enabled: enabled && interval_secs > 0,
            interval_secs: interval_secs.max(1),
            last_fetch: now,
            last_completed: None,
            stale_since: None,
        }
    }

    pub(super) fn is_due(&self, now: Instant) -> bool {
        self.enabled
            && self.interval_secs > 0
            && now.saturating_duration_since(self.last_fetch)
                >= Duration::from_secs(self.interval_secs)
    }

    pub(super) fn mark_succeeded(&mut self, local_now: DateTime<Local>) {
        self.stale_since = None;
        self.last_completed = Some(local_now);
    }

    pub(super) fn mark_failed(&mut self, now: Instant) {
        self.stale_since.get_or_insert(now);
    }
}

/// Footer status line and startup notice queue.
pub struct StatusBanner {
    pub text: String,
    pub is_error: bool,
    /// Startup notice `(message, is_error)` shown instead of the first "loaded" status.
    deferred: Option<(String, bool)>,
}

impl StatusBanner {
    fn new(deferred: Option<(String, bool)>) -> Self {
        Self {
            text: String::new(),
            is_error: false,
            deferred,
        }
    }

    pub(super) fn set(&mut self, msg: impl Into<String>) {
        self.text = msg.into();
        self.is_error = false;
    }

    pub(super) fn set_error(&mut self, msg: impl Into<String>) {
        self.text = msg.into();
        self.is_error = true;
    }

    pub(super) fn clear_deferred(&mut self) {
        self.deferred = None;
    }

    pub(super) fn apply_deferred_or(&mut self, fallback: impl FnOnce() -> String) {
        match self.deferred.take() {
            Some((notice, true)) => self.set_error(notice),
            Some((notice, false)) => self.set(notice),
            None => self.set(fallback()),
        }
    }
}

/// Persisted configuration metadata held by the running TUI session.
pub struct AppConfig {
    /// Effective fetch limit, persisted by the settings save action.
    pub max_rows: usize,
    pub explain_query_position: ExplainQueryPosition,
    /// TOML file written by the TUI save/reset actions.
    pub path: PathBuf,
}

pub struct App {
    db: Box<dyn DbClient>,
    pending: Pending,
    store: Box<dyn AppStore>,
    ports: AppPorts,
    /// What we are connected to: dialect (if a server) and reported counters.
    pub profile: SourceProfile,
    pub connection: String,
    pub tab: Tab,
    pub queries: QueriesState,
    pub sessions: SessionsState,
    pub views: ViewsState,
    pub history: HistoryState,
    pub modal: ModalState,
    pub refresh: RefreshSchedule,
    pub banner: StatusBanner,
    pub config: AppConfig,
    /// Catalog metadata cached with fetch timestamp, keyed by (default schema, requested table).
    pub schema_cache: HashMap<(Option<String>, String), (TableSchema, Instant)>,
    pub quit: bool,
}

impl App {
    pub fn new(
        db: DbHandle,
        store: Store,
        profile: SourceProfile,
        connection: String,
        startup: StartupSettings,
    ) -> Self {
        Self::with_ports(
            Box::new(db),
            Box::new(store),
            profile,
            connection,
            startup,
            AppPorts::default(),
        )
    }

    pub fn with_ports(
        db: Box<dyn DbClient>,
        mut store: Box<dyn AppStore>,
        profile: SourceProfile,
        connection: String,
        startup: StartupSettings,
        ports: AppPorts,
    ) -> Self {
        // A settings file or saved view may name a metric the engine cannot
        // populate; sort by the default rather than by a column that is always
        // empty, and tell the user why.
        let unavailable_sort =
            (!startup.sort.column.available_for(profile.metrics)).then_some(startup.sort.column);
        let sort = if unavailable_sort.is_some() {
            SortSpec::default()
        } else {
            startup.sort
        };
        let columns = ColumnLayout::new(
            startup.column_labels,
            &startup.sticky_columns,
            &startup.hidden_columns,
            &startup.column_weights,
            profile.metrics,
            sort.column,
        );
        let mut deferred_status = unavailable_sort.map(|column| {
            (
                format!(
                    "{} is not available for {}; using {}",
                    column.label(),
                    profile.label(),
                    sort.summary()
                ),
                false,
            )
        });
        let now_ts = ports.clock.utc().timestamp();
        let now_mono = ports.clock.monotonic();
        let history_target_id = match store.ensure_target(
            &startup.target_key,
            profile.engine,
            &connection,
            now_ts,
        ) {
            Ok(id) => {
                let _ = store.prune_older_than(startup.history.retention_days, now_ts);
                Some(id)
            }
            Err(e) => {
                deferred_status = Some((
                    format!("History disabled (target init failed): {e:#}"),
                    true,
                ));
                None
            }
        };
        let mut app = Self {
            db,
            pending: Pending::default(),
            store,
            ports,
            profile,
            connection,
            tab: startup.tab,
            queries: QueriesState::new(sort, columns),
            sessions: SessionsState::default(),
            views: ViewsState::default(),
            history: HistoryState::new(history_target_id, startup.history),
            modal: ModalState::default(),
            refresh: RefreshSchedule::new(startup.auto_refresh, startup.refresh_secs, now_mono),
            banner: StatusBanner::new(deferred_status),
            config: AppConfig {
                max_rows: startup.max_rows,
                explain_query_position: startup.explain_query_position,
                path: startup.config_path,
            },
            schema_cache: HashMap::new(),
            quit: false,
        };
        app.reload_views();
        app.reload_history_summaries();
        app.refresh_queries();
        if app.tab == Tab::Sessions {
            app.refresh_sessions();
        }
        app
    }

    pub fn store_path(&self) -> &Path {
        self.store.path()
    }

    pub fn history_path(&self) -> Option<&Path> {
        self.store.history_path()
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.banner.set(msg);
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.banner.set_error(msg);
    }

    fn error_popup(&mut self, title: impl Into<String>, err: &anyhow::Error) {
        let body = format!("{err:#}");
        self.banner
            .set_error(body.lines().next().unwrap_or("error").to_string());
        self.modal.open_error(title, body);
    }

    // ---------------------------------------------------------------- data

    pub fn refresh_current(&mut self) {
        self.refresh.last_fetch = self.ports.clock.monotonic();
        match self.tab {
            Tab::Queries => self.refresh_queries(),
            Tab::Sessions => self.refresh_sessions(),
            Tab::Views => {
                self.reload_views();
            }
            Tab::History => {
                self.refresh_queries();
                self.reload_history_summaries();
            }
        }
    }

    /// Ask the worker for fresh query aggregates (no-op while one is pending).
    pub fn refresh_queries(&mut self) {
        if self.pending.queries.is_some() {
            return;
        }
        self.pending.queries = Some(self.db.send(DbRequest::Queries));
        self.set_status("Loading query digests…");
        self.poll_db();
    }

    /// Ask the worker for live sessions (no-op while a request is pending).
    pub fn refresh_sessions(&mut self) {
        if self.pending.sessions.is_some() {
            return;
        }
        self.pending.sessions = Some(self.db.send(DbRequest::Sessions));
        self.set_status("Loading sessions…");
        self.poll_db();
    }

    /// Apply every finished database response. Returns true if anything
    /// arrived (the screen should be redrawn).
    pub fn poll_db(&mut self) -> bool {
        let mut changed = false;
        while let Some(response) = self.db.try_recv() {
            self.apply_response(response);
            changed = true;
        }
        changed
    }

    /// True while any database request is in flight.
    pub fn has_pending(&self) -> bool {
        let p = &self.pending;
        p.queries.is_some()
            || p.sessions.is_some()
            || p.explain.is_some()
            || p.history_plan.is_some()
            || p.schemas.is_some()
    }

    fn apply_response(&mut self, response: DbResponse) {
        let DbResponse {
            id,
            elapsed,
            result,
        } = response;
        if self.pending.queries == Some(id) {
            self.pending.queries = None;
            match result {
                Ok(DbPayload::Queries(batch)) => {
                    let now_mono = self.ports.clock.monotonic();
                    let local_now = self.ports.clock.local();
                    let n = self.queries.apply_batch(batch, now_mono);
                    self.refresh.mark_succeeded(local_now);
                    let history_err = self.record_queries_for_history();
                    if let Some(err) = history_err {
                        self.banner.clear_deferred();
                        self.set_error(err);
                    } else {
                        self.banner.apply_deferred_or(|| {
                            format!("{n} query digests loaded in {} ms", elapsed.as_millis())
                        });
                    }
                }
                Ok(_) => unreachable!("queries request answered with another payload"),
                Err(e) => {
                    let now_mono = self.ports.clock.monotonic();
                    self.banner.clear_deferred();
                    self.refresh.mark_failed(now_mono);
                    self.set_error(format!("{e:#}"));
                }
            }
        } else if self.pending.sessions == Some(id) {
            self.pending.sessions = None;
            match result {
                Ok(DbPayload::Sessions(rows)) => {
                    let local_now = self.ports.clock.local();
                    let n = rows.len();
                    self.sessions.items = rows;
                    self.sessions.loaded = true;
                    self.sessions.clamp_selection();
                    self.refresh.mark_succeeded(local_now);
                    self.set_status(format!(
                        "{n} sessions loaded in {} ms",
                        elapsed.as_millis()
                    ));
                }
                Ok(_) => unreachable!("sessions request answered with another payload"),
                Err(e) => {
                    let now_mono = self.ports.clock.monotonic();
                    self.refresh.mark_failed(now_mono);
                    self.set_error(format!("{e:#}"));
                }
            }
        } else if self.pending.explain.is_some_and(|(pid, _)| pid == id) {
            let (_, seq) = self.pending.explain.take().expect("checked above");
            self.finish_explain(seq, result);
        } else if self
            .pending
            .history_plan
            .is_some_and(|(pid, _)| pid == id)
        {
            let (_, query_id) = self.pending.history_plan.take().expect("checked above");
            self.finish_history_plan(query_id, result);
        } else if let Some(request) = self.pending.schemas.take_if(|r| r.id == id) {
            self.finish_schemas(request, result);
        }
        // Anything else is a response to a request that was superseded or
        // abandoned (e.g. EXPLAIN cancelled with Esc): drop it.
    }

    /// Adopt values the renderer fitted to the screen (see `ui::Clamped`).
    pub fn apply_clamped(&mut self, clamped: Clamped) {
        if let Some(offset) = clamped.q_col_offset {
            self.queries.columns.offset = offset;
        }
        if let (Some(value), Some(Popup::Detail { scroll, .. } | Popup::Help { scroll })) =
            (clamped.detail_scroll, self.modal.active.as_mut())
        {
            *scroll = value;
        }
    }

    pub fn recompute(&mut self) {
        self.queries.recompute();
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        match tab {
            Tab::Sessions if !self.sessions.loaded => self.refresh_sessions(),
            Tab::Views => {
                self.reload_views();
            }
            Tab::History => {
                self.reload_history_summaries();
            }
            _ => {}
        }
    }

    /// Called from the event loop when no event arrived. Triggers periodic
    /// refresh, but never while a modal window is open.
    pub fn tick(&mut self) -> bool {
        let now = self.ports.clock.monotonic();
        if self.quit || self.modal.active.is_some() || !self.refresh.is_due(now) {
            return false;
        }
        if matches!(self.tab, Tab::Queries | Tab::Sessions | Tab::History) {
            self.refresh_current();
            return true;
        }
        false
    }
}
