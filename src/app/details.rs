//! Detail popups: opening a detail, background table metadata, and EXPLAIN.

use super::*;
use crate::detail::{self, Doc};
use crate::tab::Tab;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qprof_core::model::{Engine, QueryRow, TableSchema};
use qprof_db::worker::{DbPayload, DbRequest};

impl App {
    pub(super) fn open_detail(&mut self) {
        // A new detail starts a fresh EXPLAIN cache.
        self.pending.explain = None;
        self.modal.begin_detail();
        let detail: Option<(Doc, DetailKind)> = match self.tab {
            Tab::Queries => self.queries.selected_row().cloned().map(|row| {
                let (schemas, note) = self.table_schemas_for(&row);
                let history_note = self.query_history_badge(&row);
                let doc = detail::query_detail(
                    &row,
                    &schemas,
                    note.as_deref(),
                    history_note.as_deref(),
                    self.profile.metrics,
                );
                (doc, DetailKind::Query(Box::new(row)))
            }),
            Tab::Sessions => self
                .sessions
                .items
                .get(self.sessions.selected)
                .map(|row| (detail::session_detail(row), DetailKind::Info)),
            Tab::Views => self
                .views
                .items
                .get(self.views.selected)
                .map(|row| (detail::view_detail(row), DetailKind::Info)),
            Tab::History => None,
        };
        if let Some((doc, kind)) = detail {
            self.modal.active = Some(Popup::Detail {
                doc,
                scroll: 0,
                kind,
            });
            // Table metadata may already be waiting (always, for inline sources).
            self.poll_db();
        }
    }

    /// Open the plan for a query detail, reusing the cached plan when present.
    /// `original` is the detail popup we must return to on Esc.
    pub(super) fn open_plan_from_detail(&mut self, original: Popup, row: QueryRow) {
        if let Some(cache) = &self.modal.explain_cache {
            let plan = Popup::Detail {
                doc: cache.plan.clone(),
                scroll: cache.plan_scroll,
                kind: DetailKind::LivePlan,
            };
            self.modal.detail_back = Some(Box::new(original));
            self.modal.active = Some(plan);
            self.set_status("EXPLAIN plan restored from cache (Esc goes back)");
            return;
        }
        // Stay on the detail while the plan is computed.
        self.modal.active = Some(original);
        if self.pending.explain.is_some() {
            self.set_status("EXPLAIN is already running (Esc closes the detail)");
            return;
        }
        let id = self.db.send(DbRequest::Explain(Box::new(row)));
        self.pending.explain = Some((id, self.modal.detail_seq));
        self.set_status("Running EXPLAIN… (Esc closes the detail and discards it)");
        self.poll_db();
    }

    /// Show a finished EXPLAIN if the query detail that asked for it is still
    /// open and not already showing a plan.
    pub(super) fn finish_explain(&mut self, seq: u64, result: anyhow::Result<DbPayload>) {
        let still_open = seq == self.modal.detail_seq
            && self.modal.detail_back.is_none()
            && matches!(
                &self.modal.active,
                Some(Popup::Detail {
                    kind: DetailKind::Query(_),
                    ..
                })
            );
        if !still_open {
            return;
        }
        let original = self.modal.active.take().expect("checked above");
        let Popup::Detail {
            kind: DetailKind::Query(row),
            ..
        } = &original
        else {
            unreachable!("checked above")
        };
        match result {
            Ok(DbPayload::Plan(report)) => {
                let row_clone = (**row).clone();
                let plan = detail::plan_detail(row, &report, self.config.explain_query_position);
                let history_result = self.record_interactive_plan(&row_clone, &report);
                self.modal.explain_cache = Some(ExplainCache {
                    plan: plan.clone(),
                    plan_scroll: 0,
                });
                self.modal.detail_back = Some(Box::new(original));
                self.modal.active = Some(Popup::Detail {
                    doc: plan,
                    scroll: 0,
                    kind: DetailKind::LivePlan,
                });
                match history_result {
                    Ok(Some(notice)) => self.set_status(format!("{notice} (Esc goes back)")),
                    Ok(None) => self.set_status(
                        "EXPLAIN plan loaded (the statement was not executed; Esc goes back)",
                    ),
                    Err(err) => self.set_error(err),
                }
            }
            Ok(_) => unreachable!("explain request answered with another payload"),
            Err(e) => {
                // Stay on the detail (with its scroll position) and report the
                // failure in the status line.
                self.modal.active = Some(original);
                self.set_error(format!("EXPLAIN failed: {e:#}"));
            }
        }
    }

    #[cfg(test)]
    pub fn is_plan_popup(&self) -> bool {
        matches!(
            self.modal.active,
            Some(Popup::Detail {
                kind: DetailKind::LivePlan,
                ..
            })
        )
    }

