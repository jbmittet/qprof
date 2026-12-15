//! Queries-table column layout: sliding window, pinned and hidden columns,
//! display weights, labels, and the sort popup.

use super::*;
use crossterm::event::{KeyCode, KeyEvent};
use qprof_core::model::{
    ColumnLabels, ColumnWeights, Metrics, SortColumn, SortSpec, hideable_columns, normalize_hidden,
    normalize_sticky, sanitize_weights, scroll_columns_for, sort_columns_for,
};

/// Numeric/temporal columns default to descending; text columns default to
/// ascending.
pub(super) fn default_sort_desc(column: SortColumn) -> bool {
    !matches!(
        column,
        SortColumn::User | SortColumn::Schema | SortColumn::Tables | SortColumn::Query
    )
}

/// How the Queries table lays out its metric columns: label style, pinned
/// ("sticky") and hidden columns, display weights, and the sliding window
/// offset. Every operation takes the source's `metrics` and the current sort
/// column and returns the status message to show.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnLayout {
    /// Compact or full column names in the table header and sort popup.
    pub labels: ColumnLabels,
    /// Columns pinned left of the sliding window, in display order.
    pub sticky: Vec<SortColumn>,
    /// Columns omitted from the table. Pinned columns are never hidden.
    pub hidden: Vec<SortColumn>,
    /// Display-order weights; higher moves a column further left.
    pub weights: ColumnWeights,
    /// First scrollable column shown; clamped against the table width each draw.
    pub offset: usize,
}

impl ColumnLayout {
    /// The layout from settings, cleaned up for this source: unknown or
    /// unavailable columns dropped, pinned columns and the sort column never
    /// hidden.
    pub fn new(
        labels: ColumnLabels,
        sticky: &[SortColumn],
        hidden: &[SortColumn],
        weights: &ColumnWeights,
        metrics: Metrics,
        sort: SortColumn,
    ) -> Self {
        let weights = sanitize_weights(weights);
        let sticky = normalize_sticky(metrics, sticky, &weights);
        let hidden = normalize_hidden(metrics, hidden, &weights)
            .into_iter()
            .filter(|column| !sticky.contains(column) && *column != sort)
            .collect();
        Self {
            labels,
            sticky,
            hidden,
            weights,
            offset: 0,
        }
    }

    /// Columns in the sliding window, in display order.
    pub fn scroll_columns(&self, metrics: Metrics, sort: SortColumn) -> Vec<SortColumn> {
        scroll_columns_for(metrics, sort, &self.sticky, &self.hidden, &self.weights)
    }

    /// Columns offered by the sort popup, sort key first.
    pub fn sort_popup_columns(&self, metrics: Metrics, sort: SortColumn) -> Vec<SortColumn> {
        sort_columns_for(metrics, sort, &self.sticky, &self.weights)
    }

    /// The sort column is always visible.
    pub fn show(&mut self, column: SortColumn) {
        self.hidden.retain(|c| *c != column);
    }

    /// Keep the window offset valid after the set of columns changed.
    pub fn clamp_offset(&mut self, metrics: Metrics, sort: SortColumn) {
        let len = self.scroll_columns(metrics, sort).len();
        self.offset = self.offset.min(len.saturating_sub(1));
    }

    /// Slide the window. The exact width-based clamp happens when drawing,
    /// which knows the terminal width.
    pub fn slide(&mut self, delta: isize, metrics: Metrics, sort: SortColumn) {
        let Some(max) = self.scroll_columns(metrics, sort).len().checked_sub(1) else {
            return;
        };
        self.offset = if delta < 0 {
            self.offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.offset.saturating_add(delta as usize).min(max)
        };
    }

    /// Pin or unpin a column. Pinning a hidden column also shows it again.
    pub fn toggle_sticky(
        &mut self,
        col: SortColumn,
        metrics: Metrics,
        sort: SortColumn,
        source: &str,
    ) -> String {
        if col == SortColumn::Query {
            return "Query is always pinned".into();
        }
        if !col.available_for(metrics) {
            return format!("{} is not available for {source}", col.label());
        }
        self.hidden.retain(|c| *c != col);
        let message = if let Some(pos) = self.sticky.iter().position(|c| *c == col) {
            self.sticky.remove(pos);
            format!("Unpinned {} — press W to save", col.label())
        } else {
            self.sticky.push(col);
            self.sticky = normalize_sticky(metrics, &self.sticky, &self.weights);
            format!("Pinned {} — press W to save", col.label())
        };
        self.clamp_offset(metrics, sort);
        message
    }

