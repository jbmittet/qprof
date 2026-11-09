//! Keyboard and mouse handling: the main screen, each popup, and clipboard copy.

use super::columns::default_sort_desc;
use super::settings::parse_refresh_interval;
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
        }
    }

    pub(super) fn current_selection(&self) -> usize {
        match self.tab {
            Tab::Queries => self.q_selected,
            Tab::Sessions => self.s_selected,
            Tab::Views => self.v_selected,
        }
    }

    pub(super) fn selected_mut(&mut self) -> &mut usize {
        match self.tab {
            Tab::Queries => &mut self.q_selected,
            Tab::Sessions => &mut self.s_selected,
            Tab::Views => &mut self.v_selected,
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

    pub(super) fn handle_popup_key(&mut self, popup: Popup, key: KeyEvent) -> Option<Popup> {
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
}
