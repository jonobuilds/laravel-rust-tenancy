//! Review 10: the `tenancy-database` store when a connection is lost while other processes work.
//!
//! PostgreSQL and MySQL only: SQLite has no connection to lose, and the tests return at once.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::sync::Arc;
use std::time::Duration;

use laravel::Application;
use laravel::cache::Store as _;
use laravel::config::cache::StoreConfig;
use laravel::config::database::ConnectionConfig;
use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStore, DatabaseStoreSettings};
use lossy_proxy::{Gate, Lose, LossyProxy};
use support::{
    CENTRAL, PREFIX, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database, with_database_name,
};

mod cache_tables {
    laravel::cache::tables!();
}

const HOUR: Duration = Duration::from_secs(3600);

/// `ours` loses connections; `theirs` is another process's store, straight to the server.
async fn with_stores(
    test: &str,
    precision: u8,
    body: impl AsyncFnOnce(LossyProxy, Gate, Arc<DatabaseStore>, DatabaseStore),
) {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let Some(url) = database_url(test) else {
        return;
    };
    let name = format!("{PREFIX}{}", process_key(&format!("r10_{test}")));
    let proxy = LossyProxy::start(&url);
    let gate = Gate::start(&proxy);
    let direct = with_database_name(&url_or_unreachable(), &name);
    let central = gate.url(&proxy.url(&direct));
    let app: Application = database_builder_on(&url, &central, |_| {})
        .with_config(move |config, _env| {
            let mut theirs = ConnectionConfig::new(direct);
            theirs.time_precision = precision;
            config.database.add_connection("theirs", theirs);
            config
                .database
                .connections
                .get_mut(CENTRAL)
                .unwrap()
                .time_precision = precision;
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings::default()),
            );
            config.cache.default = "tenant".into();
        })
        .create();
    app.scope(async move || {
        with_database(&url, &name, async {
            laravel::db::connection(CENTRAL)
                .unwrap()
                .transaction(async |tx| cache_tables::migrate(tx).await)
                .await
                .unwrap();
            let store = |connection: &str| {
                DatabaseStore::new(
                    laravel::db::manager().into(),
                    connection,
                    &DatabaseStoreSettings::default(),
                )
                .unwrap()
            };
            body(proxy, gate, Arc::new(store(CENTRAL)), store("theirs")).await;
            laravel::db::connection("theirs").unwrap().disconnect();
        })
        .await;
    })
    .await;
}

/// Two counts must make two. Ours is lost before the server gets its `COMMIT`, so the server rolls
/// it back; another process then counts. Its value is the one ours would have been.
#[tokio::test]
async fn a_count_rolled_back_isnt_taken_for_another_processs() {
    with_stores("count", 6, async |proxy, gate, ours, theirs| {
        ours.put("hits", "1".into(), HOUR).await.unwrap();
        gate.arm();
        proxy.lose(Lose::Request, "commit");
        let counting = {
            let ours = Arc::clone(&ours);
            laravel::task::spawn(async move { ours.increment("hits", 1).await })
        };
        gate.until_shut().await;
        let other = theirs.increment("hits", 1).await.unwrap();
        gate.open();
        let mine = counting.await.unwrap();
        let total = theirs.get("hits").await.unwrap();
        // An error is honest: the caller knows it may not have counted.
        assert!(
            mine.is_err() || total.as_deref() == Some("3"),
            "both were told they counted, and only one did: {mine:?}, {other:?}, {total:?}"
        );
    })
    .await;
}

