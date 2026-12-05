# Laravel's Rust starter kits: findings and designs

Tested 5th December 2026 against `laravel-rust-tenancy` 0.2.0-beta.4 (crates.io) and this branch, on PostgreSQL (Herd), with throwaway `tenancy_test_*` databases.

| Starter | Commit | Framework |
|---|---|---|
| `laravel/rust`, branch `0.x` (default, `laravel new --rust`) | `1f0686d` | `laravel-rust = "0.2"`, no lock file |
| `laravel/laravel-rust-flux-react` | `83ece10` | `laravel-rust = "0.1"`, no lock file |
| `laravel/cloud-starter-laravel-rust` | `12cf9c6` | `laravel-rust = "0.1"`, `Cargo.lock` at 0.1.4 |

## 1. Findings

### Adding the package

- **A 0.1 starter plus `cargo add laravel-rust-tenancy`** picks **0.2.0-beta.4**, not 0.1.0-beta.10: Cargo prefers the newest pre-release when there's no stable release. That brings in `laravel-rust` 0.2.0 beside the starter's 0.1.6 (or 0.1.4 on Cloud). The add and an unchanged build succeed; the first use of the package fails: `the trait ServiceProvider is not implemented for Installer` … "there are multiple different versions of crate `laravel`".
- **Our documented Cargo lines on a 0.1 starter** (`laravel = { package = "laravel-rust", version = "=0.2.0", … }` beside the starter's `laravel-rust = "0.1"`) fail earlier: `error[E0464]: multiple candidates for rmeta dependency laravel found`.
- **0.1.0-beta.10, chosen on purpose**, resolves to one framework (Cargo moves the starter to 0.1.6, Cloud's lock included) and builds. It has no `tenancy:install`, so setup is by hand.
- **After the two edits** (`version = "0.2"`, module-level `laravel::db::migrations!(fn migrations = …)`), everything is on the 0.2 line. Without the second edit 0.2 stops the build: "declare migrations at module level".
- **No Cargo clash on 0.2**: our `laravel = { package = "laravel-rust", … }` line beside the starter's `laravel-rust = "0.2"` builds; it's the same crate twice under one library name. It's also unnecessary: `laravel-rust-tenancy` alone is enough, since the starter's line already enables `database-postgres` and `^0.2` unifies with our `=0.2.0`.
- **The default starter** needs nothing but `cargo add laravel-rust-tenancy`.

### `.env` before it boots

- `DATABASE_URL` → an empty central database; `APP_KEY` via `cargo run -- key:generate`.
- **The six central-driver lines, and the trap:** the starters' `.env` already has `SESSION_CONNECTION=`, `DB_CACHE_CONNECTION=`, `DB_QUEUE_CONNECTION=` and `DB_QUEUE_FAILED_CONNECTION=`, empty. The first assignment wins, so appending the lines `tenancy:install` printed ("Add to `.env`") still fails to boot, with an error that says to set variables that are visibly set. They must be changed in place; `DB_FEATURE_CONNECTION` and `DB_WORKFLOW_CONNECTION` are added. **Fixed on this branch** (the installer reads `.env`).
- `TENANCY_DATABASE_PREFIX` optional; `TENANCY_CENTRAL_DOMAINS` defaults to `localhost`, which suits `*.localhost` subdomains.

### Wiring

- The starters are a library `app` with `src/app.rs` and a thin `main.rs`, so `mod tenancy;` goes in `src/lib.rs`; the installer's "with `mod tenancy;` beside it" pointed at the wrong file. **Fixed** (the installer recognises the layout).
- **Central and tenant routes side by side:** the router refuses the same path in two middleware groups ("`GET /` is registered twice"). Putting the central group in `route.domain("localhost")` works: domain routes take precedence, and a literal domain adds no route parameters, so tenant handlers' `Params` are unchanged. (A `{tenant}.localhost` domain on the tenant group would add a parameter and break `Params(token): Params<String>` in the starter's reset handler.) **Documented, and the installer prints it.**

### Flux React: auth on a tenant's domain

With the starter's own pages and handlers, and its central `users` table:

- **Unchanged, registration fails**: inside a tenant route the default connection is the tenant's, so `User`, `unique(User::email)` and the password broker query `tenant_acme`, which has no `users` table (500).
- **With `#[model(connection = "postgres")]` on `User`** (one central table): register and log in on `acme.localhost` work; `RedirectIfAuthenticated` sends a signed-in user from `/login` to that tenant's `/dashboard`; `Authenticate` sends a guest to that tenant's `/login`.
- **`BindSessionToTenant` holds:** acme's session cookie sent to globex or to the central host gets 403 and the session is invalidated (acme is then signed out too, as documented). Logging in on acme doesn't sign you in on globex (host-only cookie plus the binding).
- **But a central users table is global:** Ann, registered on acme, signs in on globex with the same password. The package has nothing for this in database-per-tenant mode (`EnsureUserBelongsToTenant` and `TenantUsers` are single-database only). See design 3.2.
- **Users in each tenant's database instead** (the starter's users migration split: `users` becomes a tenant migration, `sessions` stays central): no change to any handler. The same email registers on both tenants, each signs in only on its own, Ann's acme password fails on globex, and two users with ID 1 in two tenants are kept apart by the binding (403). This is what the new guide page recommends.
- **Password reset:** the link is built from the request host, so it points at `acme.localhost`. The queued mail job ran with `tenant="acme"`; the email's header link uses `APP_URL` (central). A token made on acme is refused on globex. A reset deletes the user's sessions (framework behaviour).
- **Reset tokens and login rate limits live in the default cache store**, which `tenancy:install` set to the package's in-memory tenant store: tenant-scoped, but lost on restart and not shared between servers. Fixed in round 2 (section 4).
- **Mail is queued** (`QUEUE_CONNECTION=database`): nothing is sent until `queue:work` runs (`npm run dev` runs it).

