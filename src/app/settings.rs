//! Refresh settings and the settings file (save / reset).

use super::*;
use crate::config;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::Path;

pub(super) fn parse_refresh_interval(value: &str) -> Result<u64, String> {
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

impl App {
    pub(super) fn toggle_auto_refresh(&mut self) {
        if self.refresh.interval_secs == 0 {
            self.set_error("Auto-refresh unavailable: refresh interval is 0s");
            return;
        }
        self.refresh.enabled = !self.refresh.enabled;
        self.set_status(format!(
            "Auto-refresh {} (every {}s)",
            if self.refresh.enabled { "on" } else { "off" },
            self.refresh.interval_secs
        ));
    }

    pub(super) fn set_refresh_interval(&mut self, secs: u64) {
        self.refresh.interval_secs = secs;
        // Start the new delay from now instead of firing immediately because
        // the previous interval had already elapsed.
        self.refresh.last_fetch = self.ports.clock.monotonic();
        if self.refresh.enabled {
            self.set_status(format!("Auto-refresh every {secs}s"));
        } else {
            self.set_status(format!(
                "Refresh interval {secs}s (auto-refresh is off; press A to enable)"
            ));
        }
    }

    /// Persist the effective settings plus the current UI sort, auto-refresh
    /// state and tab to the active TOML file.
    pub(super) fn save_settings(&mut self) -> bool {
        let values = config::Settings {
            refresh_enabled: self.refresh.enabled,
            refresh_secs: self.refresh.interval_secs,
            sort: self.queries.sort,
            column_labels: self.queries.columns.labels,
            sticky_columns: self.queries.columns.sticky.clone(),
            hidden_columns: self.queries.columns.hidden.clone(),
            column_weights: self.queries.columns.weights.clone(),
            max_rows: self.config.max_rows,
            store_path: self.store.path().to_path_buf(),
            history: self.history.settings.clone(),
            startup_tab: self.tab,
            explain_query_position: self.config.explain_query_position,
        };
        match self.ports.config.write_settings(&self.config.path, &values) {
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

    pub(super) fn reset_settings(&mut self, path: &Path) {
        match self.ports.config.write_default_settings(path) {
            Ok(path) => self.set_status(format!(
                "Settings reset to defaults at {} (restart to apply)",
                path.display()
            )),
            Err(e) => self.error_popup("Could not reset settings", &e),
        }
    }

    /// Keys in the refresh-interval popup.
    pub(super) fn refresh_interval_popup_key(
        &mut self,
        key: KeyEvent,
        mut value: String,
        mut error: Option<String>,
    ) -> PopupAction {
        match key.code {
            KeyCode::Esc => {
                self.set_status("Refresh interval unchanged");
                PopupAction::Close
            }
            KeyCode::Enter => match parse_refresh_interval(&value) {
                Ok(secs) => {
                    self.set_refresh_interval(secs);
                    PopupAction::Close
                }
                Err(msg) => {
                    error = Some(msg);
                    PopupAction::Keep(Popup::RefreshInterval { value, error })
                }
            },
            KeyCode::Char('W') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                match parse_refresh_interval(&value) {
                    Ok(secs) => {
                        self.set_refresh_interval(secs);
                        if self.save_settings() {
                            PopupAction::Close
                        } else {
                            PopupAction::Replaced
                        }
                    }
                    Err(msg) => {
                        error = Some(msg);
                        PopupAction::Keep(Popup::RefreshInterval { value, error })
                    }
                }
            }
            _ => {
                if apply_text_edit(&mut value, key, true) {
                    error = None;
                }
                PopupAction::Keep(Popup::RefreshInterval { value, error })
            }
        }
    }
}
