# Upgrade guide

`laravel-rust-tenancy` pins an exact `laravel-rust` version, because it relies on a few hidden framework APIs and on framework behaviour that can change in a patch release while Laravel Rust is in beta (see NOTES.md, "Hidden and undocumented framework APIs relied on"). Each release of this package names the one `laravel-rust` version it supports. **Upgrade the two together**: when you move your application to a new `laravel-rust`, move to the `laravel-rust-tenancy` release that pins it.

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.7.0-beta.4 | `=0.7.0` |
| 0.7.0-beta.3 | `=0.7.0` |
| 0.7.0-beta.2 | `=0.7.0` |
| 0.7.0-beta.1 | `=0.7.0` |
| 0.5.0-beta.1 | `=0.5.0` (last release for 0.5) |
| 0.4.0-beta.2 | `=0.4.0` (last release for 0.4) |
| 0.4.0-beta.1 | `=0.4.0` |
| 0.3.0-beta.1 | `=0.3.0` (last release for 0.3) |
| 0.2.0-beta.8 | `=0.2.0` (last release for 0.2) |
| 0.2.0-beta.7 | `=0.2.0` |
| 0.2.0-beta.6 | `=0.2.0` |
| 0.2.0-beta.5 | `=0.2.0` |
| 0.2.0-beta.4 | `=0.2.0` |
| 0.2.0-beta.3 | `=0.2.0` |
| 0.2.0-beta.2 | `=0.2.0` |
| 0.2.0-beta.1 | `=0.2.0` |
| 0.1.0-beta.10 | `=0.1.6` (last release for 0.1) |
| 0.1.0-beta.9 | `=0.1.5` |
| 0.1.0-beta.8 | `=0.1.5` |
| 0.1.0-beta.7 | `=0.1.5` |
| 0.1.0-beta.6 | `=0.1.5` |
| 0.1.0-beta.5 | `=0.1.5` |
| 0.1.0-beta.4 | `=0.1.4` |
| 0.1.0-beta.3 | `=0.1.4` |
| 0.1.0-beta.2 | `=0.1.4` |
| 0.1.0-beta.1 | `=0.1.4` |

## Upgrading to 0.7.0-beta.4

It pins the same framework, `laravel-rust` `=0.7.0`. Resource syncing and scheduled deletion change. There's no new migration.

- **Removing a tenant now forgets its synced copies.** If you call `Tenants::deprovision` and then provision the same tenant again, `tenants:sync` no longer fills it: `attach` its rows again.
- **Check the results of `syncing::push` and `syncing::pull`.** An error from your `find` is now in each tenant's result, where `push` returned it before.
- **Give each synced resource a `NAME` of its own**, of 1 to 64 bytes. `tenants:sync` refuses to run when two share one.
- **Behind a pooler in transaction mode** (PgBouncer), syncing now needs a direct or session-mode central connection, as tenant migrations do.
- **Finish the deploy before you rely on the lock.** An older version doesn't take it. Run `tenants:sync` once every process is upgraded.
- **A scheduled deletion forgets the tenant's synced copies after your handler.** A call to `syncing::forget_tenant` in the handler does no harm, and isn't needed any more.

## Upgrading to 0.7.0-beta.3

It pins the same framework, `laravel-rust` `=0.7.0`. The new features are off until you turn them on.

**If you use scheduled deletion, run `migrate` before you start the new version.** `deletion::migrations()` adds a column to `tenant_deletions`, and scheduling or sweeping fails without it.

## Upgrading to 0.7.0-beta.2

It pins the same framework, `laravel-rust` `=0.7.0`. There's nothing to change in your code.

**Finish the deploy before you create, remove or restore tenants.** An older version reads a database marked `failed` as one it can go on with. On SQLite the two versions also use different lock files, so they don't wait for each other.

**On SQLite, delete the old lock files** once every process is upgraded: `{database_prefix}drops-00-lock` to `{database_prefix}drops-63-lock` in the tenants' directory, with any `-wal` and `-shm` beside them. Nothing uses them any more. See [The drop lock](https://jonobuilds.github.io/laravel-rust-tenancy/database/sqlite#the-drop-lock).

**If your finder has its own `store_database_identity`,** check that it writes through the central connection, as a model does. Removing a tenant now calls it inside a transaction there.

## Upgrading to 0.7.0-beta.1

It pins `laravel-rust` and `laravel-rust-workflow` `=0.7.0`, so upgrade the framework with it. There's no release for 0.6, so follow both the v0.6.0 and v0.7.0 sections of the framework's own upgrade guide (`docs/upgrade.md` in the `laravel-rust` 0.7.0 crate), then:

```toml
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.7.0-beta.1"
```

If your application depends on `laravel-rust-workflow` itself, pin it `=0.7.0` too. If you're on `laravel-rust` 0.6.0, this is the release to move to.

Check these points.

**Table names, in every tenant's database.** The framework's plural rules changed: a `Feedback` model now reads `feedback`, not `feedbacks`. Name the old table on the model with `#[model(table = "feedbacks")]`, and in `tenant_tables` if you list tables there. Look at `.constrained()` in your tenant migrations as well: a tenant you create after the upgrade runs them all from the start.

**`isolation_lock_expires_at` on commands you run with `tenants:run`.** Rename it to `isolated_for`. The old name still compiles and is ignored, so the lock would last an hour.

