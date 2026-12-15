//! Query performance history: TUI recording, watch toggles, background plan
//! checks, History tab state, and the interactive History / Timeline popup.

use super::*;
use crate::detail;
use crate::store::{PlanRecordOutcome, QueryHistory};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qprof_core::history::{DigestIdentity, HistoryMetric, TimeRange};
use qprof_core::model::{PlanReport, QueryRow};
use qprof_db::worker::{DbPayload, DbRequest};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPanel {
    Plans,
    Segments,
}

/// Interactive state for the Query History & Graph modal (`Popup::History`).
#[derive(Debug, Clone)]
pub struct HistoryViewState {
    pub query_id: i64,
    pub history: QueryHistory,
    pub metrics: Vec<HistoryMetric>,
    pub metric_idx: usize,
    pub range: TimeRange,
    pub panel: HistoryPanel,
    pub plan_selected: usize,
    pub segment_selected: usize,
    /// Matching live row (when present in the current Queries snapshot), used
    /// to trigger an on-demand live EXPLAIN check from inside the modal.
    pub live_row: Option<QueryRow>,
}

impl HistoryViewState {
    pub fn active_metric(&self) -> HistoryMetric {
        self.metrics
            .get(self.metric_idx)
            .copied()
            .unwrap_or(HistoryMetric::MeanLatency)
    }

    pub fn clamp_selections(&mut self) {
        self.plan_selected = self
            .plan_selected
            .min(self.history.plans.len().saturating_sub(1));
        self.segment_selected = self
            .segment_selected
            .min(self.history.segments.len().saturating_sub(1));
    }
}

impl App {
    pub fn reload_history_summaries(&mut self) -> bool {
        let Some(target_id) = self.history.target_id else {
            return true;
        };
        match self.store.list_summaries(target_id) {
            Ok(items) => {
                self.history.watched_digests = items
                    .iter()
                    .filter(|item| item.watched)
                    .map(|item| item.identity.clone())
                    .collect();
                self.history.items = items;
                self.history.clamp_selection();
                true
            }
            Err(e) => {
                self.set_error(format!("History load error: {e:#}"));
                false
            }
        }
    }

    pub fn is_row_watched(&self, row: &QueryRow) -> bool {
        self.history.is_row_watched(row)
    }

    /// Persist freshly fetched query counters into the coalesced history store
    /// (throttled to `history.settings.interval_secs`), and queue background
    /// EXPLAIN checks for watched queries that changed or are due. Returns an
    /// error message when persistence fails so callers do not clobber it.
    pub(super) fn record_queries_for_history(&mut self) -> Option<String> {
        let target_id = self.history.target_id?;
        if !self.history.settings.enabled || self.queries.all.is_empty() {
            return None;
        }
        let now_mono = self.ports.clock.monotonic();
        let interval = Duration::from_secs(self.history.settings.interval_secs.max(1));
        if let Some(last) = self.history.last_record
            && now_mono.saturating_duration_since(last) < interval
        {
            return None;
        }
        let now_ts = self.ports.clock.utc().timestamp();
        let plan_check_secs = self.history.settings.plan_check_secs.max(1) as i64;
        match self.store.record_refresh(
            target_id,
            &self.queries.all,
            now_ts,
            plan_check_secs,
        ) {
            Ok(res) => {
                self.history.last_record = Some(now_mono);
                for (query_id, row_idx, _priority) in res.plan_check_candidates {
                    if let Some(row) = self.queries.all.get(row_idx) {
                        self.enqueue_history_plan_check(query_id, row.clone());
                    }
                }
                self.pump_history_plan_queue();
                if self.tab == Tab::History {
                    self.reload_history_summaries();
                }
                self.refresh_open_history_popup();
                None
            }
            Err(e) => Some(format!("History write failed: {e:#}")),
        }
    }

    /// Record a plan captured during an interactive EXPLAIN (`x`) so the user
    /// gets automatic plan-change detection with zero extra server round-trips.
    pub(super) fn record_interactive_plan(
        &mut self,
        row: &QueryRow,
        report: &PlanReport,
    ) -> Result<Option<String>, String> {
        let Some(target_id) = self.history.target_id else {
            return Ok(None);
        };
        let Some(signature) = report.signature.as_ref() else {
            return Ok(None);
        };
        let now_ts = self.ports.clock.utc().timestamp();
        let query_id = self
            .store
            .ensure_query(target_id, row, now_ts)
            .map_err(|e| format!("Saving plan failed: {e:#}"))?;
        let rendered = report.lines.join("\n");
        let outcome = self
            .store
            .record_plan(query_id, signature, report.plan_source, &rendered, now_ts)
            .map_err(|e| format!("Saving plan failed: {e:#}"))?;
        if self.tab == Tab::History {
            self.reload_history_summaries();
        }
        self.refresh_open_history_popup();
        match outcome {
            PlanRecordOutcome::Changed(v) => Ok(Some(format!(
                "Plan change detected: {}",
                if v.diff_summary.is_empty() {
                    v.summary
                } else {
                    v.diff_summary
                }
            ))),
            PlanRecordOutcome::Initial => Ok(Some("Initial plan baseline recorded".to_string())),
            PlanRecordOutcome::Unchanged => Ok(None),
        }
    }

