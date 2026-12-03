//! `Tenants::run_each` and `Tenants::run_each_concurrent`: work run inside each tenant's scope,
//! on the driver `TENANCY_TEST_DRIVER` selects. Tests that need a database server skip without
//! `TENANCY_TEST_DATABASE_URL`; the rest run on an unreachable URL.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenantKey, TenantResults, Tenants, tenancy,
};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, process_key,
    unreachable_url, url_or_unreachable, with_database_name, with_keys,
};

fn n(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

/// A directory of exactly `keys`, enumerated in key order. Reading the chunk after
/// `fail_after`, if given, fails.
fn directory(mut keys: Vec<String>, fail_after: Option<&'static str>) -> Tenants {
    keys.sort();
    let keys = Arc::new(keys);
    let known = Arc::clone(&keys);
    Tenants::new(
        find_with(move |key: TenantKey| {
            let known = Arc::clone(&known);
            async move { Ok(known.contains(&key.to_string()).then(|| Team(key.into()))) }
        })
        .chunk_with(move |after: Option<TenantKey>, limit: NonZeroUsize| {
            let keys = Arc::clone(&keys);
            async move {
                if after
                    .as_ref()
                    .is_some_and(|after| Some(after.as_str()) == fail_after)
                {
                    return Err(laravel::Error::msg("the finder fails on purpose"));
                }
                Ok(keys
                    .iter()
                    .filter(|key| {
                        after
                            .as_ref()
                            .is_none_or(|after| key.as_str() > after.as_str())
                    })
                    .take(limit.get())
                    .map(|key| Team(key.clone()))
                    .collect())
            }
        }),
    )
}

fn offline_keys() -> Vec<String> {
    (0..7).map(|n| format!("tenant_{n:02}")).collect()
}

fn app_with(tenants: Tenants) -> Application {
    database_builder(&unreachable_url(), |_| {})
        .with_services(move |app| {
            app.instance(tenants);
        })
        .create()
}

fn offline_app() -> Application {
    app_with(directory(offline_keys(), None))
}

fn keys_of(results: &TenantResults) -> Vec<String> {
    results.iter().map(|(key, _)| key.to_string()).collect()
}

#[laravel::test(app = offline_app)]
async fn run_each_runs_inside_each_tenants_scope_in_key_order(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let results = tenants
        .run_each(n(3), |key| {
            let seen = Arc::clone(&seen);
            async move {
                assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
                assert_eq!(tenancy::current::<Team>()?, Team(key.to_string()));
                seen.lock().unwrap().push(key.to_string());
                Ok(())
            }
        })
        .await
        .unwrap();
    assert_eq!(keys_of(&results), offline_keys());
    assert!(results.iter().all(|(_, result)| result.is_ok()));
    assert_eq!(*seen.lock().unwrap(), offline_keys());
    // Outside, there's no tenant again.
    assert_eq!(tenancy::current_key(), None);
}

#[laravel::test(app = offline_app)]
async fn one_tenants_error_doesnt_stop_the_others(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let fail = |key: TenantKey| async move {
        if key.as_str() == "tenant_02" {
            Err(laravel::Error::msg("fails on purpose"))
        } else {
            Ok(())
        }
    };
    for results in [
        tenants.run_each(n(2), fail).await.unwrap(),
        tenants.run_each_concurrent(n(2), n(3), fail).await.unwrap(),
    ] {
        assert_eq!(keys_of(&results), offline_keys());
        let failed: Vec<_> = results
            .iter()
            .filter(|(_, result)| result.is_err())
            .map(|(key, _)| key.to_string())
            .collect();
        assert_eq!(failed, ["tenant_02"]);
        assert_eq!(results.succeeded().count(), 6);
        let error = results.into_result().unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::TenantsFailed { keys }) if keys == &["tenant_02"]
            ),
            "{error}"
        );
    }
    let all_ok = tenants.run_each(n(2), |_| async { Ok(()) }).await.unwrap();
    assert_eq!(all_ok.len(), 7);
    all_ok.into_result().unwrap();
}