### Inertia

- **`HandleInertiaRequests` runs outside the tenant scope.** The starter appends it to the whole `web` group, which runs before the route group's `InitializeTenancy`: `share()` saw `current_key() == None`. Worse, with users in tenant databases, `request.user()` in `share()` reads the **central** database. Moved into each route group after `InitializeTenancy`/`EnsureCentral` and `BindSessionToTenant`, `share()` runs as the tenant and reads its settings (`settings::app_name()` gave "Acme Portal" on acme, the configured name on globex). **Documented, and the installer prints it.**

### Frontend

- `npm ci && npm run build` works unchanged; asset URLs are root-relative (`/build/assets/…`) and are served with the right content type on every host, a tenant's or an unknown one (static files are answered before routing). The styled pages render on `acme.localhost`. The Vite dev server (`vp dev`, HMR) on a tenant subdomain was **not** tested.

### Smaller things noticed

- The starter's auth tests hit the central host, so with auth as tenant routes they fail with "no tenant matches this request"; they need rewriting with the `testing` helpers. Not done.
- `tenants:migrate` logs the server's `relation "tenant_provisioning" already exists, skipping` notices at `INFO` on every run, per tenant: noisy. Not changed.
- The PostgreSQL `CREATEDB` warning prints on every command, which is right but long; starters' `laravel dev` will show it on every restart.
- `tenants:doctor` doesn't flag a central `users` table beside per-tenant ones unless `users` is declared in `tenant_tables`; the guide now declares it.

## 2. What changed on this branch

