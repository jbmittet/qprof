//! Queries-table column layout: sliding window, pinned and hidden columns,
//! display weights, labels, and the sort popup.

use super::*;
use crossterm::event::{KeyCode, KeyEvent};
use db_tools_core::model::{
    SortColumn, SortSpec, hideable_columns, normalize_hidden, normalize_sticky, scroll_columns_for,
    sort_columns_for,
};

/// Numeric/temporal columns default to descending; text columns default to
/// ascending.
pub(super) fn default_sort_desc(column: SortColumn) -> bool {
    !matches!(
        column,
        SortColumn::User | SortColumn::Schema | SortColumn::Tables | SortColumn::Query
    )
}

impl App {
    /// Slide the scrollable column window. The exact width-based clamp happens
    /// in `draw_queries`, which knows the terminal area.
    pub(super) fn move_column_window(&mut self, delta: isize) {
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
    pub(super) fn toggle_sticky(&mut self, col: SortColumn) {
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
    pub(super) fn toggle_hide(&mut self, col: SortColumn) {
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
    pub(super) fn toggle_all_hidden(&mut self) {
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
    pub(super) fn adjust_column_weight(&mut self, col: SortColumn, delta: i32) {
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
    pub(super) fn set_column_weight(&mut self, col: SortColumn, weight: i32) {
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
    pub(super) fn clamp_column_offset(&mut self) {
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

    pub(super) fn sort_popup_columns(&self) -> Vec<SortColumn> {
        sort_columns_for(
            self.profile.metrics,
            self.sort.column,
            &self.sticky_columns,
            &self.column_weights,
        )
    }

    pub(super) fn open_sort(&mut self) {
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

    /// Switch the table header and sort popup between compact and full
    /// column names. Persisted by the next settings save.
    pub(super) fn toggle_column_labels(&mut self) {
        self.column_labels = self.column_labels.toggled();
        self.set_status(format!(
            "Column labels: {} — press W to save",
            self.column_labels.name()
        ));
    }

    /// Apply the column highlighted in the sort popup. `direction` is the
    /// pending direction chosen with `d`; when absent, Enter keeps its old
    /// behavior (toggle the active column, otherwise use the column default).
    /// `toggle_active` is false for the save shortcut so `W` stores the current
    /// direction instead of flipping it.
    pub(super) fn apply_sort_column(
        &mut self,
        col: SortColumn,
        direction: Option<bool>,
        toggle_active: bool,
    ) {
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
    pub(super) fn restore_sort(&mut self, original: SortSpec) {
        if self.sort.column != original.column || self.sort.desc != original.desc {
            self.sort = original;
            self.hidden_columns.retain(|c| *c != self.sort.column);
            self.q_selected = 0;
            self.recompute();
            self.set_status(format!("Sort reverted to {}", self.sort.summary()));
        }
    }

    /// Keys in the sort popup.
    pub(super) fn sort_popup_key(
        &mut self,
        key: KeyEvent,
        mut selected: usize,
        mut direction: Option<bool>,
        original: SortSpec,
        mut columns: Vec<SortColumn>,
    ) -> Option<Popup> {
        match key.code {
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
        }
    }
}
