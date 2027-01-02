# Version pairing

## Introduction

Each release of `laravel-rust-tenancy` is built and tested against exactly one release of `laravel-rust`, and pins it with `=`. This page says which package version to use with your framework version, and why the two move together.

**The package's minor version follows the framework's.** `laravel-rust-tenancy` 0.7 pairs with `laravel-rust` 0.7, starting with 0.7.0-beta.1 for `laravel-rust` 0.7.0. **There's no release for `laravel-rust` 0.6**: if you're on 0.6.0, move to 0.7.0. 0.5.0-beta.1 is the last release for `laravel-rust` 0.5 (0.5.0), 0.4.0-beta.2 the last for `laravel-rust` 0.4 (0.4.0), 0.3.0-beta.1 the last for 0.3 (0.3.0), 0.2.0-beta.8 the last for 0.2 (0.2.0), and 0.1.0-beta.10 the last for 0.1 (0.1.6); they stay available for applications that haven't moved.

## Choosing versions {#choosing-versions}

Put the two lines for your framework version in `Cargo.toml`:

```toml
# laravel-rust 0.7 (and 0.6: move to 0.7.0)
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.7.0-beta.4"

# laravel-rust 0.5 (no further releases)
laravel = { package = "laravel-rust", version = "=0.5.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.5.0-beta.1"

# laravel-rust 0.4 (no further releases)
laravel = { package = "laravel-rust", version = "=0.4.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.4.0-beta.2"

# laravel-rust 0.3 (no further releases)
laravel = { package = "laravel-rust", version = "=0.3.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.3.0-beta.1"

# laravel-rust 0.2 (no further releases)
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.8"

# laravel-rust 0.1 (no further releases)
laravel = { package = "laravel-rust", version = "=0.1.6", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.10"
```

Cargo reads `"0.7.0-beta.4"` as `^0.7.0-beta.4`: later 0.7 releases, never 0.8. `"0.5.0-beta.1"` never resolves to a 0.7 release, `"0.4.0-beta.2"` never resolves to a 0.5 release, `"0.3.0-beta.1"` never resolves to a 0.4 release, `"0.2.0-beta.8"` to a 0.3 one, nor `"0.1.0-beta.10"` to a 0.2 one. Each package release still pins one exact framework version, so keep the two lines together.

The package relies on a few hidden framework APIs, and on framework behaviour that can change in a patch release while Laravel Rust is in beta, so a framework version it hasn't been checked against isn't allowed to build.

## Laravel's starter kits {#starter-kits}

Which package line suits each of Laravel's Rust starter kits today (27th December 2026):

| Starter | Its framework | Use |
|---|---|---|
| `laravel/rust`, branch `0.x` (`laravel new --rust`), tagged `v0.7.0` | 0.7 | **0.7** (`0.7.0-beta.4`): `cargo add laravel-rust-tenancy` |
| `laravel/cloud-starter-laravel-rust` | 0.5 | **0.7**, after changing the starter's `laravel-rust` line to `version = "0.7"` |
| `laravel/laravel-rust-flux-react` | 0.1 | **0.7**, after moving the starter to framework 0.7 (three edits) |

