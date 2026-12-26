//! A connection can die while it sits in the pool.
//!
//! A server restarts, a failover happens, a firewall forgets the session — and
//! nobody finds out until the next query goes down the dead socket and fails.
//! The pool asks a connection that has been idle whether it is still there
//! before handing it out; these tests kill a real backend from a second
//! connection and watch what the first one's pool does about it.
//!
//! A fake driver cannot show this. It can show that the pool *asks*, and the
//! unit tests in `pool.rs` do; whether a terminated backend actually makes a
//! ping fail, on this server's protocol, is only something the server can say.
//!
//! Set `DATABASE_URL` and/or `MYSQL_URL`; whichever is set is run, and the
//! kill statement is chosen by the dialect, not by the variable. A suite that
//! finds neither says so and passes, so the CI job that is meant to run it
//! checks the log for the skip message.

use rustlavel_db::prelude::*;
use std::time::{Duration, Instant};

/// Every configured PostgreSQL or MySQL database, as the connection under test
/// and a second one used to kill it.
async fn targets() -> Vec<(Database, Database)> {
    let mut out = Vec::new();
    for variable in ["DATABASE_URL", "MYSQL_URL"] {
        let Ok(url) = std::env::var(variable) else {
            eprintln!("skipping: {variable} is not set");
            continue;
        };
        if url.is_empty() {
            eprintln!("skipping: {variable} is empty");
            continue;
        }
        let db = Database::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("{variable} is set but connecting failed: {e}"));
        match db.dialect().name() {
            "postgres" | "mysql" => {}
            other => {
                eprintln!(
                    "skipping: {variable} is {other}, which this suite has no kill statement for"
                );
                continue;
            }
        }
        let killer = Database::connect(&url).await.expect("a second connection");
        out.push((db, killer));
    }
    out
}

/// The server-side id of the one connection `db`'s pool is holding, which
/// then goes back to the pool idle.
async fn idle_backend(db: &Database) -> i64 {
    let sql = match db.dialect().name() {
        "postgres" => "select pg_backend_pid()",
        _ => "select cast(connection_id() as signed)",
    };
    db.scalar::<i64>(sql, &[]).await.expect("asking for the backend id").expect("a row")
}

/// Terminate that backend from another connection, and wait until the server
/// has actually let go of it. Termination is a signal, not a call that
/// returns when the work is done; killing and querying at once would race the
/// server instead of testing the pool.
async fn kill(killer: &Database, dialect: &str, id: i64) {
    let (kill, alive) = match dialect {
        "postgres" => (
            format!("select pg_terminate_backend({id})"),
            format!("select count(*) from pg_stat_activity where pid = {id}"),
        ),
        _ => (
            format!("kill {id}"),
            format!("select count(*) from information_schema.processlist where id = {id}"),
        ),
    };
    killer.run(&kill).await.unwrap_or_else(|e| panic!("{dialect}: killing {id}: {e}"));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = killer.scalar::<i64>(&alive, &[]).await.unwrap().unwrap_or(0);
        if remaining == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "{dialect}: backend {id} was still there after 10s");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// **The control, and the reason the next test means anything.** With the ping
/// switched off, the borrower is handed the dead connection and the query on it
/// fails. If this ever passes without an error, the kill did not kill, and the
/// test below it proves nothing.
#[tokio::test]
async fn without_a_ping_a_dead_idle_connection_fails_the_first_query() {
    for (db, killer) in targets().await {
        let dialect = db.dialect().name().to_string();
        db.pool().set_ping_after(Duration::from_secs(3600));

        let id = idle_backend(&db).await;
        kill(&killer, &dialect, id).await;

        assert!(
            db.select("select 1", &[]).await.is_err(),
            "{dialect}: the query on a killed connection succeeded, so nothing was killed"
        );
        // The broken connection was discarded rather than put back.
        assert_eq!(
            db.scalar::<i64>("select 1", &[]).await.unwrap(),
            Some(1),
            "{dialect}: the pool kept handing out the dead connection"
        );
    }
}

#[tokio::test]
async fn a_dead_idle_connection_is_replaced_before_it_is_used() {
    for (db, killer) in targets().await {
        let dialect = db.dialect().name().to_string();
        db.pool().set_ping_after(Duration::ZERO);

        let id = idle_backend(&db).await;
        kill(&killer, &dialect, id).await;

        assert_eq!(
            db.scalar::<i64>("select 1", &[]).await.unwrap_or_else(|e| {
                panic!("{dialect}: the first query after the kill failed, so the ping did not catch it: {e}")
            }),
            Some(1),
            "{dialect}"
        );
        assert_ne!(idle_backend(&db).await, id, "{dialect}: still the connection that was killed");
    }
}

/// The ping off, so the dead connection *is* handed out — and `begin` is the
/// one place a failure on a fresh connection is retried, because nothing has
/// run and nothing can be applied twice.
#[tokio::test]
async fn a_transaction_that_meets_a_dead_connection_starts_on_a_new_one() {
    for (db, killer) in targets().await {
        let dialect = db.dialect().name().to_string();
        db.pool().set_ping_after(Duration::from_secs(3600));

        let id = idle_backend(&db).await;
        kill(&killer, &dialect, id).await;

        let tx = db.begin().await.unwrap_or_else(|e| {
            panic!("{dialect}: begin on a killed connection was not retried: {e}")
        });
        tx.rollback().await.unwrap();
    }
}