    pub(super) fn enqueue_history_plan_check(&mut self, query_id: i64, row: QueryRow) {
        if self.pending.history_plan.is_some_and(|(_, qid)| qid == query_id) {
            return;
        }
        if self
            .history
            .pending_plan_queue
            .iter()
            .any(|(qid, _)| *qid == query_id)
        {
            return;
        }
        self.history.pending_plan_queue.push_back((query_id, row));
    }

    pub(super) fn pump_history_plan_queue(&mut self) {
        if self.pending.history_plan.is_some() {
            return;
        }
        if let Some((query_id, row)) = self.history.pending_plan_queue.pop_front() {
            let id = self.db.send(DbRequest::ExplainForHistory(Box::new(row)));
            self.pending.history_plan = Some((id, query_id));
        }
    }

    pub(super) fn finish_history_plan(
        &mut self,
        query_id: i64,
        result: anyhow::Result<DbPayload>,
    ) {
        let now_ts = self.ports.clock.utc().timestamp();
        match result {
            Ok(DbPayload::HistoryPlan(report)) => {
                if let Some(sig) = report.signature.as_ref() {
                    let rendered = report.lines.join("\n");
                    match self.store.record_plan(
                        query_id,
                        sig,
                        report.plan_source,
                        &rendered,
                        now_ts,
                    ) {
                        Ok(PlanRecordOutcome::Changed(v)) => {
                            let detail = if v.diff_summary.is_empty() {
                                v.summary
                            } else {
                                v.diff_summary
                            };
                            self.set_status(format!("Plan change recorded: {detail}"));
                        }
                        Ok(PlanRecordOutcome::Initial) => {
                            self.set_status("Plan baseline recorded in history");
                        }
                        Ok(PlanRecordOutcome::Unchanged) => {
                            if matches!(self.modal.active, Some(Popup::History(_))) {
                                self.set_status("Plan checked — structure unchanged");
                            }
                        }
                        Err(e) => self.set_error(format!("Saving plan failed: {e:#}")),
                    }
                    if self.tab == Tab::History {
                        self.reload_history_summaries();
                    }
                    self.refresh_open_history_popup();
                } else if matches!(self.modal.active, Some(Popup::History(_))) {
                    self.set_status("EXPLAIN returned no JSON plan signature");
                }
            }
            Ok(_) => unreachable!("history plan request answered with another payload"),
            Err(e) => {
                // Only surface background EXPLAIN errors prominently when the
                // user is actively viewing History; otherwise keep browsing quiet.
                if matches!(self.modal.active, Some(Popup::History(_))) || self.tab == Tab::History
                {
                    self.set_error(format!("Plan check failed: {e:#}"));
                }
            }
        }
        self.pump_history_plan_queue();
    }

    /// Toggle Watch status on the currently selected query (Queries or History tab).
    pub(super) fn toggle_watch_selected(&mut self) {
        let now_ts = self.ports.clock.utc().timestamp();
        match self.tab {
            Tab::Queries => {
                let Some(row) = self.queries.selected_row().cloned() else {
                    return;
                };
                self.toggle_watch_row(&row, now_ts);
            }
            Tab::History => {
                let Some(item) = self.history.items.get(self.history.selected).cloned() else {
                    return;
                };
                let next = !item.watched;
                match self
                    .store
                    .set_watched_by_id(item.query_id, next, now_ts)
                {
                    Ok(()) => {
                        let reloaded = self.reload_history_summaries();
                        if next {
                            if let Some(row) = self.find_live_row(&item.identity) {
                                self.enqueue_history_plan_check(item.query_id, row);
                                self.pump_history_plan_queue();
                            }
                            if reloaded {
                                self.set_status("Watching query (metrics + plan changes tracked)");
                            }
                        } else if reloaded {
                            self.set_status("Stopped watching query (stored history kept)");
                        }
                    }
                    Err(e) => self.set_error(format!("Could not update watch: {e:#}")),
                }
            }
            _ => {}
        }
    }

