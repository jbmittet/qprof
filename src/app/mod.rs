use crate::config::{ExplainQueryPosition, HistorySettings};
use crate::detail::Doc;
use crate::history_store::TrackedQuerySummary;
use crate::store::Store;
use crate::tab::Tab;
use crate::ui::Clamped;
use chrono::{DateTime, Local, Utc};
use qprof_core::history::DigestIdentity;
use qprof_core::model::{
    ColumnLabels, ColumnWeights, FilterSet, QueryRow, SavedView, SessionRow, SortColumn, SortSpec,
    SourceProfile, TableSchema, sort_rows,
};
use qprof_core::rates;
use qprof_db::worker::{DbHandle, DbPayload, DbRequest, DbResponse, RequestId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod columns;
mod details;
mod history;
mod input;
mod settings;
mod views;

pub use columns::ColumnLayout;
pub use history::{HistoryPanel, HistoryViewState};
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

pub struct App {
    db: DbHandle,
    pending: Pending,
    /// Startup notice `(message, is_error)` shown instead of the first "loaded" status.
    deferred_status: Option<(String, bool)>,
    /// Incremented whenever a detail popup opens, so late responses can tell
    /// whether the detail that asked for them is still the one on screen.
    detail_seq: u64,
    pub store: Store,
    pub history_target_id: Option<i64>,
    pub history_settings: HistorySettings,
    /// What we are connected to: dialect (if a server) and reported counters.
    pub profile: SourceProfile,
    pub connection: String,
    pub tab: Tab,
    pub rows_all: Vec<QueryRow>,
    pub rows: Vec<QueryRow>,
    /// True when the latest snapshot hit `max_rows` and additional digests exist
    /// on the server beyond the fetched cap.
    pub queries_truncated: bool,
    pub sessions: Vec<SessionRow>,
    pub views: Vec<SavedView>,
    pub history_items: Vec<TrackedQuerySummary>,
    pub watched_digests: HashSet<DigestIdentity>,
    pub filter: FilterSet,
    pub sort: SortSpec,
    /// Label style, pinned/hidden columns, weights and window offset.
    pub columns: ColumnLayout,
    pub q_selected: usize,
    pub s_selected: usize,
    pub v_selected: usize,
    pub h_selected: usize,
    /// Catalog metadata cached with fetch timestamp, keyed by (default schema, requested table).
    pub schema_cache: HashMap<(Option<String>, String), (TableSchema, Instant)>,
    pub popup: Option<Popup>,
    /// Plan and scroll position cached while the current query detail is open.
    explain_cache: Option<ExplainCache>,
    /// The query detail (or history view) to return to when a nested detail popup closes.
    detail_back: Option<Box<Popup>>,
    /// The query detail to return to when the History popup closes.
    history_back: Option<Box<Popup>>,
    /// Queue of watched queries awaiting a background EXPLAIN check.
    pending_plan_queue: VecDeque<(i64, QueryRow)>,
    /// When we last wrote a history snapshot from the TUI.
    last_history_record: Option<Instant>,
    pub status: String,
    pub status_is_error: bool,
    /// Set when a `Queries` or `Sessions` refresh fails, and cleared only once
    /// a subsequent refresh succeeds, so stale data stays visibly flagged.
    pub stale_since: Option<Instant>,
    pub last_refresh: Option<DateTime<Local>>,
    pub auto_refresh: bool,
    pub refresh_secs: u64,
    pub last_fetch: Instant,
    pub sessions_loaded: bool,
    pub quit: bool,
    /// Effective fetch limit, persisted by the settings save action.
    pub max_rows: usize,
    pub explain_query_position: ExplainQueryPosition,
    /// TOML file written by the TUI save/reset actions.
    pub config_path: PathBuf,
    /// When the current query snapshot arrived.
    snapshot_at: Option<Instant>,
    /// Time covered by the rates in the current snapshot (`None` until the
    /// second snapshot).
    pub rate_window: Option<Duration>,
}

impl App {
    pub fn new(
        db: DbHandle,
        mut store: Store,
        profile: SourceProfile,
        connection: String,
        startup: StartupSettings,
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
        let now_ts = Utc::now().timestamp();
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
            deferred_status,
            detail_seq: 0,
            store,
            history_target_id,
            history_settings: startup.history,
            profile,
            connection,
            tab: startup.tab,
            rows_all: Vec::new(),
            rows: Vec::new(),
            queries_truncated: false,
            sessions: Vec::new(),
            views: Vec::new(),
            history_items: Vec::new(),
            watched_digests: HashSet::new(),
            filter: FilterSet::default(),
            sort,
            columns,
            q_selected: 0,
            s_selected: 0,
            v_selected: 0,
            h_selected: 0,
            schema_cache: HashMap::new(),
            popup: None,
            explain_cache: None,
            detail_back: None,
            history_back: None,
            pending_plan_queue: VecDeque::new(),
            last_history_record: None,
            status: String::new(),
            status_is_error: false,
            stale_since: None,
            last_refresh: None,
            auto_refresh: startup.auto_refresh && startup.refresh_secs > 0,
            refresh_secs: startup.refresh_secs.max(1),
            last_fetch: Instant::now(),
            sessions_loaded: false,
            quit: false,
            max_rows: startup.max_rows,
            explain_query_position: startup.explain_query_position,
            config_path: startup.config_path,
            snapshot_at: None,
            rate_window: None,
        };
        app.reload_views();
        app.reload_history_summaries();
        app.refresh_queries();
        if app.tab == Tab::Sessions {
            app.refresh_sessions();
        }
        app
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = false;
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = true;
    }

    fn error_popup(&mut self, title: impl Into<String>, err: &anyhow::Error) {
        let body = format!("{err:#}");
        self.set_error(body.lines().next().unwrap_or("error").to_string());
        self.detail_back = None;
        self.history_back = None;
        self.popup = Some(Popup::Error {
            title: title.into(),
            body,
        });
    }

    // ---------------------------------------------------------------- data

    pub fn refresh_current(&mut self) {
        self.last_fetch = Instant::now();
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
                    let mut rows = batch.rows;
                    self.queries_truncated = batch.truncated;
                    let n = rows.len();
                    // Rates use the real time between snapshots, which differs
                    // from the configured interval after `r` or a pause.
                    let now = Instant::now();
                    if let Some(previous_at) = self.snapshot_at {
                        let window = now - previous_at;
                        rates::attach_intervals(&self.rows_all, &mut rows, window);
                        self.rate_window = Some(window);
                    }
                    self.snapshot_at = Some(now);
                    self.rows_all = rows;
                    self.stale_since = None;
                    self.recompute();
                    let history_err = self.record_queries_for_history();
                    self.mark_refreshed();
                    if let Some(err) = history_err {
                        self.deferred_status = None;
                        self.set_error(err);
                    } else {
                        match self.deferred_status.take() {
                            Some((notice, true)) => self.set_error(notice),
                            Some((notice, false)) => self.set_status(notice),
                            None => self.set_status(format!(
                                "{n} query digests loaded in {} ms",
                                elapsed.as_millis()
                            )),
                        }
                    }
                }
                Ok(_) => unreachable!("queries request answered with another payload"),
                Err(e) => {
                    self.deferred_status = None;
                    self.stale_since.get_or_insert_with(Instant::now);
                    self.set_error(format!("{e:#}"));
                }
            }
        } else if self.pending.sessions == Some(id) {
            self.pending.sessions = None;
            match result {
                Ok(DbPayload::Sessions(rows)) => {
                    let n = rows.len();
                    self.sessions = rows;
                    self.sessions_loaded = true;
                    self.stale_since = None;
                    self.mark_refreshed();
                    self.clamp_selection();
                    self.set_status(format!(
                        "{n} sessions loaded in {} ms",
                        elapsed.as_millis()
                    ));
                }
                Ok(_) => unreachable!("sessions request answered with another payload"),
                Err(e) => {
                    self.stale_since.get_or_insert_with(Instant::now);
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
            self.columns.offset = offset;
        }
        if let (Some(value), Some(Popup::Detail { scroll, .. } | Popup::Help { scroll })) =
            (clamped.detail_scroll, self.popup.as_mut())
        {
            *scroll = value;
        }
    }

    fn mark_refreshed(&mut self) {
        self.last_refresh = Some(Local::now());
    }

    pub fn recompute(&mut self) {
        let mut rows: Vec<QueryRow> = self
            .rows_all
            .iter()
            .filter(|r| self.filter.matches(r))
            .cloned()
            .collect();
        sort_rows(&mut rows, self.sort);
        self.rows = rows;
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        self.q_selected = self.q_selected.min(self.rows.len().saturating_sub(1));
        self.s_selected = self.s_selected.min(self.sessions.len().saturating_sub(1));
        self.v_selected = self.v_selected.min(self.views.len().saturating_sub(1));
        self.h_selected = self
            .h_selected
            .min(self.history_items.len().saturating_sub(1));
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        match tab {
            Tab::Sessions if !self.sessions_loaded => self.refresh_sessions(),
            Tab::Views => {
                self.reload_views();
            }
            Tab::History => {
                self.reload_history_summaries();
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------- popups

    // ---------------------------------------------------------------- input

    /// Called from the event loop when no event arrived. Triggers periodic
    /// refresh, but never while a modal window is open.
    pub fn tick(&mut self) -> bool {
        if self.quit || !self.auto_refresh || self.popup.is_some() || self.refresh_secs == 0 {
            return false;
        }
        if matches!(self.tab, Tab::Queries | Tab::Sessions | Tab::History)
            && self.last_fetch.elapsed() >= Duration::from_secs(self.refresh_secs)
        {
            self.refresh_current();
            return true;
        }
        false
    }
}
