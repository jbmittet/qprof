use crate::sha256::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

// ------------------------------------------------------------------ Plan hash

/// How the statement was supplied to EXPLAIN when capturing a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// MySQL 8.0+ `QUERY_SAMPLE_TEXT` (in-memory only; literals are not saved).
    SampleText,
    /// Normalized digest text with `?` / `$n` placeholders replaced.
    #[default]
    DigestApprox,
    /// Synthetic demo plan.
    Demo,
}

impl PlanSource {
    pub fn id(self) -> &'static str {
        match self {
            PlanSource::SampleText => "sample_text",
            PlanSource::DigestApprox => "digest_approx",
            PlanSource::Demo => "demo",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s {
            "sample_text" => PlanSource::SampleText,
            "demo" => PlanSource::Demo,
            _ => PlanSource::DigestApprox,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            PlanSource::SampleText => "sample",
            PlanSource::DigestApprox => "digest",
            PlanSource::Demo => "demo",
        }
    }
}

/// One structural node in a canonicalized execution plan. Volatile planner
/// estimates (cost, row counts, widths, filtered %) and query literals are
/// intentionally excluded so the hash changes only when plan structure changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub depth: usize,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_parts: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub flags: BTreeSet<String>,
}

/// Cost-free, literal-free structural signature of an execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanSignature {
    pub steps: Vec<PlanStep>,
}

impl PlanSignature {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Canonical textual representation fed into the structural hash.
    /// Each string field is length-prefixed (`len:val`) so quoted SQL
    /// identifiers containing delimiters (`|`, `,`, `\n`) cannot collide.
    pub(crate) fn canonical_text(&self) -> String {
        fn push_tagged(out: &mut String, tag: &str, val: &str) {
            out.push_str(&format!("|{tag}={}:{val}", val.len()));
        }
        let mut out = String::new();
        for step in &self.steps {
            out.push_str(&format!("d={}", step.depth));
            push_tagged(&mut out, "op", &step.op);
            if let Some(table) = &step.table {
                push_tagged(&mut out, "t", table);
            }
            if let Some(access) = &step.access {
                push_tagged(&mut out, "a", access);
            }
            if let Some(index) = &step.index {
                push_tagged(&mut out, "k", index);
            }
            if !step.key_parts.is_empty() {
                out.push_str(&format!("|kp={}", step.key_parts.len()));
                for kp in &step.key_parts {
                    out.push_str(&format!(",{}:{kp}", kp.len()));
                }
            }
            if !step.flags.is_empty() {
                out.push_str(&format!("|f={}", step.flags.len()));
                for f in &step.flags {
                    out.push_str(&format!(",{}:{f}", f.len()));
                }
            }
            out.push('\n');
        }
        out
    }

    /// Deterministic SHA-256 hex digest of the canonical plan structure.
    pub fn hash(&self) -> String {
        sha256_hex(self.canonical_text().as_bytes())
    }

    /// One-line human summary of the plan's table accesses and major flags.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let mut extra_flags: BTreeSet<&str> = BTreeSet::new();

        for step in &self.steps {
            if let Some(table) = &step.table {
                let mut desc = match (&step.access, &step.index) {
                    (Some(access), Some(index)) => format!("{table}: {access} ({index})"),
                    (Some(access), None) => format!("{table}: {access}"),
                    (None, Some(index)) => format!("{table}: {} ({index})", step.op),
                    (None, None) => format!("{table}: {}", step.op),
                };
                if !step.flags.is_empty() {
                    let flags: Vec<&str> = step.flags.iter().map(String::as_str).collect();
                    desc.push_str(&format!(" [{}]", flags.join(", ")));
                }
                parts.push(desc);
            } else {
                for flag in &step.flags {
                    extra_flags.insert(flag.as_str());
                }
            }
        }

        if parts.is_empty() {
            parts = self
                .steps
                .iter()
                .take(4)
                .map(|s| s.op.clone())
                .collect();
        }
        let mut line = parts.join(" → ");
        if !extra_flags.is_empty() {
            let flags: Vec<&str> = extra_flags.into_iter().collect();
            if !line.is_empty() {
                line.push_str(" · ");
            }
            line.push_str(&flags.join(", "));
        }
        line
    }
}

