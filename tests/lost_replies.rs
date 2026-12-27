//! Writes that commit but whose reply is lost. Laravel Rust 0.5 sends a statement once more after
//! a lost connection, unless it's in a transaction, so an insert or a compare-and-set can run
//! twice: the second time it finds its own first run's row, and reports a conflict that isn't
//! one. These tests lose replies with a proxy in front of the server (`support/lossy_proxy.rs`)
//! and check what the package does then.
//!
//! On the driver `TENANCY_TEST_DRIVER` selects; skips without `TENANCY_TEST_DATABASE_URL`, except
//! on SQLite, which has no connection to lose: there the same calls run with nothing lost.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::time::Duration;

use laravel::Application;
use laravel::cache::Store as _;
use laravel::config::cache::StoreConfig;
use laravel::rate_limit::{self, Limit};
use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStore, DatabaseStoreSettings};
use lossy_proxy::{Lose, LossyProxy};
use support::{
    CENTRAL, PREFIX, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database, with_database_name,
};

mod cache_tables {
    laravel::cache::tables!();
}

const HOUR: Duration = Duration::from_secs(3600);

/// Run `body` in an application whose central connection goes through a proxy, on a central
/// database of its own (named after `test`) with the framework's cache tables.
async fn with_store(test: &str, body: impl AsyncFnOnce(LossyProxy, DatabaseStore)) {
    let Some(url) = database_url(test) else {
        return;
    };
    let name = format!("{PREFIX}{}", process_key(&format!("lost_{test}")));
    let proxy = LossyProxy::start(&url);
    let app = app(&name, &proxy);
    app.scope(async move || {
        with_database(&url, &name, async {
            laravel::db::connection(CENTRAL)
                .unwrap()
                .transaction(async |tx| cache_tables::migrate(tx).await)
                .await
                .unwrap();
            let store = DatabaseStore::new(
                laravel::db::manager().into(),
                CENTRAL,
                &DatabaseStoreSettings::default(),
            )
            .unwrap();
            body(proxy, store).await;
        })
        .await;
    })
    .await;
}

fn app(name: &str, proxy: &LossyProxy) -> Application {
    let url = url_or_unreachable();
    let central = proxy.url(&with_database_name(&url, name));
    database_builder_on(&url, &central, |_| {})
        .with_config(|config, _env| {
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings::default()),
            );
            config.cache.default = "tenant".into();
        })
        .create()
}

// The database cache store.

const INSERT_LOCK: &str = "into cache_locks";
const UPDATE_LOCK: &str = "update cache_locks";
const INSERT_VALUE: &str = "into cache ";
const UPDATE_VALUE: &str = "update cache ";

/// `owner` holds `name`, and only `owner`: nobody can take it, `owner` included.
async fn assert_held(store: &DatabaseStore, name: &str, owner: &str) {
    assert_eq!(
        store.lock_owner(name).await.unwrap().as_deref(),
        Some(owner)
    );
    for other in [owner, "someone-else"] {
        assert!(
            !store.acquire_lock(name, other, HOUR).await.unwrap(),
            "`{other}` acquired a lock `{owner}` already holds"
        );
    }
    assert!(store.release_lock(name, owner).await.unwrap());
}

#[tokio::test]
async fn an_acquired_lock_whose_reply_is_lost_is_acquired() {
    with_store("lock", async |proxy, store| {
        for (n, lose) in [Lose::Reply, Lose::CommitReply, Lose::Request]
            .into_iter()
            .enumerate()
        {
            let name = format!("reports-{n}");
            proxy.lose(lose, INSERT_LOCK);
            assert!(
                store.acquire_lock(&name, "me", HOUR).await.unwrap(),
                "{lose:?}: our own lock was reported as someone else's"
            );
            proxy.assert_lost(n + 1);
            assert_held(&store, &name, "me").await;
        }
    })
    .await;
}