    #[cfg(test)]
    pub fn has_cached_explain(&self) -> bool {
        self.modal.explain_cache.is_some()
    }

    /// Cached columns and indexes for the tables referenced by a query, plus a
    /// note for the detail. Tables missing from the cache are requested from
    /// the worker; `finish_schemas` refreshes the open detail when they
    /// arrive. Only the first few tables are inspected to bound latency.
    pub(super) fn table_schemas_for(
        &mut self,
        row: &QueryRow,
    ) -> (Vec<TableSchema>, Option<String>) {
        let default_schema = if self.profile.engine == Some(Engine::Postgres) {
            // PostgreSQL resolves unqualified names through search_path.
            None
        } else {
            row.schema.clone().or_else(|| row.database.clone())
        };
        let now = self.ports.clock.monotonic();
        let limited: Vec<String> = row.tables.iter().take(MAX_DETAIL_TABLES).cloned().collect();
        let missing: Vec<String> = limited
            .iter()
            .filter(|t| {
                self.schema_cache
                    .get(&(default_schema.clone(), (*t).clone()))
                    .is_none_or(|(_, cached_at)| now.saturating_duration_since(*cached_at) >= SCHEMA_CACHE_TTL)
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
        // Avoid sending a duplicate catalog request if one is already in flight
        // for this open detail (e.g. toggling `w` while schemas are loading).
        if self
            .pending
            .schemas
            .as_ref()
            .is_some_and(|pending| pending.seq == self.modal.detail_seq)
        {
            return (schemas, Some("Loading table metadata…".to_string()));
        }
        let id = self.db.send(DbRequest::Schemas {
            tables: missing.clone(),
            default_schema: default_schema.clone(),
        });
        self.pending.schemas = Some(SchemaRequest {
            id,
            seq: self.modal.detail_seq,
            row: row.clone(),
            default_schema,
            tables: missing,
            note,
        });
        (schemas, Some("Loading table metadata…".to_string()))
    }

    pub(super) fn cached_schemas(
        &self,
        tables: &[String],
        default_schema: &Option<String>,
    ) -> Vec<TableSchema> {
        let now = self.ports.clock.monotonic();
        tables
            .iter()
            .filter_map(|t| {
                self.schema_cache
                    .get(&(default_schema.clone(), t.clone()))
                    .filter(|(_, cached_at)| {
                        now.saturating_duration_since(*cached_at) < SCHEMA_CACHE_TTL
                    })
                    .map(|(schema, _)| schema.clone())
            })
            .collect()
    }

    /// Cache fetched table metadata and, if the query detail that asked is
    /// still open (possibly behind its EXPLAIN popup), rebuild its lines.
    pub(super) fn finish_schemas(
        &mut self,
        request: SchemaRequest,
        result: anyhow::Result<DbPayload>,
    ) {
        let mut note = request.note;
        match result {
            Ok(DbPayload::Schemas(schemas)) => {
                let now = self.ports.clock.monotonic();
                self.schema_cache.retain(|_, (_, cached_at)| {
                    now.saturating_duration_since(*cached_at) < SCHEMA_CACHE_TTL
                });
                for (requested, schema) in request.tables.iter().zip(schemas) {
                    if self.schema_cache.len() >= SCHEMA_CACHE_MAX
                        && !self
                            .schema_cache
                            .contains_key(&(request.default_schema.clone(), requested.clone()))
                        && let Some(oldest_key) = self
                            .schema_cache
                            .iter()
                            .min_by_key(|(_, (_, ts))| *ts)
                            .map(|(k, _)| k.clone())
                    {
                        self.schema_cache.remove(&oldest_key);
                    }
                    self.schema_cache.insert(
                        (request.default_schema.clone(), requested.clone()),
                        (schema, now),
                    );
                }
            }
            Ok(_) => unreachable!("schemas request answered with another payload"),
            Err(e) => note = Some(format!("Table metadata unavailable: {e:#}")),
        }
        if request.seq != self.modal.detail_seq {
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
        let history_note = self.query_history_badge(&request.row);
        let rebuilt = detail::query_detail(
            &request.row,
            &schemas,
            note.as_deref(),
            history_note.as_deref(),
            self.profile.metrics,
        );
        let target = if let Some(back) = self.modal.detail_back.as_deref_mut()
            && matches!(
                back,
                Popup::Detail {
                    kind: DetailKind::Query(_),
                    ..
                }
            ) {
            Some(back)
        } else if let Some(back) = self.modal.history_back.as_deref_mut()
            && matches!(
                back,
                Popup::Detail {
                    kind: DetailKind::Query(_),
                    ..
                }
            ) {
            Some(back)
        } else {
            self.modal.active.as_mut()
        };
        if let Some(Popup::Detail {
            doc,
            kind: DetailKind::Query(_),
            ..
        }) = target
        {
            *doc = rebuilt;
        }
    }

    /// Keys in a detail or EXPLAIN popup.
    pub(super) fn detail_popup_key(
        &mut self,
        key: KeyEvent,
        doc: Doc,
        mut scroll: u16,
        kind: DetailKind,
    ) -> PopupAction {
        // Esc/Enter/q in a nested plan popup goes back to the previous modal.
        // Closing the query detail itself discards the live plan cache.
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
            if let Some(back) = self.modal.detail_back.take() {
                if matches!(kind, DetailKind::LivePlan)
                    && let Some(cache) = self.modal.explain_cache.as_mut()
                {
                    cache.plan_scroll = scroll;
                }
                return PopupAction::Keep(*back);
            }
            self.modal.explain_cache = None;
            self.pending.explain = None;
            return PopupAction::Close;
        }

        if matches!(key.code, KeyCode::Char('x')) && !key.modifiers.contains(KeyModifiers::CONTROL) {
            match &kind {
                DetailKind::LivePlan => {
                    self.set_status("Already showing the cached EXPLAIN plan; Esc goes back");
                    return PopupAction::Keep(Popup::Detail { doc, scroll, kind });
                }
                DetailKind::HistoryPlan => {
                    self.set_status("Inspecting a stored plan version; Esc returns to timeline");
                    return PopupAction::Keep(Popup::Detail { doc, scroll, kind });
                }
                DetailKind::Query(row) => {
                    let row = (**row).clone();
                    let original = Popup::Detail { doc, scroll, kind };
                    self.open_plan_from_detail(original, row);
                    return PopupAction::Replaced;
                }
                DetailKind::Info => {
                    self.set_status("EXPLAIN is only available for query details");
                }
            }
        }
        if matches!(key.code, KeyCode::Char('t'))
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && let DetailKind::Query(row) = &kind
        {
            let row = (**row).clone();
            let original = Popup::Detail { doc, scroll, kind };
            self.open_history_for_row(&row, Some(original));
            return PopupAction::Replaced;
        }
        if matches!(key.code, KeyCode::Char('w'))
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && let DetailKind::Query(row) = &kind
        {
            let row = (**row).clone();
            let now_ts = self.ports.clock.utc().timestamp();
            self.toggle_watch_row(&row, now_ts);
            let (schemas, note) = self.table_schemas_for(&row);
            let history_note = self.query_history_badge(&row);
            let rebuilt = detail::query_detail(
                &row,
                &schemas,
                note.as_deref(),
                history_note.as_deref(),
                self.profile.metrics,
            );
            return PopupAction::Keep(Popup::Detail {
                doc: rebuilt,
                scroll,
                kind,
            });
        }
        // Do not cap against logical lines: long plan lines wrap, and
        // the renderer clamps the offset to the wrapped height.
        match key.code {
            KeyCode::Char('y') => {
                let (label, text) = match &kind {
                    DetailKind::Query(row) => ("query", row.query.clone()),
                    DetailKind::LivePlan | DetailKind::HistoryPlan => ("plan text", doc.text()),
                    DetailKind::Info => ("detail text", doc.text()),
                };
                self.copy_text(&text, label);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::Char('Y') => {
                let label = match &kind {
                    DetailKind::LivePlan | DetailKind::HistoryPlan => "plan text",
                    DetailKind::Query(_) | DetailKind::Info => "detail text",
                };
                self.copy_text(&doc.text(), label);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::Down | KeyCode::Char('j') => {
                scroll = scroll.saturating_add(1);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::Up | KeyCode::Char('k') => {
                scroll = scroll.saturating_sub(1);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                scroll = scroll.saturating_add(15);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::PageUp => {
                scroll = scroll.saturating_sub(15);
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::Home | KeyCode::Char('g') => PopupAction::Keep(Popup::Detail {
                doc,
                scroll: 0,
                kind,
            }),
            KeyCode::End | KeyCode::Char('G') => PopupAction::Keep(Popup::Detail {
                doc,
                scroll: u16::MAX,
                kind,
            }),
            // Settings shortcuts stay available while inspecting a
            // detail or plan.
            KeyCode::Char('A') => {
                self.toggle_auto_refresh();
                PopupAction::Keep(Popup::Detail { doc, scroll, kind })
            }
            KeyCode::Char('W') => {
                if self.save_settings() {
                    PopupAction::Keep(Popup::Detail { doc, scroll, kind })
                } else {
                    PopupAction::Replaced
                }
            }
            _ => PopupAction::Keep(Popup::Detail { doc, scroll, kind }),
        }
    }
}
