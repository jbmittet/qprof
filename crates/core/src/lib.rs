//! Engine-neutral core of qprof: the query/plan model, formatting, SQL text
//! heuristics, diagnosis and plan-step attribution. No terminal or database
//! driver dependencies.

pub mod attribution;
pub mod diagnose;
pub mod fmt;
pub mod history;
pub mod model;
pub mod rates;
pub(crate) mod sha256;
pub mod sql;