/// `add` lets one caller win. Ours is rolled back, another process adds the same value.
async fn one_winner(test: &str, precision: u8) {
    with_stores(test, precision, async |proxy, gate, ours, theirs| {
        for n in 0..2 {
            let key = format!("once-{n}");
            // Whole seconds: start early in one, so both fall in it.
            let into = laravel::time::Timestamp::now().subsec_millisecond();
            tokio::time::sleep(Duration::from_millis(
                u64::try_from(1050 - into).unwrap() % 1000,
            ))
            .await;
            gate.arm();
            proxy.lose(Lose::Request, "commit");
            let adding = {
                let (ours, key) = (Arc::clone(&ours), key.clone());
                laravel::task::spawn(async move { ours.add(&key, "1".into(), HOUR).await })
            };
            gate.until_shut().await;
            let other = theirs.add(&key, "1".into(), HOUR).await.unwrap();
            gate.open();
            let mine = adding.await.unwrap();
            assert!(
                !(matches!(mine, Ok(true)) && other),
                "`{key}` was added twice"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn an_added_value_has_one_winner_with_whole_second_expirations() {
    one_winner("add0", 0).await;
}

#[tokio::test]
async fn an_added_value_has_one_winner_with_microsecond_expirations() {
    one_winner("add6", 6).await;
}

/// A lock is reported as acquired once its time has already run out.
#[tokio::test]
async fn a_lock_acquired_after_a_slow_reconnect_is_held() {
    with_stores("stale", 6, async |proxy, gate, ours, theirs| {
        gate.arm();
        proxy.lose(Lose::Request, "into cache_locks");
        let acquiring = {
            let ours = Arc::clone(&ours);
            laravel::task::spawn(async move {
                ours.acquire_lock("reports", "me", Duration::from_secs(1))
                    .await
            })
        };
        gate.until_shut().await;
        tokio::time::sleep(Duration::from_millis(1300)).await;
        gate.open();
        let mine = acquiring.await.unwrap().unwrap();
        let other = theirs.acquire_lock("reports", "them", HOUR).await.unwrap();
        assert!(!(mine && other), "two owners at once");
    })
    .await;
}

/// A lock taken in an open transaction is outside it: others see it, and a rollback keeps it.
#[tokio::test]
async fn a_lock_taken_in_an_open_transaction_is_seen_and_survives_a_rollback() {
    with_stores("tx", 6, async |_proxy, _gate, ours, theirs| {
        let rolled_back: laravel::Result<()> = laravel::db::connection(CENTRAL)
            .unwrap()
            .transaction(async |_tx| {
                assert!(ours.acquire_lock("a", "me", HOUR).await.unwrap());
                assert_eq!(theirs.lock_owner("a").await.unwrap().as_deref(), Some("me"));
                assert!(!theirs.acquire_lock("a", "them", HOUR).await.unwrap());
                Err(laravel::Error::msg("undo"))
            })
            .await;
        assert!(rolled_back.is_err());
        assert_eq!(theirs.lock_owner("a").await.unwrap().as_deref(), Some("me"));
    })
    .await;
}

/// The commit is still on its way when the row is looked for, so it isn't there, and the second try
/// waits for it. Then the row in the way is our own.
#[tokio::test]
async fn a_lock_or_value_committed_late_is_still_ours() {
    with_stores("late", 6, async |proxy, _gate, ours, theirs| {
        proxy.lose(Lose::LateCommit, "into cache_locks");
        assert!(ours.acquire_lock("reports", "me", HOUR).await.unwrap());
        assert!(
            ours.acquire_lock("old", "them", Duration::ZERO)
                .await
                .unwrap()
        );
        proxy.lose(Lose::LateCommit, "update cache_locks");
        assert!(ours.acquire_lock("old", "me", HOUR).await.unwrap());
        for name in ["reports", "old"] {
            assert_eq!(
                theirs.lock_owner(name).await.unwrap().as_deref(),
                Some("me")
            );
            assert!(!ours.acquire_lock(name, "me", HOUR).await.unwrap());
        }

        proxy.lose(Lose::LateCommit, "into cache ");
        assert!(ours.add("once", "1".into(), HOUR).await.unwrap());
        assert!(!ours.add("once", "1".into(), HOUR).await.unwrap());
        proxy.assert_lost(3);
    })
    .await;
}

/// Many processes and one lock, with connections lost at random: never two owners.
#[tokio::test]
async fn one_lock_never_has_two_owners_while_connections_drop() {
    with_stores("storm", 6, async |proxy, _gate, ours, theirs| {
        for round in 0..60 {
            let lose = [Lose::Reply, Lose::CommitReply, Lose::Request][round % 3];
            let needle = ["into cache_locks", "commit", "exists"][(round / 3) % 3];
            proxy.lose(lose, needle);
            let name = format!("job-{round}");
            let (a, b, c) = futures_util::join!(
                ours.acquire_lock(&name, "a", HOUR),
                ours.acquire_lock(&name, "b", HOUR),
                theirs.acquire_lock(&name, "c", HOUR),
            );
            let owner = theirs.lock_owner(&name).await.unwrap();
            let winners: Vec<&str> = [("a", &a), ("b", &b), ("c", &c)]
                .into_iter()
                .filter(|(_, won)| matches!(won, Ok(true)))
                .map(|(name, _)| name)
                .collect();
            assert!(
                winners.len() <= 1 && winners.iter().all(|won| Some(*won) == owner.as_deref()),
                "{lose:?} of {needle}: {a:?} {b:?} {c:?}, stored {owner:?}"
            );
            // Held by one that was told no is stuck until it expires.
            if let Some(owner) = &owner {
                let told = [("a", &a), ("b", &b), ("c", &c)]
                    .into_iter()
                    .find(|(name, _)| name == owner)
                    .unwrap()
                    .1;
                assert!(
                    !matches!(told, Ok(false)),
                    "{lose:?} of {needle}: `{owner}` holds it and was told it doesn't"
                );
            }
        }
    })
    .await;
}

/// Whole-second expirations, and a commit that's still on its way when it's looked for: the second
/// try finds a row in the way, which is our own. `add`'s documentation says it fails when it can't
/// tell; it must not say that someone else added the value.
#[tokio::test]
async fn a_value_added_late_with_whole_seconds_isnt_reported_as_someone_elses() {
    with_stores("late0", 0, async |proxy, _gate, ours, theirs| {
        proxy.lose(Lose::LateCommit, "into cache ");
        let mine = ours.add("once", "1".into(), HOUR).await;
        proxy.assert_lost(1);
        let stored = theirs.get("once").await.unwrap();
        assert!(
            !matches!(mine, Ok(false)),
            "nobody else added anything, the value is {stored:?}, and we were told {mine:?}"
        );
    })
    .await;
}

/// A lifetime past the year 9999 is `Duration::MAX`, which the store keeps as one far-off time:
/// the same stamp for every process, whatever the precision.
#[tokio::test]
async fn a_value_added_for_ever_has_one_winner() {
    with_stores("ever", 6, async |proxy, gate, ours, theirs| {
        gate.arm();
        proxy.lose(Lose::Request, "commit");
        let adding = {
            let ours = Arc::clone(&ours);
            laravel::task::spawn(async move { ours.add("once", "1".into(), Duration::MAX).await })
        };
        gate.until_shut().await;
        let other = theirs.add("once", "1".into(), Duration::MAX).await;
        gate.open();
        let mine = adding.await.unwrap();
        assert!(
            !(matches!(mine, Ok(true)) && matches!(other, Ok(true))),
            "added twice: {mine:?} {other:?}"
        );
    })
    .await;
}

/// The column keeps whole seconds and the connection is set to microseconds (an application that
/// changed `DB_TIME_PRECISION` without changing the column): the stamp never matches.
#[tokio::test]
async fn a_lock_in_a_whole_second_column_is_ours_after_a_lost_commit() {
    with_stores("column", 6, async |proxy, _gate, ours, theirs| {
        laravel::db::connection("theirs")
            .unwrap()
            .query(if driver() == TestDriver::Postgres {
                "ALTER TABLE cache_locks ALTER COLUMN expiration TYPE timestamptz(0)"
            } else {
                "ALTER TABLE cache_locks MODIFY expiration DATETIME(0) NOT NULL"
            })
            .statement()
            .await
            .unwrap();
        proxy.lose(Lose::CommitReply, "into cache_locks");
        let mine = ours.acquire_lock("reports", "me", HOUR).await;
        proxy.assert_lost(1);
        let owner = theirs.lock_owner("reports").await.unwrap();
        assert!(
            !matches!(mine, Ok(false)),
            "told {mine:?}, stored {owner:?}"
        );
    })
    .await;
}

/// The second try's own commit is lost too, after the first's was late.
#[tokio::test]
async fn a_storm_of_late_commits_never_misreports_a_lock_or_value() {
    with_stores("late_storm", 6, async |proxy, _gate, ours, theirs| {
        for round in 0..12_usize {
            let first = [Lose::LateCommit, Lose::CommitReply, Lose::Request][round % 3];
            let second = [
                Lose::LateCommit,
                Lose::Request,
                Lose::Reply,
                Lose::CommitReply,
            ][round % 4];
            let (lock, value) = (format!("l{round}"), format!("v{round}"));
            for needle in ["into cache_locks", "into cache "] {
                proxy.lose(
                    if first == Lose::Request {
                        Lose::LateCommit
                    } else {
                        first
                    },
                    needle,
                );
                proxy.lose(second, needle);
            }
            let (mine, other, added, also) = futures_util::join!(
                ours.acquire_lock(&lock, "a", HOUR),
                // A head start for ours, so that it's the one that loses its commit.
                async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    theirs.acquire_lock(&lock, "b", HOUR).await
                },
                ours.add(&value, "1".into(), HOUR),
                async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    theirs.add(&value, "1".into(), HOUR).await
                },
            );
            tokio::time::sleep(Duration::from_millis(700)).await;
            let owner = theirs.lock_owner(&lock).await.unwrap();
            let state = format!(
                "{first:?} then {second:?}: {mine:?} {other:?} stored {owner:?}; {added:?} {also:?}"
            );
            let said = |answer: &laravel::Result<bool>| answer.as_ref().ok().copied();
            // Never two winners, and never a wrong answer about our own.
            let locked = (said(&mine), said(&other));
            assert_ne!(locked, (Some(true), Some(true)), "{state}");
            if let Some(mine) = locked.0 {
                assert_eq!(mine, owner.as_deref() == Some("a"), "{state}");
            }
            let stored = (said(&added), said(&also));
            assert_ne!(stored, (Some(true), Some(true)), "{state}");
            assert!(stored.0 != Some(false) || stored.1 == Some(true), "{state}");
        }
    })
    .await;
}
