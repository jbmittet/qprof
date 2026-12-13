//! Top-level TUI tabs.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tab {
    Queries,
    Sessions,
    Views,
    History,
}

impl Tab {
    pub fn next(self) -> Tab {
        match self {
            Tab::Queries => Tab::Sessions,
            Tab::Sessions => Tab::Views,
            Tab::Views => Tab::History,
            Tab::History => Tab::Queries,
        }
    }
    pub fn prev(self) -> Tab {
        match self {
            Tab::Queries => Tab::History,
            Tab::Sessions => Tab::Queries,
            Tab::Views => Tab::Sessions,
            Tab::History => Tab::Views,
        }
    }
}