    /// Hide or show a column. The sort column and pinned columns stay visible.
    pub fn toggle_hidden(
        &mut self,
        col: SortColumn,
        metrics: Metrics,
        sort: SortColumn,
        source: &str,
    ) -> String {
        if col == SortColumn::Query {
            return "Query cannot be hidden".into();
        }
        if col == sort {
            return format!(
                "{} is the sort column; sort by another column before hiding it",
                col.label()
            );
        }
        if self.sticky.contains(&col) {
            return format!(
                "{} is pinned; unpin it (Space) before hiding it",
                col.label()
            );
        }
        if !col.available_for(metrics) {
            return format!("{} is not available for {source}", col.label());
        }
        let message = if let Some(pos) = self.hidden.iter().position(|c| *c == col) {
            self.hidden.remove(pos);
            format!("Unhid {} — press W to save", col.label())
        } else {
            self.hidden.push(col);
            self.hidden = normalize_hidden(metrics, &self.hidden, &self.weights);
            format!("Hid {} — press W to save", col.label())
        };
        self.clamp_offset(metrics, sort);
        message
    }

    /// Hide every hideable column, or show them all when all are hidden.
    pub fn toggle_all_hidden(&mut self, metrics: Metrics, sort: SortColumn) -> String {
        let hideable = hideable_columns(metrics, sort, &self.sticky, &self.weights);
        if hideable.is_empty() {
            return "No columns can be hidden".into();
        }
        let message = if hideable.iter().all(|col| self.hidden.contains(col)) {
            self.hidden.clear();
            format!("Unhid all {} columns — press W to save", hideable.len())
        } else {
            self.hidden = hideable;
            format!("Hid all {} columns — press W to save", self.hidden.len())
        };
        self.clamp_offset(metrics, sort);
        message
    }

    /// Raise or lower a column's weight by `delta`.
    pub fn adjust_weight(
        &mut self,
        col: SortColumn,
        delta: i32,
        metrics: Metrics,
        sort: SortColumn,
    ) -> String {
        let current = self.weights.get(&col).copied().unwrap_or(0);
        self.set_weight_with(col, current.saturating_add(delta), metrics, sort, "")
    }

    /// Set a column's weight directly (digit keys). Zero restores the default
    /// position.
    pub fn set_weight(
        &mut self,
        col: SortColumn,
        weight: i32,
        metrics: Metrics,
        sort: SortColumn,
    ) -> String {
        self.set_weight_with(col, weight, metrics, sort, " set to")
    }

    fn set_weight_with(
        &mut self,
        col: SortColumn,
        weight: i32,
        metrics: Metrics,
        sort: SortColumn,
        verb: &str,
    ) -> String {
        if col == SortColumn::Query {
            return "Query is always first; its weight cannot be changed".into();
        }
        let message = if weight == 0 {
            self.weights.remove(&col);
            format!("{} weight reset to 0 — press W to save", col.label())
        } else {
            self.weights.insert(col, weight);
            let note = if col == sort {
                " (sort column stays first)"
            } else {
                ""
            };
            let value = if verb.is_empty() {
                format!("{weight:+}")
            } else {
                weight.to_string()
            };
            format!(
                "{} weight{verb} {value}{note} — press W to save",
                col.label()
            )
        };
        self.clamp_offset(metrics, sort);
        message
    }

    /// Switch between compact and full column names.
    pub fn toggle_labels(&mut self) -> String {
        self.labels = self.labels.toggled();
        format!("Column labels: {} — press W to save", self.labels.name())
    }
}

impl App {
    pub(super) fn move_column_window(&mut self, delta: isize) {
        self.queries
            .columns
            .slide(delta, self.profile.metrics, self.queries.sort.column);
    }

    pub(super) fn toggle_sticky(&mut self, col: SortColumn) {
        let message = self.queries.columns.toggle_sticky(
            col,
            self.profile.metrics,
            self.queries.sort.column,
            self.profile.label(),
        );
        self.set_status(message);
    }

    pub(super) fn toggle_hide(&mut self, col: SortColumn) {
        let message = self.queries.columns.toggle_hidden(
            col,
            self.profile.metrics,
            self.queries.sort.column,
            self.profile.label(),
        );
        self.set_status(message);
    }

