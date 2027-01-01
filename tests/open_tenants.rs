//! `max_open_tenants`: a limit on the tenants a process is connected to that holds under load.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::num::NonZeroUsize;
use std::time::Duration;

use laravel::Application;
use laravel_rust_tenancy::{TenancyError, tenancy};

use support::{Team, url_or_unreachable};

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |tenancy| {
        tenancy.max_open_tenants = NonZeroUsize::new(2);
        tenancy.open_tenants_wait = Duration::from_millis(1500);
        // The databases are made by hand, without a marker.
        tenancy.check_tenant_readiness = false;
    })
    .create()
}

fn open() -> usize {
    laravel::db::manager()
        .connection_names()
        .iter()
        .filter(|name| name.starts_with("tenant_") && *name != "tenant_template")
        .count()
}

#[laravel::test(app = app)]
async fn the_limit_holds_while_every_tenant_is_busy(_app: Application) {
    let Some(url) = support::database_url("open_tenants") else {
        return;
    };
    let keys: Vec<String> = (0..4)
        .map(|n| support::unique_key(&format!("open{n}")))
        .collect();
    support::with_keys(&url, keys.clone(), |teams| async move {
        // Four at once through two places: each waits for one, and there are never more.
        let work = |team: Team| async move {
            Box::pin(tenancy::run(&team, async {
                assert!(open() <= 2, "{} open", open());
                tokio::time::sleep(Duration::from_millis(100)).await;
                support::current_database().await
            }))
            .await
        };
        let done = futures_util::future::join_all(teams.iter().cloned().map(work)).await;
        for (team, database) in teams.iter().zip(done) {
            assert!(database.unwrap().contains(&team.0));
        }
        assert!(open() <= 2);

        // None comes free: the third is told so in time, and the two go on.
        let (a, b, c) = (&teams[0], &teams[1], &teams[2]);
        let refused = tenancy::run(a, async {
            tenancy::run(b, async {
                Box::pin(tenancy::run(c, async {})).await.unwrap_err()
            })
            .await
            .unwrap()
        });
        let refused = Box::pin(refused).await.unwrap();
        assert!(
            matches!(
                refused.downcast_ref::<TenancyError>(),
                Some(TenancyError::TenantConnectionsBusy { limit: 2 })
            ),
            "{refused:?}"
        );
        // Two for one tenant share its place, also when the second had to wait for one.
        let twice = Box::pin(tenancy::run(a, async {
            let work = || tenancy::run(b, tokio::time::sleep(Duration::from_secs(2)));
            futures_util::future::join(work(), work()).await
        }));
        let (first, second) = twice.await.unwrap();
        first.unwrap();
        second.unwrap();
        // The places are free again.
        Box::pin(tenancy::run(c, async {})).await.unwrap();
    })
    .await;
}