- **`tenancy:install`** reads (never writes) `Cargo.toml`, `.env` and, in a starter's layout, `src/lib.rs`, `src/app.rs` and `src/routes/web.rs`. It names the starter and prints: `pub mod tenancy;` in `src/lib.rs`; the `src/app.rs` change; that `Cargo.toml` needs nothing more, or the exact replacement line for a MySQL/SQLite app on the default `postgres` feature, or that a renamed `laravel` line duplicates the starter's; `.env` lines to change in place and lines to add; the central `domain` group; moving the Inertia middleware; the users-table choice. It skips the `APP_KEY` step when `.env` has one. Test: `install_reads_a_starter_kit_and_edits_none_of_it`.
- **It can't detect framework 0.1**, as the brief asked: the installer runs inside the application, and a 0.1 application can't compile with the 0.2 package registered, so it never gets to run. The 0.1 symptoms and the two edits are on the guide page and the version-pairing page instead. A way to do it in the installer would be a separate, framework-free binary (`cargo install`), which I'd not build for this.
- **Guide page** `docs/guide/starter-kits.md`, replayed literally on a fresh Flux React clone (with this branch's package): two tenants, a user each, signed in on their own subdomains; cross-tenant login and session refused; reset link on the tenant's host.
- **`scripts/install-check.sh postgres starter`**, in CI's example job: clones the default starter at a pinned commit, adds the package, runs `tenancy:install`, applies its printed edits (`.env` in place), adds a central and a tenant `/`, builds, migrates, provisions, serves, and checks `acme.localhost/`, `localhost/` and an unknown tenant.
- **Version pairing** has a "Laravel's starter kits" section; Installation links the guide and says `.env` lines may need changing in place.

## 3. Designs for approval

### 3.1 A tenancy agent skill

**What:** `tenancy:install` writes `.agents/skills/laravel-rust-tenancy/SKILL.md` when `.agents/skills/` exists (the starters' layout), beside the starters' own skills. Never overwrites: if the file exists it's left and reported. `--no-skill` skips it. It doesn't touch `AGENTS.md` or `CLAUDE.md` (not ours).

**Format** (as the starters' skills): YAML front matter with `name: laravel-rust-tenancy` and a `description` that starts with what it covers and ends "Use when …" (tenant routes, tenant models and migrations, jobs, streamed responses, spawned tasks, central data, users and sessions, `tenants:*` commands). Then short rule bullets per section with one code block each, about 100 to 150 lines, like `database-and-models` (74) and `writing-laravel-rust-apps` (184).

**Sections:**
1. Where code runs: central vs tenant routes; `InitializeTenancy` → `BindSessionToTenant` → auth order; the central `domain` group; Inertia middleware in the groups.
2. Tenant data: `tenant_model!`, `for_tenant()`, tenant migrations in `src/tenancy.rs` and `tenants:migrate`, never the same table name centrally.
3. Leaving the request: `tenancy::stream`, `tenancy::spawn`, `TenantAware` jobs, never reading the tenant from the `tenant` context value (the Essentials list, verbatim in substance).
4. Central data from tenant code: `tenancy::central`, models pinned with `connection = "…"`.
5. Users and sessions: per-tenant users by default; what a central users table means.
6. Commands: `tenants:create-database --migrate`, `tenants:migrate`, `tenants:run`, `tenants:doctor`.
7. Where the docs are: the site's URLs, plus the crate's `docs.rs` page. The starters locate framework docs through a script into the installed crate; ours aren't in the crate (`include` keeps only `src`, README, CHANGELOG, UPGRADE), so the skill links the site, or we add `docs/` to `include` and give it a path. **Decision needed.**

**Versioning:** the file carries `<!-- laravel-rust-tenancy 0.2.0-beta.5 -->`; a later `tenancy:skill --update` could rewrite it when that marker is ours and the body is unchanged (hash). Out of scope for the first version.

**Tested by:** the install test checks the file is written only when `.agents/skills` exists, never overwritten, and parses as front matter + Markdown; install-check's starter mode checks it's there.

### 3.2 Users per tenant

**Works today, per tenant database (recommended, verified):** the starter's `users` table as a tenant migration, `sessions` central. No handler changes; `model::Users<User>`, validation `unique`, the password broker, remember-me and `BindSessionToTenant` all behave. What's missing is convenience, not safety:
- **`tenancy:install --users`** could do the split for a starter: write the tenant users migration and register it in `src/tenancy.rs` (files it owns), add `users` to `tenant_tables`, and print the one edit to the starter's first migration (not ours to rewrite).
- **The starter's tests** need a tenant: a small `testing::on_tenant_host(app, "acme")` (or documenting `as_tenant` with the starter's `#[laravel::test]` + `refresh_database`) so `app.get("/dashboard")` goes to `acme.localhost`. Needs a look at how `refresh_database` interacts with tenant databases.
- **Seeders**: the starter's `database()` seeder creates a central `User`; per tenant it should run under `tenants:seed`. Document.

**Works today, one central users table:** `#[model(connection = "postgres")]`. Accounts are global: any account signs in on every tenant. To make it safe the package would need, in database-per-tenant mode:
- a central membership table (`tenant_user` with `tenant_key`, `user_id`, `role`), with a migration under `tenant_users` or a new `memberships` module;
- `CentralMembers<P>`, a `UserProvider` wrapper like `TenantUsers<P>`: `find` and `find_for_login` return a user only if a membership row joins them to the current tenant; outside a tenant scope, the inner provider as is;
- `EnsureUserBelongsToTenant` extended to database mode when that provider is in use, as the backstop for request guards;
- validation: `unique(User::email)` stays global (one account, many tenants), which is the point of this model;
- password reset across tenants: the token is tenant-scoped today (cache store); with global accounts a reset on acme would change the password used on globex too. Acceptable for this model, but documented.
That's a medium feature (a migration, a provider wrapper, middleware change, tests on three drivers, a review pass). I'd only build it if users ask for the "one account, many teams" model; the per-tenant model already works with the starters.

### 3.3 Backporting the R8-1 fix to 0.1 as 0.1.0-beta.11

**Who is exposed:** applications on 0.1.0-beta.4 to beta.10 using MySQL per-tenant users (`mysql_tenant_users`) **and** `tenants:db-users` to adopt tenants provisioned before the setting was on, on a server that lets the tenant account create functions. The attack needs SQL of the attacker's choosing as the adopted tenant's account. The official starters default to PostgreSQL, so a starter user isn't exposed unless they moved to MySQL and used that feature.

**Cost, measured:** a dry cherry-pick of `2e4be8d` onto `v0.1.0-beta.10` (in a throwaway worktree, now removed): `src/commands.rs` merges cleanly, `src/mysql_users/definers.rs` is new, `src/mysql_users.rs` has two conflict hunks, both 0.2-only additions (the module-level `migrations!` form, and `before_restore`/`after_restore` hooks that 0.1's `tenants:restore` doesn't call). Without the hooks, a 0.1 restore of an old backup brings back admin-defined objects; the backport either ports the restore side too or tells users to run `tenants:db-users` after a restore. `tests/review8.rs` doesn't exist on 0.1, so the `r8_1_*` tests need porting with their support code. It also needs a re-pin check against `laravel-rust` 0.1.6 and the MySQL suite. Estimate: half a day plus review.

**Recommendation: backport, narrowly.** Ship 0.1.0-beta.11 with only R8-1 (the `tenants:db-users` re-definer and `tenants:doctor` listing), its ported tests, a CHANGELOG entry, and a GitHub security advisory covering 0.1.0-beta.4 to beta.10 and 0.2.0-beta.1 to beta.2. Reasons: two of three official starters are on 0.1 today, the version-pairing page says 0.1.0-beta.10 "stays available", and Cargo will keep resolving `"0.1.0-beta.10"` for anyone who pinned it; a fix there costs little. Keep the docs steering starter users to 0.2 regardless. The alternative, an advisory only ("upgrade to 0.2.0-beta.3+, or run without adoption"), is acceptable if you'd rather not maintain a 0.1 branch at all; then say so on the version-pairing page.

**Decisions needed:** backport or advisory only; the skill's docs location (3.1 item 7); whether to build `--users` (3.2).

## 4. Round 2: built on this branch

- **Persistent cache store.** New `tenancy-database` driver (`src/cache/database.rs`): a `TenantStore` over the framework's `cache`/`cache_locks` tables, always on the central connection. `tenancy:install` makes it the default (or `tenancy-redis` when the app's default cache store is Redis), with `tenancy-memory` under `APP_ENV=testing` only, and writes a central cache-tables migration when the app has none (the starters have one). Tests: `tests/database_cache.rs` on each driver; install-check's database modes check the store and the tables. The Flux reset flow was re-run across a server restart.
- **3.1, the agent skill: built.** Text in `src/install/SKILL.md`, compiled into the crate with its version substituted, so it matches the installed version; it links the site (item 7: site links, no `docs/` in the crate). Never overwritten; `--no-skill`. Tests: `install_users_and_the_agent_skill`; install-check's starter mode checks it's written beside the starter's skills.
- **3.2, `tenancy:install --users`: built**, as designed. The guide uses it and warns near the top about a central users table. The membership feature for one central table is not built.
- **3.3:** an advisory draft for R8-1 is in `.claude-review/`, unpublished. The backport decision is still open.


## 5. Round 3: the cache store check

The check found no way across tenants, and three findings inside one tenant, fixed here:

- **Cancelled `Lock::get` (medium, every `TenantStore`).** The framework releases a cancelled `get`'s lock in a background task without the package's scope, so the release used the central segment and the lock stayed held until its TTL. `TenantStore` now remembers the segment each owner took a lock under inside a tenant and uses it for a release or refresh from a task without a scope. Another tenant's release still uses its own segment. Every released version is affected. Test: `a_cancelled_lock_get_frees_that_tenants_lock_on_every_store`, on the database, memory and Redis stores; it fails on all three without the fix.
- **MySQL collation (low): documented, not changed.** A byte compare keeps the primary-key lookup for reads (`type const` in `EXPLAIN` for `` `key` = ? AND CAST(`key` AS BINARY) = CAST(? AS BINARY) ``), but the case-insensitive primary key still holds one row for `Case` and `case`: an upsert of `case` overwrote `Case`'s row and `INSERT IGNORE` of `CASE` inserted nothing. Exact reads would then miss values just written. The cache page documents it, notes the framework's store behaves the same, and gives the `utf8mb4_bin` migration.
- **Keys over 255 characters (low).** Refused before any query, on every driver (`MAX_KEY_LENGTH`).
- **Connection check.** `DatabaseStoreSettings.connection` must be a configured connection other than the tenant template.
