//! A fixed set of read-only SQLite connections shared by every handler.
//!
//! [`Pool::run`] is the only way to reach a connection. It waits for a free one
//! without occupying a thread, then runs the query on the blocking pool.

use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;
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

/// Unschedules a blocking task that has not started when its caller goes away.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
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
    /// `query` comes back as a [`JoinError`].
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
        let mut task = AbortOnDrop(tokio::task::spawn_blocking(move || {
            // Borrow the whole lease so the closure owns it, not just `conn`.
            let lease = &lease;
            query(
                lease
                    .conn
                    .as_ref()
                    .expect("a permit guarantees an idle connection"),
            )
        }));
        (&mut task.0).await
    }
}
