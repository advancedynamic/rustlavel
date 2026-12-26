//! The connection pool.
//!
//! Opening a connection costs a TCP handshake plus authentication, whatever the
//! database, which is far too much to pay per request. The pool keeps a small
//! set alive and hands them out, discarding any that broke or that a handler
//! left inside a transaction.
//!
//! It knows nothing about any particular database: it holds a [`Driver`], and
//! the driver knows the protocol.

use crate::dialect::Dialect;
use crate::driver::{Driver, DriverConnection};
use rustlavel_core::{Error, Result};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// How long a connection may sit idle before it is asked whether it is still
/// alive. A connection used a moment ago is not pinged: the check would cost a
/// round trip on every borrow to catch something that only happens to
/// connections nobody was using.
const PING_AFTER: Duration = Duration::from_secs(1);

/// How long a ping may take. A connection whose far end vanished without a
/// reset — a NAT table that forgot it — never answers, and waiting for it would
/// be slower than the failure the ping exists to avoid.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection waiting in the pool.
struct Idle {
    /// The credential generation it was opened under, so one belonging to a
    /// rotated credential can be told apart from one that is still current.
    generation: u64,
    /// When it was handed back, which is how long it has been unobserved.
    since: Instant,
    connection: Box<dyn DriverConnection>,
}

struct Inner {
    driver: Arc<dyn Driver>,
    idle: Mutex<VecDeque<Idle>>,
    /// Bounds how many connections exist at once, including those in use.
    permits: Arc<Semaphore>,
    /// [`PING_AFTER`], in nanoseconds, settable so a test can ask for zero
    /// instead of sleeping.
    ping_after: AtomicU64,
}

#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