    pub(super) fn toggle_all_hidden(&mut self) {
        let message = self
            .queries
            .columns
            .toggle_all_hidden(self.profile.metrics, self.queries.sort.column);
        self.set_status(message);
    }

    pub(super) fn adjust_column_weight(&mut self, col: SortColumn, delta: i32) {
        let message = self.queries.columns.adjust_weight(
            col,
            delta,
            self.profile.metrics,
            self.queries.sort.column,
        );
        self.set_status(message);
    }

    pub(super) fn set_column_weight(&mut self, col: SortColumn, weight: i32) {
        let message = self.queries.columns.set_weight(
            col,
            weight,
            self.profile.metrics,
            self.queries.sort.column,
        );
        self.set_status(message);
    }

    pub(super) fn sort_popup_columns(&self) -> Vec<SortColumn> {
        self.queries
            .columns
            .sort_popup_columns(self.profile.metrics, self.queries.sort.column)
    }

    pub(super) fn open_sort(&mut self) {
        let columns = self.sort_popup_columns();
        let selected = columns
            .iter()
            .position(|c| *c == self.queries.sort.column)
            .unwrap_or(0);
        self.modal.active = Some(Popup::Sort {
            selected,
            direction: None,
            original: self.queries.sort,
            columns,
        });
    }