#[laravel::test(app = offline_app)]
async fn run_each_concurrent_runs_up_to_the_limit_at_once_each_in_its_own_scope(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let results = tenants
        .run_each_concurrent(n(2), n(3), |key| {
            let (active, most) = (Arc::clone(&active), Arc::clone(&most));
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                // Interleave with the other tenants' work, then check the scope again.
                for _ in 0..5 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
    assert_eq!(keys_of(&results), offline_keys(), "results in key order");
    assert!(
        results.iter().all(|(_, result)| result.is_ok()),
        "{results:?}"
    );
    assert_eq!(most.load(Ordering::SeqCst), 3, "three at once, never more");
    assert_eq!(tenancy::current_key(), None);
}

#[laravel::test(app = offline_app)]
async fn a_limit_of_one_runs_one_at_a_time(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    tenants
        .run_each_concurrent(n(100), n(1), |_key| {
            let (active, most) = (Arc::clone(&active), Arc::clone(&most));
            async move {
                most.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
    assert_eq!(most.load(Ordering::SeqCst), 1);
}

fn failing_finder_app() -> Application {
    app_with(directory(offline_keys(), Some("tenant_03")))
}

#[laravel::test(app = failing_finder_app)]
async fn a_chunk_that_fails_to_read_fails_the_walk_and_starts_no_later_tenant(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let started = Arc::new(Mutex::new(Vec::new()));
    let record = |key: TenantKey| {
        let started = Arc::clone(&started);
        async move {
            started.lock().unwrap().push(key.to_string());
            Ok(())
        }
    };

    let error = tenants.run_each(n(2), record).await.unwrap_err();
    assert!(error.to_string().contains("fails on purpose"), "{error}");
    let error = tenants
        .run_each_concurrent(n(2), n(2), record)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("fails on purpose"), "{error}");

    // Chunks of two: tenants 00 to 03 were read before the chunk after 03 failed.
    let started = started.lock().unwrap();
    assert!(
        started.iter().all(|key| key.as_str() <= "tenant_03"),
        "{started:?}"
    );
}

fn not_enumerable_app() -> Application {
    app_with(Tenants::new(find_with(|key: TenantKey| async move {
        Ok(Some(Team(key.into())))
    })))
}

#[laravel::test(app = not_enumerable_app)]
async fn a_finder_that_cant_enumerate_fails_clearly(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    for error in [
        tenants
            .run_each(n(10), |_| async { Ok(()) })
            .await
            .unwrap_err(),
        tenants
            .run_each_concurrent(n(10), n(2), |_| async { Ok(()) })
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error.downcast_ref(), Some(TenancyError::NotEnumerable)),
            "{error}"
        );
    }
}

// Against a server: concurrent tenants each query their own database.

fn server_keys() -> Vec<String> {
    ["each_a", "each_b", "each_c", "each_unready"]
        .map(process_key)
        .to_vec()
}

fn server_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(directory(server_keys(), None));
        })
        .create()
}

/// `key`'s database as the server names it (SQLite: the file's stem).
fn database_of(key: &str) -> String {
    let name = support::database_name(laravel::config().section::<TenancyConfig>(), key);
    name.rsplit('/')
        .next()
        .unwrap()
        .trim_end_matches(".sqlite")
        .to_owned()
}

#[laravel::test(app = server_app)]
async fn concurrent_tenants_each_query_their_own_database(_app: Application) {
    let Some(url) = database_url("concurrent_tenants_each_query_their_own_database") else {
        return;
    };
    let keys = server_keys();
    with_keys(&url, keys[..3].to_vec(), |_teams| async move {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let results = tenants
            .run_each_concurrent(n(2), n(3), |key| {
                let ran = Arc::clone(&ran);
                async move {
                    for _ in 0..3 {
                        assert_eq!(support::current_database().await, database_of(key.as_str()));
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    ran.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert_eq!(keys_of(&results), keys);
        // The three ready tenants ran; the fourth has no database, and its work didn't run.
        assert_eq!(ran.load(Ordering::SeqCst), 3);
        for (key, result) in &results {
            assert_eq!(result.is_ok(), key.as_str() != keys[3], "{key}: {result:?}");
        }
    })
    .await;
}

fn single_keys() -> Vec<String> {
    ["each_single_a", "each_single_b"].map(process_key).to_vec()
}

fn single_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &format!("{PREFIX}{}", process_key("each_single"))),
        |config| config.mode = Mode::SingleDatabase,
    )
    .with_services(|app| {
        app.instance(directory(single_keys(), None));
    })
    .create()
}

#[laravel::test(app = single_app)]
async fn single_database_mode_runs_each_tenants_scope_concurrently(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let results = tenants
        .run_each_concurrent(n(10), n(2), |key| async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(keys_of(&results), single_keys());
    assert!(results.iter().all(|(_, result)| result.is_ok()));
}

// From a console command, whose future must be `Send`.

/// Visit every tenant both ways and print what each saw.
#[laravel::console::command("probe:each")]
async fn probe_each(
    tenants: laravel::container::Inject<Tenants>,
    console: &mut laravel::console::Console,
) -> laravel::Result<u8> {
    let seen = Mutex::new(Vec::new());
    let record = |key: TenantKey| {
        let seen = &seen;
        async move {
            let current = tenancy::require_key()?;
            seen.lock().unwrap().push(format!("{key}={current}"));
            Ok(())
        }
    };
    let one = tenants.run_each(n(3), record).await?;
    let many = tenants.run_each_concurrent(n(3), n(2), record).await?;
    console.line(format!(
        "{} {} {}",
        one.len(),
        many.len(),
        seen.lock().unwrap().len()
    ));
    Ok(0)
}

fn command_app() -> Application {
    database_builder(&unreachable_url(), |_| {})
        .with_services(|app| {
            app.instance(directory(offline_keys(), None));
        })
        .with_commands(|commands, _| {
            commands.discover(env!("CARGO_CRATE_NAME"));
        })
        .create()
}

#[laravel::test(app = command_app)]
async fn both_run_from_a_console_command(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;

    app.command("probe:each")
        .await
        .assert_successful()
        .assert_output_contains("7 7 14");
}