/// One stored plan version recorded when the structural hash changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanVersion {
    pub id: i64,
    pub plan_hash: String,
    pub captured_at: i64,
    pub plan_source: PlanSource,
    pub summary: String,
    pub canonical_json: String,
    pub rendered_plan: String,
    pub diff_summary: String,
}

/// Produce concise, human-readable differences between two structural plans.
pub fn diff_signatures(old: &PlanSignature, new: &PlanSignature) -> Vec<String> {
    let mut changes = Vec::new();

    fn table_steps(sig: &PlanSignature) -> Vec<&PlanStep> {
        sig.steps.iter().filter(|s| s.table.is_some()).collect()
    }
    let old_tables = table_steps(old);
    let new_tables = table_steps(new);

    let old_order: Vec<&str> = old_tables
        .iter()
        .filter_map(|s| s.table.as_deref())
        .collect();
    let new_order: Vec<&str> = new_tables
        .iter()
        .filter_map(|s| s.table.as_deref())
        .collect();
    if old_order.len() > 1 && old_order != new_order {
        let mut old_sorted = old_order.clone();
        let mut new_sorted = new_order.clone();
        old_sorted.sort_unstable();
        new_sorted.sort_unstable();
        if old_sorted == new_sorted {
            changes.push(format!(
                "join order: [{}] → [{}]",
                old_order.join(", "),
                new_order.join(", ")
            ));
        }
    }

    let format_access = |step: &PlanStep| -> String {
        let base = step.access.as_deref().unwrap_or(step.op.as_str());
        match (&step.index, step.key_parts.is_empty()) {
            (Some(idx), false) => format!("{base} ({idx} [{}])", step.key_parts.join(",")),
            (Some(idx), true) => format!("{base} ({idx})"),
            (None, _) => base.to_string(),
        }
    };

    // Match table steps by table name (in order for repeated self-joins).
    let mut used_old = vec![false; old_tables.len()];
    for new_step in &new_tables {
        let Some(table) = new_step.table.as_deref() else {
            continue;
        };
        if let Some((idx, old_step)) = old_tables
            .iter()
            .enumerate()
            .find(|(i, s)| !used_old[*i] && s.table.as_deref() == Some(table))
        {
            used_old[idx] = true;
            let a = format_access(old_step);
            let b = format_access(new_step);
            if a != b {
                changes.push(format!("{table}: {a} → {b}"));
            }
        } else {
            changes.push(format!("+ {table}: {}", format_access(new_step)));
        }
    }
    for (idx, old_step) in old_tables.iter().enumerate() {
        if !used_old[idx]
            && let Some(table) = old_step.table.as_deref()
        {
            changes.push(format!("- {table}: {}", format_access(old_step)));
        }
    }

    // Compare aggregate structural flags (filesort, temporary_table, join_buffer, …).
    let collect_flags = |sig: &PlanSignature| -> BTreeSet<String> {
        sig.steps
            .iter()
            .flat_map(|s| s.flags.iter().cloned())
            .collect()
    };
    let old_flags = collect_flags(old);
    let new_flags = collect_flags(new);
    for flag in new_flags.difference(&old_flags) {
        changes.push(format!("+ {flag}"));
    }
    for flag in old_flags.difference(&new_flags) {
        changes.push(format!("- {flag}"));
    }

    // Compare join / high-level operator types when table accesses look unchanged
    // (e.g. PostgreSQL Nested Loop → Hash Join).
    if changes.is_empty() {
        fn ops(sig: &PlanSignature) -> Vec<&str> {
            sig.steps
                .iter()
                .filter(|s| s.table.is_none())
                .map(|s| s.op.as_str())
                .collect()
        }
        let old_ops = ops(old);
        let new_ops = ops(new);
        if old_ops != new_ops {
            changes.push(format!(
                "plan ops: [{}] → [{}]",
                old_ops.join(" → "),
                new_ops.join(" → ")
            ));
        }
    }

    if changes.is_empty() && old.hash() != new.hash() {
        changes.push("plan structure changed".to_string());
    }
    changes
}