    pub(super) fn toggle_watch_row(&mut self, row: &QueryRow, now_ts: i64) -> Option<bool> {
        let Some(target_id) = self.history.target_id else {
            self.set_error("History store is unavailable for this session");
            return None;
        };
        let next = !self.is_row_watched(row);
        match self.store.set_watched(target_id, row, next, now_ts) {
            Ok(query_id) => {
                let reloaded = self.reload_history_summaries();
                if next {
                    self.enqueue_history_plan_check(query_id, row.clone());
                    self.pump_history_plan_queue();
                    if reloaded {
                        self.set_status(
                            "Watching query ★ (tracking metric changes & EXPLAIN plan versions)",
                        );
                    }
                } else if reloaded {
                    self.set_status("Stopped watching query (existing history kept)");
                }
                Some(next)
            }
            Err(e) => {
                self.set_error(format!("Could not update watch: {e:#}"));
                None
            }
        }
    }

    /// Open the interactive History / Timeline modal for the selected query.
    pub(super) fn open_history_for_selected(&mut self) {
        match self.tab {
            Tab::Queries => {
                let Some(row) = self.queries.selected_row().cloned() else {
                    return;
                };
                self.open_history_for_row(&row, None);
            }
            Tab::History => {
                let Some(item) = self.history.items.get(self.history.selected).cloned() else {
                    return;
                };
                let live_row = self.find_live_row(&item.identity);
                self.open_history_by_id(item.query_id, live_row, None);
            }
            _ => {}
        }
    }

    pub(super) fn open_history_for_row(&mut self, row: &QueryRow, back: Option<Popup>) {
        let Some(target_id) = self.history.target_id else {
            self.set_error("History store is unavailable for this session");
            return;
        };
        let now_ts = self.ports.clock.utc().timestamp();
        match self.store.ensure_query(target_id, row, now_ts) {
            Ok(query_id) => self.open_history_by_id(query_id, Some(row.clone()), back),
            Err(e) => self.set_error(format!("Could not open history: {e:#}")),
        }
    }

    pub(super) fn open_history_by_id(
        &mut self,
        query_id: i64,
        live_row: Option<QueryRow>,
        back: Option<Popup>,
    ) {
        let range = TimeRange::All;
        match self.store.load_history(query_id, None) {
            Ok(Some(history)) => {
                let metrics = HistoryMetric::available_for(self.profile.metrics);
                let panel = if history.plans.is_empty() && !history.segments.is_empty() {
                    HistoryPanel::Segments
                } else {
                    HistoryPanel::Plans
                };
                let plan_selected = history.plans.len().saturating_sub(1);
                let segment_selected = history.segments.len().saturating_sub(1);
                self.modal.history_back = back.map(Box::new);
                self.modal.active = Some(Popup::History(Box::new(HistoryViewState {
                    query_id,
                    history,
                    metrics,
                    metric_idx: 0,
                    range,
                    panel,
                    plan_selected,
                    segment_selected,
                    live_row,
                })));
            }
            Ok(None) => self.set_status("No history found for this query"),
            Err(e) => self.set_error(format!("Could not load history: {e:#}")),
        }
    }

    pub(super) fn find_live_row(&self, identity: &DigestIdentity) -> Option<QueryRow> {
        self.queries
            .all
            .iter()
            .find(|r| identity.matches_row(r))
            .cloned()
    }

    /// Reload data inside an open `Popup::History` (e.g. after a new refresh or
    /// background plan check finishes).
    fn refresh_open_history_popup(&mut self) {
        let Some(Popup::History(state)) = self.modal.active.as_mut() else {
            return;
        };
        let now_ts = self.ports.clock.utc().timestamp();
        let since = state.range.since_ts(now_ts);
        if let Ok(Some(history)) = self.store.load_history(state.query_id, since) {
            state.history = history;
            state.clamp_selections();
        }
    }

    pub(super) fn trigger_plan_check_on_history_tab(&mut self) {
        let Some(item) = self.history.items.get(self.history.selected).cloned() else {
            return;
        };
        if let Some(row) = self.find_live_row(&item.identity) {
            self.enqueue_history_plan_check(item.query_id, row);
            self.pump_history_plan_queue();
            self.set_status("Checking live EXPLAIN plan…");
        } else {
            self.set_status("Query is not in the current live snapshot; refresh Queries first");
        }
    }

    pub(super) fn delete_history_entry(&mut self, query_id: i64) {
        match self.store.delete_query_history(query_id) {
            Ok(()) => {
                if self.reload_history_summaries() {
                    self.set_status("Deleted recorded history for query");
                }
            }
            Err(e) => self.set_error(format!("Could not delete history: {e:#}")),
        }
    }

