//! Detail popups: opening a detail, background table metadata, and EXPLAIN.

use super::*;
use crate::detail::{self, Doc};
use crate::tab::Tab;
use db_tools_core::model::{Engine, QueryRow, TableSchema};
use db_tools_db::worker::{DbPayload, DbRequest};

impl App {
    pub(super) fn open_detail(&mut self) {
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
    pub(super) fn open_plan_from_detail(&mut self, original: Popup, row: QueryRow) {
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
    pub(super) fn finish_explain(&mut self, seq: u64, result: anyhow::Result<DbPayload>) {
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

    pub(super) fn cached_schemas(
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
    pub(super) fn finish_schemas(
        &mut self,
        request: SchemaRequest,
        result: anyhow::Result<DbPayload>,
    ) {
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
}