**`stateful_api()`, if you turn it on.** Add `BindSessionToTenant` to every `api` route, after `InitializeTenancy` or `EnsureCentral`. The application refuses to boot without it. If you use `ScopeSessionCookies`, move it to the global middleware. See [API routes that use the session](https://jonobuilds.github.io/laravel-rust-tenancy/features/authentication#stateful-api).

**Two-factor authentication, if you turn it on.** Put its columns in a tenant migration in database-per-tenant mode. If you use login handoff, it now asks these users for their code. When your central login has already asked, call `Handoff::two_factor_confirmed()`. See [Users with two-factor authentication](https://jonobuilds.github.io/laravel-rust-tenancy/features/login-handoff#two-factor).

**Finish the deploy before you make handoffs with `two_factor_confirmed`.** A process on an older version refuses their links.

**Login throttling of your own.** Laravel now limits login attempts itself, per tenant. Remove code that counts them with `rate_limit`, and expect a `429`.

**`ip_address` columns on PostgreSQL.** `table.ip_address(..)` now makes an `inet` column. In tenant migrations that affects only tenants created from now on, so old and new tenants would differ. A field of type `IpAddr` reads both. For a `String` field, change the migration to `table.string("ip_address").length(45)`.

**Long cache keys.** With a `tenancy-database` store, a key over 255 characters is stored under a hash, where it failed before. Nothing stored earlier changes.

**What you can remove:**

- The hand-written AI conversation tables for MySQL. New applications can use `laravel::ai::tables!()`. Leave a migration that has already run as it is.
- A step that removed a PostgreSQL restore's copy by hand after the tenant was removed.

## Upgrading to 0.5.0-beta.1

It pins `laravel-rust` and `laravel-rust-workflow` `=0.5.0`, so upgrade the framework with it. Follow the framework's own upgrade guide (`docs/upgrade.md` in the `laravel-rust` 0.5.0 crate) for your application, then:

```toml
laravel = { package = "laravel-rust", version = "=0.5.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.5.0-beta.1"
```

If your application depends on `laravel-rust-workflow` itself, pin it `=0.5.0` too. If `cargo` warns that `serde` 1.0.229 is yanked, run `cargo update -p serde`.

Nothing in the package's API changed. Check these five points. The fourth is for database-per-tenant mode only.

**Code that relied on a language leaking out of a tenant.** `lang::set_locale` inside `tenancy::run`, `tenancy::central`, `TenantAware` or a tenant command now ends with that scope. If code after the scope needs it, set it there too. Requests aren't affected: a language set in a handler still applies to its response. In a job, middleware outside `TenantAware`, a `failed` hook and the next job of a chain no longer see a language that `handle` set. See [Each tenant's language](https://jonobuilds.github.io/laravel-rust-tenancy/features/running-commands#language).

**Your own writes.** The framework now sends a write again when the connection is lost, unless it's in a transaction, so one that had committed runs twice. Give rows that must not exist twice a unique index. In single-database mode, put the tenant column in it. See [When a connection is lost](https://jonobuilds.github.io/laravel-rust-tenancy/database/connections#lost-connections).

**Rate-limit keys built from `request.ip()`.** Use `request.ip_network()`, so an IPv6 client can't start a new count from each of its addresses.

**Finish the deploy before you remove or restore tenants.** Whatever makes or drops a tenant's database now takes a lock, which processes on an older version don't know. Until they've all stopped, don't run `tenants:drop-database`, `tenants:migrate-fresh` or `tenants:restore`. On PostgreSQL the lock needs a session of its own, so run these, and create tenants, through the direct host, not a transaction-mode pooler. See [The drop lock](https://jonobuilds.github.io/laravel-rust-tenancy/database/creating-and-removing-tenants#the-drop-lock).

**If you start using the AI SDK**, turn on the package's `ai` feature, stream with `laravel_rust_tenancy::ai::stream`, and create the conversation tables in a tenant migration. In single-database mode, use `ai::participant` from the first conversation: ones stored without it need an update to be found again. See [AI SDK](https://jonobuilds.github.io/laravel-rust-tenancy/features/ai).

**What you can remove:**

- `RUST_MIN_STACK`, if you set it for `schedule:run` in debug builds.
- Any `lang::set_locale` that put the language back after a tenant scope.

## Upgrading to 0.4.0-beta.2

It pins the same framework, `laravel-rust` `=0.4.0`. In database-per-tenant mode there's nothing you must change. In single-database mode, check the first five points.

**A `TenantBound<M>` model must be declared with `belongs_to_tenant!`.** If you implemented `BelongsToTenant` by hand because the model has `Hooks` of its own, `TenantBound<M>` no longer compiles. Declare the model with `own_hooks`, remove your implementations of the package's traits, and keep your `Hooks`:

```rust
belongs_to_tenant!(Project, tenant_id, own_hooks);
```

**Take models without a tenant column as a `TenantBound` too.** If a handler takes a plain model below a tenant's, such as `(TenantBound<Order>, Line)` for `/orders/{order:number}/lines/{line:sku}`, the request is now a `500`: Laravel finds the line through any tenant's order with that number. Declare the model, and take a `TenantBound<Line>`:

```rust
tenant_child!(Line);
```

A route that finds the order by its primary key isn't affected. A handler that takes only a plain `Line` isn't refused, but has the same problem, so check those yourself. See [Models without a tenant column](https://jonobuilds.github.io/laravel-rust-tenancy/single-database#models-without-a-tenant-column).

**Nested routes are scoped to a `TenantBound` parent**, as they are to a plain model. In `/projects/{project}/tasks/{task:slug}`, a task of another project is now a `404`. If the two models have no relationship, the route is a `500` that names them: add the relationship, or call `.without_scoped_bindings()` on the route.

**Check your forms and policies.** `#[validate(authorize(Policy::method, route))]`, `request.bound()`, `request.model()` and `.ignore_route(..)` find the first row with the key, in any tenant. Load the model with `TenantBound::<Project>::load(request)` instead: see [Rules and policies](https://jonobuilds.github.io/laravel-rust-tenancy/single-database#rules-and-policies).

**Check your queries** for `eq_if_some` on the tenant column, and for `with_where`, `with_required`, `with_required_where`, `with_count`, `load_where`, `load_missing`, `load_count` and `attach_missing`: see [Reading](https://jonobuilds.github.io/laravel-rust-tenancy/single-database#reading).

**Check your login listeners**, in both modes. `LoggedIn` and `UserAuthenticated` are dispatched for impersonations and login handoffs too. If a listener emails the user or records a last login, ask `auth::login_origin()` first, and give the central routes where users sign in `EnsureCentral`, without which it can't tell: see [Sign-in emails and last-login times](https://jonobuilds.github.io/laravel-rust-tenancy/features/impersonation#login-events).

**What behaves differently:**

- **An impersonation is marked before the login**, and a handoff removes the mark before it, so `LoggedIn` listeners that read the session see the new state. If the login fails, the session goes back to what it was.
- **Another tenant's row is an ordinary `404` from `TenantBound`**, not a `TenancyError::WrongTenant`. The response is the same. Code that looks for `WrongTenant` in the error no longer finds it.
- **`TenantBound` finds a tenant's own row** where it used to answer `404` because another tenant's row had the same key. You can remove workarounds, such as keys made unique across tenants.

## Upgrading to 0.4.0-beta.1

It pins `laravel-rust` and `laravel-rust-workflow` `=0.4.0`, so upgrade the framework with it. Follow the framework's own upgrade guide (`docs/upgrade.md` in the `laravel-rust` 0.4.0 crate) for your application, then:

```toml
laravel = { package = "laravel-rust", version = "=0.4.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.4.0-beta.1"
```

If your application depends on `laravel-rust-workflow` itself, pin it `=0.4.0` too.

**Single-database applications: make a `TenantStore` the default cache store.** Single-database mode now refuses to boot with `SharedDefaultCacheStore` when the default cache store isn't one, as database-per-tenant mode already did. A shared store lets tenants share login throttling counts, so a successful login on one tenant resets another tenant's count for the same email, and isolated commands' locks. In `with_config`, add:

```rust
use laravel::config::cache::StoreConfig;

config.cache.add_store("tenant", StoreConfig::custom(laravel_rust_tenancy::cache::DATABASE_DRIVER));
config.cache.default = "tenant".into();
```

`tenancy-database` keeps entries in the framework's `cache` and `cache_locks` tables on the central connection: add a central migration containing `laravel::cache::tables!();` if you have none, and schedule `cache:prune`. Use `REDIS_DRIVER` instead if your cache already runs on Redis, or `MEMORY_DRIVER` for a single process. To keep sharing the store deliberately, set `config.section_mut::<TenancyConfig>().allow_shared_default_cache = true;`: the application then boots with a warning. See [Cache, locks and rate limits](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache#when-the-application-refuses-to-boot).

**What to change otherwise:** nothing in the package's API changed. The framework's changes are your application's: `#[validate]` choices in brackets (`one_of(["draft", "published"])`), lowercase `laravel::str::Ulid` (lowercase stored keys on PostgreSQL and SQLite, as its guide says, tenant databases included: run that migration with `tenants:migrate`), a `RequestGuard` taking `&mut Request`, and renaming any model field or method called `load_where`.

**What behaves differently:**

- **Unique jobs** (`#[job(unique)]`, new in Laravel Rust 0.4) dispatched inside a tenant scope are unique per tenant. Every dispatcher and worker must share the default cache store, `tenancy-database` or `tenancy-redis`, as the framework requires. `queue:retry` takes a retried job's lock centrally: see [Retrying a unique job](https://jonobuilds.github.io/laravel-rust-tenancy/features/queued-jobs#retrying-a-unique-job).
- **A lock taken inside a tenant writes a second, small lock** (`lock-owner:{hash}`) beside it in the store, so it can be released from another process. Expect two rows in `cache_locks` per tenant lock on `tenancy-database`. `tenancy-database` doesn't prune expired rows itself: schedule `cache:prune` hourly (see [Using the database](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache#using-the-database)). Reusing one `Lock` in two tenants at once now fails with `LockOwnerInAnotherTenant`: take one per tenant.
- **Eager loading a list that mixes two tenants' models is refused** (`TenantConnectionOutsideScope`). Under 0.3 the framework read the whole list from the first model's connection, which could give one tenant's models another's records. Load each tenant's models inside its own scope.
- **Throttled logins** (`auth.attempt(..).throttle(limit)`, new in Laravel Rust 0.4) count per tenant only with a `TenantStore` default store. With a plain store, every tenant shares the count, and a success on one tenant clears another's: see [Throttling logins](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache#throttling-logins). Single-database applications now need a `TenantStore` default store to boot (above).
- **`tenants:run` takes isolated commands' locks**, per tenant: a `#[command(isolated)]` command whose lock a tenant already holds is skipped for that tenant, and counts as a failure if its isolated exit code isn't 0.
- **`context::on_finish` callbacks run as central code**, after the tenant scope: enter the tenant again inside them. See [Work that runs when the request ends](https://jonobuilds.github.io/laravel-rust-tenancy/features/running-commands#finish-callbacks).
- **A password provider on the template connection** (new in Laravel Rust 0.4) is used by tenant connections that log in as the template's user, never by those with a tenant's own user or role. See [Short-lived passwords](https://jonobuilds.github.io/laravel-rust-tenancy/database/connections#short-lived-passwords).
- **Remember-me cookies** from before the upgrade carry no expiry, so the framework signs those users in again when their sessions expire.

## Upgrading to 0.3.0-beta.1

It pins `laravel-rust` and `laravel-rust-workflow` `=0.3.0`, so upgrade the framework with it. Follow the framework's own upgrade guide (`docs/upgrade.md` in the `laravel-rust` 0.3.0 crate) for your application, then:

```toml
laravel = { package = "laravel-rust", version = "=0.3.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.3.0-beta.1"
```

If your application depends on `laravel-rust-workflow` itself, pin it `=0.3.0` too.

**What to change:**

- **Migrations, tenant migrations included,** take `&mut laravel::db::Transaction<'_>` (or `&laravel::db::Connection`) instead of `AnyTransaction<'_>`. Search `database/` and `src/` for `AnyTransaction`. `laravel::db::sqlx` is gone: if your `tenant_template` was built from `SQLx` connect options, build it from `laravel::config::database::PostgresOptions` (or `MySqlOptions`, `SqliteOptions`), or a URL.
- **A CSRF token mismatch is `403` with `X-CSRF-Error: token-mismatch`**, not `419`. The package's `403`s, such as a session from another tenant, never carry that header. If your frontend refreshes its token on `419`, check the header instead, not the status alone: a `403` without it is a refusal, and retrying won't help.
- **Through a transaction-mode pooler** (PgBouncer's `pool_mode = transaction`, Neon's `-pooler` host), add `statement_cache_capacity=0` to the central connection's and the template's URLs. Run `tenants:migrate` through a direct host or a session-mode pooler: see [Connection poolers](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#connection-poolers).

**What behaves differently:**

- **TLS trust on PostgreSQL.** Under 0.2, `SQLx` trusted Mozilla's roots, plus the `sslrootcert` file when one was named. Now, with `sslmode=verify-full` and no `sslrootcert`, the framework trusts Mozilla's roots and the system's certificate store, and an `sslrootcert` replaces both, so to trust the system bundle only, as with plaintext role passwords on Neon, set `sslrootcert=/etc/ssl/certs/ca-certificates.crt` (`/etc/ssl/cert.pem` on macOS): see [Laravel Cloud and Neon](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#laravel-cloud-and-neon).
- **A tenant model held as a job field fails the job** on the worker (`TenantConnectionOutsideScope`), instead of loading the central row with the same key. Hold a `TenantRef<M>`. Jobs queued before the upgrade still reload centrally: drain the queue first if any hold tenant models.
- **A template URL's `user` and `password` query parameters are dropped** from tenants' URLs, so with a role or MySQL user per tenant, each tenant logs in as its own account. If a template held them, tenant connections were logging in as that account until now: run `tenants:doctor` after the upgrade.
- **Fallback routes run for `GET` and `HEAD` only**, in the framework. Other methods to an unknown path get a bare `404` with no session.
- **SQLite templates:** the framework now ignores `immutable` and `vfs`; the package still refuses them at boot.
- **A MySQL tenant account that doesn't exist is reported as refused**, as before under 0.2, so `tenants:db-users --rotate` says to use `--repair`. (Laravel Rust 0.3's MySQL driver can't speak the method MySQL 9.7 proposes for a missing account, and the package now reads that as a refusal.)
- **`DEBUG` logs hold SQL text.** Laravel Rust 0.3's PostgreSQL driver logs every statement sent as text, and every statement it prepares, at `DEBUG` (target `tokio_postgres`), with its literals and bound parameters. The package keeps role passwords out of them; keep your own secrets out of literals, or keep `tokio_postgres` above `DEBUG` in production.

## Upgrading to 0.2.0-beta.8

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.8"
```

Nothing has to change. What behaves differently:

- **A provisioning run that fails drops the database it created**, and removes the identity it stored on the tenant's row, instead of leaving them for a resume. A retry starts afresh. Code that inspected a half-provisioned database after a failure (in tests, say) will find none. A database a run didn't create is still kept.
- **New PostgreSQL tenant and pending databases are closed to `PUBLIC`** the moment they're made, with or without a role per tenant: `CONNECT` and `TEMPORARY` are granted to the template connection's role only. If another role (a reporting user, say) connected to tenant databases through `PUBLIC`, grant it `CONNECT` on each.
- **With a role per tenant, provisioning closes the central database** when the admin account owns it, as `tenants:db-users` already did: `PUBLIC` loses `CONNECT`, and the admin account and the central connection's role get it. Grant `CONNECT` to any other role that needs the central database.
- **On Laravel Cloud's Serverless Postgres (Neon)**, set `tenant_user_passwords = TenantUserPasswords::Plaintext` and add `sslmode=verify-full` to the template connection's URL: see [Laravel Cloud and Neon](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#laravel-cloud-and-neon).

## Upgrading to 0.2.0-beta.7

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.7"
```

**Nothing to change.** It adds [rolling migrations](https://jonobuilds.github.io/laravel-rust-tenancy/database/rolling-migrations), `tenants:migrate --rolling`, which need the workflow and queue tables and a queue worker only if you use them. Plain `tenants:migrate` is unchanged.

One behaviour changes: the `tenant` log context value, while tenant scopes overlap in one request or job (`run_each_concurrent`, or `join_all` over `tenancy::run`), now names none of them, and goes back to its earlier value once they've all ended. It used to show whichever scope wrote it last, and could keep a finished scope's key afterwards. If a log search relies on that label during concurrent work, use the `tenant` span's field instead, which names the right tenant throughout.

## Upgrading to 0.2.0-beta.6

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.6"
```

**Nothing to add for the workflow store.** `TenancyServiceProvider` now makes the default workflow store tenant-aware before your config runs. If your own config sets `config.workflow.default`, the application refuses to boot (`WorkflowStoreNotTenantAware`) until you add this after that line, as the error says:

```rust
laravel_rust_tenancy::workflows::configure(config);
```

**If you use workflows**, every release before this one let tenants' runs collide and resume each other (see the CHANGELOG's Security section). Before you deploy:

1. **Drain or cancel in-flight runs**, with the old version still running. Runs started before the upgrade belong to no tenant: tenants can't see or cancel them, links already sent for them answer `404`, and `workflows::resume_unsegmented`, from central code, resumes their waits (a tenant's resume reaches one only if its token itself reads `tenant:{key}:…`). Each `workflow:cancel` selects at most `--limit` runs (50 by default), so repeat it until `workflow:list` shows none, for each of `pending`, `running` and `waiting`:

   ```bash
   cargo run -- workflow:cancel --status waiting --limit 500 --force
   ```

2. **Keep the tenant in each tenant workflow's input** as a `JobTenant`, and wrap each step's work in `workflows::as_tenant`. Without it, steps still run on the central database.
3. **Build resume and webhook links with `workflows::resume_url` and `workflows::webhook_url`**, and mount `workflows::routes` inside the tenant route group. The framework's route, `/_workflow/resume`, now resumes nothing: every link built with the framework's helpers, including those already sent, answers `404`.
4. **Start and resume outside `db::transaction`.** Inside one, the framework does both after the commit without a scope, and the store refuses them, whoever opened the transaction.
5. **If you run central workflows, say they're central.** The store never treats a missing scope as central: a start, resume, `find`, `cancel`, `waiting_for` or listing with no scope at all fails with `WorkflowWithoutScope`. Wrap that code in `tenancy::central`, including your own commands, scheduled closures, central routes not behind `EnsureCentral`, and central workflows' steps that start, resume, find or cancel runs. The framework's `workflow:*` commands need nothing. Send central runs' links with `workflows::central_resume_url` and `workflows::central_webhook_url`, and mount `workflows::central_routes` with your central routes.
6. **Rename any workflow attribute called `tenant` or `tenancy.segment`**, in any letter case, and keep attribute names and values within 255 characters. The store refuses both.

If you followed the earlier workaround and put the tenant key in tokens and unique keys, they keep working. See [Workflows](https://jonobuilds.github.io/laravel-rust-tenancy/features/workflows) for the full page.

## Upgrading to 0.2.0-beta.5

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.5"
```

Nothing needs changing: there's no migration and no breaking change. What's new is mostly in `tenancy:install`, which only affects applications you set up with it from now on.

**If `tenancy:install` set up your application, its default cache store is the in-memory one.** Password reset tokens and rate limits are then lost on a restart, and each server has its own. To keep them, switch to the new `tenancy-database` store:

1. Make sure a central migration creates the framework's cache tables. Laravel's starter kits have one. Otherwise, add a file to `database/tenancy_migrations/`, such as `2026_12_06_000000_create_cache_table.rs`, containing:

   ```rust
   laravel::cache::tables!();
   ```

2. In `src/tenancy.rs`, replace the `tenant` store:

   ```rust
   use laravel::config::app::Environment;

   let store = if config.app.env == Environment::Testing {
       StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER)
   } else {
       StoreConfig::custom(laravel_rust_tenancy::cache::DATABASE_DRIVER)
   };
   config.cache.add_store("tenant", store);
   ```

3. Run `migrate`.

If your cache is Redis, use `tenancy-redis` instead: see [Cache, locks and rate limits](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache#using-redis).

**If your users table is central in database-per-tenant mode,** one account signs in on every tenant. To give each tenant its own users, see [Starting from a Laravel starter kit](https://jonobuilds.github.io/laravel-rust-tenancy/guide/starter-kits#giving-each-tenant-its-own-users).

## Upgrading to 0.2.0-beta.4

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.4"
```

Nothing needs changing: there's no migration and no breaking change. Three names are deprecated, so the compiler warns where you use them. Rename them when convenient:

| Deprecated | Use |
|---|---|
| `laravel_rust_tenancy::mysql_users` (and `mysql_users::migrations()`) | `laravel_rust_tenancy::tenant_users` (`tenant_users::migrations()`, the same migrations) |
| `TenancyConfig::mysql_tenant_user_prefix` | `TenancyConfig::tenant_user_prefix` |
| `TenancyConfig::mysql_tenant_users` | `TenancyConfig::tenant_database_users` |

If you set `mysql_tenant_user_prefix`, set `tenant_user_prefix` to the same value instead. Don't change the value itself: existing tenants' accounts were named with it. The old field is read only while `tenant_user_prefix` is at its default, `tnt_`.

`mysql_tenant_users` still turns per-tenant accounts on, on MySQL only. `tenant_database_users` does the same on MySQL, and gives each tenant a role on PostgreSQL 16 or later.

## Upgrading to 0.2.0-beta.3

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.3"
```

Nothing you already use needs changing except as below. What to check first: **run `migrate`** if you use per-tenant database accounts (it's required, see below), and update a hand-written finder's `store_database_identity`.

- **Breaking, for a finder that implements `store_database_identity` by hand.** The method is now a compare-and-set, and its signature changed, so your implementation stops compiling until you update it:

  ```rust ignore
  // Before
  async fn store_database_identity(&self, key: &TenantKey, identity: Option<String>)
      -> laravel::Result<()>;
  // After
  async fn store_database_identity(&self, key: &TenantKey, expected: Option<&str>, identity: Option<String>)
      -> laravel::Result<IdentityWrite>;
  ```

  Add `AND identity = $expected` (or `AND identity IS NULL` for `None`) to your `UPDATE`, comparing bytes (`COLLATE "C"` on PostgreSQL, `CAST(… AS BINARY)` on MySQL), and return `IdentityWrite::from_rows(affected)`. The Database identity page has a complete example. `tenant_finder!(.., identity = column)` and the built-in model need no change.
- An SQLite template URL may now set `journal_mode=wal`, `synchronous` and `busy_timeout`; tenant connections take the last two. Any other `journal_mode` is refused at boot, as tenant files are in WAL mode. A template that boots today needs no change.
- Provisioning, and a claim from the pending pool, can now fail with `TenancyError::IdentityConflict` (`409`) when another run for the same tenant stored its identity first, or the row doesn't hold what the run stored. It leaves nothing of its own behind (a database it had created is dropped again); retry, or treat it as "already being set up".

- **Pending databases are off** until `pending_pool_size` is above `0`; nothing changes without it. To use them, see the Pending databases page (`docs/database/pending-databases.md`): register `pending::migrations()` (and `mysql_users::migrations()`, whose lock table they use on a PostgreSQL or MySQL central database), run `migrate`, schedule `pending::schedule_top_up`, and call `Tenants::provision_from_pending` for new tenants. Pick a `pending_database_prefix` that neither starts with your `database_prefix` nor is started by it: the default `"pending_"` suits the default `"tenant_"`, but a `database_prefix` of `"p"` or `"pending_tenant_"` needs another.
- **Take new backups after upgrading.** `tenants:restore` now refuses a backup whose manifest doesn't record the tenant's current database identity, for a tenant that stores one; manifests `tenants:backup` made before this release record none. A tenant whose application doesn't track identities is checked by server only, so its old backups still restore.
- **MySQL with per-tenant users: run `tenants:db-users` after upgrading** (R8-1). For a tenant adopted by `tenants:db-users` in an earlier release, it makes each view, routine, trigger and event its migrations made with the admin account as definer again with the tenant's own account as definer. `tenants:db-users --dry-run` names them first, and `tenants:doctor` lists any that remain. A server with binary logging on needs `log_bin_trust_function_creators` for this, as it did for your migrations. Tenants provisioned with the setting on need nothing.
- **Run `migrate` before deploying if you use `tenant_database_users` or `mysql_tenant_users`: it's required.** `mysql_users::migrations()` adds a `server` column to `tenant_database_users`, and the new code reads it. Until the migration has run, every tenant with a per-tenant account is refused (its requests fail, as at a fresh install without the lock table), and no tenant's database or account is made or dropped; the error, and `tenants:doctor`, say to run `migrate`. Nothing is changed or lost meanwhile. Existing rows get `NULL`, the default server, which is where their accounts are.
- **Database servers are unused** until you register one; nothing changes without it. To place tenants on other servers, see the Database servers page (`docs/database/database-servers.md`): register `servers::migrations()`, run `migrate`, add each server with `tenants:server-add`, and return its name from `Tenant::database_server`.
- `Tenant` has a new method, `database_server`, with a default that returns `None`, so existing implementations compile unchanged. `TenantEntry` has a matching `database_server()` accessor.
- `tenants:list` and `tenants:usage` have a new column, `Server`, and their `--json` output a new field, `server` (`null` for the default server); `tenants:list --json` also has `error`. `tenants:list` now lists every tenant when a server can't be asked, reporting it for that server's tenants and exiting with `1`; in 0.2.0-beta.2 the first failure stopped it.
- **Lifecycle events** (`lifecycle` module) are dispatched whether or not you listen; with no listeners nothing changes. If you dispatched your own event after `Tenants::provision` or `maintenance::down`, you can listen for the package's instead. A listener's error is reported, never returned, so it can't fail the operation. `TenancyError` gains `StaleLifecycleEvent` (`409`); the enum is `#[non_exhaustive]`, so a `match` with a wildcard arm keeps compiling.
- **`tenants:restore` no longer refuses with `tenant_database_users` on**, or for a tenant on a registered server: it grants the restored database to the tenant's own account under its lock. On PostgreSQL a backup holding an unpinned `SECURITY DEFINER` routine is loaded but left closed to the tenant, as a migration run would refuse it. It's still experimental.
- `ProvisionReport` has a new field, `from_pool`. It's `#[non_exhaustive]`, so nothing that reads it breaks.
- **PostgreSQL with `tenant_database_users` on:** the next grant run (`tenants:migrate` or `tenants:db-users`) revokes `PUBLIC`'s `EXECUTE` on every routine the admin account owns whose access list is unset, in any schema, not only the tenant's own (PostgreSQL's built-in routines and extensions' aside). If something other than tenant code relied on calling such a routine through `PUBLIC`, grant `EXECUTE` to that role by name.

## Upgrading to 0.2.0-beta.2

It still pins `laravel-rust` `=0.2.0`:

```toml
laravel-rust-tenancy = "0.2.0-beta.2"
```

Nothing you already use needs changing except as below. What to check:

- **Run `migrate` if you register the new tables.** [Tenant settings](https://jonobuilds.github.io/laravel-rust-tenancy/features/settings) store values in a central `tenant_settings` table, and [scheduled deletion](https://jonobuilds.github.io/laravel-rust-tenancy/features/scheduled-deletion) records due deletions in a central `tenant_deletions` table. Register each module's migrations, then run `migrate`:

  ```rust
  .with_migrations(laravel_rust_tenancy::settings::migrations())
  .with_migrations(laravel_rust_tenancy::deletion::migrations())
  ```

  Login handoff adds a `purpose` column to `tenant_impersonation_tokens`, which `impersonation::migrations()` creates: **if you register those, run `migrate`** too. Existing tokens are impersonation tokens.
- **`tenants:list` in single-database mode** no longer lists a database for each tenant (it listed a name no tenant uses, always as missing): the table has `Tenant` and `Connection` only. Database-per-tenant mode is unchanged. A script that read the old table in single-database mode should use `tenants:list --json`, where `database` and `database_exists` are `null`.
- **New commands:** `tenants:list --json`, `tenants:usage`, and, experimental, `tenants:schedule-deletion`, `tenants:cancel-deletion` and `tenants:delete-due`. `tenancy:install` is registered only by the new `install::Installer` provider, for new applications; an application that's set up doesn't need it. See [Console commands](https://jonobuilds.github.io/laravel-rust-tenancy/reference/console-commands).
- **New `TenancyError` variants:** `InvalidSetting` (`422`), `DeletionInTenantScope` (`500`) and `DeletionInProgress` (`409`). `TenancyError` is `#[non_exhaustive]`, so a `match` on it already has a catch-all arm; add arms if you report these differently.
- **Experimental:** scheduled deletion and login handoff haven't had an independent review. See [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews).

## Upgrading to 0.2.0-beta.1

**The package's minor version follows the framework's.** `laravel-rust-tenancy` 0.2 pairs with `laravel-rust` 0.2, starting with 0.2.0-beta.1 for `laravel-rust` 0.2.0. 0.1.0-beta.10 is the last release for `laravel-rust` 0.1 (0.1.6), and stays available for applications that haven't moved. To stay on `laravel-rust` 0.1, keep `laravel-rust-tenancy = "0.1.0-beta.10"`.

It pins `laravel-rust` `=0.2.0`. Move both together in your `Cargo.toml`:

```toml
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.1"
```

Keep your own driver feature in place of `database-postgres`. Then work through the framework's own guide for 0.2.0, [`docs/upgrade.md`](https://github.com/laravel/rust-framework/blob/v0.2.0/docs/upgrade.md) in its repository. The change every application makes:

- **`laravel::db::migrations!` is declared at module level.** `.with_migrations(laravel::db::migrations!("database/migrations"))` becomes `laravel::db::migrations!(fn migrations = "database/migrations");` beside `configure`, and `.with_migrations(migrations())`. The package's own migration functions (`default_tenant::migrations()`, `default_tenant::domain_migrations()`, `impersonation::migrations()`, `mysql_users::migrations()`, `syncing::migrations()`) keep their names: register them as before.

No other package code changed, and no package API changed. Framework changes your application may notice:

- **Sticky reads are on by default.** After a request, job or command writes to a connection with read replicas, its later reads use the writer. **If your central connection has read replicas and you set `DB_STICKY=false`**, a tenant read back from a replica right after provisioning can be missing the database identity just stored, and the tenant is then refused with `DatabaseIdentityMismatch` although nothing is wrong (from the next release, whose identity write is a compare-and-set, the same lag can instead fail provisioning with `IdentityConflict`). Either way it fails closed: nothing is served from or created in the wrong database, and a retry succeeds once the replica catches up. Keep sticky reads on for the central connection. Sticky reads cover one request, job or command only: a request that follows provisioning can still read a lagging replica, so send it to the writer if you provision and serve the tenant back to back. Tenant connections can't have replicas: the package refuses read and write endpoints on the tenant template.
- `first_or_create` and `update_or_create` (and the package's `*_for_tenant` versions) read from the writer.
- A zero decimal keeps its scale (`"0.00"`); a JSON body's keys are capped at ten times `LimitBody`; `queue::tables!()` indexes `jobs` on `(queue, id)`.

## Upgrading to 0.1.0-beta.10

It pins `laravel-rust` `=0.1.6`, and changes nothing else. Move both together in your `Cargo.toml`:

```toml
laravel = { package = "laravel-rust", version = "=0.1.6", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.10"
```

Keep your own driver feature in place of `database-postgres`.

No package code changed. Two framework changes in 0.1.6 that your application may notice, neither of which the package relies on:

- **`TRUSTED_PROXIES=*`** (and Laravel Cloud) now trusts only the proxy that calls the application, so the reported client address is the last forwarded address before it, not the furthest. Anything you key by client address, such as a rate limit, may see different addresses. The request's host is read as before.
- **`multer` `=4.0.0-rc.1`**, a pre-release, is now the framework's multipart parser.

## Upgrading to 0.1.0-beta.9

It still pins `laravel-rust` `=0.1.5`:

```toml
laravel-rust-tenancy = "0.1.0-beta.9"
```

**Run `migrate` after upgrading if you use either of these**, because each adds a central table or column the package reads:

- **The default tenant model** (`default-tenant` feature): `default_tenant::migrations()` gains a migration that adds the `primary_domain` column to `tenants`. `TenantRecord` reads it, so run `migrate` before the new version serves requests.
- **Resource syncing (experimental)**: register `syncing::migrations()` and run `migrate` to create the central `tenant_resources` table, which records which tenants hold a copy of which central row. Nothing uses it until you do.

Also check:

- **A new console command is registered**: `tenants:sync`. An application command with that name now clashes with the package's.
- **New `TenancyError` variants:** `DomainNotAttached` (`422`), `SyncInTenantScope` (`500`), `SyncedResourceNotFound` (`404`) and `NoSuchTenant` (`404`). The enum is `#[non_exhaustive]`, so existing matches keep compiling.
- **`QueryResolver`'s docs now say plainly** that its parameter is chosen by whoever makes the request, so it must not be the only thing deciding which tenant an authenticated user reaches. It was always opt-in, and nothing changed in its behaviour.

## Upgrading to 0.1.0-beta.8

It still pins `laravel-rust` `=0.1.5`:

```toml
laravel-rust-tenancy = "0.1.0-beta.8"
```

**Nothing changes for an existing install until it uses something new.** This release adds features and changes none of the isolation code. Check these:

- **Three new console commands are registered**: `tenants:run`, `tenants:backup` and `tenants:restore`. An application command with one of those names now clashes with the package's.
- **`tenants:restore` is experimental.** It drops and recreates the tenant's database, and has not had an independent review. It refuses while `tenant_database_users` is on. Read [Backing up and restoring tenants](https://jonobuilds.github.io/laravel-rust-tenancy/features/backups) before using it, and take the tenant down first.
- **`tenants:backup` and `tenants:restore` run the database's client tools** (`pg_dump` and `pg_restore`, or `mysqldump` and `mysql`) from the `PATH`, or from the paths you set in `BackupTools`. On PostgreSQL, use tools from the server's major version or newer.
- **Dependencies:** `futures-util` is now a regular dependency (the framework already used it), the `mysql` and `sqlite` features now also enable `sha2` (already used with `postgres`), and tokio's `process` feature is used.
- **New `TenancyError` variants:** `AmbiguousTenantParameter` (`400`), `OriginHostMismatch` (`403`) and `TenantsFailed` (`500`). The enum is `#[non_exhaustive]`, so existing matches keep compiling.

## Upgrading to 0.1.0-beta.7

It still pins `laravel-rust` `=0.1.5`:

```toml
laravel-rust-tenancy = "0.1.0-beta.7"
```

**Nothing changes until you turn on `tenant_database_users`**, except for what applies to every install:

- **`MigrationLockTimeout` has a new field, `blocking`**, naming the session that held the lock, and is now returned on every driver: PostgreSQL and SQLite migrations used to wait for the lock without limit, and now wait `migration_lock_timeout` (30 seconds by default). A pattern match on its fields needs `blocking` or `..`. Raise the setting if your migrations legitimately queue longer.
- **One thing for every PostgreSQL install:** the provisioning marker is now read as `public.tenant_provisioning`, so a tenant database whose marker is in another schema on the `search_path` isn't found. The package always creates it in `public`.

`tenant_database_users` is the new name of the per-tenant account switch, for both drivers. On MySQL, `mysql_tenant_users = true` still works and means the same; you may rename it. On PostgreSQL only `tenant_database_users` turns it on.

### Turning on a role per tenant (PostgreSQL)

It needs **PostgreSQL 16 or later**: below 16 the application refuses to boot with it on. Read [A PostgreSQL role per tenant](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#a-postgresql-role-per-tenant) first, then:

1. **Give the template connection's role `CREATEROLE`**, as a superuser: `ALTER ROLE app CREATEROLE;`. It keeps `CREATEDB`, and needn't be a superuser. Boot checks both.
2. **Move request-time DDL into tenant migrations.** Requests then log in as the tenant's role, which owns no table: `CREATE`, `ALTER` and `DROP TABLE` from a request fail. Tenant migrations run as the admin account, and seeders as the tenant's role. Temporary tables are refused too: tenant roles aren't given `TEMPORARY` in this release.
3. **Register `mysql_users::migrations()`** (the central `tenant_database_users` and `tenant_database_user_locks` tables), set `tenant_database_users = true`, deploy, and run `migrate`. Until `tenant_database_user_locks` exists, tenants are refused with `PostgresTenantRoles`, saying to run `migrate`.
4. **Give existing tenants their roles**, straight after deploying, since until then their requests are refused with `PostgresTenantRoles`:

   ```bash
   cargo run -- tenants:db-users --dry-run
   cargo run -- tenants:db-users
   ```

   This also revokes `PUBLIC`'s `CONNECT` on the central database when the admin account owns it; when another role does, it prints the statement for that owner to run.
5. **Run `tenants:doctor`.** It lists every database a tenant role can still connect to. For `postgres` and `template1` that takes a superuser: `REVOKE CONNECT ON DATABASE postgres, template1 FROM PUBLIC;`, after granting `CONNECT` back to the roles that need it. Recommended, not required; some managed services don't allow it.

If a tenant migration creates a `SECURITY DEFINER` routine, pin its `search_path` (`ALTER FUNCTION f(…) SET search_path = public, pg_temp;`, the list unquoted) in a tenant migration first: with roles on, every migration run, `tenants:db-users` and `tenants:doctor` fail on an unpinned one, and revoke `EXECUTE` on it. With roles on, `PUBLIC` can't execute the admin account's routines in a tenant database, and the tenant's role can execute each one a grant run has checked.

**Large objects requests made before the switch** belong to the admin account, since requests ran as it, and the tenant's role can't read them. If your tenants use large objects (`lo_create`, `lo_from_bytea`), give them to each tenant's group role in its database, as the admin account, after step 4: `GRANT "tnt_x" TO CURRENT_USER WITH INHERIT FALSE, SET TRUE;`, then `ALTER LARGE OBJECT <oid> OWNER TO "tnt_x";` for each, then `REVOKE "tnt_x" FROM CURRENT_USER;`, where `tnt_x` is the stored login role without `_1` or `_2`. `tenants:doctor` doesn't report them. See [Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits). See [Functions that run as the admin account](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#functions-that-run-as-the-admin-account).

To turn it off again, set it to `false`: tenant connections use the template's role again, as in 0.1.0-beta.6, and the roles stay until you drop them.

### Per-tenant MySQL users

- **Run `migrate`** after upgrading: `mysql_users::migrations()` adds the central `tenant_database_user_locks` table. With per-tenant users on, tenant migrations and account changes lock a row in it instead of `GET_LOCK`, which any account could take. **Until it exists, tenants are refused**: a tenant connection, provisioning, deprovisioning, tenant migrations and `tenants:db-users` fail with `MySqlTenantUsers`, saying to run `migrate`, and nothing is made or dropped. Deploy and run `migrate` together.
- **`tenants:db-users --rotate` no longer discards a password the server rejects.** It refuses, changing nothing, and names `--rotate --repair`, which does what `--rotate` did. To recover an account the package locked, use `--rotate --repair`. An account that accepts an empty password is still closed by plain `--rotate`.

## Upgrading to 0.1.0-beta.6

A security fix for PostgreSQL in database-per-tenant mode (see the changelog). It still pins `laravel-rust` `=0.1.5`:

```toml
laravel-rust-tenancy = "0.1.0-beta.6"
```

There's no migration to run. What you might notice on MySQL and SQLite, in single-database mode only: inside a tenant scope, `USE` and database statements (MySQL), and `ATTACH` and `DETACH` (SQLite), are refused with `OutsideTenantDatabase`, as on a tenant connection. Run them from central code.

What you might notice on PostgreSQL:

- **Server-wide statements on tenant connections are refused** with `OutsideTenantDatabase`: `CREATE`, `ALTER` or `DROP` of a database, role, user, group or tablespace, `ALTER SYSTEM`, `REASSIGN OWNED`, `DROP OWNED`, and `GRANT` or `REVOKE` of role membership or on a database or tablespace. Likewise in single-database mode, inside a tenant scope. Run them from central code if your application really needs them. Tenant migrations that create extensions or schemas, use `DO` blocks, or grant on tables are unaffected.
- **Tenant connections refuse a statement the package can't read**, with `OutsideTenantDatabase` ("the statement has something the package can't read"). "Can't read" means: a control character outside a string (other than tab, line feed and carriage return), a character outside ASCII outside quotes, such as `SELECT année FROM notes`, or a `U&` string or name. Quote the name (`SELECT "année" FROM notes`) or use an ASCII one. MySQL and SQLite tenant connections already refused these.
- **A warning at boot and in `tenants:doctor`** when the role tenant connections log in as is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database. It doesn't stop anything, and it isn't a misconfiguration you can fix today: provisioning needs `CREATEDB`, and tenant connections use the template's role until the runtime role in the next feature release. The one thing to do now is have the central database owned by another role, as the PostgreSQL page ("What a tenant connection's role can do") shows; the warning then stops mentioning the central database.

## Upgrading to 0.1.0-beta.5

It pins `laravel-rust` `=0.1.5`, and changes nothing else: the package's code is the same as 0.1.0-beta.4. Move both together in your `Cargo.toml`:

```toml
laravel = { package = "laravel-rust", version = "=0.1.5", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.5"
```

Keep your own driver feature in place of `database-postgres`. There's no migration to run.

What 0.1.5 changes that you might notice: `truncate` on a query with a filter, join, `having`, order, limit or offset now fails in the framework rather than emptying the table, and an SQLite connection URL may set `journal_mode`, `synchronous` and `busy_timeout`. The package still refuses those three options on the SQLite **template** connection (`UnsupportedTemplate`); tenant connections set WAL themselves.

## Upgrading to 0.1.0-beta.4

It still pins `laravel-rust` `=0.1.4`. Change the version in your `Cargo.toml`:

```toml
laravel-rust-tenancy = "0.1.0-beta.4"
```

### If you use the built-in tenant model (`default-tenant`)

Its `tenants` table gains a `database_identity` column, and `TenantRecords` now stores each tenant's database identity and serves a tenant only the database that carries it. Existing tenants have none recorded, so **requests for them are refused with `DatabaseIdentityMismatch` until you record it**. Straight after deploying:

```bash
cargo run -- migrate
cargo run -- tenants:doctor                            # drop any orphaned database first
cargo run -- tenants:record-identity --all --dry-run    # read what it would do; changes nothing
cargo run -- tenants:record-identity --all
```

Until then, the error names `tenants:record-identity`, and `tenants:doctor` lists the tenants still missing one. `--dry-run` prints, for each tenant, whether it would record the identity the database's marker already carries, write a new one (a marker without one: expected once, on this upgrade), or refuse and why, and changes nothing; the real run prints the same detail as it acts. `tenants:record-identity` trusts that each tenant's existing database is its own: run `tenants:doctor` first, and don't run `--all` again later (see the "Database identity" page). It also handles a PostgreSQL tenant from before 0.1.0-beta.3 with no marker, whose tenant migrations are all applied: it gives the database a marker and identity, then records it. `tenants:mark-ready` refuses a tenant that tracks identities and has none stored, as every path but `tenants:record-identity` does.

### If you use your own tenant model

Nothing changes until you opt in. The package logs a warning once per process that orphan protection is off. To turn it on: add a nullable `database_identity` column (64 characters), return `StoredIdentity::from_column(..)` from `Tenant::database_identity`, add `identity = database_identity` to your `tenant_finder!` (or implement `TenantFinder::store_database_identity`), deploy, then run the three commands above.

### Likely

- **`tenants:down` reaches other processes within `readiness_revalidate_interval`** (30 seconds by default). Set `check_tenant_maintenance_per_request = true` to read the state on every request instead, at one query each.
- **`check_tenant_readiness = false`** now also turns off the maintenance check.
- **`TenantDomain::attach` refuses non-ASCII hosts** (attach IDNs as punycode, `xn--…`) and another tenant's subdomain of a central domain or the tenant URL domain. `migrate` adds a `default-tenant` domains migration that gives `tenant_domains.domain` a binary collation. A row already holding a non-ASCII domain no longer resolves: replace it with its punycode form.
- **`Impersonation::create` inside a tenant scope** now fails with `ImpersonationInTenantScope`. Call it from central code, or wrap the call in `tenancy::central` deliberately, after your own authorisation check.
- **A custom `TenantFinder` that returns a tenant whose key differs from the one asked for** (a lookup by a case-insensitive collation, say) is refused with `FinderReturnedOtherTenant`.
- **Code that builds `TenancyConfig`, `ProvisionReport` or `DeprovisionReport` field by field** keeps compiling (they're `#[non_exhaustive]`); new fields default as before.

### New, opt-in

- **MySQL user per tenant**: register `mysql_users::migrations()`, grant the central user `CREATE USER` and `WITH GRANT OPTION` on the tenant databases, set `mysql_tenant_users = true`, deploy, then run `tenants:db-users` once to give existing tenants their users. Until a tenant has one, requests for it are refused with `MySqlTenantUsers`. See "A MySQL user per tenant" on the MySQL page.
- **Impersonation**: register `impersonation::migrations()`.
- **Tenant storage, maintenance mode, seeders and tenant URLs** need no migration.

## Upgrading to 0.1.0-beta.3

It still pins `laravel-rust` `=0.1.4`. Change the version in your `Cargo.toml`:

```toml
laravel-rust-tenancy = "0.1.0-beta.3"
```

PostgreSQL applications need nothing else to keep building. MySQL and SQLite are new: see the driver pages in the documentation.

### Likely

- **Behind a proxy, the tenant now comes from the `Host` header.** If you call `trust_proxies`, make sure the proxy passes `Host` through (nginx: `proxy_set_header Host $host;`; load balancers do by default). If it rewrites `Host` to an internal name and puts the public host in `X-Forwarded-Host`, overwriting the client's, set `TenancyConfig::host_source = HostSource::ForwardedHost`. See "Behind a proxy" on the custom domains page.
- **Don't delete a tenant's row without deprovisioning it first**, and run `tenants:doctor` after upgrading: it now lists orphaned databases, which until 0.1.0-beta.4 are served to the next tenant created with the same key.
- **Tenants need to be provisioned before requests reach them.** Each tenant database now carries a `tenant_provisioning` marker, written by `Tenants::provision`, `tenants:create-database --migrate` and `tenants:migrate`. A request for a tenant whose database isn't marked ready gets `TenantNotReady` (`503`).
- **Run `tenants:mark-ready` once, straight after deploying 0.1.0-beta.3, before you add any new tenant migration.** Your existing tenant databases have no marker. Until they get one, a PostgreSQL tenant counts as ready only while every registered tenant migration is recorded as applied in its `tenant_migrations` table, so the first deploy that adds a tenant migration would make every tenant unready until `tenants:migrate` reached it. `tenants:mark-ready` checks each tenant's migrations and writes a `ready` marker, with an identity, to each one that is fully migrated; it reports and skips the rest, for `tenants:migrate`. A tenant database with no `tenant_migrations` table (an application without tenant migrations, or a database created by hand) never counted as ready: run `tenants:mark-ready` for it too, or call `provisioning::mark_ready` on it.

  ```bash
  cargo run -- tenants:mark-ready
  ```
- **`Tenants::provision` is for new tenants only.** It fails with `DatabaseExists` (`409`) when the tenant's database already exists, rather than adopt it. To carry on with a tenant whose provisioning stopped part-way, call `Tenants::resume_provisioning(&tenant, IfReady::Refuse)`; pass `IfReady::Migrate` only when a ready database is known to be this tenant's. `tenants:migrate` and `tenants:create-database` work on known tenants and are unchanged. To remove a tenant, deprovision it first, then delete its row.
- **`tenants:create-database` without `--migrate` leaves tenants not ready.** Add `--migrate`, or run `tenants:migrate` afterwards.

### Possible

- **Reserved keys.** `www`, `api`, `admin`, `app`, `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs` and `central` are no longer valid tenant keys inside the application (`ReservedKey`, `404`). If a tenant has one of them, remove it from `TenancyConfig::reserved_keys`.
- **Hand-written `TenantFinder::chunk` must order keys by their bytes** (`ORDER BY key COLLATE "C"` on PostgreSQL), or two keys differing in `-` and `_` make every command that walks tenants fail with `ChunkOutOfOrder` under a linguistic collation. `tenant_finder!` does it for you.
- **New `TenancyConfig` fields**: `check_tenant_readiness`, `readiness_revalidate_interval`, `migration_lock_timeout` and `reserved_keys`. `TenancyConfig` is `#[non_exhaustive]`, so code that builds it from `default()` is unaffected. Tests that turn `verify_tenant_database` off to register connections without a server must turn `check_tenant_readiness` off too.
- **`TenancyError` has new variants**: `DatabaseExists`, `AlreadyProvisioned`, `ReservedKey`, `DomainNotAllowed`, `MigrationLockTimeout`, `CentralDatabaseUnknown` and `OutsideTenantDatabase`. It's `#[non_exhaustive]`.
- **Single-database mode: inside a tenant scope, a statement the guard can't read reliably is refused whatever it names** (a dollar-quoted `DO` block, an `E'…'` string, a `U&` identifier, a character outside ASCII outside quotes, a control character other than tab and line breaks), and so are writes through a table alias.
- **More statements are refused**: a NUL byte anywhere; inside a tenant scope, `DO`, `PREPARE`, `EXECUTE` and `DEALLOCATE`; on MySQL tenant connections, `SHOW … FROM` another database; in single-database mode, writes that use `CASE` or `END` as names. See "Statements the package can't read" in How isolation works.
- **`TenantDomain::attach` refuses central domains and empty hosts**, and `find_domain` never resolves them.
- **`MigrationStatus` has a new field, `partially_applied`.** Code that builds one with a struct literal needs it (`false` outside MySQL).
- **`TenancyError::DatabaseNameTooLong` has a new field, `limit`.** Match it with `{ .. }`.
- **The `testing` feature no longer enables `postgres`.** `postgres` is still a default feature; if you turn default features off, enable your driver's feature next to `testing`.
- **Single-database mode: the write guard refuses more.** Inside a tenant scope, on tenant tables, it now refuses a call holding several statements, a `WHERE` with a top-level `OR` however it's spaced, `XOR` or `BETWEEN`, and any write (model writes included) that holds a dollar-quoted or `E'…'` string. On MySQL and SQLite it also refuses multi-table writes, update modifiers and conflict clauses. Rewrite such statements to start from `for_tenant()`, or run them centrally.
- **A database whose central and template connections use different drivers refuses to boot** (`MixedDrivers`), as does a connection on MariaDB (`UnsupportedDriver`) or on a driver whose feature isn't enabled (`DriverNotEnabled`).

## Upgrading to 0.1.0-beta.2

A documentation and packaging release with **no code changes**: the library is the same as 0.1.0-beta.1, and it still pins `laravel-rust` `=0.1.4`. Change the version in your `Cargo.toml`:

```toml
laravel-rust-tenancy = "0.1.0-beta.2"
```

Name the pre-release version in full. A requirement of `"0.1"`, which earlier instructions showed, doesn't match a pre-release, so Cargo won't resolve it to any `0.1.0-beta` version.

## Upgrading to 0.1.0-beta.1

0.1.0-beta.1 is the first release, so there's nothing to upgrade from. If you used a git checkout during development, these changes may affect you. Each says how likely it is to.

### Likely

- **Tenant keys are lowercase-only: `[a-z0-9_-]{1,64}`.** An uppercase key is rejected with `InvalidKey`, never folded. Lower-case existing keys, and their tenant database names, before upgrading. Resolvers already lower-case hosts.
- **The application refuses to boot in database-per-tenant mode unless the default cache store keeps tenants apart** (`SharedDefaultCacheStore`). Make the default a `tenancy-memory` or `tenancy-redis` store, list your own tenant-scoped driver in `tenant_cache_drivers`, or set `allow_shared_default_cache` if nothing tenant-specific uses the default store.
- **A query on a tenant's connection outside that tenant's scope is refused** (`TenantConnectionOutsideScope`), and `for_tenant()` pins its query to the tenant's connection. Code that streamed a cursor built in a handler without `tenancy::stream`, or queried from a `laravel::task::spawn` task, used to read the tenant's rows and now fails. Wrap streams in `tenancy::stream` and spawn with `tenancy::spawn`.

### Possible

- **`BindSessionToTenant` responds `500` (`NoTenancyDecision`) when neither `InitializeTenancy` nor `EnsureCentral` ran before it.** Before, it silently passed every request. Fix the middleware order.
- **`tenants:drop-database` requires a tenant the finder knows.** For a prefixed database whose tenant is gone, pass `--orphan`. It never drops the central or template connection's database.
- **`tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` only run in database-per-tenant mode** (`RequiresDatabaseMode`).
- **Hosts are normalised** (lowercase, no port, no trailing dot) by every resolver and central-domain check, and `DomainResolver` passes that form to your lookup. Store custom domains that way.
- **With `HeaderResolver`, sign tenant URLs with `signed::signed_route`** and protect them with `ValidateTenantSignature`; a URL signed with the framework's helper isn't bound to a tenant.
- **Single-database mode:** the write guard now refuses `UPDATE ONLY`, `DELETE FROM ONLY`, `table*`, row assignments (`SET (a, b) = …`), and mass writes containing dollar-quoted or `E'…'` strings, and it ignores comments when matching the tenant predicate. A model hook's write authorisation now covers only the next statement its task runs, so a custom hook must call the tenant helper last.

## Re-pinning `laravel-rust` (for maintainers)

A daily workflow (`.github/workflows/repin.yml`) builds and tests against the newest `laravel-rust` with the pin relaxed, including the `UserProvider` tripwire. It never blocks CI, and it never merges, tags or publishes anything.

- **When it fails**, it opens or updates the issue "Framework re-pin needed". That is the signal to start this checklist.
- **When every driver passes** against a version newer than the pin, it opens (or updates) a pull request from `repin/laravel-rust-X.Y.Z` that does step 6 for you with `scripts/repin_bump.py`: the pin in `Cargo.toml` and `examples/saas/Cargo.toml` and both lockfiles, the install snippets, the pairing tables, and a CHANGELOG entry saying no package code changed, linking the framework's release. When the CHANGELOG has nothing unreleased it bumps the package version (`0.N.0-beta.M` to `beta.M+1` for a patch release of the framework, `0.N+1.0-beta.1` for a new minor) and adds an "Upgrading to" section; otherwise it leaves the version for the release that ships the unreleased work and records the re-pin under Unreleased. Its description says `Closes #N` for an open "Framework re-pin needed" issue, so merging it closes the issue. **Review it against steps 2 to 5, 8 and 9 before merging**: passing tests don't check the hidden APIs or the framework's new behaviour.
- A pull request opened with the workflow's own token doesn't start CI. Add a repository secret `REPIN_TOKEN` (a fine-grained token with contents and pull-requests write on this repository only) and the workflow opens it with that; without it, close and reopen the pull request. The repository setting "Allow GitHub Actions to create and approve pull requests" must be on.

Do this for every new `laravel-rust` version, before releasing a `laravel-rust-tenancy` that pins it. Work on a branch.

1. **Triage the workflow's run.** Open its log, not just the issue: a failure can be the workflow rather than the framework. Its test servers and settings must match `ci.yml`'s, and CI fails if they don't (`scripts/check_repin_servers.py`): several early runs failed only because they didn't.
2. **Get the new source and diff it.** Bump the pin (step 6) and run `cargo update -p laravel-rust` so every framework crate is in `~/.cargo/registry/src/*/`. Compare every crate's `src/` between the old and new version, **and** each crate's `Cargo.toml` (a dependency's features unify into this package's build: 0.1.5 swapped `serde_json`'s `arbitrary_precision` for `raw_value`). The 0.1.2 → 0.1.3 diff was empty (0.1.3 only ships the guides); 0.1.3 → 0.1.4 changed seven files; 0.1.4 → 0.1.5 changed 72 (NOTES.md). Don't assume the next one is small.
   - **Read the framework's `docs/upgrade.md`** for the new version (its upgrade guide; 0.2.0 started it, and `UPGRADE.md` there stops at 0.1). List every breaking and behaviour change it names, and check each against the package and `examples/saas` before trusting the diff alone.
3. **Check the behaviour the safety model rests on.** These would fail unsafely and silently if they changed, so check them first, and stop before changing package code if one did:
   - `DatabaseManager::before_executing` is called for every builder and raw `query` statement, with its final SQL text and connection name, including any new bulk, cursor or unprepared API. Both query guards and the execution-time scope check are built on it.
   - `Context::current()` captures the database defaults and `Context::scope` restores them. `tenancy::stream` and the scope check depend on it.
   - Inline jobs (`dispatch_sync`, the `sync` queue) still run in a fresh context, and job model fields are still reloaded before job middleware.
   - Trusted proxies run before the request's host is read, and `Request::host` keeps its precedence (`X-Forwarded-Host`, then `Host`).
   - Every database-backed framework driver still appears in the boot check (`src/boot_check.rs`): compare it with every config field that names a connection (session, cache stores and locks, queue connections, failed jobs, batches, features, workflow, and anything new). Do the same for every place the framework picks a cache store.
   - The workflow `Store` trait still has exactly the methods `TenantWorkflowStore` forwards, and the other details in NOTES.md's "Workflows (0.2.0-beta.6)" still hold. `laravel-rust-workflow` is pinned beside `laravel-rust`; the re-pin scripts move both.
   - Anything the framework now accepts that the package allowlists or refuses (0.1.5's new SQLite URL options against `check_template_source`, say).
4. **Check the hidden APIs** in NOTES.md's table (`Raw::__verbatim`, used by `for_tenant()` and by the finder macro `tenant_finder!` through `resolvers::__byte_ordered`; `UserProvider::__id_column` and `__resolve`; the `laravel::axum` re-export; `Internals::with_locale` and `sync_scope`, for a scope's language and AI streams). Update the line numbers on both sides, and copy the table to `docs/reference/version-pairing.md`, which must match it. `the_generated_finder_walks_a_linguistic_column_in_byte_order` in `tests/review4_fixes.rs` and `holds_the_generated_finder_walks_awkward_keys_in_byte_order` in `tests/review4_verify.rs` fail if the finder's byte ordering breaks. `tests/tripwire.rs` fails if the `UserProvider` trait's items change: review `TenantUsers` in `src/auth.rs` before updating its snapshot.
5. **Re-read the upstream drafts** in UPSTREAM_ISSUE.md, and update each draft's **Version** line. Where the framework now offers what an issue asked for (an exported migrator, a hook for queued mail, wrappable cache stores, middleware around `failed`), plan to adopt it. Check too whether the framework pull requests NOTES.md waits on (`WithoutOverlapping`, laravel/rust-framework#388) have shipped.
6. **Bump the pin and the version** in `Cargo.toml` (the pin and the package's own `version`: its minor follows the framework's, so a new framework minor starts a new package line at `0.N.0-beta.1`, and a patch release takes the next beta number), `examples/saas/Cargo.toml` (then `cargo update -p laravel-rust` there), this file's table and a new "Upgrading to" section, the pairing tables in README.md and `docs/reference/version-pairing.md`, the version in `docs/.vitepress/config.mts`, the install snippets in README.md and `docs/`, SPEC.md, and source comments that describe the current framework ("Laravel Rust 0.1.4 doesn't…"). Leave history as it is ("since 0.1.0-beta.4", "in 0.1.4"). Planned work never names a version number (the roadmap says "next feature release" or "planned"); keep it that way.
7. **Run everything,** as CI does, with `CI=true` so missing databases fail rather than skip: `cargo fmt --check`; clippy with `-D warnings` on `--all-features` and on each driver alone; `cargo test --doc --all-features`; rustdoc with `-D warnings`; `cargo test --all-features --tests` on PostgreSQL, MySQL and SQLite, with `TENANCY_TEST_REDIS_URL` set; and in `examples/saas`, `cargo fmt --check`, clippy, `cargo test` and `smoke.sh`; and **the docs site**, `scripts/docs-check.sh` (after `npm ci` in `docs/` once), which builds it as the Docs workflow does, failing on a dead link, and checks its `#anchors`. A release isn't ready until it passes: the Docs workflow only runs on `main`, and 0.2.0-beta.1's site failed to deploy on a dead link found after merging. CI's "Docs site" check runs the same on every pull request.
8. **Read the new guides** that ship in the crate (`laravel-rust-*/docs/`), especially `packages.md`, and update NOTES.md's list of departures from it.
9. **Record it:** a "Re-pin to …" section in NOTES.md, a CHANGELOG entry (say plainly when no package code changed; the automated pull request writes one), and the security reviews page if a finding's behaviour changed upstream. Merging the automated pull request closes the "Framework re-pin needed" issue; close it yourself if you re-pinned by hand.
