//! Keyboard and mouse handling: the main screen, each popup, and clipboard copy.

use super::views::suggest_export_path;
use super::*;
use crate::clipboard;
use crate::tab::Tab;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use db_tools_core::model::FilterSet;

impl App {
    pub(super) fn current_len(&self) -> usize {
        match self.tab {
            Tab::Queries => self.rows.len(),
            Tab::Sessions => self.sessions.len(),
            Tab::Views => self.views.len(),
            Tab::History => self.history_items.len(),
        }
    }

    pub(super) fn current_selection(&self) -> usize {
        match self.tab {
            Tab::Queries => self.q_selected,
            Tab::Sessions => self.s_selected,
            Tab::Views => self.v_selected,
            Tab::History => self.h_selected,
        }
    }

    pub(super) fn selected_mut(&mut self) -> &mut usize {
        match self.tab {
            Tab::Queries => &mut self.q_selected,
            Tab::Sessions => &mut self.s_selected,
            Tab::Views => &mut self.v_selected,
            Tab::History => &mut self.h_selected,
        }
    }

    pub(super) fn move_selection(&mut self, delta: isize) {
        let len = self.current_len();
        if len == 0 {
            return;
        }
        let sel = self.selected_mut();
        let next = (*sel as isize + delta).clamp(0, len as isize - 1);
        *sel = next as usize;
    }

    pub(super) fn select_edge(&mut self, end: bool) {
        let len = self.current_len();
        if len == 0 {
            return;
        }
        *self.selected_mut() = if end { len - 1 } else { 0 };
    }

    pub(super) fn copy_payload(&self) -> Option<(String, &'static str)> {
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
            Tab::History => self
                .history_items
                .get(self.h_selected)
                .filter(|item| !item.digest_text.trim().is_empty())
                .map(|item| (item.digest_text.clone(), "query")),
        }
    }

    #[cfg(test)]
    pub(super) fn copy_detail_payload(&self, popup: &Popup) -> Option<(String, &'static str)> {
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

    pub(super) fn copy_text(&mut self, text: &str, label: &str) {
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

    pub(super) fn copy_current(&mut self) {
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
            Popup::History(mut state) => {
                let delta: isize = match mouse.kind {
                    MouseEventKind::ScrollUp => -1,
                    MouseEventKind::ScrollDown => 1,
                    _ => 0,
                };
                if delta != 0 {
                    match state.panel {
                        HistoryPanel::Plans if !state.history.plans.is_empty() => {
                            let before = state.plan_selected;
                            state.plan_selected = (state.plan_selected as isize + delta)
                                .clamp(0, state.history.plans.len() as isize - 1)
                                as usize;
                            changed = state.plan_selected != before;
                        }
                        HistoryPanel::Segments if !state.history.segments.is_empty() => {
                            let before = state.segment_selected;
                            state.segment_selected = (state.segment_selected as isize + delta)
                                .clamp(0, state.history.segments.len() as isize - 1)
                                as usize;
                            changed = state.segment_selected != before;
                        }
                        _ => {}
                    }
                }
                Popup::History(state)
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

    pub(super) fn handle_main_key(&mut self, key: KeyEvent) {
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
            KeyCode::Char('4') => self.switch_tab(Tab::History),
            KeyCode::Char('r') => self.refresh_current(),
            KeyCode::Char('R') => {
                self.schema_cache.clear();
                self.reload_views();
                self.reload_history_summaries();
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
            KeyCode::Char('w') if matches!(self.tab, Tab::Queries | Tab::History) => {
                self.toggle_watch_selected();
            }
            KeyCode::Char('t') if matches!(self.tab, Tab::Queries | Tab::History) => {
                self.open_history_for_selected();
            }
            KeyCode::Char('x') if self.tab == Tab::History => {
                self.trigger_plan_check_on_history_tab();
            }
            KeyCode::Char('d') if self.tab == Tab::History => {
                if let Some(item) = self.history_items.get(self.h_selected) {
                    let preview = item
                        .digest_text
                        .chars()
                        .take(50)
                        .collect::<String>()
                        .replace('\n', " ");
                    self.popup = Some(Popup::ConfirmDeleteHistory {
                        query_id: item.query_id,
                        preview,
                    });
                }
            }
            KeyCode::Enter => {
                if self.tab == Tab::Views {
                    self.apply_view(self.v_selected);
                } else if self.tab == Tab::History {
                    self.open_history_for_selected();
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

    pub(super) fn handle_popup_key(&mut self, popup: Popup, key: KeyEvent) -> Option<Popup> {
        match popup {
            Popup::Help { scroll } => self.help_popup_key(key, scroll),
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
                selected,
                direction,
                original,
                columns,
            } => self.sort_popup_key(key, selected, direction, original, columns),
            Popup::Filter(form) => self.filter_popup_key(key, form),
            Popup::SaveView { name } => self.save_view_popup_key(key, name),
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
            Popup::ConfirmDeleteHistory { query_id, preview } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.delete_history_entry(query_id);
                    None
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.set_status("Delete cancelled");
                    None
                }
                _ => Some(Popup::ConfirmDeleteHistory { query_id, preview }),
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
            Popup::RefreshInterval { value, error } => {
                self.refresh_interval_popup_key(key, value, error)
            }
            Popup::Path { action, value } => self.path_popup_key(key, action, value),
            Popup::Detail {
                doc,
                scroll,
                plan_query,
            } => self.detail_popup_key(key, doc, scroll, plan_query),
            Popup::History(state) => self.history_popup_key(key, state),
        }
    }

    /// Keys in the help popup.
    pub(super) fn help_popup_key(&mut self, key: KeyEvent, mut scroll: u16) -> Option<Popup> {
        match key.code {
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
        }
    }
}
