//! Runs `QuerySource` calls off the UI thread.
//!
//! The TUI sends a [`DbRequest`] and later drains [`DbResponse`]s from
//! [`DbHandle::try_recv`]; every request gets exactly one response, matched by
//! its [`RequestId`]. The background worker owns the connection, so requests
//! are executed one at a time in submission order.
//!
//! [`DbHandle::inline`] executes each request synchronously inside `send`
//! (the response is ready on the next `try_recv`). Tests use it to stay
//! deterministic without a thread.

use crate::QuerySource;
use anyhow::{Result, anyhow};
use db_tools_core::model::{PlanReport, QueryRow, SessionRow, TableSchema};
use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

#[derive(Debug, Clone)]
pub enum DbRequest {
    Queries,
    Sessions,
    Explain(Box<QueryRow>),
    ExplainForHistory {
        query_id: i64,
        row: Box<QueryRow>,
    },
    Schemas {
        tables: Vec<String>,
        default_schema: Option<String>,
    },
}

#[derive(Debug)]
pub enum DbPayload {
    Queries(Vec<QueryRow>),
    Sessions(Vec<SessionRow>),
    Plan(Box<PlanReport>),
    HistoryPlan {
        query_id: i64,
        report: Box<PlanReport>,
    },
    Schemas(Vec<TableSchema>),
}

#[derive(Debug)]
pub struct DbResponse {
    pub id: RequestId,
    /// Time spent executing the request on the source.
    pub elapsed: Duration,
    pub result: Result<DbPayload>,
}

pub struct DbHandle {
    next_id: u64,
    mode: Mode,
}

enum Mode {
    Thread {
        tx: Sender<(RequestId, DbRequest)>,
        rx: Receiver<DbResponse>,
        /// Requests sent but not yet answered; answered with an error if the
        /// worker disappears.
        outstanding: HashSet<RequestId>,
        failed: VecDeque<RequestId>,
    },
    Inline {
        source: Box<dyn QuerySource>,
        ready: VecDeque<DbResponse>,
    },
}

const WORKER_GONE: &str = "database worker stopped unexpectedly";

