use super::{Engine, QueryRow, SortSpec};
use serde::{Deserialize, Serialize};

/// A reusable set of filters. All criteria are ANDed together; empty criteria
/// are ignored. The struct is serialized as-is into SQLite and into exported
/// JSON files, so keep field names stable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterSet {
    pub query_contains: String,
    pub schema: String,
    pub table: String,
    pub user: String,
    pub min_calls: Option<u64>,
    pub min_total_ms: Option<f64>,
    pub min_mean_ms: Option<f64>,
    pub min_rows_examined: Option<u64>,
    pub min_rows_returned: Option<u64>,
    pub only_no_index: bool,
    pub only_tmp_disk: bool,
}

impl FilterSet {
    pub fn is_empty(&self) -> bool {
        self.active_count() == 0
    }

    pub fn active_count(&self) -> usize {
        let mut n = 0;
        if !self.query_contains.trim().is_empty() {
            n += 1;
        }
        if !self.schema.trim().is_empty() {
            n += 1;
        }
        if !self.table.trim().is_empty() {
            n += 1;
        }
        if !self.user.trim().is_empty() {
            n += 1;
        }
        n + [
            self.min_calls.is_some(),
            self.min_total_ms.is_some(),
            self.min_mean_ms.is_some(),
            self.min_rows_examined.is_some(),
            self.min_rows_returned.is_some(),
            self.only_no_index,
            self.only_tmp_disk,
        ]
        .iter()
        .filter(|b| **b)
        .count()
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "no filters".to_string();
        }
        let mut parts = Vec::new();
        if !self.query_contains.trim().is_empty() {
            parts.push(format!("query ~ \"{}\"", self.query_contains.trim()));
        }
        if !self.schema.trim().is_empty() {
            parts.push(format!("schema = {}", self.schema.trim()));
        }
        if !self.table.trim().is_empty() {
            parts.push(format!("table = {}", self.table.trim()));
        }
        if !self.user.trim().is_empty() {
            parts.push(format!("user = {}", self.user.trim()));
        }
        if let Some(v) = self.min_calls {
            parts.push(format!("calls ≥ {v}"));
        }
        if let Some(v) = self.min_total_ms {
            parts.push(format!("total ≥ {v} ms"));
        }
        if let Some(v) = self.min_mean_ms {
            parts.push(format!("mean ≥ {v} ms"));
        }
        if let Some(v) = self.min_rows_examined {
            parts.push(format!("rows examined ≥ {v}"));
        }
        if let Some(v) = self.min_rows_returned {
            parts.push(format!("rows returned ≥ {v}"));
        }
        if self.only_no_index {
            parts.push("no index used".into());
        }
        if self.only_tmp_disk {
            parts.push("disk temp table".into());
        }
        parts.join(" · ")
    }

    pub fn matches(&self, row: &QueryRow) -> bool {
        let q = self.query_contains.trim().to_ascii_lowercase();
        if !q.is_empty() && !row.query.to_ascii_lowercase().contains(&q) {
            return false;
        }
        if !self.schema.trim().is_empty() {
            let want = self.schema.trim();
            let schema_ok = row
                .schema
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want));
            let db_ok = row
                .database
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want));
            if !schema_ok && !db_ok {
                return false;
            }
        }
        if !self.table.trim().is_empty() && !self.table_matches(row, self.table.trim()) {
            return false;
        }
        if !self.user.trim().is_empty() {
            let want = self.user.trim();
            if !row
                .user
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(want))
            {
                return false;
            }
        }
        if self.min_calls.is_some_and(|min| row.calls < min) {
            return false;
        }
        if self.min_total_ms.is_some_and(|min| row.total_time_ms < min) {
            return false;
        }
        if self.min_mean_ms.is_some_and(|min| row.mean_time_ms < min) {
            return false;
        }
        if self
            .min_rows_examined
            .is_some_and(|min| row.rows_examined.is_none_or(|v| v < min))
        {
            return false;
        }
        if self
            .min_rows_returned
            .is_some_and(|min| row.rows_sent.is_none_or(|v| v < min))
        {
            return false;
        }
        if self.only_no_index && row.no_index_used.unwrap_or(0) == 0 {
            return false;
        }
        if self.only_tmp_disk && row.tmp_disk_tables.unwrap_or(0) == 0 {
            return false;
        }
        true
    }

    fn table_matches(&self, row: &QueryRow, want: &str) -> bool {
        let want = want.to_ascii_lowercase();
        row.tables.iter().any(|t| {
            let t = t.to_ascii_lowercase();
            t == want
                || t.ends_with(&format!(".{want}"))
                || t.trim_matches(|c| c == '"' || c == '`').contains(&want)
        })
    }
}

/// A filter + ordering combination saved by the user. Stored in SQLite and
/// exchanged as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `None` means the view is valid for every engine.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "view_engine"
    )]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub filters: FilterSet,
    #[serde(default)]
    pub sort: SortSpec,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// A saved view's engine. `"demo"` (written by older versions, when the demo
/// counted as an engine) means "any engine".
fn view_engine<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Engine>, D::Error> {
    match Option::<String>::deserialize(deserializer)? {
        None => Ok(None),
        Some(id) if id.eq_ignore_ascii_case("demo") => Ok(None),
        Some(id) => Engine::from_id(&id)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown engine {id:?}"))),
    }
}

