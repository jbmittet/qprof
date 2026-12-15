//! Runs `QuerySource` calls off the UI thread.
//!
//! The TUI sends a [`DbRequest`] and later drains [`DbResponse`]s from
//! [`DbHandle::try_recv`]; every request gets exactly one response, matched by
//! its [`RequestId`]. The background worker owns the connection and executes
//! requests one at a time using a bounded two-tier priority queue:
//! - Interactive requests (`Queries`, `Sessions`, `Explain`, `Schemas`) always
//!   run ahead of queued background `ExplainForHistory` requests (FIFO within
//!   each tier).
//! - Duplicate queued `Queries` or `Sessions` refreshes coalesce so only the
//!   latest pending refresh executes.
//!
//! [`DbHandle::inline`] executes each request synchronously inside `send`
//! (the response is ready on the next `try_recv`). Tests use it to stay
//! deterministic without a thread.

use crate::{QueryBatch, QuerySource};
use anyhow::{Result, anyhow};
use qprof_core::model::{PlanReport, QueryRow, SessionRow, TableSchema};
use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

#[derive(Debug, Clone)]
pub enum DbRequest {
    Queries,
    Sessions,
    Explain(Box<QueryRow>),
    ExplainForHistory(Box<QueryRow>),
    Schemas {
        tables: Vec<String>,
        default_schema: Option<String>,
    },
}

impl DbRequest {
    fn is_background(&self) -> bool {
        matches!(self, DbRequest::ExplainForHistory(_))
    }
}

#[derive(Debug)]
pub enum DbPayload {
    Queries(QueryBatch),
    Sessions(Vec<SessionRow>),
    Plan(Box<PlanReport>),
    HistoryPlan(Box<PlanReport>),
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

/// Hard cap on pending queued requests so a slow or wedged server cannot grow
/// the worker queue without bound.
const MAX_QUEUED_REQUESTS: usize = 64;

#[derive(Default)]
struct QueueState {
    interactive: VecDeque<(RequestId, DbRequest)>,
    background: VecDeque<(RequestId, DbRequest)>,
    closed: bool,
    dead: bool,
}

impl QueueState {
    fn len(&self) -> usize {
        self.interactive.len() + self.background.len()
    }

    fn pop_next(&mut self) -> Option<(RequestId, DbRequest)> {
        self.interactive
            .pop_front()
            .or_else(|| self.background.pop_front())
    }
}

/// Marks the queue dead when the worker thread exits (normally or via panic)
/// so subsequent `send()` calls fail immediately instead of enqueueing forever.
struct WorkerExitGuard(Arc<(Mutex<QueueState>, Condvar)>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.0.lock() {
            state.dead = true;
            self.0.1.notify_all();
        }
    }
}

enum Mode {
    Thread {
        queue: Arc<(Mutex<QueueState>, Condvar)>,
        rx: Receiver<DbResponse>,
        /// Requests sent but not yet answered; answered with an error if the
        /// worker disappears.
        outstanding: HashSet<RequestId>,
        /// Responses generated locally without running on the worker (worker
        /// gone, coalesced duplicate refresh, or queue full).
        immediate: VecDeque<DbResponse>,
    },
    Inline {
        source: Box<dyn QuerySource>,
        ready: VecDeque<DbResponse>,
    },
}

const WORKER_GONE: &str = "database worker stopped unexpectedly";
const REQUEST_SUPERSEDED: &str = "superseded by a newer refresh request";
const QUEUE_FULL: &str = "database worker queue is full";

impl Drop for DbHandle {
    fn drop(&mut self) {
        if let Mode::Thread { queue, .. } = &self.mode
            && let Ok(mut state) = queue.0.lock()
        {
            state.closed = true;
            queue.1.notify_all();
        }
    }
}

