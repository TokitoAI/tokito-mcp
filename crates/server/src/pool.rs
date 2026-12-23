//! A fixed set of read-only SQLite connections shared by every handler.
//!
//! [`Pool::run`] is the only way to reach a connection. It waits for a free one
//! without occupying a thread, then runs the query on the blocking pool.

use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, InterruptHandle};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinError, JoinHandle};

#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

struct Inner {
    idle: Mutex<Vec<Connection>>,
    /// One permit per idle connection.
    free: Arc<Semaphore>,
    size: usize,
}

impl Inner {
    fn idle(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.idle.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A checked-out connection. Dropping it returns the connection, whether the
/// query returned, panicked, or never started.
struct Lease {
    conn: Option<Connection>,
    pool: Arc<Inner>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Runs before `_permit` drops, so a waiter always finds a connection.
        if let Some(conn) = self.conn.take() {
            self.pool.idle().push(conn);
        }
    }
}

/// What a query's caller and its blocking task share.
#[derive(Default)]
struct Query {
    cancelled: bool,
    /// Set only while this query owns its connection, so an interrupt can never
    /// reach the connection's next user.
    running: Option<InterruptHandle>,
}

fn lock(query: &Mutex<Query>) -> MutexGuard<'_, Query> {
    query.lock().unwrap_or_else(|p| p.into_inner())
}

/// Held by the caller. A caller that goes away unschedules its query, or
/// interrupts it if it is already running.
struct Caller<T> {
    task: JoinHandle<T>,
    query: Arc<Mutex<Query>>,
}

impl<T> Drop for Caller<T> {
    fn drop(&mut self) {
        self.task.abort();
        let mut query = lock(&self.query);
        query.cancelled = true;
        // Interrupt under the lock: the task cannot give up the connection meanwhile.
        if let Some(handle) = &query.running {
            handle.interrupt();
        }
    }
}

/// Held by the blocking task while it uses the connection.
struct Running<'a>(&'a Mutex<Query>);

impl<'a> Running<'a> {
    /// `None` if the caller has already gone.
    fn start(query: &'a Mutex<Query>, handle: InterruptHandle) -> Option<Self> {
        let mut state = lock(query);
        if state.cancelled {
            return None;
        }
        state.running = Some(handle);
        Some(Self(query))
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        lock(self.0).running = None;
    }
}

impl Pool {
    /// Connections to open by default: one per CPU, at least 2 and at most 8.
    pub fn default_size() -> usize {
        std::thread::available_parallelism()
            .map_or(2, std::num::NonZeroUsize::get)
            .clamp(2, 8)
    }

    pub fn new(connections: Vec<Connection>) -> Self {
        let size = connections.len();
        Self {
            inner: Arc::new(Inner {
                idle: Mutex::new(connections),
                free: Arc::new(Semaphore::new(size)),
                size,
            }),
        }
    }

    pub fn size(&self) -> usize {
        self.inner.size
    }

    /// Run `query` on a free connection, off the async workers. A panic in
    /// `query` comes back as a [`JoinError`]. Dropping the returned future
    /// interrupts a `query` that is already running.
    pub async fn run<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> T + Send + 'static,
    ) -> Result<T, JoinError> {
        let permit = self
            .inner
            .free
            .clone()
            .acquire_owned()
            .await
            .expect("the pool semaphore is never closed");
        let lease = Lease {
            conn: self.inner.idle().pop(),
            pool: self.inner.clone(),
            _permit: permit,
        };
        let state = Arc::new(Mutex::new(Query::default()));
        let shared = state.clone();
        let task = tokio::task::spawn_blocking(move || {
            // Borrow the whole lease so the closure owns it, not just `conn`.
            let lease = &lease;
            let conn = lease
                .conn
                .as_ref()
                .expect("a permit guarantees an idle connection");
            // SQLite forgets an interrupt once no statement is running. This
            // one stays unfinished, so an interrupt that lands before or between
            // the statements of `query` still stops them.
            let mut open = conn.prepare_cached("SELECT 1").expect("SELECT 1 prepares");
            let mut open = open.query([]).expect("SELECT 1 runs");
            open.next().expect("SELECT 1 returns a row");
            let _running = Running::start(&shared, conn.get_interrupt_handle())?;
            Some(query(conn))
        });
        let mut caller = Caller { task, query: state };
        let output = (&mut caller.task).await?;
        Ok(output.expect("only a dropped caller cancels its query"))
    }
}