impl Inner {
    /// The idle queue.
    ///
    /// **A synchronous lock, and that is the fix, not a detail.** Handing a
    /// connection back has to finish before its permit is released, and the
    /// hand-back happens in `Drop`, which cannot `await`. With an async lock
    /// the only option was `tokio::spawn`, which let the next caller win the
    /// permit, find this queue not yet refilled, and open another connection —
    /// measured at four and five connections from a pool allowed two.
    ///
    /// No lock here is ever held across an `await`: every critical section is
    /// a push, a pop or a drain, and anything slow — closing a connection —
    /// happens after the guard is gone.
    ///
    /// A poisoned lock is recovered rather than propagated. Poisoning means a
    /// thread panicked while holding it, and none of these sections can panic;
    /// taking the whole pool down over somebody else's panic would turn one
    /// failed request into every request failing.
    fn idle(&self) -> MutexGuard<'_, VecDeque<Idle>> {
        self.idle.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Pool {
    /// Create a pool. No connection is opened until one is needed, so an
    /// application still boots when the database is briefly unavailable.
    pub fn new(driver: Arc<dyn Driver>) -> Self {
        let permits = Arc::new(Semaphore::new(driver.max_connections().max(1)));
        Pool {
            inner: Arc::new(Inner {
                driver,
                idle: Mutex::new(VecDeque::new()),
                permits,
                ping_after: AtomicU64::new(PING_AFTER.as_nanos() as u64),
            }),
        }
    }

    /// Change how long a connection may sit idle before it is pinged on the way
    /// out. One second by default; zero pings every reused connection.
    pub fn set_ping_after(&self, idle: Duration) {
        self.inner
            .ping_after
            .store(idle.as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }

    /// Open one connection immediately, so a misconfiguration is reported at
    /// boot rather than on the first request.
    pub async fn verify(&self) -> Result<()> {
        let mut connection = self.acquire().await?;
        connection.simple_query("select 1").await?;
        Ok(())
    }

    pub fn driver(&self) -> &Arc<dyn Driver> {
        &self.inner.driver
    }

    pub fn dialect(&self) -> Arc<dyn Dialect> {
        self.inner.driver.dialect()
    }

    /// Take a connection, opening one if none is idle.
    pub async fn acquire(&self) -> Result<PooledConnection> {
        let permit = Arc::clone(&self.inner.permits)
            .acquire_owned()
            .await
            .map_err(|_| Error::msg("the database pool has been closed"))?;

        let generation = self.inner.driver.generation();

        let ping_after = Duration::from_nanos(self.inner.ping_after.load(Ordering::Relaxed));

        // Discard anything opened under a credential that has since been
        // replaced. Such a connection usually still *works* — a database
        // authenticates once, at connect time — which is exactly why it has to
        // be dropped deliberately: left alone it would keep an access granted
        // by a revoked account alive for as long as the process runs.
        loop {
            // Popped with the lock released again before anything is awaited.
            let Some(idle) = self.inner.idle().pop_front() else {
                break;
            };

            // Generation first: there is no point asking a connection whether
            // it is alive when it is about to be closed for another reason.
            if idle.generation != generation {
                idle.connection.close().await;
                continue;
            }

            let mut connection = idle.connection;

            // One that has sat idle may have died there. Asked *here*, on the
            // bare connection and before it is wrapped in a
            // [`PooledConnection`]: wrapped first, an `acquire` cancelled
            // mid-ping would run `Drop`, which puts the connection back in the
            // queue with a half-read reply still on the wire. Unwrapped, a
            // cancelled ping just drops the socket.
            if idle.since.elapsed() >= ping_after {
                let answered = matches!(
                    tokio::time::timeout(PING_TIMEOUT, connection.ping()).await,
                    Ok(Ok(()))
                );
                if !answered || connection.is_broken() {
                    connection.close().await;
                    continue;
                }
            }

            return Ok(PooledConnection {
                connection: Some(connection),
                generation,
                pool: Arc::clone(&self.inner),
                _permit: permit,
            });
        }

        let connection = self.inner.driver.connect().await?;
        Ok(PooledConnection {
            connection: Some(connection),
            generation,
            pool: Arc::clone(&self.inner),
            _permit: permit,
        })
    }

    /// How many connections are currently idle. Used by tests and diagnostics.
    pub async fn idle_count(&self) -> usize {
        self.inner.idle().len()
    }

    /// How many sockets this pool is holding open: idle plus borrowed.
    ///
    /// The number that matters to the *server*, which is a different number
    /// from the one the semaphore governs. A permit is held only while a
    /// connection is borrowed, so the semaphore caps concurrent use; a
    /// connection handed back sits in `idle` holding no permit and a very much
    /// open socket. An application with one pool never has to care. One with a
    /// pool per tenant does: fifty idle pools are five hundred sockets against
    /// a server whose default limit is a hundred, while every semaphore reads
    /// zero.
    pub async fn open_count(&self) -> usize {
        let borrowed = self
            .inner
            .driver
            .max_connections()
            .max(1)
            .saturating_sub(self.inner.permits.available_permits());
        self.inner.idle().len() + borrowed
    }

    /// Close up to `limit` idle connections, returning how many went.
    ///
    /// Only idle ones: a borrowed connection is in the middle of somebody's
    /// query, and taking it away would turn a capacity problem into a failed
    /// request. Freeing what is idle is enough — that is where a pool nobody
    /// is using keeps its sockets.
    pub async fn close_idle(&self, limit: usize) -> usize {
        let mut closed = 0;
        while closed < limit {
            let Some(idle) = self.inner.idle().pop_front() else { break };
            idle.connection.close().await;
            closed += 1;
        }
        closed
    }

    /// Close every idle connection.
    pub async fn close(&self) {
        // Taken out first and closed afterwards: closing is network I/O, and
        // nothing that slow may happen while the idle queue is locked.
        let drained: Vec<_> = self.inner.idle().drain(..).collect();
        for idle in drained {
            idle.connection.close().await;
        }
    }

    /// Close idle connections belonging to a superseded credential, now.
    ///
    /// [`Pool::acquire`] already refuses to hand one out, so this is not needed
    /// for correctness — it is for closing the window between a rotation and
    /// the next request on a quiet pool, where an idle session opened with a
    /// revoked account would otherwise sit there until somebody happened to
    /// need it. Connections currently lent out are left alone; they are retired
    /// when their borrower gives them back.
    ///
    /// Returns how many were closed.
    pub async fn retire_superseded(&self) -> usize {
        let generation = self.inner.driver.generation();

        // Sorted under the lock, closed outside it.
        let superseded: Vec<_> = {
            let mut idle = self.inner.idle();
            let mut superseded = Vec::new();
            let mut keeping = VecDeque::with_capacity(idle.len());
            for entry in idle.drain(..) {
                if entry.generation == generation {
                    keeping.push_back(entry);
                } else {
                    superseded.push(entry);
                }
            }
            *idle = keeping;
            superseded
        };

        let closed = superseded.len();
        for idle in superseded {
            idle.connection.close().await;
        }
        closed
    }
}

/// A connection borrowed from the pool, returned when dropped.
pub struct PooledConnection {
    connection: Option<Box<dyn DriverConnection>>,
    /// The credential generation this connection was opened under.
    generation: u64,
    pool: Arc<Inner>,
    /// Held for the lifetime of the borrow; releasing it lets another caller in.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl std::ops::Deref for PooledConnection {
    type Target = dyn DriverConnection;

    fn deref(&self) -> &(dyn DriverConnection + 'static) {
        self.connection.as_deref().expect("connection is present until drop")
    }
}

impl std::ops::DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut (dyn DriverConnection + 'static) {
        self.connection.as_deref_mut().expect("connection is present until drop")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else { return };

        // A broken connection, or one still inside a transaction, must not go
        // back into rotation: the next borrower would inherit the mess.
        if connection.is_broken() || connection.in_transaction() {
            tokio::spawn(async move { connection.close().await });
            return;
        }

        // A connection opened under a credential that has since been replaced
        // is closed rather than returned: this is the "busy connections go when
        // their borrower is finished" half of the rotation. Closing is the only
        // part that needs a task — nothing is waiting on it.
        if self.generation != self.pool.driver.generation() {
            tokio::spawn(async move { connection.close().await });
            return;
        }

        // **Back in the queue before this function returns**, and so before
        // `_permit` is dropped with the rest of the fields. That ordering is
        // the whole fix: the next caller cannot win this permit without also
        // finding this connection waiting for it.
        self.pool.idle().push_back(Idle {
            generation: self.generation,
            since: Instant::now(),
            connection,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Postgres;
    use crate::driver::BoxFuture;

    /// A driver that hands out connections and counts how many it opened, with
    /// a generation the test can move on by hand.
    struct Counting {
        opened: Arc<std::sync::atomic::AtomicUsize>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        generation: Arc<std::sync::atomic::AtomicU64>,
    }

    struct Nothing(Arc<std::sync::atomic::AtomicUsize>);

    impl DriverConnection for Nothing {
        fn query<'a>(
            &'a mut self,
            _sql: &'a str,
            _params: &'a [crate::value::Value],
        ) -> BoxFuture<'a, Result<crate::driver::QueryResult>> {
            Box::pin(async { Err(Error::msg("not a real connection")) })
        }

        fn simple_query<'a>(
            &'a mut self,
            _sql: &'a str,
        ) -> BoxFuture<'a, Result<crate::driver::QueryResult>> {
            Box::pin(async { Err(Error::msg("not a real connection")) })
        }

        fn is_broken(&self) -> bool {
            false
        }

        fn in_transaction(&self) -> bool {
            false
        }

        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {})
        }

        // `simple_query` above always fails, and the default ping goes through
        // it: left alone, every reused connection older than the threshold
        // would look dead.
        fn ping(&mut self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl Driver for Counting {
        fn dialect(&self) -> Arc<dyn Dialect> {
            Arc::new(Postgres)
        }

        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn DriverConnection>>> {
            self.opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let closed = Arc::clone(&self.closed);
            Box::pin(async move { Ok(Box::new(Nothing(closed)) as Box<dyn DriverConnection>) })
        }

        fn describe(&self) -> String {
            "test://counting".into()
        }

        fn generation(&self) -> u64 {
            self.generation.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    /// Counts connections like `Counting`, with a ceiling small enough that
    /// exceeding it is unmistakable.
    struct Capped {
        opened: Arc<std::sync::atomic::AtomicUsize>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        max: usize,
    }

    impl Driver for Capped {
        fn dialect(&self) -> Arc<dyn Dialect> {
            Arc::new(Postgres)
        }

        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn DriverConnection>>> {
            self.opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let closed = Arc::clone(&self.closed);
            Box::pin(async move { Ok(Box::new(Nothing(closed)) as Box<dyn DriverConnection>) })
        }

        fn describe(&self) -> String {
            "test://capped".into()
        }

        fn max_connections(&self) -> usize {
            self.max
        }
    }

    /// **The pool may never hold more connections than it was allowed.**
    ///
    /// Every connection here is healthy and outside any transaction, so each
    /// one handed back must be reused rather than joined by a new one. On a
    /// correct pool the number ever opened therefore cannot pass the ceiling,
    /// however hard it is hammered.
    ///
    /// It did. `PooledConnection`'s `Drop` returned the connection through
    /// `tokio::spawn`, but the permit — a field — was released as soon as
    /// `drop` returned. The next caller could win that permit, find the idle
    /// queue not yet refilled, and open another connection; the spawned task
    /// then added the original to an idle queue with no bound. The permit
    /// counted *borrowed* connections, and nothing counted the open ones.
    ///
    /// Invisible in any single test, and against a server merely wasteful —
    /// until enough pools overshoot at once to reach the server's own
    /// `max_connections`, which refuses whoever asks next. Found because
    /// SQLite's `:memory:` makes a second connection a second, empty database.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn a_pool_never_opens_more_connections_than_it_is_allowed() {
        const CEILING: usize = 2;
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pool = Pool::new(Arc::new(Capped {
            opened: Arc::clone(&opened),
            closed: Arc::clone(&closed),
            max: CEILING,
        }));

        let mut workers = Vec::new();
        for _ in 0..16 {
            let pool = pool.clone();
            workers.push(tokio::spawn(async move {
                for _ in 0..200 {
                    let connection = pool.acquire().await.expect("a connection");
                    // Give the scheduler a chance to interleave the drop with
                    // another task's acquire — the window the bug lives in.
                    tokio::task::yield_now().await;
                    drop(connection);
                }
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }

        let opened = opened.load(std::sync::atomic::Ordering::SeqCst);
        let closed = closed.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened <= CEILING,
            "a pool allowed {CEILING} connections opened {opened} ({closed} closed) \
             across 3,200 borrows"
        );
        assert!(
            pool.open_count().await <= CEILING,
            "{} connections are open in a pool allowed {CEILING}",
            pool.open_count().await
        );
    }

    fn counting() -> (
        Pool,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicU64>,
    ) {
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let driver = Counting {
            opened: Arc::clone(&opened),
            closed: Arc::clone(&closed),
            generation: Arc::clone(&generation),
        };
        (Pool::new(Arc::new(driver)), opened, closed, generation)
    }

    /// The drop handler returns the connection on a spawned task, so a test has
    /// to let the runtime run before the pool has it back.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_connection_comes_back_and_is_reused() {
        let (pool, opened, _, _) = counting();

        drop(pool.acquire().await.unwrap());
        settle().await;
        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(
            opened.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second borrow reused it"
        );
    }

    #[tokio::test]
    async fn an_idle_connection_from_a_rotated_credential_is_never_handed_out() {
        // It would still work — a database authenticates once, at connect — and
        // that is the danger: reusing it keeps access alive under an account
        // the store has already revoked.
        let (pool, opened, closed, generation) = counting();

        drop(pool.acquire().await.unwrap());
        settle().await;
        assert_eq!(pool.idle_count().await, 1);

        generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 2, "a fresh connection");
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1, "the stale one was closed");
    }

    #[tokio::test]
    async fn a_borrowed_connection_is_retired_when_it_comes_back() {
        // The other half of the rotation: nothing in flight is interrupted, but
        // a connection handed back after the credential changed does not go
        // into the idle set.
        let (pool, _, closed, generation) = counting();

        let borrowed = pool.acquire().await.unwrap();
        generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(borrowed);
        settle().await;

        assert_eq!(pool.idle_count().await, 0);
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retiring_early_closes_the_stale_and_keeps_the_current() {
        let (pool, _, closed, generation) = counting();

        // Two idle connections from the current generation.
        let first = pool.acquire().await.unwrap();
        let second = pool.acquire().await.unwrap();
        drop(first);
        drop(second);
        settle().await;
        assert_eq!(pool.idle_count().await, 2);

        generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(pool.retire_superseded().await, 2);
        assert_eq!(pool.idle_count().await, 0);
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 2);

        // And it leaves current ones alone.
        drop(pool.acquire().await.unwrap());
        settle().await;
        assert_eq!(pool.retire_superseded().await, 0);
        assert_eq!(pool.idle_count().await, 1);
    }

    #[tokio::test]
    async fn a_pool_with_static_credentials_never_retires_anything() {
        // Everything above must cost nothing for the ordinary case, where the
        // generation is zero on both sides forever.
        let (pool, opened, closed, _) = counting();

        for _ in 0..5 {
            drop(pool.acquire().await.unwrap());
            settle().await;
        }

        assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A driver that refuses to connect, so the pool can be tested with no
    /// database anywhere near it.
    struct Unreachable;

    impl Driver for Unreachable {
        fn dialect(&self) -> Arc<dyn Dialect> {
            Arc::new(Postgres)
        }

        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn DriverConnection>>> {
            Box::pin(async { Err(Error::msg("nothing is listening")) })
        }

        fn describe(&self) -> String {
            "test://unreachable".into()
        }

        fn max_connections(&self) -> usize {
            3
        }
    }

    #[tokio::test]
    async fn a_pool_opens_nothing_until_it_is_used() {
        let pool = Pool::new(Arc::new(Unreachable));
        assert_eq!(pool.idle_count().await, 0);
    }

    #[tokio::test]
    async fn acquiring_reports_the_drivers_failure() {
        let pool = Pool::new(Arc::new(Unreachable));

        let error = match pool.acquire().await {
            Err(error) => error.to_string(),
            Ok(_) => panic!("this driver cannot connect"),
        };
        assert!(error.contains("nothing is listening"), "{error}");
    }

    #[tokio::test]
    async fn the_pool_carries_its_drivers_dialect() {
        let pool = Pool::new(Arc::new(Unreachable));
        assert_eq!(pool.dialect().name(), "postgres");
    }

    /// A connection that can be killed from outside, the way a restarted
    /// server or a firewall that forgot the session kills one: nobody is using
    /// it when it happens.
    struct Mortal {
        rig: Arc<Rig>,
        /// This connection's own switch. A killed connection stays dead; one
        /// opened afterwards is alive, as a restarted server's would be.
        alive: Arc<std::sync::atomic::AtomicBool>,
    }

    impl DriverConnection for Mortal {
        fn query<'a>(
            &'a mut self,
            _sql: &'a str,
            _params: &'a [crate::value::Value],
        ) -> BoxFuture<'a, Result<crate::driver::QueryResult>> {
            Box::pin(async { Err(Error::msg("not a real connection")) })
        }

        fn simple_query<'a>(
            &'a mut self,
            _sql: &'a str,
        ) -> BoxFuture<'a, Result<crate::driver::QueryResult>> {
            Box::pin(async { Err(Error::msg("not a real connection")) })
        }

        fn is_broken(&self) -> bool {
            false
        }

        fn in_transaction(&self) -> bool {
            false
        }

        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            self.rig.closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {})
        }

        fn ping(&mut self) -> BoxFuture<'_, Result<()>> {
            self.rig.pings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let alive = self.alive.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(
                async move { if alive { Ok(()) } else { Err(Error::msg("server has gone away")) } },
            )
        }
    }

    /// The switches and counters a test reaches the driver through.
    #[derive(Default)]
    struct Rig {
        /// The switch of every connection opened so far.
        switches: Mutex<Vec<Arc<std::sync::atomic::AtomicBool>>>,
        generation: std::sync::atomic::AtomicU64,
        opened: std::sync::atomic::AtomicUsize,
        pings: std::sync::atomic::AtomicUsize,
        closed: std::sync::atomic::AtomicUsize,
    }

    impl Rig {
        fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
            counter.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Every connection opened so far stops answering.
        fn kill_all(&self) {
            for switch in self.switches.lock().unwrap().iter() {
                switch.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    struct Fragile(Arc<Rig>);

    impl Driver for Fragile {
        fn dialect(&self) -> Arc<dyn Dialect> {
            Arc::new(Postgres)
        }

        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn DriverConnection>>> {
            self.0.opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
            self.0.switches.lock().unwrap().push(Arc::clone(&alive));
            let connection = Mortal { rig: Arc::clone(&self.0), alive };
            Box::pin(async move { Ok(Box::new(connection) as Box<dyn DriverConnection>) })
        }

        fn describe(&self) -> String {
            "test://fragile".into()
        }

        fn generation(&self) -> u64 {
            self.0.generation.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn fragile() -> (Pool, Arc<Rig>) {
        let rig = Arc::new(Rig::default());
        (Pool::new(Arc::new(Fragile(Arc::clone(&rig)))), rig)
    }

    #[tokio::test]
    async fn a_connection_used_a_moment_ago_is_not_pinged() {
        // The default threshold is a second, and nothing here waits that long:
        // pinging every borrow would add a round trip to every query.
        let (pool, rig) = fragile();

        drop(pool.acquire().await.unwrap());
        settle().await;
        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(Rig::count(&rig.opened), 1);
        assert_eq!(Rig::count(&rig.pings), 0);
    }

    #[tokio::test]
    async fn a_connection_that_sat_idle_is_pinged_before_it_is_reused() {
        let (pool, rig) = fragile();
        pool.set_ping_after(Duration::ZERO);

        drop(pool.acquire().await.unwrap());
        settle().await;
        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(Rig::count(&rig.pings), 1, "asked once, on the way out");
        assert_eq!(Rig::count(&rig.opened), 1, "it answered, so it was reused");
        assert_eq!(Rig::count(&rig.closed), 0);
    }

    /// The case the ping exists for. Without it the borrower is handed a dead
    /// connection and the first query on it is the one that fails.
    #[tokio::test]
    async fn an_idle_connection_that_died_is_replaced_rather_than_handed_out() {
        let (pool, rig) = fragile();
        pool.set_ping_after(Duration::ZERO);

        drop(pool.acquire().await.unwrap());
        settle().await;
        assert_eq!(pool.idle_count().await, 1);

        // The server goes away while the connection sits in the pool.
        rig.kill_all();
        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(Rig::count(&rig.opened), 2, "a new connection was opened");
        assert_eq!(Rig::count(&rig.closed), 1, "the dead one was closed, not handed out");
        assert_eq!(pool.idle_count().await, 1, "and the pool holds the fresh one");
    }

    #[tokio::test]
    async fn a_connection_from_a_rotated_credential_is_closed_without_being_pinged() {
        let (pool, rig) = fragile();
        pool.set_ping_after(Duration::ZERO);

        drop(pool.acquire().await.unwrap());
        settle().await;
        rig.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(pool.acquire().await.unwrap());
        settle().await;

        assert_eq!(Rig::count(&rig.closed), 1, "retired for its credential");
        assert_eq!(Rig::count(&rig.pings), 0, "and not asked anything first");
        assert_eq!(Rig::count(&rig.opened), 2);
    }
}