#[tokio::test]
async fn an_expired_lock_taken_over_with_a_lost_reply_is_acquired() {
    with_store("takeover", async |proxy, store| {
        for (n, lose) in [Lose::Reply, Lose::CommitReply, Lose::Request]
            .into_iter()
            .enumerate()
        {
            let name = format!("reports-{n}");
            assert!(
                store
                    .acquire_lock(&name, "old", Duration::ZERO)
                    .await
                    .unwrap()
            );
            proxy.lose(lose, UPDATE_LOCK);
            assert!(
                store.acquire_lock(&name, "me", HOUR).await.unwrap(),
                "{lose:?}: our own lock was reported as someone else's"
            );
            proxy.assert_lost(n + 1);
            assert_held(&store, &name, "me").await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_second_acquire_by_the_same_owner_fails_even_when_its_reply_is_lost() {
    with_store("second", async |proxy, store| {
        assert!(store.acquire_lock("reports", "me", HOUR).await.unwrap());
        for (needle, lose) in [
            (INSERT_LOCK, Lose::Reply),
            (INSERT_LOCK, Lose::CommitReply),
            (UPDATE_LOCK, Lose::Reply),
            (UPDATE_LOCK, Lose::CommitReply),
        ] {
            proxy.lose(lose, needle);
            assert!(
                !store.acquire_lock("reports", "me", HOUR).await.unwrap(),
                "{lose:?} of {needle}: a held lock was acquired again"
            );
        }
        proxy.assert_lost(4);
        assert_held(&store, "reports", "me").await;
    })
    .await;
}

#[tokio::test]
async fn an_added_value_whose_reply_is_lost_is_added() {
    with_store("add", async |proxy, store| {
        for (n, lose) in [Lose::Reply, Lose::CommitReply, Lose::Request]
            .into_iter()
            .enumerate()
        {
            let key = format!("once-{n}");
            proxy.lose(lose, INSERT_VALUE);
            assert!(
                store.add(&key, "1".into(), HOUR).await.unwrap(),
                "{lose:?}: our own value was reported as someone else's"
            );
            proxy.assert_lost(2 * n + 1);
            assert_eq!(store.get(&key).await.unwrap().as_deref(), Some("1"));
            // The key is there now: even the same value isn't added again.
            proxy.lose(lose, INSERT_VALUE);
            assert!(!store.add(&key, "1".into(), HOUR).await.unwrap());
            proxy.assert_lost(2 * n + 2);
        }
    })
    .await;
}

#[tokio::test]
async fn an_increment_whose_reply_is_lost_counts_once() {
    with_store("increment", async |proxy, store| {
        for (n, lose) in [Lose::Reply, Lose::Request].into_iter().enumerate() {
            let key = format!("hits-{n}");
            store.put(&key, "1".into(), HOUR).await.unwrap();
            proxy.lose(lose, UPDATE_VALUE);
            assert_eq!(
                store.increment(&key, 1).await.unwrap(),
                Some(2),
                "{lose:?}: counted twice"
            );
            proxy.assert_lost(n + 1);
            assert_eq!(store.get(&key).await.unwrap().as_deref(), Some("2"));
        }
    })
    .await;
}

/// Whether a commit whose reply is lost counted can't be told: another process may have counted to
/// the same value. So the error is returned, and nothing is counted twice.
#[tokio::test]
async fn an_increment_whose_commit_reply_is_lost_fails_and_counts_once() {
    with_store("count_commit", async |proxy, store| {
        store.put("hits", "1".into(), HOUR).await.unwrap();
        proxy.lose(Lose::CommitReply, UPDATE_VALUE);
        let counted = store.increment("hits", 1).await;
        if driver() == TestDriver::Sqlite {
            assert_eq!(counted.unwrap(), Some(2));
        } else {
            assert!(laravel::db::is_lost_connection(&counted.unwrap_err()));
        }
        proxy.assert_lost(1);
        assert_eq!(store.get("hits").await.unwrap().as_deref(), Some("2"));
    })
    .await;
}

/// The rate limiter swaps its value with a compare-and-set, and tries again when it's told the
/// value had changed. A lost reply can therefore count one attempt twice, which refuses early
/// and never late.
#[tokio::test]
async fn a_rate_limit_never_undercounts_after_a_lost_reply() {
    with_store("limit", async |proxy, _store| {
        let limit = Limit::per_hour(5);
        rate_limit::hit("login", limit).await.unwrap();
        proxy.lose(Lose::Reply, UPDATE_VALUE);
        rate_limit::hit("login", limit).await.unwrap();
        proxy.assert_lost(1);
        let quota = rate_limit::check("login", limit).await.unwrap().unwrap();
        assert!(quota.remaining() <= 3, "undercounted: {quota:?}");
        assert!(
            quota.remaining() >= 2,
            "counted more than once over: {quota:?}"
        );
    })
    .await;
}

/// The proxy itself. The framework's PostgreSQL driver runs a statement before the server has
/// said it's done preparing it, so the first `ReadyForQuery` the proxy sees after the statement
/// may be the preparation's. The statement's reply is lost at its own: until then the server may
/// still be running it.
#[test]
fn a_reply_isnt_lost_before_the_server_has_finished() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    if driver() != TestDriver::Postgres {
        return;
    }
    let message = |tag: u8, body: &[u8]| {
        let length = u32::try_from(body.len() + 4).unwrap();
        [&[tag], length.to_be_bytes().as_slice(), body].concat()
    };
    let ready = message(b'Z', b"I");
    let sent = [
        8_u32.to_be_bytes().to_vec(),
        196_608_u32.to_be_bytes().to_vec(),
        message(b'P', b"s0\0DROP DATABASE x\0\0\0"),
        message(b'S', b""),
        message(b'B', b"\0s0\0\0\0\0\0\0\0"),
        message(b'E', b"\0\0\0\0\0"),
        message(b'S', b""),
    ]
    .concat();

    for lose in [Lose::Reply, Lose::After] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let proxy = LossyProxy::start(&format!("postgres://x@127.0.0.1:{port}/x"));
        proxy.lose(lose, "drop database");
        let through = url::Url::parse(&proxy.url("postgres://x@127.0.0.1/x")).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", through.port().unwrap())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (mut server, _) = server.accept().unwrap();
        client.write_all(&sent).unwrap();
        server.read_exact(&mut vec![0; sent.len()]).unwrap();

        // The server has it all, and has only finished the preparation.
        server.write_all(&ready).unwrap();
        let mut reply = vec![0; ready.len()];
        client
            .read_exact(&mut reply)
            .unwrap_or_else(|error| panic!("{lose:?}: the preparation's reply was lost: {error}"));
        assert_eq!(proxy.take_lost(), None, "{lose:?}: it's still running");

        server.write_all(&ready).unwrap();
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest);
        assert_eq!(rest.is_empty(), lose == Lose::Reply, "{lose:?}");
        assert_eq!(proxy.take_lost().as_deref(), Some("drop database x"));
    }
}
