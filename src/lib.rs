//! Multi-tenancy for [Laravel Rust](https://laravel.com/rust/docs). An unofficial package, not
//! affiliated with Laravel.
//!
//! `laravel-rust-tenancy` makes an application tenant-aware and **fails closed**: when no tenant is
//! set, tenant-scoped helpers return [`TenancyError::NoTenant`] instead of running unscoped.
//!
//! Implement [`Tenant`] on your tenant model, add [`TenancyServiceProvider`], and run tenant work
//! inside [`tenancy::run`]:
//!
//! ```no_run
//! use laravel_rust_tenancy::{Tenant, tenancy};
//!
//! #[derive(Clone)]
//! struct Team { slug: String }
//!
//! impl Tenant for Team {
//!     fn tenant_key(&self) -> String { self.slug.clone() }
//! }
//!
//! # async fn example() -> laravel::Result<()> {
//! let acme = Team { slug: "acme".into() };
//!
//! tenancy::run(&acme, async {
//!     assert_eq!(tenancy::require_key()?, "acme");
//!     Ok::<_, laravel::Error>(())
//! })
//! .await??;
//! # Ok(()) }
//! ```
//!
//! # Scope and spawned tasks
//!
//! The current tenant belongs to the async task that entered [`tenancy::run`]. **A task started
//! with raw `tokio::spawn` or `laravel::task::spawn` does not inherit it.** Start tasks with
//! [`tenancy::spawn`], which carries the tenant into the new task.

#![forbid(unsafe_code)]

#[cfg(feature = "ai")]
pub mod ai;
pub mod auth;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod backup;
mod binding;
mod boot_check;
pub mod broadcast;
pub mod cache;
mod central_guard;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod commands;
mod config;
mod connections;
pub mod database;
#[cfg(all(
    feature = "default-tenant",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]
pub mod default_tenant;
pub mod deletion;
mod directory;
mod driver;
mod drop_lock;
mod error;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod fresh;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod handoff;
pub mod impersonation;
pub mod install;
pub mod jobs;
mod key;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod lifecycle;
mod login;
pub mod logs;
mod lookup;
pub mod mail;
pub mod maintenance;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod make;
pub mod middleware;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod migrations;
pub mod models;
/// The earlier name of [`tenant_users`], from when per-tenant accounts were MySQL only.
#[deprecated(
    since = "0.2.0-beta.4",
    note = "renamed to `tenant_users`, which covers MySQL users and PostgreSQL roles"
)]
pub mod mysql_users {
    pub use crate::tenant_users::*;
}
#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mysql"))]
pub mod pending;
mod placement;
pub mod postgres_roles;
mod protected;
mod provider;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod provisioning;
#[cfg(feature = "redis")]
pub mod redis;
mod remembered;
pub mod resolvers;
pub mod rls;
pub mod rolling;
pub mod schema_dump;
mod schemas;
#[cfg(feature = "search")]
pub mod search;
pub mod seeders;
pub mod selection;
pub mod servers;
mod session;
pub mod settings;
pub mod signed;
mod single_guard;
mod sql;
pub mod storage;
pub mod syncing;
pub mod tenancy;
mod tenant;
pub mod tenant_commands;
mod tenant_guard;
mod tenant_lock;
pub mod tenant_users;
#[cfg(all(
    feature = "testing",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]
pub mod testing;
pub mod urls;
pub mod workflows;

pub use config::{
    CentralTableRule, HostSource, Mode, TenancyConfig, TenantUserPasswords, Unresolved,
};
pub use directory::{TenantEntry, TenantResults, TenantWalk, Tenants};
pub use error::TenancyError;
pub use key::TenantKey;
pub use provider::TenancyServiceProvider;
pub use tenant::{Isolation, StoredIdentity, Tenant};

#[doc(hidden)]
pub mod __private {
    pub use inventory;
}

/// The documentation site's pages whose Rust examples are compiled and run as doctests, so they
/// can't drift from the API. Every fenced block on these pages names its language.
#[cfg(doctest)]
mod doc_pages {
    #[cfg(feature = "ai")]
    #[doc = include_str!("../docs/features/ai.md")]
    struct Ai;

    #[doc = include_str!("../docs/features/authentication.md")]
    struct Authentication;

    #[doc = include_str!("../docs/database/database-identity.md")]
    struct DatabaseIdentity;

    #[doc = include_str!("../docs/features/impersonation.md")]
    struct Impersonation;

    #[doc = include_str!("../docs/features/storage.md")]
    struct Storage;

    #[doc = include_str!("../docs/features/maintenance.md")]
    struct Maintenance;

    #[doc = include_str!("../docs/database/seeding-and-fresh.md")]
    struct SeedingAndFresh;

    #[doc = include_str!("../docs/features/tenant-urls.md")]
    struct TenantUrls;

    #[doc = include_str!("../docs/database/mysql.md")]
    struct MySql;

    #[doc = include_str!("../docs/database/postgresql.md")]
    struct Postgres;

    #[doc = include_str!("../docs/database/tenant-schemas.md")]
    struct TenantSchemas;

    #[doc = include_str!("../docs/features/broadcasting.md")]
    struct Broadcasting;

    #[doc = include_str!("../docs/features/identify-by-origin.md")]
    struct IdentifyByOrigin;

    #[doc = include_str!("../docs/features/lifecycle-events.md")]
    struct LifecycleEvents;
}
