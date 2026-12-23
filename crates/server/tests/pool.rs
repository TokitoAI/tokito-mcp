//! The connection pool: queries run side by side, and no outcome of one query
//! costs the pool a connection.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

use axum::{body::Body, http::Request};
use tokito_mcp_server::{build_app, pool::Pool, state::AppState};
use tower::ServiceExt;

mod common;

/// Only reached when a test is failing, so it never paces a passing one.
const STUCK: Duration = Duration::from_secs(2);

struct Held {
    release: Vec<mpsc::Sender<()>>,
    queries: Vec<tokio::task::JoinHandle<()>>,
}

impl Held {
    async fn release(self) {
        drop(self.release);
        for query in self.queries {
            query.await.unwrap();
        }
    }
}

/// Start `count` queries and return once all of them are running at the same
/// time, each on its own connection.
async fn hold(pool: &Pool, count: usize) -> Held {
    let (inside, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let mut held = Held {
        release: Vec::new(),
        queries: Vec::new(),
    };
    for _ in 0..count {
        let (release, released) = mpsc::channel::<()>();
        let (pool, inside) = (pool.clone(), inside.clone());
        held.release.push(release);
        held.queries.push(tokio::spawn(async move {
            pool.run(move |conn| {
                conn.query_row("SELECT COUNT(*) FROM symbol", [], |r| r.get::<_, i64>(0))
                    .unwrap();
                inside.send(()).unwrap();
                let _ = released.recv_timeout(STUCK * 2);
            })
            .await
            .unwrap();
        }));
    }
    for n in 0..count {
        tokio::time::timeout(STUCK, entered.recv())
            .await
            .unwrap_or_else(|_| panic!("only {n} of {count} queries ran at once"));
    }
    held
}

async fn libraries(state: AppState) -> axum::http::StatusCode {
    let req = Request::builder()
        .uri("/v1/libraries")
        .body(Body::empty())
        .unwrap();
    let call = build_app(state).oneshot(req);
    tokio::time::timeout(STUCK, call)
        .await
        .expect("request waited for another query")
        .unwrap()
        .status()
}

#[tokio::test]
async fn queries_overlap_on_several_connections() {
    let state = common::fixture_app_state();
    assert!(state.pool.size() >= 2);
    let held = hold(&state.pool, state.pool.size() - 1).await;
    assert_eq!(libraries(state.clone()).await, 200);
    held.release().await;
}

#[tokio::test]
async fn a_panicking_query_leaves_the_pool_at_full_size() {
    let state = common::fixture_app_state();
    for _ in 0..state.pool.size() * 2 {
        let outcome = state
            .pool
            .run(|_| -> () { panic!("deliberate panic in a query") })
            .await;
        assert!(outcome.unwrap_err().is_panic());
    }
    hold(&state.pool, state.pool.size()).await.release().await;
    assert_eq!(libraries(state).await, 200);
}

#[tokio::test]
async fn a_cancelled_wait_never_runs_its_query() {
    let state = common::fixture_app_state();
    let held = hold(&state.pool, state.pool.size()).await;
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    {
        let waiting = state.pool.run(move |_| flag.store(true, Ordering::SeqCst));
        // Polled once, so it is queued for a connection, then dropped.
        assert!(futures::FutureExt::now_or_never(waiting).is_none());
    }
    held.release().await;
    hold(&state.pool, state.pool.size()).await.release().await;
    assert!(!ran.load(Ordering::SeqCst));
}

#[test]
fn a_cancelled_query_that_has_not_started_never_runs() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let state = common::fixture_app_state();
        // The only blocking thread is busy, so the query below cannot start.
        let (release, released) = mpsc::channel::<()>();
        let busy = tokio::task::spawn_blocking(move || released.recv_timeout(STUCK));
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        {
            let queued = state.pool.run(move |_| flag.store(true, Ordering::SeqCst));
            assert!(futures::FutureExt::now_or_never(queued).is_none());
        }
        drop(release);
        let _ = busy.await.unwrap();
        // A later query runs after anything still queued ahead of it.
        state.pool.run(|_| ()).await.unwrap();
        assert!(!ran.load(Ordering::SeqCst));
    });
}

/// Runs for seconds, long enough to tell an interrupt from a finished query.
const SLOW_SQL: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                        SELECT COUNT(*) FROM (SELECT x FROM c LIMIT 30000000)";

fn count(conn: &rusqlite::Connection, sql: &str) -> rusqlite::Result<i64> {
    conn.query_row(sql, [], |r| r.get(0))
}

/// The caller leaves between two statements, when SQLite has none running.
#[tokio::test]
async fn a_dropped_query_is_interrupted_even_between_statements() {
    let state = common::fixture_app_state();
    let (inside, entered) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel::<()>();
    let (report, outcome) = tokio::sync::oneshot::channel();
    let mut query = Box::pin(state.pool.run(move |conn| {
        count(conn, "SELECT COUNT(*) FROM symbol").unwrap();
        inside.send(()).unwrap();
        let _ = released.recv_timeout(STUCK);
        let _ = report.send(count(conn, SLOW_SQL));
    }));
    tokio::select! {
        _ = &mut query => panic!("the query was not held"),
        entered = entered => entered.unwrap(),
    }
    drop(query);
    release.send(()).unwrap();

    let outcome = tokio::time::timeout(STUCK, outcome)
        .await
        .expect("the dropped query kept running")
        .unwrap();
    assert_eq!(
        outcome.unwrap_err().sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
}

#[tokio::test]
async fn a_late_cancel_never_interrupts_the_next_user() {
    let pool = Pool::new(vec![rusqlite::Connection::open_in_memory().unwrap()]);
    // Started, finished on its thread, and never polled again.
    let mut finished = Box::pin(pool.run(|_| ()));
    assert!(futures::poll!(&mut finished).is_pending());

    let (inside, entered) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel::<()>();
    let next = tokio::spawn({
        let pool = pool.clone();
        async move {
            pool.run(move |conn| {
                let mut stmt = conn.prepare("VALUES (1), (2)").unwrap();
                let mut rows = stmt.query([]).unwrap();
                rows.next().unwrap();
                inside.send(()).unwrap();
                let _ = released.recv_timeout(STUCK);
                rows.next().map(|row| row.is_some())
            })
            .await
        }
    });
    tokio::time::timeout(STUCK, entered)
        .await
        .expect("the connection never came free")
        .unwrap();
    drop(finished);
    release.send(()).unwrap();
    assert_eq!(next.await.unwrap().unwrap(), Ok(true));
}
