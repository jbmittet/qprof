use crate::clipboard;
use crate::config::{self, ExplainQueryPosition};
use crate::detail::{self, Doc};
use crate::store::{Store, export_to_file, import_from_file, import_views, make_view};
use crate::tab::Tab;
use crate::ui::Clamped;
use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use db_tools_core::model::{
    ColumnLabels, ColumnWeights, Engine, FilterSet, Metrics, QueryRow, SavedView, SessionRow,
    SortColumn, SortSpec, SourceProfile, TableSchema, hideable_columns, normalize_hidden,
    normalize_sticky, sanitize_weights, scroll_columns_for, sort_columns_for, sort_rows,
};
use db_tools_core::rates;
use db_tools_db::worker::{DbHandle, DbPayload, DbRequest, DbResponse, RequestId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
            refresh_secs: 10,
            max_rows: 5000,
            explain_query_position: ExplainQueryPosition::After,
            config_path: PathBuf::from("db_tools.toml"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAction {
    ExportSelected,
    ExportAll,
    Import,
}

#[derive(Debug, Clone)]
pub struct FilterForm {
    pub selected: usize,
    pub error: Option<String>,
    pub query_contains: String,
    pub schema: String,
    pub table: String,
    pub user: String,
    pub min_calls: String,
    pub min_total_ms: String,
    pub min_mean_ms: String,
    pub min_rows_examined: String,
    pub min_rows_returned: String,
    pub only_no_index: bool,
    pub only_tmp_disk: bool,
}

pub const FILTER_FIELDS: [&str; 11] = [
    "Query contains",
    "Schema / database",
    "Table",
    "Connected user",
    "Min calls",
    "Min total time (ms)",
    "Min mean time (ms)",
    "Min rows examined (MySQL)",
    "Min rows returned",
    "Only queries not using an index (MySQL)",
    "Only queries using a disk temp table (MySQL)",
];

impl FilterForm {
    pub fn from_filter(f: &FilterSet) -> Self {
        Self {
            selected: 0,
            error: None,
            query_contains: f.query_contains.clone(),
            schema: f.schema.clone(),
            table: f.table.clone(),
            user: f.user.clone(),
            min_calls: f.min_calls.map(|v| v.to_string()).unwrap_or_default(),
            min_total_ms: f.min_total_ms.map(|v| v.to_string()).unwrap_or_default(),
            min_mean_ms: f.min_mean_ms.map(|v| v.to_string()).unwrap_or_default(),
            min_rows_examined: f
                .min_rows_examined
                .map(|v| v.to_string())
                .unwrap_or_default(),
            min_rows_returned: f
                .min_rows_returned
                .map(|v| v.to_string())
                .unwrap_or_default(),
            only_no_index: f.only_no_index,
            only_tmp_disk: f.only_tmp_disk,
        }
    }

    pub fn text_mut(&mut self, idx: usize) -> Option<&mut String> {
        match idx {
            0 => Some(&mut self.query_contains),
            1 => Some(&mut self.schema),
            2 => Some(&mut self.table),
            3 => Some(&mut self.user),
            4 => Some(&mut self.min_calls),
            5 => Some(&mut self.min_total_ms),
            6 => Some(&mut self.min_mean_ms),
            7 => Some(&mut self.min_rows_examined),
            8 => Some(&mut self.min_rows_returned),
            _ => None,
        }
    }

    pub fn value(&self, idx: usize) -> String {
        match idx {
            0 => self.query_contains.clone(),
            1 => self.schema.clone(),
            2 => self.table.clone(),
            3 => self.user.clone(),
            4 => self.min_calls.clone(),
            5 => self.min_total_ms.clone(),
            6 => self.min_mean_ms.clone(),
            7 => self.min_rows_examined.clone(),
            8 => self.min_rows_returned.clone(),
            9 => {
                if self.only_no_index {
                    "yes".into()
                } else {
                    "no".into()
                }
            }
            10 => {
                if self.only_tmp_disk {
                    "yes".into()
                } else {
                    "no".into()
                }
            }
            _ => String::new(),
        }
    }

    fn toggle(&mut self, idx: usize) {
        match idx {
            9 => self.only_no_index = !self.only_no_index,
            10 => self.only_tmp_disk = !self.only_tmp_disk,
            _ => {}
        }
    }

    pub fn is_toggle(idx: usize) -> bool {
        idx >= 9
    }

    pub fn to_filter(&self) -> Result<FilterSet, String> {
        Ok(FilterSet {
            query_contains: self.query_contains.trim().to_string(),
            schema: self.schema.trim().to_string(),
            table: self.table.trim().to_string(),
            user: self.user.trim().to_string(),
            min_calls: parse_opt_u64(&self.min_calls, "Min calls")?,
            min_total_ms: parse_opt_f64(&self.min_total_ms, "Min total time")?,
            min_mean_ms: parse_opt_f64(&self.min_mean_ms, "Min mean time")?,
            min_rows_examined: parse_opt_u64(&self.min_rows_examined, "Min rows examined")?,
            min_rows_returned: parse_opt_u64(&self.min_rows_returned, "Min rows returned")?,
            only_no_index: self.only_no_index,
            only_tmp_disk: self.only_tmp_disk,
        })
    }
}

fn parse_opt_u64(s: &str, label: &str) -> Result<Option<u64>, String> {
    let s = s.trim();
    if s.is_empty() {
        Ok(None)
    } else {
        s.replace([' ', '_', ','], "")
            .parse()
            .map(Some)
            .map_err(|_| format!("{label}: expected a whole number"))
    }
}

fn parse_opt_f64(s: &str, label: &str) -> Result<Option<f64>, String> {
    let s = s.trim();
    if s.is_empty() {
        Ok(None)
    } else {
        let value: f64 = s
            .replace([' ', '_', ','], "")
            .parse()
            .map_err(|_| format!("{label}: expected a non-negative number"))?;
        if value.is_finite() && value >= 0.0 {
            Ok(Some(value))
        } else {
            Err(format!("{label}: expected a non-negative number"))
        }
    }
}

/// Rendered EXPLAIN kept for the lifetime of one query detail, so switching
/// detail ↔ plan does not hit the database again.
#[derive(Debug, Clone, Default)]
struct ExplainCache {
    plan: Doc,
    plan_scroll: u16,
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
    ConfirmOverwrite {
        name: String,
    },
    ConfirmDelete {
        id: i64,
        name: String,
    },
    ConfirmResetSettings {
        path: PathBuf,
    },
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
        /// Some for query details so `x` can run EXPLAIN; None for session/view details.
        plan_query: Option<Box<QueryRow>>,
    },
    Error {
        title: String,
        body: String,
    },
}

/// Tables whose catalog metadata is shown in a query detail.
const MAX_DETAIL_TABLES: usize = 8;

/// Requests in flight on the database worker. A response is applied only if
/// its id still occupies the matching slot; anything else is stale.
#[derive(Default)]
struct Pending {
    queries: Option<RequestId>,
    sessions: Option<RequestId>,
    /// EXPLAIN for the query detail opened as `detail_seq`.
    explain: Option<(RequestId, u64)>,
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
    /// Startup notice shown instead of the first "loaded" status.
    deferred_status: Option<String>,
    /// Incremented whenever a detail popup opens, so late responses can tell
    /// whether the detail that asked for them is still the one on screen.
    detail_seq: u64,
    pub store: Store,
    /// What we are connected to: dialect (if a server) and reported counters.
    pub profile: SourceProfile,
    pub connection: String,
    pub tab: Tab,
    pub rows_all: Vec<QueryRow>,
    pub rows: Vec<QueryRow>,
    pub sessions: Vec<SessionRow>,
    pub views: Vec<SavedView>,
    pub filter: FilterSet,
    pub sort: SortSpec,
    /// Compact or full column names in the table header and sort popup.
    pub column_labels: ColumnLabels,
    /// Columns pinned left of the sliding column window, in display order.
    pub sticky_columns: Vec<SortColumn>,
    /// Columns omitted from the table. Hidden takes precedence over pinned.
    pub hidden_columns: Vec<SortColumn>,
    /// Display-order weights; higher moves a column further left.
    pub column_weights: ColumnWeights,
    /// First scrollable column shown; clamped against the table width each draw.
    pub q_col_offset: usize,
    pub q_selected: usize,
    pub s_selected: usize,
    pub v_selected: usize,
    /// Catalog metadata cached for this session, keyed by (default schema, requested table).
    pub schema_cache: HashMap<(Option<String>, String), TableSchema>,
    pub popup: Option<Popup>,
    /// Plan and scroll position cached while the current query detail is open.
    explain_cache: Option<ExplainCache>,
    /// The query detail to return to when the EXPLAIN popup is closed.
    detail_back: Option<Box<Popup>>,
    pub status: String,
    pub status_is_error: bool,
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
    last_refresh_ms: u128,
    /// When the current query snapshot arrived.
    snapshot_at: Option<Instant>,
    /// Time covered by the rates in the current snapshot (`None` until the
    /// second snapshot).
    pub rate_window: Option<Duration>,
}

/// Numeric/temporal columns default to descending; text columns default to
/// ascending.
fn default_sort_desc(column: SortColumn) -> bool {
    !matches!(
        column,
        SortColumn::User | SortColumn::Schema | SortColumn::Tables | SortColumn::Query
    )
}

impl App {
    pub fn new(
        db: DbHandle,
        store: Store,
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
        let column_weights = sanitize_weights(&startup.column_weights);
        let sticky_columns =
            normalize_sticky(profile.metrics, &startup.sticky_columns, &column_weights);
        // Pinned columns can never be hidden, even if the file lists both.
        let hidden_columns =
            normalize_hidden(profile.metrics, &startup.hidden_columns, &column_weights)
                .into_iter()
                .filter(|column| !sticky_columns.contains(column) && *column != sort.column)
                .collect();
        let deferred_status = unavailable_sort.map(|column| {
            format!(
                "{} is not available for {}; using {}",
                column.label(),
                profile.label(),
                sort.summary()
            )
        });
        let mut app = Self {
            db,
            pending: Pending::default(),
            deferred_status,
            detail_seq: 0,
            store,
            profile,
            connection,
            tab: startup.tab,
            rows_all: Vec::new(),
            rows: Vec::new(),
            sessions: Vec::new(),
            views: Vec::new(),
            filter: FilterSet::default(),
            sort,
            column_labels: startup.column_labels,
            sticky_columns,
            hidden_columns,
            column_weights,
            q_col_offset: 0,
            q_selected: 0,
            s_selected: 0,
            v_selected: 0,
            schema_cache: HashMap::new(),
            popup: None,
            explain_cache: None,
            detail_back: None,
            status: String::new(),
            status_is_error: false,
            last_refresh: None,
            auto_refresh: startup.auto_refresh && startup.refresh_secs > 0,
            refresh_secs: startup.refresh_secs.max(1),
            last_fetch: Instant::now(),
            sessions_loaded: false,
            quit: false,
            max_rows: startup.max_rows,
            explain_query_position: startup.explain_query_position,
            config_path: startup.config_path,
            last_refresh_ms: 0,
            snapshot_at: None,
            rate_window: None,
        };
        app.reload_views();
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
        self.popup = Some(Popup::Error {
            title: title.into(),
            body,
        });
    }

    // ---------------------------------------------------------------- data

    pub fn reload_views(&mut self) {
        match self.store.list_views() {
            Ok(views) => {
                self.views = views;
                self.clamp_selection();
            }
            Err(e) => self.set_error(format!("cannot list saved views: {e:#}")),
        }
    }

    pub fn refresh_current(&mut self) {
        self.last_fetch = Instant::now();
        match self.tab {
            Tab::Queries => self.refresh_queries(),
            Tab::Sessions => self.refresh_sessions(),
            Tab::Views => self.reload_views(),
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
        p.queries.is_some() || p.sessions.is_some() || p.explain.is_some() || p.schemas.is_some()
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
                Ok(DbPayload::Queries(mut rows)) => {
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
                    self.recompute();
                    self.mark_refreshed(elapsed);
                    match self.deferred_status.take() {
                        Some(notice) => self.set_status(notice),
                        None => self.set_status(format!(
                            "{n} query digests loaded in {} ms",
                            self.last_refresh_ms
                        )),
                    }
                }
                Ok(_) => unreachable!("queries request answered with another payload"),
                Err(e) => {
                    self.deferred_status = None;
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
                    self.mark_refreshed(elapsed);
                    self.clamp_selection();
                    self.set_status(format!(
                        "{n} sessions loaded in {} ms",
                        self.last_refresh_ms
                    ));
                }
                Ok(_) => unreachable!("sessions request answered with another payload"),
                Err(e) => self.set_error(format!("{e:#}")),
            }
        } else if self.pending.explain.is_some_and(|(pid, _)| pid == id) {
            let (_, seq) = self.pending.explain.take().expect("checked above");
            self.finish_explain(seq, result);
        } else if let Some(request) = self.pending.schemas.take_if(|r| r.id == id) {
            self.finish_schemas(request, result);
        }
        // Anything else is a response to a request that was superseded or
        // abandoned (e.g. EXPLAIN cancelled with Esc): drop it.
    }

    /// Adopt values the renderer fitted to the screen (see `ui::Clamped`).
    pub fn apply_clamped(&mut self, clamped: Clamped) {
        if let Some(offset) = clamped.q_col_offset {
            self.q_col_offset = offset;
        }
        if let (Some(value), Some(Popup::Detail { scroll, .. })) =
            (clamped.detail_scroll, self.popup.as_mut())
        {
            *scroll = value;
        }
    }

    fn mark_refreshed(&mut self, elapsed: Duration) {
        self.last_refresh = Some(Local::now());
        self.last_refresh_ms = elapsed.as_millis();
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
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        match tab {
            Tab::Sessions if !self.sessions_loaded => self.refresh_sessions(),
            Tab::Views => self.reload_views(),
            _ => {}
        }
    }

    fn current_len(&self) -> usize {
        match self.tab {
            Tab::Queries => self.rows.len(),
            Tab::Sessions => self.sessions.len(),
            Tab::Views => self.views.len(),
        }
    }

    fn current_selection(&self) -> usize {
        match self.tab {
            Tab::Queries => self.q_selected,
            Tab::Sessions => self.s_selected,
            Tab::Views => self.v_selected,
        }
    }

    fn selected_mut(&mut self) -> &mut usize {
        match self.tab {
            Tab::Queries => &mut self.q_selected,
            Tab::Sessions => &mut self.s_selected,
            Tab::Views => &mut self.v_selected,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.current_len();
        if len == 0 {
            return;
        }
        let sel = self.selected_mut();
        let next = (*sel as isize + delta).clamp(0, len as isize - 1);
        *sel = next as usize;
    }

    fn select_edge(&mut self, end: bool) {
        let len = self.current_len();
        if len == 0 {
            return;
        }
        *self.selected_mut() = if end { len - 1 } else { 0 };
    }

    /// Slide the scrollable column window. The exact width-based clamp happens
    /// in `draw_queries`, which knows the terminal area.
    fn move_column_window(&mut self, delta: isize) {
        let columns = scroll_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.hidden_columns,
            &self.column_weights,
        );
        let Some(max) = columns.len().checked_sub(1) else {
            return;
        };
        self.q_col_offset = if delta < 0 {
            self.q_col_offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.q_col_offset.saturating_add(delta as usize).min(max)
        };
    }

    /// Pin or unpin a column in the sort popup. Pinning a hidden column also
    /// shows it again. Pins are session state until `W` saves them.
    fn toggle_sticky(&mut self, col: SortColumn) {
        if col == SortColumn::Query {
            self.set_status("Query is always pinned");
            return;
        }
        if !col.available_for(self.profile.metrics) {
            self.set_status(format!(
                "{} is not available for {}",
                col.label(),
                self.profile.label()
            ));
            return;
        }
        self.hidden_columns.retain(|c| *c != col);
        if let Some(pos) = self.sticky_columns.iter().position(|c| *c == col) {
            self.sticky_columns.remove(pos);
            self.set_status(format!("Unpinned {} — press W to save", col.label()));
        } else {
            self.sticky_columns.push(col);
            self.sticky_columns = normalize_sticky(
                self.profile.metrics,
                &self.sticky_columns,
                &self.column_weights,
            );
            self.set_status(format!("Pinned {} — press W to save", col.label()));
        }
        let len = scroll_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.hidden_columns,
            &self.column_weights,
        )
        .len();
        self.q_col_offset = self.q_col_offset.min(len.saturating_sub(1));
    }

    /// Hide or show a column in the sort popup. Pinned columns always stay
    /// visible, and the table title warns in red while anything is hidden.
    fn toggle_hide(&mut self, col: SortColumn) {
        if col == SortColumn::Query {
            self.set_status("Query cannot be hidden");
            return;
        }
        if col == self.sort.column {
            self.set_status(format!(
                "{} is the sort column; sort by another column before hiding it",
                col.label()
            ));
            return;
        }
        if self.sticky_columns.contains(&col) {
            self.set_status(format!(
                "{} is pinned; unpin it (Space) before hiding it",
                col.label()
            ));
            return;
        }
        if !col.available_for(self.profile.metrics) {
            self.set_status(format!(
                "{} is not available for {}",
                col.label(),
                self.profile.label()
            ));
            return;
        }
        if let Some(pos) = self.hidden_columns.iter().position(|c| *c == col) {
            self.hidden_columns.remove(pos);
            self.set_status(format!("Unhid {} — press W to save", col.label()));
        } else {
            self.hidden_columns.push(col);
            self.hidden_columns = normalize_hidden(
                self.profile.metrics,
                &self.hidden_columns,
                &self.column_weights,
            );
            self.set_status(format!("Hid {} — press W to save", col.label()));
        }
        let len = scroll_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.hidden_columns,
            &self.column_weights,
        )
        .len();
        self.q_col_offset = self.q_col_offset.min(len.saturating_sub(1));
    }

    /// Capital `H`: hide every hideable column, or show them all again when
    /// every one is already hidden.
    fn toggle_all_hidden(&mut self) {
        let hideable = hideable_columns(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.column_weights,
        );
        if hideable.is_empty() {
            self.set_status("No columns can be hidden");
            return;
        }
        if hideable.iter().all(|col| self.hidden_columns.contains(col)) {
            self.hidden_columns.clear();
            self.set_status(format!(
                "Unhid all {} columns — press W to save",
                hideable.len()
            ));
        } else {
            self.hidden_columns = hideable;
            self.set_status(format!(
                "Hid all {} columns — press W to save",
                self.hidden_columns.len()
            ));
        }
        let len = scroll_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.hidden_columns,
            &self.column_weights,
        )
        .len();
        self.q_col_offset = self.q_col_offset.min(len.saturating_sub(1));
    }

    /// Raise or lower a column's display weight. Zero removes the entry, so the
    /// column falls back to its default position.
    fn adjust_column_weight(&mut self, col: SortColumn, delta: i32) {
        if col == SortColumn::Query {
            self.set_status("Query is always first; its weight cannot be changed");
            return;
        }
        let current = self.column_weights.get(&col).copied().unwrap_or(0);
        let next = current.saturating_add(delta);
        if next == 0 {
            self.column_weights.remove(&col);
            self.set_status(format!(
                "{} weight reset to 0 — press W to save",
                col.label()
            ));
        } else {
            self.column_weights.insert(col, next);
            let note = if col == self.sort.column {
                " (sort column stays first)"
            } else {
                ""
            };
            self.set_status(format!(
                "{} weight {:+}{} — press W to save",
                col.label(),
                next,
                note
            ));
        }
        self.clamp_column_offset();
    }

    /// Set a column's display weight directly from a digit key. Zero removes
    /// the entry and restores the default position; negative weights remain
    /// available through `-`.
    fn set_column_weight(&mut self, col: SortColumn, weight: i32) {
        if col == SortColumn::Query {
            self.set_status("Query is always first; its weight cannot be changed");
            return;
        }
        if weight == 0 {
            self.column_weights.remove(&col);
            self.set_status(format!(
                "{} weight reset to 0 — press W to save",
                col.label()
            ));
        } else {
            self.column_weights.insert(col, weight);
            let note = if col == self.sort.column {
                " (sort column stays first)"
            } else {
                ""
            };
            self.set_status(format!(
                "{} weight set to {}{} — press W to save",
                col.label(),
                weight,
                note
            ));
        }
        self.clamp_column_offset();
    }

    /// Keep the sliding-column offset valid after weights change the window.
    fn clamp_column_offset(&mut self) {
        let len = scroll_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.hidden_columns,
            &self.column_weights,
        )
        .len();
        self.q_col_offset = self.q_col_offset.min(len.saturating_sub(1));
    }

    // -------------------------------------------------------------- popups

    fn sort_popup_columns(&self) -> Vec<SortColumn> {
        sort_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.column_weights,
        )
    }

    fn open_sort(&mut self) {
        let columns = self.sort_popup_columns();
        let selected = columns
            .iter()
            .position(|c| *c == self.sort.column)
            .unwrap_or(0);
        self.popup = Some(Popup::Sort {
            selected,
            direction: None,
            original: self.sort,
            columns,
        });
    }

    fn open_filter(&mut self) {
        self.popup = Some(Popup::Filter(Box::new(FilterForm::from_filter(
            &self.filter,
        ))));
    }

    fn apply_filter(&mut self, form: FilterForm) {
        match form.to_filter() {
            Ok(filter) => {
                self.filter = filter;
                self.q_selected = 0;
                self.recompute();
                let mut note = String::new();
                if self.profile.metrics == Metrics::MYSQL && !self.filter.user.trim().is_empty() {
                    note = " — MySQL digest metrics have no user dimension; see the Sessions tab"
                        .to_string();
                } else if self.profile.metrics == Metrics::POSTGRES
                    && (self.filter.min_rows_examined.is_some() || self.filter.only_no_index)
                {
                    note = " — PostgreSQL does not track rows examined or index usage per query"
                        .to_string();
                }
                self.set_status(format!(
                    "Filters applied ({} active): {} — {} matching{}",
                    self.filter.active_count(),
                    self.filter.summary(),
                    self.rows.len(),
                    note
                ));
            }
            Err(msg) => {
                let mut form = form;
                form.error = Some(msg);
                self.popup = Some(Popup::Filter(Box::new(form)));
            }
        }
    }

    fn save_view(&mut self, name: &str) {
        let view = make_view(
            name,
            "",
            self.profile.engine,
            self.filter.clone(),
            self.sort,
        );
        match self.store.save_view(&view) {
            Ok(saved) => {
                self.reload_views();
                self.set_status(format!(
                    "Saved view \"{}\" to {}",
                    saved.name,
                    self.store.path().display()
                ));
            }
            Err(e) => self.error_popup("Could not save view", &e),
        }
    }

    fn apply_view(&mut self, index: usize) {
        let Some(view) = self.views.get(index).cloned() else {
            return;
        };
        self.filter = view.filters.clone();
        let mut sort = view.sort;
        let mut sort_note = String::new();
        if !sort.column.available_for(self.profile.metrics) {
            sort_note = format!(
                " ({} not available; using {})",
                sort.column.label(),
                SortSpec::default().summary()
            );
            sort = SortSpec::default();
        }
        self.sort = sort;
        // The sort column is always shown as the first pinned column.
        self.hidden_columns.retain(|c| *c != self.sort.column);
        self.q_selected = 0;
        self.recompute();
        self.tab = Tab::Queries;
        let engine_note = match view.engine {
            Some(e) if Some(e) != self.profile.engine => {
                format!(" (saved for {})", e.label())
            }
            _ => String::new(),
        };
        self.set_status(format!(
            "Applied view \"{}\": {} · sorted by {}{}{}",
            view.name,
            self.filter.summary(),
            self.sort.summary(),
            sort_note,
            engine_note
        ));
    }

    fn delete_view(&mut self, id: i64) {
        match self.store.delete_view(id) {
            Ok(true) => {
                self.reload_views();
                self.set_status("View deleted");
            }
            Ok(false) => self.set_status("View no longer exists"),
            Err(e) => self.error_popup("Could not delete view", &e),
        }
    }

    fn export_views(&mut self, path: &str, views: &[SavedView]) {
        if views.is_empty() {
            self.set_status("Nothing to export");
            return;
        }
        match export_to_file(path, views) {
            Ok(p) => self.set_status(format!(
                "Exported {} view(s) to {}",
                views.len(),
                p.display()
            )),
            Err(e) => self.error_popup("Export failed", &e),
        }
    }

    fn import_views(&mut self, path: &str) {
        let result = import_from_file(path).and_then(|views| {
            let n = views.len();
            import_views(&self.store, views, false).map(|imported| (n, imported))
        });
        match result {
            Ok((n, imported)) => {
                self.reload_views();
                let renamed = imported
                    .iter()
                    .filter(|v| v.name.contains("(imported"))
                    .count();
                self.set_status(format!(
                    "Imported {n} view(s){} from {path}",
                    if renamed > 0 {
                        format!(" ({renamed} renamed to avoid conflicts)")
                    } else {
                        String::new()
                    }
                ));
            }
            Err(e) => self.error_popup("Import failed", &e),
        }
    }

    fn open_detail(&mut self) {
        // A new detail starts a fresh EXPLAIN cache.
        self.explain_cache = None;
        self.detail_back = None;
        self.pending.explain = None;
        self.detail_seq += 1;
        let detail: Option<(Doc, Option<Box<QueryRow>>)> = match self.tab {
            Tab::Queries => self.rows.get(self.q_selected).cloned().map(|row| {
                let (schemas, note) = self.table_schemas_for(&row);
                let doc =
                    detail::query_detail(&row, &schemas, note.as_deref(), self.profile.metrics);
                (doc, Some(Box::new(row)))
            }),
            Tab::Sessions => self
                .sessions
                .get(self.s_selected)
                .map(|row| (detail::session_detail(row), None)),
            Tab::Views => self
                .views
                .get(self.v_selected)
                .map(|row| (detail::view_detail(row), None)),
        };
        if let Some((doc, plan_query)) = detail {
            self.popup = Some(Popup::Detail {
                doc,
                scroll: 0,
                plan_query,
            });
            // Table metadata may already be waiting (always, for inline sources).
            self.poll_db();
        }
    }

    /// Open the plan for a query detail, reusing the cached plan when present.
    /// `original` is the detail popup we must return to on Esc.
    fn open_plan_from_detail(&mut self, original: Popup, row: QueryRow) {
        if let Some(cache) = &self.explain_cache {
            let plan = Popup::Detail {
                doc: cache.plan.clone(),
                scroll: cache.plan_scroll,
                plan_query: None,
            };
            self.detail_back = Some(Box::new(original));
            self.popup = Some(plan);
            self.set_status("EXPLAIN plan restored from cache (Esc goes back)");
            return;
        }
        // Stay on the detail while the plan is computed.
        self.popup = Some(original);
        if self.pending.explain.is_some() {
            self.set_status("EXPLAIN is already running (Esc closes the detail)");
            return;
        }
        let id = self.db.send(DbRequest::Explain(Box::new(row)));
        self.pending.explain = Some((id, self.detail_seq));
        self.set_status("Running EXPLAIN… (Esc closes the detail and discards it)");
        self.poll_db();
    }

    /// Show a finished EXPLAIN if the query detail that asked for it is still
    /// open and not already showing a plan.
    fn finish_explain(&mut self, seq: u64, result: anyhow::Result<DbPayload>) {
        let still_open = seq == self.detail_seq
            && self.detail_back.is_none()
            && matches!(
                &self.popup,
                Some(Popup::Detail {
                    plan_query: Some(_),
                    ..
                })
            );
        if !still_open {
            return;
        }
        let original = self.popup.take().expect("checked above");
        let Popup::Detail {
            plan_query: Some(row),
            ..
        } = &original
        else {
            unreachable!("checked above")
        };
        match result {
            Ok(DbPayload::Plan(report)) => {
                let plan = detail::plan_detail(row, &report, self.explain_query_position);
                self.explain_cache = Some(ExplainCache {
                    plan: plan.clone(),
                    plan_scroll: 0,
                });
                self.detail_back = Some(Box::new(original));
                self.popup = Some(Popup::Detail {
                    doc: plan,
                    scroll: 0,
                    plan_query: None,
                });
                self.set_status(
                    "EXPLAIN plan loaded (the statement was not executed; Esc goes back)",
                );
            }
            Ok(_) => unreachable!("explain request answered with another payload"),
            Err(e) => {
                // Stay on the detail (with its scroll position) and report the
                // failure in the status line.
                self.popup = Some(original);
                self.set_error(format!("EXPLAIN failed: {e:#}"));
            }
        }
    }

    fn toggle_auto_refresh(&mut self) {
        if self.refresh_secs == 0 {
            self.set_error("Auto-refresh unavailable: refresh interval is 0s");
            return;
        }
        self.auto_refresh = !self.auto_refresh;
        self.set_status(format!(
            "Auto-refresh {} (every {}s)",
            if self.auto_refresh { "on" } else { "off" },
            self.refresh_secs
        ));
    }

    /// Switch the table header and sort popup between compact and full
    /// column names. Persisted by the next settings save.
    fn toggle_column_labels(&mut self) {
        self.column_labels = self.column_labels.toggled();
        self.set_status(format!(
            "Column labels: {} — press W to save",
            self.column_labels.name()
        ));
    }

    fn set_refresh_interval(&mut self, secs: u64) {
        self.refresh_secs = secs;
        // Start the new delay from now instead of firing immediately because
        // the previous interval had already elapsed.
        self.last_fetch = Instant::now();
        if self.auto_refresh {
            self.set_status(format!("Auto-refresh every {secs}s"));
        } else {
            self.set_status(format!(
                "Refresh interval {secs}s (auto-refresh is off; press A to enable)"
            ));
        }
    }

    /// Apply the column highlighted in the sort popup. `direction` is the
    /// pending direction chosen with `d`; when absent, Enter keeps its old
    /// behavior (toggle the active column, otherwise use the column default).
    /// `toggle_active` is false for the save shortcut so `W` stores the current
    /// direction instead of flipping it.
    fn apply_sort_column(&mut self, col: SortColumn, direction: Option<bool>, toggle_active: bool) {
        match direction {
            Some(desc) => {
                self.sort.column = col;
                self.sort.desc = desc;
            }
            None if col == self.sort.column && toggle_active => {
                self.sort.desc = !self.sort.desc;
            }
            None if col == self.sort.column => {}
            None => {
                self.sort.column = col;
                self.sort.desc = default_sort_desc(col);
            }
        }
        self.hidden_columns.retain(|c| *c != self.sort.column);
        self.q_selected = 0;
        self.recompute();
        self.set_status(format!("Sorted by {}", self.sort.summary()));
    }

    /// Undo the live preview if the sort popup is cancelled.
    fn restore_sort(&mut self, original: SortSpec) {
        if self.sort.column != original.column || self.sort.desc != original.desc {
            self.sort = original;
            self.hidden_columns.retain(|c| *c != self.sort.column);
            self.q_selected = 0;
            self.recompute();
            self.set_status(format!("Sort reverted to {}", self.sort.summary()));
        }
    }

    fn copy_payload(&self) -> Option<(String, &'static str)> {
        match self.tab {
            Tab::Queries => self
                .rows
                .get(self.q_selected)
                .filter(|row| !row.query.trim().is_empty())
                .map(|row| (row.query.clone(), "query")),
            Tab::Sessions => self
                .sessions
                .get(self.s_selected)
                .and_then(|row| row.query.as_deref())
                .filter(|query| !query.trim().is_empty())
                .map(|query| (query.to_string(), "session statement")),
            Tab::Views => None,
        }
    }

    #[cfg(test)]
    fn copy_detail_payload(&self, popup: &Popup) -> Option<(String, &'static str)> {
        match popup {
            Popup::Detail {
                plan_query: Some(row),
                ..
            } => Some((row.query.clone(), "query")),
            Popup::Detail { doc, .. } => {
                if doc.is_empty() {
                    None
                } else {
                    let label = if self.detail_back.is_some() {
                        "plan text"
                    } else {
                        "detail text"
                    };
                    Some((doc.text(), label))
                }
            }
            Popup::Error { body, .. } => Some((body.clone(), "error text")),
            _ => None,
        }
    }

    fn copy_text(&mut self, text: &str, label: &str) {
        if text.trim().is_empty() {
            self.set_status(format!("No {label} to copy"));
            return;
        }
        match clipboard::copy(text) {
            Ok(clipboard::CopyOutcome::Native) => {
                self.set_status(format!("Copied {label} to clipboard"));
            }
            Ok(clipboard::CopyOutcome::Terminal) => {
                if cfg!(target_os = "linux") {
                    self.set_status(format!(
                        "Copied {label} via OSC 52; if paste is empty, install wl-clipboard or xclip"
                    ));
                } else {
                    self.set_status(format!("Copied {label} via terminal clipboard (OSC 52)"));
                }
            }
            Err(error) => self.set_error(format!("Copy failed: {error:#}")),
        }
    }

    fn copy_current(&mut self) {
        match self.tab {
            Tab::Views => self.set_status("No query text to copy on Saved views"),
            _ => match self.copy_payload() {
                Some((text, label)) => self.copy_text(&text, label),
                None => self.set_status("Nothing to copy"),
            },
        }
    }

    #[cfg(test)]
    pub fn copy_payload_for_test(&self) -> Option<(String, &'static str)> {
        match &self.popup {
            Some(popup) => self.copy_detail_payload(popup),
            None => self.copy_payload(),
        }
    }

    /// `Y` copies the complete rendered detail body (metrics, diagnosis,
    /// schema and SQL), unlike `y`, which copies only the SQL for a query
    /// detail. Kept separate from the key handler so tests do not touch the
    /// real clipboard.
    #[cfg(test)]
    pub fn copy_full_payload_for_test(&self) -> Option<(String, &'static str)> {
        match &self.popup {
            Some(Popup::Detail { doc, .. }) if !doc.is_empty() => {
                let label = if self.detail_back.is_some() {
                    "plan text"
                } else {
                    "detail text"
                };
                Some((doc.text(), label))
            }
            _ => None,
        }
    }

    /// Persist the effective settings plus the current UI sort, auto-refresh
    /// state and tab to the active TOML file.
    fn save_settings(&mut self) -> bool {
        let values = config::PersistedSettings {
            refresh_enabled: self.auto_refresh,
            refresh_secs: self.refresh_secs,
            sort: self.sort,
            column_labels: self.column_labels,
            sticky_columns: self.sticky_columns.clone(),
            hidden_columns: self.hidden_columns.clone(),
            column_weights: self.column_weights.clone(),
            max_rows: self.max_rows,
            store_path: self.store.path().to_path_buf(),
            startup_tab: self.tab,
            explain_query_position: self.explain_query_position,
        };
        match config::write_settings(&self.config_path, &values) {
            Ok(path) => {
                self.set_status(format!("Settings saved to {}", path.display()));
                true
            }
            Err(e) => {
                self.error_popup("Could not save settings", &e);
                false
            }
        }
    }

    fn reset_settings(&mut self, path: &PathBuf) {
        match config::write_default_settings(path) {
            Ok(path) => self.set_status(format!(
                "Settings reset to defaults at {} (restart to apply)",
                path.display()
            )),
            Err(e) => self.error_popup("Could not reset settings", &e),
        }
    }

    pub fn is_plan_popup(&self) -> bool {
        self.detail_back.is_some()
    }

    #[cfg(test)]
    pub fn has_cached_explain(&self) -> bool {
        self.explain_cache.is_some()
    }

    /// Cached columns and indexes for the tables referenced by a query, plus a
    /// note for the detail. Tables missing from the cache are requested from
    /// the worker; `finish_schemas` refreshes the open detail when they
    /// arrive. Only the first few tables are inspected to bound latency.
    fn table_schemas_for(&mut self, row: &QueryRow) -> (Vec<TableSchema>, Option<String>) {
        let default_schema = if self.profile.engine == Some(Engine::Postgres) {
            // PostgreSQL resolves unqualified names through search_path.
            None
        } else {
            row.schema.clone().or_else(|| row.database.clone())
        };
        let limited: Vec<String> = row.tables.iter().take(MAX_DETAIL_TABLES).cloned().collect();
        let missing: Vec<String> = limited
            .iter()
            .filter(|t| {
                !self
                    .schema_cache
                    .contains_key(&(default_schema.clone(), (*t).clone()))
            })
            .cloned()
            .collect();

        let note = (row.tables.len() > MAX_DETAIL_TABLES).then(|| {
            format!(
                "Only the first {MAX_DETAIL_TABLES} of {} referenced tables are inspected.",
                row.tables.len()
            )
        });
        let schemas = self.cached_schemas(&limited, &default_schema);
        if missing.is_empty() {
            return (schemas, note);
        }
        let id = self.db.send(DbRequest::Schemas {
            tables: missing.clone(),
            default_schema: default_schema.clone(),
        });
        self.pending.schemas = Some(SchemaRequest {
            id,
            seq: self.detail_seq,
            row: row.clone(),
            default_schema,
            tables: missing,
            note,
        });
        (schemas, Some("Loading table metadata…".to_string()))
    }

    fn cached_schemas(
        &self,
        tables: &[String],
        default_schema: &Option<String>,
    ) -> Vec<TableSchema> {
        tables
            .iter()
            .filter_map(|t| {
                self.schema_cache
                    .get(&(default_schema.clone(), t.clone()))
                    .cloned()
            })
            .collect()
    }

    /// Cache fetched table metadata and, if the query detail that asked is
    /// still open (possibly behind its EXPLAIN popup), rebuild its lines.
    fn finish_schemas(&mut self, request: SchemaRequest, result: anyhow::Result<DbPayload>) {
        let mut note = request.note;
        match result {
            Ok(DbPayload::Schemas(schemas)) => {
                for (requested, schema) in request.tables.iter().zip(schemas) {
                    self.schema_cache
                        .insert((request.default_schema.clone(), requested.clone()), schema);
                }
            }
            Ok(_) => unreachable!("schemas request answered with another payload"),
            Err(e) => note = Some(format!("Table metadata unavailable: {e:#}")),
        }
        if request.seq != self.detail_seq {
            return;
        }
        let limited: Vec<String> = request
            .row
            .tables
            .iter()
            .take(MAX_DETAIL_TABLES)
            .cloned()
            .collect();
        let schemas = self.cached_schemas(&limited, &request.default_schema);
        let rebuilt = detail::query_detail(
            &request.row,
            &schemas,
            note.as_deref(),
            self.profile.metrics,
        );
        let target = match self.detail_back.as_deref_mut() {
            Some(back) => Some(back),
            None => self.popup.as_mut(),
        };
        if let Some(Popup::Detail {
            doc,
            plan_query: Some(_),
            ..
        }) = target
        {
            *doc = rebuilt;
        }
    }

    // ---------------------------------------------------------------- input

    /// Mouse-wheel scrolling for the scrollable modals. Keyboard scrolling is
    /// handled by `handle_key`; this only reacts to wheel up/down. Returns true
    /// only when the visible state changed, so the event loop can skip redraws
    /// for motion events.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        if self.popup.is_none() {
            let delta = match mouse.kind {
                MouseEventKind::ScrollUp => -3,
                MouseEventKind::ScrollDown => 3,
                _ => return false,
            };
            if self.current_len() == 0 {
                return false;
            }
            let before = self.current_selection();
            self.move_selection(delta);
            return self.current_selection() != before;
        }
        let Some(popup) = self.popup.take() else {
            return false;
        };
        let mut changed = false;
        let popup = match popup {
            Popup::Detail {
                doc,
                mut scroll,
                plan_query,
            } => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        scroll = scroll.saturating_sub(3);
                        changed = true;
                    }
                    MouseEventKind::ScrollDown => {
                        scroll = scroll.saturating_add(3);
                        changed = true;
                    }
                    _ => {}
                }
                Popup::Detail {
                    doc,
                    scroll,
                    plan_query,
                }
            }
            Popup::Help { mut scroll } => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        scroll = scroll.saturating_sub(3);
                        changed = true;
                    }
                    MouseEventKind::ScrollDown => {
                        scroll = scroll.saturating_add(3);
                        changed = true;
                    }
                    _ => {}
                }
                Popup::Help { scroll }
            }
            other => other,
        };
        self.popup = Some(popup);
        changed
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != crossterm::event::KeyEventKind::Press
            && key.kind != crossterm::event::KeyEventKind::Repeat
        {
            return;
        }
        if let Some(popup) = self.popup.take() {
            if let Some(p) = self.handle_popup_key(popup, key) {
                self.popup = Some(p);
            }
            return;
        }
        self.handle_main_key(key);
    }

    fn handle_main_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            self.quit = true;
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('s')) {
            if self.tab == Tab::Sessions {
                self.set_status("Switch to Queries to save filter views");
            } else {
                self.popup = Some(Popup::SaveView {
                    name: String::new(),
                });
            }
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('w')) {
            self.popup = Some(Popup::ConfirmResetSettings {
                path: self.config_path.clone(),
            });
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') | KeyCode::F(1) => self.popup = Some(Popup::Help { scroll: 0 }),
            KeyCode::Tab => {
                let t = self.tab.next();
                self.switch_tab(t);
            }
            KeyCode::BackTab => {
                let t = self.tab.prev();
                self.switch_tab(t);
            }
            KeyCode::Char('1') => self.switch_tab(Tab::Queries),
            KeyCode::Char('2') => self.switch_tab(Tab::Sessions),
            KeyCode::Char('3') => self.switch_tab(Tab::Views),
            KeyCode::Char('r') => self.refresh_current(),
            KeyCode::Char('R') => {
                self.schema_cache.clear();
                self.reload_views();
                self.refresh_queries();
                self.refresh_sessions();
            }
            KeyCode::Char('A') => self.toggle_auto_refresh(),
            KeyCode::Char('I') => {
                self.popup = Some(Popup::RefreshInterval {
                    value: self.refresh_secs.to_string(),
                    error: None,
                });
            }
            KeyCode::Char('W') => {
                self.save_settings();
            }
            KeyCode::Char('y') => self.copy_current(),
            KeyCode::Char('L') if self.tab == Tab::Queries => self.toggle_column_labels(),
            KeyCode::Char('s') if self.tab == Tab::Queries => self.open_sort(),
            KeyCode::Char('f') if self.tab == Tab::Queries => self.open_filter(),
            KeyCode::Char('c') if self.tab == Tab::Queries => {
                self.filter = FilterSet::default();
                self.q_selected = 0;
                self.recompute();
                self.set_status("Filters cleared");
            }
            KeyCode::Enter => {
                if self.tab == Tab::Views {
                    self.apply_view(self.v_selected);
                } else {
                    self.open_detail();
                }
            }
            KeyCode::Char('d') if self.tab == Tab::Views => {
                let target = self
                    .views
                    .get(self.v_selected)
                    .and_then(|v| v.id.map(|id| (id, v.name.clone())));
                if let Some((id, name)) = target {
                    self.popup = Some(Popup::ConfirmDelete { id, name });
                }
            }
            KeyCode::Char('e') if self.tab == Tab::Views => {
                self.popup = Some(Popup::Path {
                    action: PathAction::ExportSelected,
                    value: suggest_export_path(false),
                });
            }
            KeyCode::Char('E') if self.tab == Tab::Views => {
                self.popup = Some(Popup::Path {
                    action: PathAction::ExportAll,
                    value: suggest_export_path(true),
                });
            }
            KeyCode::Char('i') if self.tab == Tab::Views => {
                self.popup = Some(Popup::Path {
                    action: PathAction::Import,
                    value: String::new(),
                });
            }
            KeyCode::Char('n') if self.tab == Tab::Views => {
                self.popup = Some(Popup::SaveView {
                    name: String::new(),
                });
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home | KeyCode::Char('g') => self.select_edge(false),
            KeyCode::End | KeyCode::Char('G') => self.select_edge(true),
            KeyCode::Left if self.tab == Tab::Queries => self.move_column_window(-1),
            KeyCode::Right if self.tab == Tab::Queries => self.move_column_window(1),
            _ => {}
        }
    }

    fn handle_popup_key(&mut self, popup: Popup, key: KeyEvent) -> Option<Popup> {
        match popup {
            Popup::Help { mut scroll } => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('?') => None,
                KeyCode::Down | KeyCode::Char('j') => {
                    scroll = scroll.saturating_add(1);
                    Some(Popup::Help { scroll })
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    scroll = scroll.saturating_sub(1);
                    Some(Popup::Help { scroll })
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    scroll = scroll.saturating_add(15);
                    Some(Popup::Help { scroll })
                }
                KeyCode::PageUp => {
                    scroll = scroll.saturating_sub(15);
                    Some(Popup::Help { scroll })
                }
                KeyCode::Home | KeyCode::Char('g') => Some(Popup::Help { scroll: 0 }),
                // Settings shortcuts stay available in read-only popups.
                KeyCode::Char('A') => {
                    self.toggle_auto_refresh();
                    Some(Popup::Help { scroll })
                }
                KeyCode::Char('W') => {
                    if self.save_settings() {
                        Some(Popup::Help { scroll })
                    } else {
                        None
                    }
                }
                _ => Some(Popup::Help { scroll }),
            },
            Popup::Error { title, body } => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => None,
                KeyCode::Char('y') => {
                    self.copy_text(&body, "error text");
                    Some(Popup::Error { title, body })
                }
                KeyCode::Char('A') => {
                    self.toggle_auto_refresh();
                    Some(Popup::Error { title, body })
                }
                KeyCode::Char('W') => {
                    if self.save_settings() {
                        Some(Popup::Error { title, body })
                    } else {
                        None
                    }
                }
                _ => Some(Popup::Error { title, body }),
            },
            Popup::Sort {
                mut selected,
                mut direction,
                original,
                mut columns,
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.restore_sort(original);
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = selected.saturating_sub(1);
                    // Moving the highlight only picks the row to pin or hide;
                    // the column chosen with `d` stays the sort column.
                    direction = None;
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    selected = (selected + 1).min(columns.len().saturating_sub(1));
                    direction = None;
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Enter => {
                    self.apply_sort_column(columns[selected], direction, true);
                    None
                }
                KeyCode::Char(' ') => {
                    let column = columns[selected];
                    self.toggle_sticky(column);
                    columns = self.sort_popup_columns();
                    selected = columns
                        .iter()
                        .position(|candidate| *candidate == column)
                        .unwrap_or(selected);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('h') => {
                    self.toggle_hide(columns[selected]);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char(digit @ '0'..='9') => {
                    let column = columns[selected];
                    self.set_column_weight(column, digit.to_digit(10).unwrap_or(0) as i32);
                    columns = self.sort_popup_columns();
                    selected = columns
                        .iter()
                        .position(|candidate| *candidate == column)
                        .unwrap_or(selected);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('+') | KeyCode::Char('=') => {
                    let column = columns[selected];
                    self.adjust_column_weight(column, 1);
                    columns = self.sort_popup_columns();
                    selected = columns
                        .iter()
                        .position(|candidate| *candidate == column)
                        .unwrap_or(selected);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('-') | KeyCode::Char('_') => {
                    let column = columns[selected];
                    self.adjust_column_weight(column, -1);
                    columns = self.sort_popup_columns();
                    selected = columns
                        .iter()
                        .position(|candidate| *candidate == column)
                        .unwrap_or(selected);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('H') => {
                    self.toggle_all_hidden();
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('A') => {
                    self.toggle_auto_refresh();
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('L') => {
                    self.toggle_column_labels();
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                KeyCode::Char('W') => {
                    // Apply the highlighted column and pending direction first
                    // so "save" cannot lose a pending sort choice, then persist
                    // everything at once. Saving does not flip the active
                    // column's direction when no pending direction was chosen.
                    self.apply_sort_column(columns[selected], direction, false);
                    self.save_settings();
                    None
                }
                KeyCode::Char('d') => {
                    let col = columns[selected];
                    let current = direction.unwrap_or_else(|| {
                        if col == self.sort.column {
                            self.sort.desc
                        } else {
                            default_sort_desc(col)
                        }
                    });
                    direction = Some(!current);
                    // Live preview: reorder the table behind the popup so the
                    // direction change is visible before Enter/W commits it.
                    self.apply_sort_column(col, direction, true);
                    columns = self.sort_popup_columns();
                    selected = columns
                        .iter()
                        .position(|candidate| *candidate == col)
                        .unwrap_or(selected);
                    Some(Popup::Sort {
                        selected,
                        direction,
                        original,
                        columns,
                    })
                }
                _ => Some(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                }),
            },
            Popup::Filter(mut form) => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    self.apply_filter(*form);
                    None
                }
                KeyCode::Up | KeyCode::BackTab => {
                    form.selected = form.selected.saturating_sub(1);
                    form.error = None;
                    Some(Popup::Filter(form))
                }
                KeyCode::Down | KeyCode::Tab => {
                    form.selected = (form.selected + 1).min(FILTER_FIELDS.len() - 1);
                    form.error = None;
                    Some(Popup::Filter(form))
                }
                KeyCode::Char(' ') if FilterForm::is_toggle(form.selected) => {
                    form.toggle(form.selected);
                    Some(Popup::Filter(form))
                }
                KeyCode::Backspace => {
                    if let Some(text) = form.text_mut(form.selected) {
                        text.pop();
                    }
                    form.error = None;
                    Some(Popup::Filter(form))
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !FilterForm::is_toggle(form.selected) =>
                {
                    if let Some(text) = form.text_mut(form.selected) {
                        text.push(c);
                    }
                    form.error = None;
                    Some(Popup::Filter(form))
                }
                _ => Some(Popup::Filter(form)),
            },
            Popup::SaveView { mut name } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    let name = name.trim().to_string();
                    if name.is_empty() {
                        self.set_error("A view name is required");
                        Some(Popup::SaveView { name })
                    } else if self.store.find_by_name(&name).ok().flatten().is_some() {
                        Some(Popup::ConfirmOverwrite { name })
                    } else {
                        self.save_view(&name);
                        None
                    }
                }
                KeyCode::Backspace => {
                    name.pop();
                    Some(Popup::SaveView { name })
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    name.push(c);
                    Some(Popup::SaveView { name })
                }
                _ => Some(Popup::SaveView { name }),
            },
            Popup::ConfirmOverwrite { name } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.save_view(&name);
                    None
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.set_status("Save cancelled");
                    None
                }
                _ => Some(Popup::ConfirmOverwrite { name }),
            },
            Popup::ConfirmDelete { id, name } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.delete_view(id);
                    None
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.set_status("Delete cancelled");
                    None
                }
                _ => Some(Popup::ConfirmDelete { id, name }),
            },
            Popup::ConfirmResetSettings { path } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.reset_settings(&path);
                    None
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.set_status("Settings reset cancelled");
                    None
                }
                _ => Some(Popup::ConfirmResetSettings { path }),
            },
            Popup::RefreshInterval {
                mut value,
                mut error,
            } => match key.code {
                KeyCode::Esc => {
                    self.set_status("Refresh interval unchanged");
                    None
                }
                KeyCode::Enter => match parse_refresh_interval(&value) {
                    Ok(secs) => {
                        self.set_refresh_interval(secs);
                        None
                    }
                    Err(msg) => {
                        error = Some(msg);
                        Some(Popup::RefreshInterval { value, error })
                    }
                },
                KeyCode::Char('W') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    match parse_refresh_interval(&value) {
                        Ok(secs) => {
                            self.set_refresh_interval(secs);
                            self.save_settings();
                            None
                        }
                        Err(msg) => {
                            error = Some(msg);
                            Some(Popup::RefreshInterval { value, error })
                        }
                    }
                }
                KeyCode::Backspace => {
                    value.pop();
                    error = None;
                    Some(Popup::RefreshInterval { value, error })
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    value.clear();
                    error = None;
                    Some(Popup::RefreshInterval { value, error })
                }
                KeyCode::Char(c)
                    if c.is_ascii_digit() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    value.push(c);
                    error = None;
                    Some(Popup::RefreshInterval { value, error })
                }
                _ => Some(Popup::RefreshInterval { value, error }),
            },
            Popup::Path { action, mut value } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    let path = value.trim().to_string();
                    if path.is_empty() {
                        self.set_error("A file path is required");
                        return Some(Popup::Path { action, value });
                    }
                    match action {
                        PathAction::Import => self.import_views(&path),
                        PathAction::ExportSelected => {
                            if let Some(view) = self.views.get(self.v_selected).cloned() {
                                self.export_views(&path, &[view]);
                            } else {
                                self.set_status("No saved view selected to export");
                            }
                        }
                        PathAction::ExportAll => {
                            let views = self.views.clone();
                            self.export_views(&path, &views);
                        }
                    }
                    None
                }
                KeyCode::Backspace => {
                    value.pop();
                    Some(Popup::Path { action, value })
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    value.push(c);
                    Some(Popup::Path { action, value })
                }
                _ => Some(Popup::Path { action, value }),
            },
            Popup::Detail {
                doc,
                mut scroll,
                plan_query,
            } => {
                // Esc/Enter/q in the EXPLAIN popup goes back to the query
                // detail. Closing the detail itself discards the plan cache.
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                    if let Some(back) = self.detail_back.take() {
                        if let Some(cache) = self.explain_cache.as_mut() {
                            cache.plan_scroll = scroll;
                        }
                        self.popup = Some(*back);
                        return None;
                    }
                    self.explain_cache = None;
                    self.pending.explain = None;
                    return None;
                }

                if matches!(key.code, KeyCode::Char('x'))
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    if self.detail_back.is_some() {
                        self.set_status("Already showing the cached EXPLAIN plan; Esc goes back");
                        return Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        });
                    }
                    if let Some(row) = plan_query.as_deref().cloned() {
                        let original = Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        };
                        self.open_plan_from_detail(original, row);
                        return None;
                    }
                    self.set_status("EXPLAIN is only available for query details");
                }
                // Do not cap against logical lines: long plan lines wrap, and
                // the renderer clamps the offset to the wrapped height.
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => None,
                    KeyCode::Char('y') => {
                        let label = if plan_query.is_some() {
                            "query"
                        } else if self.detail_back.is_some() {
                            "plan text"
                        } else {
                            "detail text"
                        };
                        let text = plan_query
                            .as_deref()
                            .map(|row| row.query.clone())
                            .unwrap_or_else(|| doc.text());
                        self.copy_text(&text, label);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::Char('Y') => {
                        let label = if self.detail_back.is_some() {
                            "plan text"
                        } else {
                            "detail text"
                        };
                        self.copy_text(&doc.text(), label);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        scroll = scroll.saturating_add(1);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        scroll = scroll.saturating_sub(1);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        scroll = scroll.saturating_add(15);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::PageUp => {
                        scroll = scroll.saturating_sub(15);
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::Home | KeyCode::Char('g') => Some(Popup::Detail {
                        doc,
                        scroll: 0,
                        plan_query,
                    }),
                    KeyCode::End | KeyCode::Char('G') => Some(Popup::Detail {
                        doc,
                        scroll: u16::MAX,
                        plan_query,
                    }),
                    // Settings shortcuts stay available while inspecting a
                    // detail or plan.
                    KeyCode::Char('A') => {
                        self.toggle_auto_refresh();
                        Some(Popup::Detail {
                            doc,
                            scroll,
                            plan_query,
                        })
                    }
                    KeyCode::Char('W') => {
                        if self.save_settings() {
                            Some(Popup::Detail {
                                doc,
                                scroll,
                                plan_query,
                            })
                        } else {
                            None
                        }
                    }
                    _ => Some(Popup::Detail {
                        doc,
                        scroll,
                        plan_query,
                    }),
                }
            }
        }
    }

    /// Called from the event loop when no event arrived. Triggers periodic
    /// refresh, but never while a modal window is open.
    pub fn tick(&mut self) -> bool {
        if self.quit || !self.auto_refresh || self.popup.is_some() || self.refresh_secs == 0 {
            return false;
        }
        if matches!(self.tab, Tab::Queries | Tab::Sessions)
            && self.last_fetch.elapsed() >= Duration::from_secs(self.refresh_secs)
        {
            self.refresh_current();
            return true;
        }
        false
    }
}

fn parse_refresh_interval(value: &str) -> Result<u64, String> {
    let secs = value
        .trim()
        .parse::<u64>()
        .map_err(|_| "Enter a whole number of seconds".to_string())?;
    if secs == 0 {
        Err("Enter at least 1 second; press A to turn auto-refresh off".to_string())
    } else {
        Ok(secs)
    }
}

fn suggest_export_path(all: bool) -> String {
    format!("db_tools_views{}.json", if all { "_all" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_form_parses_numbers() {
        let mut form = FilterForm::from_filter(&FilterSet::default());
        form.min_calls = "1 200".into();
        form.min_mean_ms = "3.5".into();
        let f = form.to_filter().unwrap();
        assert_eq!(f.min_calls, Some(1200));
        assert_eq!(f.min_mean_ms, Some(3.5));
    }

    #[test]
    fn filter_form_rejects_bad_numbers() {
        let mut form = FilterForm::from_filter(&FilterSet::default());
        form.min_calls = "many".into();
        assert!(form.to_filter().is_err());
    }
}