impl DbHandle {
    /// Move `source` to a background thread. Dropping the handle signals the
    /// queue closed; the thread exits after finishing its current request and
    /// is never joined, so quitting is not blocked by a slow query.
    pub fn spawn(mut source: Box<dyn QuerySource>) -> Result<Self> {
        let queue = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let (resp_tx, rx) = mpsc::channel::<DbResponse>();
        thread::Builder::new()
            .name("db-worker".into())
            .spawn(move || {
                let _guard = WorkerExitGuard(Arc::clone(&worker_queue));
                loop {
                    let next = {
                        let (lock, cvar) = &*worker_queue;
                        let Ok(mut state) = lock.lock() else {
                            break;
                        };
                        while state.interactive.is_empty()
                            && state.background.is_empty()
                            && !state.closed
                        {
                            let Ok(guard) = cvar.wait(state) else {
                                return;
                            };
                            state = guard;
                        }
                        if state.closed {
                            break;
                        }
                        state.pop_next()
                    };
                    let Some((id, request)) = next else {
                        continue;
                    };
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
                queue,
                rx,
                outstanding: HashSet::new(),
                immediate: VecDeque::new(),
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
                queue,
                outstanding,
                immediate,
                ..
            } => {
                let (lock, cvar) = &**queue;
                let Ok(mut state) = lock.lock() else {
                    immediate.push_back(error_response(id, WORKER_GONE));
                    return id;
                };
                if state.closed || state.dead {
                    immediate.push_back(error_response(id, WORKER_GONE));
                    return id;
                }

                // Coalesce duplicate queued Queries/Sessions refreshes so stale
                // polls never pile up behind a slow server.
                if matches!(request, DbRequest::Queries | DbRequest::Sessions)
                    && let Some(pos) = state.interactive.iter().position(|(_, queued)| {
                        std::mem::discriminant(queued) == std::mem::discriminant(&request)
                    })
                    && let Some((old_id, _)) = state.interactive.remove(pos)
                {
                    outstanding.remove(&old_id);
                    immediate.push_back(error_response(old_id, REQUEST_SUPERSEDED));
                }

                // Enforce bounded queue capacity; interactive requests may evict
                // the oldest queued background history EXPLAIN to stay responsive.
                if state.len() >= MAX_QUEUED_REQUESTS {
                    if !request.is_background()
                        && let Some((evicted_id, _)) = state.background.pop_front()
                    {
                        outstanding.remove(&evicted_id);
                        immediate.push_back(error_response(evicted_id, QUEUE_FULL));
                    } else {
                        immediate.push_back(error_response(id, QUEUE_FULL));
                        return id;
                    }
                }

                if request.is_background() {
                    state.background.push_back((id, request));
                } else {
                    state.interactive.push_back((id, request));
                }
                outstanding.insert(id);
                cvar.notify_one();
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
                immediate,
                ..
            } => {
                if let Some(resp) = immediate.pop_front() {
                    return Some(resp);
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
                        Some(error_response(id, WORKER_GONE))
                    }
                }
            }
        }
    }
}

fn error_response(id: RequestId, message: &'static str) -> DbResponse {
    DbResponse {
        id,
        elapsed: Duration::ZERO,
        result: Err(anyhow!(message)),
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
        DbRequest::ExplainForHistory(row) => source
            .explain_for_history(&row)
            .map(|plan| DbPayload::HistoryPlan(Box::new(plan))),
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
        fn fetch_queries(&mut self) -> Result<QueryBatch> {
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
        fn explain_for_history(&mut self, row: &QueryRow) -> Result<PlanReport> {
            thread::sleep(self.delay);
            self.inner.explain_for_history(row)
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
        assert!(
            matches!(response.result, Ok(DbPayload::Queries(ref batch)) if !batch.rows.is_empty())
        );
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
    fn interactive_requests_preempt_queued_background_history_explains() {
        let mut handle = DbHandle::spawn(slow(150)).unwrap();
        let row = QueryRow {
            digest: "d1".into(),
            query: "SELECT id FROM orders WHERE id = ?".into(),
            ..Default::default()
        };
        // Occupy the worker with one in-flight Queries request, then queue two
        // background ExplainForHistory requests and an interactive Schemas lookup.
        let in_flight = handle.send(DbRequest::Queries);
        thread::sleep(Duration::from_millis(30));
        let bg1 = handle.send(DbRequest::ExplainForHistory(Box::new(row.clone())));
        let bg2 = handle.send(DbRequest::ExplainForHistory(Box::new(row)));
        let interactive = handle.send(DbRequest::Schemas {
            tables: vec!["orders".into()],
            default_schema: None,
        });

        let r0 = wait(&mut handle);
        assert_eq!(r0.id, in_flight);
        // Interactive request must run BEFORE the two queued background EXPLAINs.
        let r1 = wait(&mut handle);
        assert_eq!(r1.id, interactive);
        let r2 = wait(&mut handle);
        assert_eq!(r2.id, bg1);
        let r3 = wait(&mut handle);
        assert_eq!(r3.id, bg2);
    }

    #[test]
    fn duplicate_queued_refreshes_coalesce() {
        let mut handle = DbHandle::spawn(slow(150)).unwrap();
        let row = QueryRow {
            digest: "d1".into(),
            query: "SELECT id FROM orders WHERE id = ?".into(),
            ..Default::default()
        };
        // Block the worker on an Explain so two queued Queries requests wait together.
        let blocker = handle.send(DbRequest::Explain(Box::new(row)));
        thread::sleep(Duration::from_millis(30));
        let stale_q = handle.send(DbRequest::Queries);
        let fresh_q = handle.send(DbRequest::Queries);

        // The superseded refresh fails immediately without hitting the worker.
        let superseded = handle.try_recv().expect("superseded response immediately");
        assert_eq!(superseded.id, stale_q);
        assert!(format!("{:#}", superseded.result.unwrap_err()).contains(REQUEST_SUPERSEDED));

        let r_blocker = wait(&mut handle);
        assert_eq!(r_blocker.id, blocker);
        let r_fresh = wait(&mut handle);
        assert_eq!(r_fresh.id, fresh_q);
        assert!(matches!(r_fresh.result, Ok(DbPayload::Queries(_))));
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