impl DbHandle {
    /// Move `source` to a background thread. Dropping the handle closes the
    /// request channel; the thread exits after finishing its current request
    /// and is never joined, so quitting is not blocked by a slow query.
    pub fn spawn(mut source: Box<dyn QuerySource>) -> Result<Self> {
        let (tx, req_rx) = mpsc::channel::<(RequestId, DbRequest)>();
        let (resp_tx, rx) = mpsc::channel::<DbResponse>();
        thread::Builder::new()
            .name("db-worker".into())
            .spawn(move || {
                for (id, request) in req_rx {
                    let response = execute(source.as_mut(), id, request);
                    if resp_tx.send(response).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| anyhow!("cannot start database worker thread: {e}"))?;
        Ok(Self {
            next_id: 0,
            mode: Mode::Thread {
                tx,
                rx,
                outstanding: HashSet::new(),
                failed: VecDeque::new(),
            },
        })
    }

    /// Execute requests synchronously on the calling thread.
    pub fn inline(source: Box<dyn QuerySource>) -> Self {
        Self {
            next_id: 0,
            mode: Mode::Inline {
                source,
                ready: VecDeque::new(),
            },
        }
    }

    pub fn send(&mut self, request: DbRequest) -> RequestId {
        self.next_id += 1;
        let id = RequestId(self.next_id);
        match &mut self.mode {
            Mode::Thread {
                tx,
                outstanding,
                failed,
                ..
            } => {
                if tx.send((id, request)).is_ok() {
                    outstanding.insert(id);
                } else {
                    failed.push_back(id);
                }
            }
            Mode::Inline { source, ready } => {
                ready.push_back(execute(source.as_mut(), id, request));
            }
        }
        id
    }

    /// The next finished response, if any. Never blocks.
    pub fn try_recv(&mut self) -> Option<DbResponse> {
        match &mut self.mode {
            Mode::Inline { ready, .. } => ready.pop_front(),
            Mode::Thread {
                rx,
                outstanding,
                failed,
                ..
            } => {
                if let Some(id) = failed.pop_front() {
                    return Some(gone(id));
                }
                match rx.try_recv() {
                    Ok(response) => {
                        outstanding.remove(&response.id);
                        Some(response)
                    }
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        let id = *outstanding.iter().min_by_key(|id| id.0)?;
                        outstanding.remove(&id);
                        Some(gone(id))
                    }
                }
            }
        }
    }
}

fn gone(id: RequestId) -> DbResponse {
    DbResponse {
        id,
        elapsed: Duration::ZERO,
        result: Err(anyhow!(WORKER_GONE)),
    }
}

fn execute(source: &mut dyn QuerySource, id: RequestId, request: DbRequest) -> DbResponse {
    let started = Instant::now();
    let result = match request {
        DbRequest::Queries => source.fetch_queries().map(DbPayload::Queries),
        DbRequest::Sessions => source.fetch_sessions().map(DbPayload::Sessions),
        DbRequest::Explain(row) => source
            .explain_query(&row)
            .map(|plan| DbPayload::Plan(Box::new(plan))),
        DbRequest::ExplainForHistory { query_id, row } => source
            .explain_for_history(&row)
            .map(|plan| DbPayload::HistoryPlan {
                query_id,
                report: Box::new(plan),
            }),
        DbRequest::Schemas {
            tables,
            default_schema,
        } => source
            .fetch_table_schemas(&tables, default_schema.as_deref())
            .map(DbPayload::Schemas),
    };
    DbResponse {
        id,
        elapsed: started.elapsed(),
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoSource;
    use anyhow::bail;

    /// Delegates to the demo source after sleeping; panics on `fetch_sessions`.
    struct SlowSource {
        delay: Duration,
        inner: DemoSource,
    }

    impl QuerySource for SlowSource {
        fn fetch_queries(&mut self) -> Result<Vec<QueryRow>> {
            thread::sleep(self.delay);
            self.inner.fetch_queries()
        }
        fn fetch_sessions(&mut self) -> Result<Vec<SessionRow>> {
            panic!("simulated driver panic");
        }
        fn fetch_table_schemas(
            &mut self,
            _tables: &[String],
            _default_schema: Option<&str>,
        ) -> Result<Vec<TableSchema>> {
            bail!("no catalog access")
        }
        fn explain_query(&mut self, row: &QueryRow) -> Result<PlanReport> {
            thread::sleep(self.delay);
            self.inner.explain_query(row)
        }
    }

    fn slow(ms: u64) -> Box<dyn QuerySource> {
        Box::new(SlowSource {
            delay: Duration::from_millis(ms),
            inner: DemoSource::new(),
        })
    }

    fn wait(handle: &mut DbHandle) -> DbResponse {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(response) = handle.try_recv() {
                return response;
            }
            assert!(Instant::now() < deadline, "no response within 5 s");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn inline_answers_on_the_next_try_recv() {
        let mut handle = DbHandle::inline(Box::new(DemoSource::new()));
        assert!(handle.try_recv().is_none());
        let id = handle.send(DbRequest::Queries);
        let response = handle.try_recv().expect("inline response");
        assert_eq!(response.id, id);
        assert!(matches!(response.result, Ok(DbPayload::Queries(ref rows)) if !rows.is_empty()));
        assert!(handle.try_recv().is_none());
    }

    #[test]
    fn spawned_send_does_not_block_and_preserves_order() {
        let mut handle = DbHandle::spawn(slow(200)).unwrap();
        let started = Instant::now();
        let first = handle.send(DbRequest::Queries);
        let second = handle.send(DbRequest::Schemas {
            tables: vec!["t".into()],
            default_schema: None,
        });
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(handle.try_recv().is_none());

        let response = wait(&mut handle);
        assert_eq!(response.id, first);
        assert!(response.elapsed >= Duration::from_millis(200));
        assert!(matches!(response.result, Ok(DbPayload::Queries(_))));

        let response = wait(&mut handle);
        assert_eq!(response.id, second);
        assert!(response.result.is_err());
    }

    #[test]
    fn a_dead_worker_answers_outstanding_requests_with_errors() {
        let mut handle = DbHandle::spawn(slow(0)).unwrap();
        let crashed = handle.send(DbRequest::Sessions);
        let response = wait(&mut handle);
        assert_eq!(response.id, crashed);
        assert!(format!("{:#}", response.result.unwrap_err()).contains(WORKER_GONE));

        let after = handle.send(DbRequest::Queries);
        let response = wait(&mut handle);
        assert_eq!(response.id, after);
        assert!(response.result.is_err());
        assert!(handle.try_recv().is_none());
    }

    #[test]
    fn dropping_the_handle_does_not_wait_for_a_slow_request() {
        let mut handle = DbHandle::spawn(slow(2_000)).unwrap();
        handle.send(DbRequest::Queries);
        let started = Instant::now();
        drop(handle);
        assert!(started.elapsed() < Duration::from_millis(100));
    }
}
