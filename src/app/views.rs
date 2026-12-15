//! Filters (the filter form) and saved views: save, apply, delete, export, import.

use super::*;
use crate::store::{export_to_file, import_from_file, make_view};
use crate::tab::Tab;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qprof_core::model::{FilterSet, Metrics, SavedView, SortSpec};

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

    pub(super) fn toggle(&mut self, idx: usize) {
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

pub(super) fn suggest_export_path(all: bool) -> String {
    format!("qprof_views{}.json", if all { "_all" } else { "" })
}

impl App {
    pub fn reload_views(&mut self) -> bool {
        match self.store.list_views() {
            Ok(views) => {
                self.views.items = views;
                self.views.clamp_selection();
                true
            }
            Err(e) => {
                self.set_error(format!("cannot list saved views: {e:#}"));
                false
            }
        }
    }

    pub(super) fn open_filter(&mut self) {
        self.modal.active = Some(Popup::Filter(Box::new(FilterForm::from_filter(
            &self.queries.filter,
        ))));
    }

    pub(super) fn apply_filter(&mut self, form: FilterForm) {
        match form.to_filter() {
            Ok(filter) => {
                self.queries.filter = filter;
                self.queries.selected = 0;
                self.recompute();
                let mut note = String::new();
                if self.profile.metrics == Metrics::MYSQL
                    && !self.queries.filter.user.trim().is_empty()
                {
                    note = " — MySQL digest metrics have no user dimension; see the Sessions tab"
                        .to_string();
                } else if self.profile.metrics == Metrics::POSTGRES
                    && (self.queries.filter.min_rows_examined.is_some()
                        || self.queries.filter.only_no_index)
                {
                    note = " — PostgreSQL does not track rows examined or index usage per query"
                        .to_string();
                }
                self.set_status(format!(
                    "Filters applied ({} active): {} — {} matching{}",
                    self.queries.filter.active_count(),
                    self.queries.filter.summary(),
                    self.queries.visible.len(),
                    note
                ));
            }
            Err(msg) => {
                let mut form = form;
                form.error = Some(msg);
                self.modal.active = Some(Popup::Filter(Box::new(form)));
            }
        }
    }

    pub(super) fn save_view(&mut self, name: &str) {
        let view = make_view(
            name,
            "",
            self.profile.engine,
            self.queries.filter.clone(),
            self.queries.sort,
        );
        match self.store.save_view(&view) {
            Ok(saved) => {
                if self.reload_views() {
                    self.set_status(format!(
                        "Saved view \"{}\" to {}",
                        saved.name,
                        self.store.path().display()
                    ));
                }
            }
            Err(e) => self.error_popup("Could not save view", &e),
        }
    }

    pub(super) fn apply_view(&mut self, index: usize) {
        let Some(view) = self.views.items.get(index).cloned() else {
            return;
        };
        self.queries.filter = view.filters.clone();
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
        self.queries.sort = sort;
        // The sort column is always shown as the first pinned column.
        self.queries.columns.show(self.queries.sort.column);
        self.queries.selected = 0;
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
            self.queries.filter.summary(),
            self.queries.sort.summary(),
            sort_note,
            engine_note
        ));
    }

    pub(super) fn delete_view(&mut self, id: i64) {
        match self.store.delete_view(id) {
            Ok(true) => {
                if self.reload_views() {
                    self.set_status("View deleted");
                }
            }
            Ok(false) => self.set_status("View no longer exists"),
            Err(e) => self.error_popup("Could not delete view", &e),
        }
    }

    pub(super) fn export_views(&mut self, path: &str, views: &[SavedView]) {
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

    pub(super) fn import_views(&mut self, path: &str) {
        let result = import_from_file(path).and_then(|views| {
            let n = views.len();
            self.store
                .import_views(views, false)
                .map(|imported| (n, imported))
        });
        match result {
            Ok((n, imported)) => {
                if self.reload_views() {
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
            }
            Err(e) => self.error_popup("Import failed", &e),
        }
    }

    /// Keys in the filter form.
    pub(super) fn filter_popup_key(
        &mut self,
        key: KeyEvent,
        mut form: Box<FilterForm>,
    ) -> PopupAction {
        match key.code {
            KeyCode::Esc => PopupAction::Close,
            KeyCode::Enter => {
                self.apply_filter(*form);
                PopupAction::Replaced
            }
            KeyCode::Up | KeyCode::BackTab => {
                form.selected = form.selected.saturating_sub(1);
                form.error = None;
                PopupAction::Keep(Popup::Filter(form))
            }
            KeyCode::Down | KeyCode::Tab => {
                form.selected = (form.selected + 1).min(FILTER_FIELDS.len() - 1);
                form.error = None;
                PopupAction::Keep(Popup::Filter(form))
            }
            KeyCode::Char(' ') if FilterForm::is_toggle(form.selected) => {
                form.toggle(form.selected);
                PopupAction::Keep(Popup::Filter(form))
            }
            KeyCode::Backspace => {
                if let Some(text) = form.text_mut(form.selected) {
                    text.pop();
                }
                form.error = None;
                PopupAction::Keep(Popup::Filter(form))
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !FilterForm::is_toggle(form.selected) =>
            {
                if let Some(text) = form.text_mut(form.selected) {
                    text.push(c);
                }
                form.error = None;
                PopupAction::Keep(Popup::Filter(form))
            }
            _ => PopupAction::Keep(Popup::Filter(form)),
        }
    }

    /// Keys while naming a saved view.
    pub(super) fn save_view_popup_key(&mut self, key: KeyEvent, mut name: String) -> PopupAction {
        match key.code {
            KeyCode::Esc => PopupAction::Close,
            KeyCode::Enter => {
                let name = name.trim().to_string();
                if name.is_empty() {
                    self.set_error("A view name is required");
                    PopupAction::Keep(Popup::SaveView { name })
                } else {
                    match self.store.find_by_name(&name) {
                        Ok(Some(_)) => {
                            PopupAction::Keep(Popup::Confirm(ConfirmAction::OverwriteView { name }))
                        }
                        Ok(None) => {
                            self.save_view(&name);
                            PopupAction::Replaced
                        }
                        Err(err) => {
                            self.set_error(format!("Checking existing views: {err:#}"));
                            PopupAction::Keep(Popup::SaveView { name })
                        }
                    }
                }
            }
            _ => {
                apply_text_edit(&mut name, key, false);
                PopupAction::Keep(Popup::SaveView { name })
            }
        }
    }

    /// Keys while typing an export/import path.
    pub(super) fn path_popup_key(
        &mut self,
        key: KeyEvent,
        action: PathAction,
        mut value: String,
    ) -> PopupAction {
        match key.code {
            KeyCode::Esc => PopupAction::Close,
            KeyCode::Enter => {
                let path = value.trim().to_string();
                if path.is_empty() {
                    self.set_error("A file path is required");
                    return PopupAction::Keep(Popup::Path { action, value });
                }
                match action {
                    PathAction::Import => self.import_views(&path),
                    PathAction::ExportSelected => {
                        if let Some(view) = self.views.items.get(self.views.selected).cloned() {
                            self.export_views(&path, &[view]);
                        } else {
                            self.set_status("No saved view selected to export");
                        }
                    }
                    PathAction::ExportAll => {
                        let views = self.views.items.clone();
                        self.export_views(&path, &views);
                    }
                }
                PopupAction::Replaced
            }
            _ => {
                apply_text_edit(&mut value, key, false);
                PopupAction::Keep(Popup::Path { action, value })
            }
        }
    }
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
