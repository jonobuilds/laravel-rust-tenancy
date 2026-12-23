//! Provisioning from the pool in a spawned task, as an application's sign-up does. The compiler
//! follows the types of nested futures only so far (`recursion_limit`), and this crate, like an
//! application, doesn't raise that: that it compiles is the test. Alone in its file, since what
//! the compiler has worked out for other code in a crate hides the limit.

#![cfg(feature = "default-tenant")]
#![allow(clippy::large_futures, missing_docs)]

use laravel::Application;
use laravel_rust_tenancy::Tenants;
use laravel_rust_tenancy::default_tenant::TenantRecord;

fn sign_up(app: Application) {
    drop(tokio::spawn(async move {
        app.scope(async || {
            let tenant = TenantRecord::register("acme", "Acme").await.unwrap();
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            let claimed = tenants.provision_from_pending(&tenant).await;
            claimed.map(drop).map_err(|error| error.to_string())
        })
        .await
    }));
}

#[test]
fn a_claim_can_be_spawned() {
    let _ = sign_up;
}