    pub(super) fn toggle_column_labels(&mut self) {
        let message = self.queries.columns.toggle_labels();
        self.set_status(message);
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
                self.queries.sort.column = col;
                self.queries.sort.desc = desc;
            }
            None if col == self.queries.sort.column && toggle_active => {
                self.queries.sort.desc = !self.queries.sort.desc;
            }
            None if col == self.queries.sort.column => {}
            None => {
                self.queries.sort.column = col;
                self.queries.sort.desc = default_sort_desc(col);
            }
        }
        self.queries.columns.show(self.queries.sort.column);
        self.queries.selected = 0;
        self.recompute();
        self.set_status(format!("Sorted by {}", self.queries.sort.summary()));
    }

    /// Undo the live preview if the sort popup is cancelled.
    pub(super) fn restore_sort(&mut self, original: SortSpec) {
        if self.queries.sort.column != original.column || self.queries.sort.desc != original.desc {
            self.queries.sort = original;
            self.queries.columns.show(self.queries.sort.column);
            self.queries.selected = 0;
            self.recompute();
            self.set_status(format!("Sort reverted to {}", self.queries.sort.summary()));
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
    ) -> PopupAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.restore_sort(original);
                PopupAction::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                selected = selected.saturating_sub(1);
                // Moving the highlight only picks the row to pin or hide;
                // the column chosen with `d` stays the sort column.
                direction = None;
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1).min(columns.len().saturating_sub(1));
                direction = None;
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Enter => {
                self.apply_sort_column(columns[selected], direction, true);
                PopupAction::Close
            }
            KeyCode::Char(' ') => {
                let column = columns[selected];
                self.toggle_sticky(column);
                columns = self.sort_popup_columns();
                selected = columns
                    .iter()
                    .position(|candidate| *candidate == column)
                    .unwrap_or(selected);
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Char('h') => {
                self.toggle_hide(columns[selected]);
                PopupAction::Keep(Popup::Sort {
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
                PopupAction::Keep(Popup::Sort {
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
                PopupAction::Keep(Popup::Sort {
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
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Char('H') => {
                self.toggle_all_hidden();
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Char('A') => {
                self.toggle_auto_refresh();
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            KeyCode::Char('L') => {
                self.toggle_column_labels();
                PopupAction::Keep(Popup::Sort {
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
                if self.save_settings() {
                    PopupAction::Close
                } else {
                    PopupAction::Replaced
                }
            }
            KeyCode::Char('d') => {
                let col = columns[selected];
                let current = direction.unwrap_or_else(|| {
                    if col == self.queries.sort.column {
                        self.queries.sort.desc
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
                PopupAction::Keep(Popup::Sort {
                    selected,
                    direction,
                    original,
                    columns,
                })
            }
            _ => PopupAction::Keep(Popup::Sort {
                selected,
                direction,
                original,
                columns,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SORT: SortColumn = SortColumn::TotalTime;

    fn layout(metrics: Metrics) -> ColumnLayout {
        ColumnLayout::new(
            ColumnLabels::Full,
            &[SortColumn::Calls, SortColumn::TotalTime],
            &[],
            &ColumnWeights::new(),
            metrics,
            SORT,
        )
    }

    #[test]
    fn settings_are_cleaned_up_for_the_source() {
        let layout = ColumnLayout::new(
            ColumnLabels::Compact,
            &[SortColumn::CacheHit, SortColumn::Calls],
            &[SortColumn::Calls, SORT, SortColumn::User],
            &ColumnWeights::from([(SortColumn::User, 0), (SortColumn::Schema, 3)]),
            Metrics::MYSQL,
            SORT,
        );
        // CacheHit is PostgreSQL-only; pinned and sort columns are never hidden.
        assert_eq!(layout.sticky, vec![SortColumn::Calls]);
        assert_eq!(layout.hidden, vec![SortColumn::User]);
        assert_eq!(
            layout.weights,
            ColumnWeights::from([(SortColumn::Schema, 3)])
        );
        assert_eq!(layout.labels, ColumnLabels::Compact);
    }

    #[test]
    fn pinning_unhides_and_refuses_query_and_unavailable_columns() {
        let mut layout = layout(Metrics::MYSQL);
        layout.hidden.push(SortColumn::User);
        let message = layout.toggle_sticky(SortColumn::User, Metrics::MYSQL, SORT, "MySQL");
        assert_eq!(message, "Pinned User — press W to save");
        assert!(layout.sticky.contains(&SortColumn::User));
        assert!(!layout.hidden.contains(&SortColumn::User));

        let before = layout.clone();
        assert_eq!(
            layout.toggle_sticky(SortColumn::Query, Metrics::MYSQL, SORT, "MySQL"),
            "Query is always pinned"
        );
        assert_eq!(
            layout.toggle_sticky(SortColumn::CacheHit, Metrics::MYSQL, SORT, "MySQL"),
            "Cache hit % is not available for MySQL"
        );
        assert_eq!(layout, before, "refused changes leave the layout alone");
    }

    #[test]
    fn hiding_protects_the_sort_and_pinned_columns_and_clamps_the_window() {
        let mut layout = layout(Metrics::ALL);
        assert!(
            layout
                .toggle_hidden(SORT, Metrics::ALL, SORT, "Demo")
                .contains("sort column")
        );
        assert!(
            layout
                .toggle_hidden(SortColumn::Calls, Metrics::ALL, SORT, "Demo")
                .contains("is pinned")
        );

        layout.offset = 100;
        layout.clamp_offset(Metrics::ALL, SORT);
        let last = layout.offset;
        assert_eq!(last + 1, layout.scroll_columns(Metrics::ALL, SORT).len());
        layout.toggle_hidden(SortColumn::User, Metrics::ALL, SORT, "Demo");
        assert_eq!(layout.offset, last - 1, "one fewer column, offset follows");

        let message = layout.toggle_all_hidden(Metrics::ALL, SORT);
        assert!(message.starts_with("Hid all"), "{message}");
        assert!(layout.scroll_columns(Metrics::ALL, SORT).is_empty());
        assert_eq!(layout.offset, 0);
        assert!(
            layout
                .toggle_all_hidden(Metrics::ALL, SORT)
                .starts_with("Unhid all")
        );
        assert!(layout.hidden.is_empty());
    }

    #[test]
    fn weights_are_set_adjusted_and_removed_at_zero() {
        let mut layout = layout(Metrics::ALL);
        assert_eq!(
            layout.set_weight(SortColumn::User, 3, Metrics::ALL, SORT),
            "User weight set to 3 — press W to save"
        );
        assert_eq!(
            layout.adjust_weight(SortColumn::User, -3, Metrics::ALL, SORT),
            "User weight reset to 0 — press W to save"
        );
        assert!(layout.weights.is_empty());
        assert_eq!(
            layout.adjust_weight(SORT, 2, Metrics::ALL, SORT),
            "Total time weight +2 (sort column stays first) — press W to save"
        );
        assert!(
            layout
                .set_weight(SortColumn::Query, 1, Metrics::ALL, SORT)
                .contains("cannot be changed")
        );
    }

    #[test]
    fn the_window_slides_within_bounds() {
        let mut layout = layout(Metrics::POSTGRES);
        let max = layout.scroll_columns(Metrics::POSTGRES, SORT).len() - 1;
        layout.slide(-5, Metrics::POSTGRES, SORT);
        assert_eq!(layout.offset, 0);
        layout.slide(1_000, Metrics::POSTGRES, SORT);
        assert_eq!(layout.offset, max);
        assert_eq!(
            layout.toggle_labels(),
            "Column labels: compact — press W to save"
        );
    }
}