    /// Key handler for `Popup::History`.
    pub(super) fn history_popup_key(
        &mut self,
        key: KeyEvent,
        mut state: Box<HistoryViewState>,
    ) -> PopupAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => match self.modal.history_back.take() {
                Some(back) => PopupAction::Keep(*back),
                None => PopupAction::Close,
            },
            KeyCode::Right | KeyCode::Char('m') => {
                if !state.metrics.is_empty() {
                    state.metric_idx = (state.metric_idx + 1) % state.metrics.len();
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Left => {
                if !state.metrics.is_empty() {
                    state.metric_idx =
                        (state.metric_idx + state.metrics.len() - 1) % state.metrics.len();
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Char('[') => {
                state.range = state.range.prev();
                self.reload_history_state(&mut state);
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Char(']') => {
                state.range = state.range.next();
                self.reload_history_state(&mut state);
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Tab | KeyCode::BackTab => {
                state.panel = match state.panel {
                    HistoryPanel::Plans => HistoryPanel::Segments,
                    HistoryPanel::Segments => HistoryPanel::Plans,
                };
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                match state.panel {
                    HistoryPanel::Plans => {
                        if state.plan_selected + 1 < state.history.plans.len() {
                            state.plan_selected += 1;
                        }
                    }
                    HistoryPanel::Segments => {
                        if state.segment_selected + 1 < state.history.segments.len() {
                            state.segment_selected += 1;
                        }
                    }
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                match state.panel {
                    HistoryPanel::Plans => {
                        state.plan_selected = state.plan_selected.saturating_sub(1);
                    }
                    HistoryPanel::Segments => {
                        state.segment_selected = state.segment_selected.saturating_sub(1);
                    }
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Enter if state.panel == HistoryPanel::Plans => {
                if state.history.plans.is_empty() {
                    self.set_status("No plan versions recorded yet (press x to capture now)");
                    return PopupAction::Keep(Popup::History(state));
                }
                let doc = detail::plan_version_detail(
                    &state.history,
                    state.plan_selected,
                    self.profile.metrics,
                );
                self.modal.detail_back = Some(Box::new(Popup::History(state)));
                PopupAction::Keep(Popup::Detail {
                    doc,
                    scroll: 0,
                    kind: DetailKind::HistoryPlan,
                })
            }
            KeyCode::Char('x') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let live = state
                    .live_row
                    .clone()
                    .or_else(|| self.find_live_row(&state.history.identity));
                if let Some(row) = live {
                    self.enqueue_history_plan_check(state.query_id, row);
                    self.pump_history_plan_queue();
                    self.set_status("Checking live EXPLAIN FORMAT=JSON plan…");
                } else {
                    self.set_status("Query not in current live snapshot; cannot run EXPLAIN");
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Char('w') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let next = !state.history.watched;
                let now_ts = self.ports.clock.utc().timestamp();
                match self
                    .store
                    .set_watched_by_id(state.query_id, next, now_ts)
                {
                    Ok(()) => {
                        state.history.watched = next;
                        if self.reload_history_summaries() {
                            self.set_status(if next {
                                "Watching query ★"
                            } else {
                                "Stopped watching query"
                            });
                        }
                    }
                    Err(e) => self.set_error(format!("Could not toggle watch: {e:#}")),
                }
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Char('A') => {
                self.toggle_auto_refresh();
                PopupAction::Keep(Popup::History(state))
            }
            KeyCode::Char('W') => {
                if self.save_settings() {
                    PopupAction::Keep(Popup::History(state))
                } else {
                    PopupAction::Replaced
                }
            }
            _ => PopupAction::Keep(Popup::History(state)),
        }
    }

    fn reload_history_state(&mut self, state: &mut HistoryViewState) {
        let now_ts = self.ports.clock.utc().timestamp();
        let since = state.range.since_ts(now_ts);
        match self.store.load_history(state.query_id, since) {
            Ok(Some(history)) => {
                state.history = history;
                state.clamp_selections();
            }
            Ok(None) => {}
            Err(e) => self.set_error(format!("Could not reload history: {e:#}")),
        }
    }

    /// Brief one-line history badge for the Query Detail popup, if recorded.
    pub(super) fn query_history_badge(&self, row: &QueryRow) -> Option<String> {
        let target_id = self.history.target_id?;
        let id = self
            .store
            .find_query_id(target_id, &DigestIdentity::from_row(row))
            .ok()??;
        let history = self.store.load_history(id, None).ok()??;
        let active_segs = history.segments.iter().filter(|s| !s.is_reset()).count();
        let plans = history.plans.len();
        if !history.watched && active_segs == 0 && plans == 0 {
            return None;
        }
        let watch = if history.watched { "★ Watched · " } else { "" };
        Some(format!(
            "{watch}{active_segs} segment(s) · {plans} plan version(s) (press t for timeline, w to watch)"
        ))
    }
}
