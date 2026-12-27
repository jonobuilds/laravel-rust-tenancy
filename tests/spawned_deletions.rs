//! Running the due deletions in a spawned task. The compiler follows the types of nested
//! futures only so far (`recursion_limit`), and this crate, like an application, doesn't raise
//! that: that it compiles is the test. It stopped compiling on Laravel Rust 0.7, whose HTTP client
//! speaks HTTP/2. Alone in its file, since what the compiler has worked out for other code in a
//! crate hides the limit.

#![cfg(feature = "default-tenant")]
#![allow(clippy::large_futures, missing_docs)]

use laravel::Application;
use laravel_rust_tenancy::Tenants;
use laravel_rust_tenancy::deletion::{TenantDeletions, delete_due};

fn sweep(app: Application, deletions: TenantDeletions) {
    drop(tokio::spawn(async move {
        app.scope(async || {
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            let report = delete_due(&tenants, &deletions).await;
            report.map(drop).map_err(|error| error.to_string())
        })
        .await
    }));
}

#[test]
fn the_deletion_sweep_can_be_spawned() {
    let _ = sweep;
}