On a starter with an older framework, `cargo add laravel-rust-tenancy` picks the 0.7 line, and the first build that uses it fails with "there are multiple different versions of crate `laravel`". For the 0.1 starter, the three edits are `version = "0.7"` on the starter's `laravel-rust` line, the module-level `laravel::db::migrations!(fn migrations = "database/migrations")`, and `Transaction` for `AnyTransaction` in the starter's migrations: see [Starting from a Laravel starter kit](/guide/starter-kits#moving-a-starter-to-framework-0-7).

`0.1.0-beta.10` does build on the 0.1 starters (Cargo moves their framework to 0.1.6), but it has no `tenancy:install`, gets no further releases, and doesn't have the fix for [R8-1](/project/security-reviews#eighth-review), which affects MySQL tenants given their own accounts by `tenants:db-users`.

## Which versions pair {#which-versions-pair}

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.7.0-beta.4 | 0.7.0 |
| 0.7.0-beta.3 | 0.7.0 |
| 0.7.0-beta.2 | 0.7.0 |
| 0.7.0-beta.1 | 0.7.0 |
| none | 0.6.0: move to 0.7.0 |
| 0.5.0-beta.1 | 0.5.0 (last release for 0.5) |
| 0.4.0-beta.2 | 0.4.0 (last release for 0.4) |
| 0.4.0-beta.1 | 0.4.0 |
| 0.3.0-beta.1 | 0.3.0 (last release for 0.3) |
| 0.2.0-beta.8 | 0.2.0 (last release for 0.2) |
| 0.2.0-beta.7 | 0.2.0 |
| 0.2.0-beta.6 | 0.2.0 |
| 0.2.0-beta.5 | 0.2.0 |
| 0.2.0-beta.4 | 0.2.0 |
| 0.2.0-beta.3 | 0.2.0 |
| 0.2.0-beta.2 | 0.2.0 |
| 0.2.0-beta.1 | 0.2.0 |
| 0.1.0-beta.10 | 0.1.6 (last release for 0.1) |
| 0.1.0-beta.9 | 0.1.5 |
| 0.1.0-beta.8 | 0.1.5 |
| 0.1.0-beta.7 | 0.1.5 |
| 0.1.0-beta.6 | 0.1.5 |
| 0.1.0-beta.5 | 0.1.5 |
| 0.1.0-beta.4 | 0.1.4 |
| 0.1.0-beta.3 | 0.1.4 |
| 0.1.0-beta.2 | 0.1.4 |
| 0.1.0-beta.1 | 0.1.4 |

## Upgrading the framework {#upgrading-the-framework}

**A new `laravel-rust` release needs a new `laravel-rust-tenancy` release.** Upgrade the two together.

A daily workflow tests the package against the newest framework release. When it breaks, it opens a "Framework re-pin needed" issue. When everything passes against a newer release, it opens a pull request that bumps the pin, the version, these tables and the changelog. A maintainer reviews and merges it; nothing is merged or published automatically. Maintainers work through the [re-pin checklist](/project/upgrade-guide#re-pinning-laravel-rust-for-maintainers).

## Under the hood

### Hidden and undocumented framework APIs relied on {#hidden-and-undocumented-framework-apis-relied-on}

Checked against `laravel-rust` 0.1.2 on 1st December 2026, and again against 0.1.3, 0.1.4, 0.1.5, 0.1.6, 0.2.0, 0.3.0, 0.4.0, 0.5.0 and 0.7.0 after each re-pin (0.7.0 on 27th December 2026: every item below is still there, with the same status, and the last two rows are new; the line numbers are 0.7.0's). The framework lines are unchanged through 0.2.0 (`expr.rs`, `lib.rs` and `auth/mod.rs` are identical in 0.2.0, at the same lines, and `UserProvider` is identical). The package lines were rechecked on 4th December 2026 for 0.2.0. Recheck every item on each re-pin; a hidden item can change or disappear in a patch release. Paths on the framework side are relative to each crate in `~/.cargo/registry/src/index.crates.io-*/`.

| API | Status | Framework | Used in the package | Why |
|---|---|---|---|---|
| `laravel::db::Raw::__verbatim(SqlStr)` | `#[doc(hidden)]` | `laravel-rust-database-0.7.0/src/db/builder/expr.rs:1701` | `src/models.rs:628` (`literal_predicate`, called by `scoped_predicate` for `for_tenant()`); `src/resolvers.rs:499` (`__byte_ordered`, which the finder `tenant_finder!` generates calls to) | The only way to put runtime SQL text into a builder condition. The single-database guard can't see bound values, so `for_tenant()` writes the tenant key as a literal; the key is re-validated as a `TenantKey` immediately before. The finder macro's `chunk` orders and compares keys by their bytes (`COLLATE "C"`, `CAST(… AS BINARY)`), which the builder has no method for; the column is an identifier from the macro, not runtime input (R4-14) |
| `UserProvider::__id_column()` | `#[doc(hidden)]` trait method with a default | `laravel-rust-http-0.7.0/src/auth/mod.rs:544` | `src/auth.rs:218` (`TenantUsers<P>` forwards it) | `model::Users` overrides it to return the model's key column. Without forwarding, `TenantUsers<model::Users>` would report `id` |
| `UserProvider::__resolve(Container)` | `#[doc(hidden)]` trait method with a default | `laravel-rust-http-0.7.0/src/auth/mod.rs:551` | `src/auth.rs:224` (`TenantUsers<P>` forwards it) | `model::Users` builds itself rather than coming from the container. Without forwarding, resolving `TenantUsers<model::Users>` fails |
| `laravel::axum` (re-export of the `axum` crate) | Public, but the re-export has no documentation | `laravel-rust-0.7.0/src/lib.rs:135` | `src/binding.rs:31-33` (`TenantBound<M>` implements `FromRequestParts`, and gives the framework a `Request` made from its parts), `src/auth.rs:34` (the `Auth` extractor, to log a mismatched user out), `src/impersonation.rs:58` and `src/handoff.rs:64` (the `Auth` extractor, to sign the user in) | The framework's route-model binding and `Auth` extractor are `axum` extractors; there's no framework-level trait to implement instead |
| `laravel::model::{__RouteBinding, __RouteScope, __Side}` | `#[doc(hidden)]`, collected with `inventory` | `laravel-rust-0.7.0/src/model/route.rs:38` (`__RouteScope`), `:70` (`__RouteBinding`), `:89` (read when a nested route is bound), `:143` (`scope`, the rules for choosing a relationship) | `src/binding.rs` (`__tenant_binding`, which `belongs_to_tenant!` submits for `TenantBound<M>`; `__tenant_scope`, a relationship from every tenant model to the marker type `CurrentTenant`; `relationship`, a copy of the framework's private `scope`; `plain_children`, which reads the framework's own bindings to refuse a plain child of a tenant model) | The framework recognises a bound parent by its extractor's `TypeId`: `M`, `Bound<M>` and `Result`s of them. Without a binding of its own, a `TenantBound<Parent>` was missed, and a `{child:key}` below it was looked up in every parent (0.4.0-beta.2). There is no public way to register an extractor. The scope puts the tenant's condition in the framework's own lookup, which has no public way to add one |
| `laravel::routing::{RouteModel::__find_in_route, __Parameter}` | `#[doc(hidden)]` trait method and type; `RouteModel` is public | `laravel-rust-http-0.7.0/src/routing/model.rs:66` (`__find_in_route`), `:99` (`__Parameter`) | `src/binding.rs` (`Located`, a `RouteModel` that returns the parameter and its parents instead of a row; `Located::find`, which calls the model's own `__find_in_route` with the tenant added to the parents; `Place`, the same for any of the route's parameters) | `TenantBound` must find the row by the route's own key, inside its parents and the tenant, in one query. `Bound<M>` finds the first row with that key in any tenant, so a tenant's own row was a `404` when another tenant's came first (0.4.0-beta.2) |
| `laravel_workflow::workflow::Factories` and the crate itself | `Factories` is `#[doc(hidden)]`; `ErasedStore`, `Manager`, `Drivers` and `DriversInternals::register` are public in `laravel-rust-workflow` but not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/workflow.rs:37-39` (`Factories`, `Drivers`, `DriversInternals`, `ErasedStore`), `:524` and `:568` (`Manager`, `Manager::store`) | `src/workflows.rs:170-171`, `:882-889`, `:1202` (the `tenancy` store builds the framework's `database` or `memory` store through `Manager` and wraps the `Arc<dyn ErasedStore>`). 0.3 made `now()` private: a cancellation is timestamped with `laravel::now()` in a context, else the system clock | The framework's `DatabaseStore` and `MemoryStore` can't be constructed through `laravel`, and the wrapper must call the store it wraps. The package depends on `laravel-rust-workflow` directly, pinned to the same version as `laravel-rust`; the re-pin scripts move both pins together |
| `laravel_workflow::console::Invoker` and `laravel_workflow::context::Internals::request` (with `RequestState::path`) | `#[doc(hidden)]` re-exports of `laravel_console::console` and `laravel_core::*` in `laravel-rust-workflow`; `Invoker` and `Internals` are public in their own crates, not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/lib.rs:11-14`; `laravel-rust-console-0.7.0/src/console/mod.rs:709` (`Invoker`), set for every command at `laravel-rust-0.7.0/src/foundation/console.rs:131`; `laravel-rust-core-0.7.0/src/context/mod.rs:768` (`Internals::request`), `:351` (`RequestState::path`) | `src/workflows.rs:460-475` (`in_command`, `framework_route_without_scope`); `src/login.rs` (`RequestLogin::current`, to answer `LoginOrigin::Unknown` outside a request) | The store refuses a workflow call with no scope (R9-1). The framework's `workflow:*` commands can't carry one, so a lookup inside a console command (its context holds a set `Invoker`) is central. A request to the framework's `/_workflow/resume`, which has no scope, is answered "no run waits" rather than an error, so old links answer `404`, not `500`. Neither has a public equivalent |
| `laravel_workflow::context::Internals::local` | `#[doc(hidden)]` re-export of `laravel_core::*` in `laravel-rust-workflow`; `Internals` is public in `laravel-rust-core`, not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/lib.rs:14`; `laravel-rust-core-0.7.0/src/context/mod.rs:775` (`Internals::local`, a `T` per context, shared by its clones), `:965` | `src/tenancy.rs` (`Mirror::set`); `src/login.rs` (`RequestLogin::current`) | In `src/login.rs`, the request's session and whether a handoff signed its user in, for `auth::login_origin()`, which must be synchronous. In `src/tenancy.rs`, the context's running tenant scopes, which decide its `tenant` log label so overlapping scopes leave no stale value (0.2.0-beta.7). It must be synchronous: `laravel::once` does the same but is async, and awaiting it in every scope grew nested scopes' futures past a 2 MiB stack in a debug build (`tests/review.rs`, `sound_run_inside_central_inside_run_switches_and_restores_connections`). If `local` goes, fall back to `once`, boxed, and measure that test's stack again |
| `laravel_workflow::context::Internals::{with_locale, locale, set_locale}` | `#[doc(hidden)]` re-export, as above | `laravel-rust-core-0.7.0/src/context/mod.rs:822` (`with_locale`), `:829` (`locale`), `:836` (`set_locale`) | `src/tenancy.rs` (`in_own_language`, `CarryLanguage`) | A tenant scope's own language: a copy of the context that differs only in where `lang::set_locale` writes. The public functions change the shared context. If `with_locale` goes, save the language before the scope and restore it after, which can't keep tenants running at once apart |
| `laravel_workflow::context::Internals::sync_scope` | `#[doc(hidden)]` re-export, as above | `laravel-rust-core-0.7.0/src/context/mod.rs:869` | `src/tenancy/handover.rs` (`Handover::enter_sync`, and its `Drop`) | `on_abort` is called while a stream is dropped, where nothing can be awaited, and `Context::scope` is async |
| `laravel_workflow::context::Internals::part` with `laravel::routing::RouteTable`, and the type names of the framework's `StatefulApi` middleware and `not_found` handler | `part` is a `#[doc(hidden)]` re-export, as above. `RouteTable` is public. The other two are private, so they're found by name | `laravel-rust-core-0.7.0/src/context/mod.rs:904`; `laravel-rust-http-0.7.0/src/routing/table.rs:182` (`RouteTable`), `:792` (`not_found`); `laravel-rust-http-0.7.0/src/auth/middleware.rs:46` (`StatefulApi`) | `src/provider.rs` (`check_stateful_api`) | Refuses to boot while a route with `stateful_api()` doesn't bind its session. `Application::routes` needs the application, which a provider doesn't have. Were a name to change, the check would find nothing: `an_api_that_doesnt_bind_its_sessions_is_refused_at_boot` in `tests/api_auth.rs` would fail |
| The names `remember_web` (the remember-me cookie) and `url.intended` (the session key of `Redirect::intended`) | Private constants | `laravel-rust-http-0.7.0/src/auth/guard.rs:48`; `laravel-rust-http-0.7.0/src/auth/mod.rs:205` | `src/middleware.rs` (`REMEMBER_COOKIE`); `src/handoff.rs` (`INTENDED`) | `BindSessionToTenant` drops the cookie from a request without a session, and a handoff that asks for a two-factor code keeps its path for after it. `tests/api_auth.rs` and `tests/two_factor.rs` fail if either changes |
| `laravel_workflow::broadcast::{connection, grant}`, `laravel_workflow::crypt::hmac::sign` and `laravel_workflow::queue::after_commit` | `#[doc(hidden)]` re-exports of `laravel_http`, `laravel_database` and `laravel_queue`; `after_commit` is `#[doc(hidden)]` itself | `laravel-rust-http-0.7.0/src/broadcast/mod.rs:292` (`connection`), `:267` (`grant`); `laravel-rust-queue-0.7.0/src/queue.rs:676` (`after_commit`) | `src/broadcast/reverb.rs` | A tenant's own Reverb application: its settings are checked, its subscriptions signed and its events sent as the framework does for a configured connection, which the framework reads from the shared configuration only |
| `laravel_workflow::console::{Invoke, ConsoleInternals}`, `laravel_workflow::db::migrations::{Migrator, database::drop_all}` and `laravel_workflow::db::seeders::SeedersInternals::find` | Public in their own crates, not re-exported by `laravel` | `laravel-rust-console-0.7.0/src/console/mod.rs:697` (`Invoke`); `laravel-rust-database-0.7.0/src/db/migrations.rs:191` (`Migrator`); `laravel-rust-database-0.7.0/src/db/migrations/database.rs:11` (`drop_all`) | `src/fresh.rs` | `migrate:fresh` that drops tenants' databases first. A command that's replaced can't be run, so the package drops the central tables with the framework's function and runs the framework's `migrate` |

**Tripwire:** `tests/tripwire.rs` reads `UserProvider` from the framework source this crate builds against (found with `cargo metadata`) and compares its items with a reviewed snapshot. It fails, with instructions to review `TenantUsers`, when the framework adds, removes or renames an item, which catches a new defaulted method that `TenantUsers` would otherwise silently not forward. It also compares `scope` in the framework's `model/route.rs` with its copy, `relationship` in `src/binding.rs`, and fails when the framework changes its rules for choosing a nested route's relationship.

The full list of what was checked, including the framework behaviour the package relies on, is in [NOTES.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/NOTES.md#hidden-and-undocumented-framework-apis-relied-on).

### Departures from the package development guide {#departures-from-the-package-development-guide}

Where this package departs from Laravel Rust's package development guide (`docs/packages.md` in the framework crate), and why:

| Guide says | This package | Why |
|---|---|---|
| Depend on `laravel-rust = { version = "0.1", default-features = false, … }` | `laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database"] }` | An exact pin: the package relies on `#[doc(hidden)]` items and on framework behaviour (see above), which can change in a patch release. The dependency is renamed to `laravel` to match the crate's library name, as every example writes `laravel::` |
| Depend on `laravel-rust` only | Also `laravel_workflow = { package = "laravel-rust-workflow", version = "=0.7.0", default-features = false }` | The tenant-aware workflow store wraps the framework's own store, whose types (`ErasedStore`, `Manager`) `laravel` doesn't re-export. Pinned to the same version as `laravel-rust`, and moved with it |
| Derive `Section` with `#[env(..)]` fields and call `config.discover(env!("CARGO_CRATE_NAME"), env)` | `config.set(TenancyConfig::default())` in `ServiceProvider::config`; no environment variables | The guide allows `config.set` for sections built in Rust. Tenancy settings (mode, central connection, prefix, rules) are deployment structure, set in `src/app.rs`, not per-environment secrets. Env support could be added without breaking anything |
| Ship migrations with `laravel::db::migrations!(fn name = "dir");` and `app.migrations().add(name())`; `migrate` runs them | Tenant migrations are a `TenantMigrations` service, run per tenant by `tenants:migrate` with the package's own migrator | Tenant tables live in every tenant database, not the application's. The framework's migrator isn't public and runs only against the default connection (upstream issue 1) |
| Give domain errors a status with `#[derive(Status)]` | `TenancyError` derives `thiserror::Error` and maps statuses itself (`TenancyError::status`), returned as `laravel::Error` through `into_error()` | Written before the guide was available. `#[derive(Status)]` fits a struct per error with a fixed status; `TenancyError` is one enum with per-variant statuses. Worth revisiting so applications can use `?` on `TenancyError` directly |
| Reserve `boot` for startup checks; keep registrations in `register` | `boot` also installs the query hooks (`DatabaseManager::before_executing`) and resolves `TenantConnections` | The hooks need the resolved `DatabaseManager`, which `register` can't resolve (services are lazy). There is no `register`-time builder for query hooks |
| A package may add its middleware with `app.middleware()` | The package adds none; the application adds `InitializeTenancy`, `BindSessionToTenant`, `EnsureUserBelongsToTenant` and the rest to its own groups | Order is security-relevant (after `StartSession`, before authentication), and only some routes are tenant routes. Adding them globally would be wrong for central routes |
