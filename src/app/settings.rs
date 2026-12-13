//! Refresh settings and the settings file (save / reset).

use super::*;
use crate::config::{self};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::PathBuf;
use std::time::Instant;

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

    pub(super) fn set_refresh_interval(&mut self, secs: u64) {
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

    /// Persist the effective settings plus the current UI sort, auto-refresh
    /// state and tab to the active TOML file.
    pub(super) fn save_settings(&mut self) -> bool {
        let values = config::PersistedSettings {
            refresh_enabled: self.auto_refresh,
            refresh_secs: self.refresh_secs,
            sort: self.sort,
            column_labels: self.columns.labels,
            sticky_columns: self.columns.sticky.clone(),
            hidden_columns: self.columns.hidden.clone(),
            column_weights: self.columns.weights.clone(),
            max_rows: self.max_rows,
            store_path: self.store.path().to_path_buf(),
            history: self.history_settings.clone(),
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

    pub(super) fn reset_settings(&mut self, path: &PathBuf) {
        match config::write_default_settings(path) {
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
    ) -> Option<Popup> {
        match key.code {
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
        }
    }
}
