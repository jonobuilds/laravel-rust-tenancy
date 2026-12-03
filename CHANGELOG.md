# Changelog

All notable changes to `laravel-rust-tenancy` are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). Until 1.0, a minor version may change the public API. [UPGRADE.md](UPGRADE.md) says what to change when you upgrade.

## [0.1.0-beta.7] - 2026-12-03

A PostgreSQL role per tenant, so the server refuses what 0.1.0-beta.6 refused only as text. Off by default: an existing install sees no change until `tenant_database_users` is turned on. Still requires `laravel-rust` `=0.1.5` and Rust 1.99. See the upgrade guide (`UPGRADE.md`).

### Added

- **A PostgreSQL role per tenant** (`tenant_database_users`, off by default; PostgreSQL 16 or later). Each tenant gets a group role, which holds `CONNECT` on its own database, `USAGE` on its schemas, `SELECT`, `INSERT`, `UPDATE` and `DELETE` on its tables, sequences and routines, and `SELECT` only on its provisioning marker, and two login roles that are members of it, which rotation alternates between. Tenant connections log in as the stored login role. It owns nothing and can create nothing, so the server refuses server-wide statements however they're sent, from a `DO` block or a function too: creating, altering, renaming or dropping databases; creating and changing other roles; `ALTER SYSTEM`; ending other tenants' or the central database's sessions; writing the marker or `tenant_migrations`; creating, altering or dropping tables. Checked on PostgreSQL 18.6 with the package's refusal switched off (`tests/postgres_runtime_roles.rs`). The beta.6 refusal stays as a second layer.
  - The template connection's role is the admin account: it needs `CREATEDB` and `CREATEROLE`, and need not be a superuser. Boot refuses the switch on a server older than 16, or without either attribute (`PostgresTenantRoles`).
  - Passwords are 40 random letters and digits. The server is sent a SCRAM-SHA-256 verifier computed by the package, never the password, and each new password is logged in with before it's stored, encrypted with the application key, in the central `tenant_database_users` table (`mysql_users::migrations()`). New dependencies, with the `postgres` feature: `sha2`, `hmac` and `pbkdf2`.
  - `CONNECT` and `TEMPORARY` on each tenant database, and `CREATE` on its `public` schema, are revoked from `PUBLIC`. `tenant_temporary_tables` (off by default) grants tenant roles `TEMPORARY`.
  - Tenant migrations, the marker and maintenance state go through the admin account, on a connection of their own; tenant seeders run as the tenant's role.
  - **`tenants:db-users`** works on PostgreSQL: it creates roles for tenants provisioned before the switch was on, or grants them what their database holds again; `--rotate` gives the idle login role a new password and switches to it; `--discard-old` gives the previous one a password nothing stores and ends its sessions; `--dry-run` says what it would do for each tenant: grants, revokes, roles it would make again, the rotation and whether it's a repair, and what would fail. When the server rejects a tenant's stored password (its role changed its own), plain `--rotate` refuses and `--rotate --repair` repairs it without the old one; either resets both login roles' own settings (`ALTER ROLE … RESET ALL`). Any other failure to check the password, or one that can't be decrypted, changes nothing. A tenant's missing roles are made again. Large objects a login role owns are given to the group on `--rotate`, `--repair` and `--discard-old`, so they survive rotation.
  - **The central database is closed to tenant roles** by `tenants:db-users`: it revokes `PUBLIC`'s `CONNECT` on it when the admin account owns it (`--dry-run` shows it), or prints the statement for its owner to run.
  - **The admin account holds no standing privileges of a tenant's roles.** To end a login role's sessions it grants itself membership in that role, ends them and revokes it, under a per-tenant lock, so two processes acting on one tenant wait for each other. The lock is a row in the new central `tenant_database_user_locks` table (`mysql_users::migrations()`), locked with `SELECT … FOR UPDATE`, which tenant roles can't reach; the wait ends at `migration_lock_timeout` with an error naming the session holding it. Creating, rotating, repairing, `--discard-old`, dropping a tenant's database and undoing a half-made tenant take it, read the stored role inside it, and end by logging in with what's stored. Deprovisioning removes the tenant's row.
  - **Tenant migrations lock a table tenant roles can't touch**: `public.tenant_migration_lock` in each tenant database, created by the admin account with every privilege revoked, and excluded from grants and default privileges, instead of an advisory lock any session on the database could take.
  - **`SECURITY DEFINER` routines with an unpinned `search_path` are refused.** They run as the admin account, so a tenant could make one run its SQL with `CREATEDB` and `CREATEROLE`. After every tenant migration run, and in `tenants:db-users` and `tenants:doctor`, each one the admin account owns whose `search_path` isn't set with `pg_temp` last has `EXECUTE` revoked from `PUBLIC` and the tenant's roles, and the run fails, naming it and the `ALTER FUNCTION … SET search_path = public, pg_temp` that fixes it.
  - **Grants fail on an object another role owns**, naming it, its owner and the fix, instead of leaving the tenant's role without it. The package's own tables and sequences are never granted to tenant roles, and `PUBLIC`'s privileges on them are revoked.
  - **`tenants:doctor`**, with roles on, reports tenants whose stored credential is missing or doesn't log in, tenant roles that can read too little or own something, roles that outlived their tenant, settings a tenant's roles gave themselves, and memberships the admin account still holds in a tenant role (left by a crash; `--revoke-admin-memberships` revokes them, as does the next rotation on that tenant), missing group or login roles, and `SECURITY DEFINER` routines with an unpinned `search_path`. It warns, without failing, about every database a tenant role can connect to besides its own: `postgres` and `template1` grant `CONNECT` to `PUBLIC` by default, and only their owner can revoke it. That step is recommended, not required; the PostgreSQL page says what it affects.
- **`tenant_database_users` is the switch for both drivers.** On MySQL it turns on a user per tenant, as `mysql_tenant_users` does; `mysql_tenant_users` still works, on MySQL only.

### Changed

- **`MigrationLockTimeout` on every driver, naming the session holding the lock** (new field `blocking`). PostgreSQL and SQLite tenant migrations waited for the lock without limit; they now wait `migration_lock_timeout`, as MySQL's did.
- **Per-tenant MySQL users** (also reviewed for the same weaknesses):
  - Tenant migrations and account changes lock a row in the central `tenant_database_user_locks` table instead of `GET_LOCK`, which every MySQL account can take, so a tenant could hold another's migrations back. Run `migrate` to create it: until it exists, tenants are refused with `MySqlTenantUsers` and nothing is provisioned or deprovisioned, rather than serve tenants while deprovisioning drops a database and leaves its account.
  - Creating, rotating, `--discard-old` and dropping an account take a per-tenant lock, which they didn't, read the stored credential inside it, and end by logging in with what's stored.
  - `--rotate` refuses, changing nothing, when the server rejects the stored password, and names `--rotate --repair`, which discards it as `--rotate` did. Only "access denied" and a locked or expired account count as rejected; any other failure changes nothing. An account that accepts an empty password is still closed by plain `--rotate`.
- **With `tenant_database_users` on PostgreSQL, requests can't change the schema.** The tenant's role owns no table, so request-time `CREATE TABLE`, `ALTER TABLE` and `DROP TABLE` fail with "permission denied" or "must be owner". Move them into tenant migrations. Temporary tables are refused too, unless `tenant_temporary_tables` is on. Nothing changes with the switch off.
- **The provisioning marker is read schema-qualified on PostgreSQL** (`public.tenant_provisioning`), everywhere, so a temporary table of the same name can't stand in for it.
- **The PostgreSQL role warning** (beta.6) isn't logged with `tenant_database_users` on: tenant connections no longer use the template's role.

### Documentation

- The PostgreSQL page has a new section, "A PostgreSQL role per tenant": what it needs, the setup steps, the roles, what the server refuses and allows, rotation, the databases every role can connect to and who can close them, and what it costs, measured on PostgreSQL 18.6: provisioning a tenant took a median of 107 to 108 ms with 10 tenants and 151 to 161 ms with 2,000 tenants' roles on the server. **Role statements slow as the tenant count grows**, because of the `ADMIN` memberships PostgreSQL 16 gives a role's creator. Nothing beyond 2,000 tenants was measured.
- PostgreSQL database per tenant is **Supported with `tenant_database_users` on**, and **Supported, with the limit linked**, without it. The roadmap no longer lists the runtime role; Known limits says what a role per tenant leaves.
- The PostgreSQL page has new sections: "Rotating passwords" (what `--repair` does, large objects, and that the previous role works until `--discard-old`), "Missing roles", "What every tenant role can see" (every database name, so every tenant key, every role and session), and "Functions that run as the admin account". Known limits says the same, and `tenant_temporary_tables` warns beside it.
- Impersonation, tenant storage and queued jobs are tested with per-tenant users on, on PostgreSQL and MySQL (`tests/tenant_database_users_features.rs`).
- CI runs the PostgreSQL tests on PostgreSQL 16 and 18, as an ordinary role with `CREATEDB` and `CREATEROLE`, and checks it isn't a superuser.

## [0.1.0-beta.6] - 2026-12-03

A security fix for PostgreSQL in database-per-tenant mode, and nothing else. Still requires `laravel-rust` `=0.1.5` and Rust 1.99. See the upgrade guide (`UPGRADE.md`).

### Security

- **PostgreSQL, database per tenant: a tenant connection could manage the server.** Affects 0.1.0-beta.1 to 0.1.0-beta.5 on PostgreSQL in database-per-tenant mode. **MySQL is not affected**: there the package already refused these statements on tenant connections, and with `mysql_tenant_users` the server refuses them too. SQLite has no server.
  - **What an attacker needs:** a way to run SQL of their choosing on a tenant connection, such as one SQL injection in a tenant's request.
  - **What they could do:** tenant connections log in as the template's role, which owns every tenant database it created and, often, the central database. PostgreSQL keeps a connection's reads and writes in its own database, but not server-wide statements, and the package didn't read PostgreSQL tenant connections' statements at all. So a tenant connection could drop another tenant's database or the central database (`DROP DATABASE … WITH (FORCE)` ends its sessions first), rename one or change its settings, create databases, revoke `CONNECT` on another tenant's database, change the role's own defaults (which every later connection of the role takes, the central connection's included), change the role's own password, and end the role's other sessions. Any role may change its own password, so `ALTER ROLE CURRENT_USER PASSWORD …` succeeds: every new connection that uses the old password then fails, the central connection's included when it shares the role, and the attacker holds a working password for that shared role. A renamed database could be served under another tenant's name to a tenant that doesn't store its database identity. With `CREATEROLE` or a superuser role it could do more. Reading or writing another database's rows directly was never possible.
  - **What 0.1.0-beta.6 changes:** on PostgreSQL the package now refuses, on every tenant connection and in single-database mode inside a tenant scope, `CREATE`, `ALTER` and `DROP` of a database, role, user, group or tablespace, `ALTER SYSTEM`, `REASSIGN OWNED`, `DROP OWNED`, `GRANT` and `REVOKE` of role membership or `ON DATABASE` / `ON TABLESPACE`, and statements it can't read, with `OutsideTenantDatabase`. At boot, and in `tenants:doctor`, it warns when the tenant connections' role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database.
  - **What it doesn't change:** the refusal reads SQL text. It's a backstop, not a boundary. A `DO` block or a function that runs `EXECUTE` still reaches what the role may do, except creating and dropping databases, which PostgreSQL refuses inside a function. That includes `ALTER ROLE CURRENT_USER PASSWORD …`: the refusal catches only the plain statement, and from a `DO` block it still succeeds in beta.6, with the effect above. `pg_terminate_backend` still ends the role's other sessions. A separate runtime role for tenant connections, which makes the server refuse these, is planned for the next feature release. Until then: have the central database owned by a role other than the one tenant connections use, and store the database identity. The first step is now tested on PostgreSQL 18: it protects the central database (altering, renaming or dropping it is refused by the server, from a `DO` block too), and the application keeps working. It does not protect other tenants' databases, which the shared role still owns, or the shared role's password. See the PostgreSQL page, "What a tenant connection's role can do", and the tests `tests/postgres_server_statements.rs`.

### Changed

- **On PostgreSQL, in database-per-tenant mode, a tenant connection now refuses any statement the package can't read**, with `OutsideTenantDatabase` ("the statement has something the package can't read"). MySQL and SQLite tenant connections already did this. "Can't read" means the package's SQL reader can't be sure where words begin and end, so it can't tell what the statement does. That covers: a control character other than tab, line feed or carriage return outside a string (a vertical tab between `DROP` and `DATABASE`, for one); a character outside ASCII outside quotes (`SELECT année FROM notes`); a `U&` string or name (`SELECT U&"d\0061ta" FROM notes`). To keep such a statement working, quote the name (`SELECT "année" FROM notes`) or use an ASCII one. Single-database mode already refused these inside a tenant scope, and still does, with `UncheckedTenantWrite`.
- **Single-database mode on MySQL and SQLite refuses, inside a tenant scope, what a tenant connection refuses for reaching other databases**, with `OutsideTenantDatabase`. On MySQL that's `USE` and `CREATE`, `ALTER`, `DROP` or `RENAME` of a database or schema, which ran before: the central user could create or drop databases from tenant code. On SQLite it's `ATTACH` and `DETACH`, which reached SQLite before (the package didn't refuse them). `VACUUM INTO '…'` was already refused there, as a statement the guard can't read (`UncheckedTenantWrite`). Central code isn't checked.

### Documentation

- The README and the documentation no longer say the database enforces the boundary on PostgreSQL without qualification: it does for reading and writing rows, not for server-wide statements. PostgreSQL stays **Supported**, with the limit linked beside it. The PostgreSQL page, the isolation page and Known limits say what a tenant connection's role can do, what the package refuses, and what it doesn't see.

## [0.1.0-beta.5] - 2026-12-03

Pins `laravel-rust` `=0.1.5`. **No code in the package had to change**: the library behaves exactly as 0.1.0-beta.4, built against the new framework version. The only edits under `src/` are comments that name the framework version. Requires `laravel-rust` `=0.1.5` and Rust 1.99. Move both versions together (see the upgrade guide, `UPGRADE.md`).

### Changed

- **Requires `laravel-rust` `=0.1.5`** (was `=0.1.4`). Its changes were compared file by file with what the package relies on: the query hook still sees every statement, `Context` capture and restore carry the same values, job restoring, job middleware and inline dispatch are unchanged, and the request host keeps its precedence behind trusted proxies. None of it changes the package's behaviour (NOTES.md, "Re-pin to 0.1.5").

### Security

- **Fixed upstream: a `truncate` on a query that chooses rows.** `laravel-rust` 0.1.5 refuses `truncate` on a query with a filter, join, `having`, order, limit or offset ([laravel/rust-framework#423](https://github.com/laravel/rust-framework/pull/423)), the framework behaviour behind R2-4, where a scoped `truncate` emptied every tenant's rows. The package keeps its own refusal of `truncate` on tenant tables in single-database mode as a second layer, which also covers an unfiltered `truncate` and raw `TRUNCATE`. A new test, `r2_4_the_guard_still_refuses_a_truncate_the_framework_allows`, checks both layers on every driver.

### Fixed

- **The daily re-pin check's MySQL job** created its test user without the privileges per-tenant MySQL users need, so it failed against every framework version and opened "Framework re-pin needed" for the wrong reason. It now sets the user up as CI does. This affects only the repository's workflow.

### Documentation

- The re-pin checklist in `UPGRADE.md`, used for the first time, now starts from the workflow's log, diffs manifests as well as sources, runs the suite on every driver and the example's tests, and lists every place a version lives. The hidden-API table's line numbers are current, and the documentation's copy matches NOTES.md's again.
- **Planned work no longer names a version number.** The roadmap and documentation say "the next feature release" or "0.2" instead, so a release that only re-pins the framework doesn't change what was promised. The compare-and-set identity store for V5-1, which 0.1.0-beta.4 said was planned for 0.1.0-beta.5, is planned for the next feature release.
- The SQLite page says which URL options `laravel-rust` 0.1.5 accepts, and that the package refuses the new ones on the template connection.

## [0.1.0-beta.4] - 2026-12-03

The database identity on the tenant row, a MySQL user per tenant, impersonation, tenant storage, per-tenant maintenance mode, `tenants:seed` and `tenants:migrate-fresh`, and tenant URLs. Requires `laravel-rust` `=0.1.4` and Rust 1.99. The upgrade guide (`UPGRADE.md`) lists what to change.

### Breaking

- **Upgrading: record existing tenants' database identities.** After upgrading and running `migrate`, run `tenants:doctor` (drop any orphaned database it lists), then `tenants:record-identity --all --dry-run` (read what it would do for each tenant; it changes nothing), then `tenants:record-identity --all`. Until then, requests for existing tenants that track their identity, every tenant of the built-in model among them, are refused with `DatabaseIdentityMismatch`. Run it once: it adopts each tenant's existing database. See `UPGRADE.md`.
- **`TenancyConfig` has new fields** (it's `#[non_exhaustive]`, so struct literals already couldn't name it). **`ProvisionReport` and `DeprovisionReport` gain fields** (`identity`, `deleted_storage`, `mysql_user_left`); both are `#[non_exhaustive]`.
- **A tenant that tracks its database identity and has none stored never continues an existing database** (R5-1, R5-2), whatever its marker says; `tenants:mark-ready` refuses it too. `tenants:record-identity` is the one path that adopts a database, and now handles a PostgreSQL tenant from before beta.3 itself.
- **`TenantDomain::attach` refuses** a host that isn't lower-case ASCII letters, digits, `.` and `-` (attach IDNs as punycode), and another tenant's subdomain of a central domain or the tenant URL domain. A new `default-tenant` domains migration gives `tenant_domains.domain` a binary collation.
- **`Impersonation::create` is refused inside a tenant scope** (`ImpersonationInTenantScope`).
- **Tenant URLs are refused** on a central domain however the host was built, and on another tenant's subdomain.
- **Every lookup by key refuses a finder that returns a tenant with another key** (`FinderReturnedOtherTenant`).
- **The `default-tenant` model's `tenants` table gains a nullable `database_identity` column** in a new migration, and `TenantRecord` a `database_identity` field. Record existing tenants' identities as the first item says.
- **`check_tenant_readiness = false` also turns off the maintenance check**, which reads the same marker.
- **The `tenant_provisioning` marker gains three columns** (`maintenance_since`, `maintenance_message`, `maintenance_retry_after`). New markers have them; older ones get them when the tenant is next provisioned or taken down, and read as "not down" until then.

### Added

- **Database identity on the tenant row.** `Tenant::database_identity` returns what the application stored (`StoredIdentity::Untracked`, `NotStored` or `Stored(id)`); `TenantFinder::store_database_identity` stores it, and `tenant_finder!(.., identity = column)` writes that. Provisioning stores a new database's identity on the row before it creates the database, writes it to the marker, and returns it in `ProvisionReport::identity`; deprovisioning clears it before dropping. A tracked tenant is served only the database that carries its identity: registration reads the marker whatever the checks say, every scope entry compares the row's identity with the registration's (no query), and revalidation keeps comparing the marker. A mismatch is refused with `DatabaseIdentityMismatch` (`500`), by requests, `resume_provisioning`, the `ProvisionTenant` job and `tenants:create-database`, `tenants:migrate`, `tenants:mark-ready`. `tenants:record-identity --tenant=KEY | --all` records existing databases' identities, saying for each tenant whether it recorded the identity the marker carried, wrote a new one to a marker without one, or refused and why; `--dry-run` prints the same and changes nothing. New identities are 32 letters and digits from `laravel::str::random` (the operating system's secure generator). When none is recorded, the error says so and names that command, and `tenants:doctor` lists such tenants. The built-in tenant model and the example app store it. Untracked tenants behave as before, and the package logs a warning once per process.
- **A MySQL user per tenant** (`mysql_tenant_users`, off by default): provisioning creates a user granted the tenant's database only, tenant connections log in as it, deprovisioning drops it, and `tenants:db-users` creates users for existing tenants, rotates passwords (`--rotate`, keeping the old one until `--discard-old`). Account statements are sent as text, never prepared; a new password is logged in with before it's stored, and an account that fails that check, or is found accepting an empty password after a failed statement, is locked. `tenants:doctor` lists tenants whose MySQL credential is missing or empty, or whose account accepts an empty password. Credentials live in the central `tenant_database_users` table (`mysql_users::migrations()`), passwords encrypted with the application key. With it on, **MySQL database-per-tenant mode is supported**, and `sql_backstop = false` may turn off the package's SQL backstop.
- **Impersonation** (`impersonation`): one-time tokens made centrally for a tenant, a user and the session guard of its user type, with a redirect path and a 60-second default lifetime, stored as a bcrypt hash in the central `tenant_impersonation_tokens` table (`impersonation::migrations()`); `impersonation::consume` signs the user in on the tenant's own host, once, and redirects; `current`, `is_impersonating`, `end`, and the `ImpersonationStarted` and `ImpersonationEnded` events.
- **Tenant storage** (`storage`): `storage::disk(name)` is the current tenant's `TenantDisk`, every path under `{storage_prefix}/{key}/`, traversal refused (`OutsideTenantStorage`), the scope checked on every call (`TenantStorageMismatch`); `url` and `temporary_url` for assets; `TenantDisk::for_tenant` for central code; `delete_storage_on_deprovision`.
- **Maintenance mode per tenant**: `tenants:down` and `tenants:up` (one tenant or all), `maintenance::{down, up, status}`. A tenant in maintenance answers `503` with `TenantInMaintenance` before any tenant code runs, and `TenantAware` jobs are released, not failed. Each process reads the state with the marker, at registration and every `readiness_revalidate_interval`, so it reaches other processes within that interval; `check_tenant_maintenance_per_request` reads it on every request instead. Database-per-tenant mode.
- **`tenants:seed`** runs the registered `TenantSeeders` in each tenant; **`tenants:migrate-fresh`** drops, recreates, migrates and optionally seeds tenant databases, with `--force`, and `--production` outside `local` and `testing`.
- **Tenant URLs** (`urls`): `urls::to`, `urls::route` and `urls::origin` on a tenant's host from jobs and commands (its `Tenant::primary_domain`, or its subdomain of `tenant_url_domain` or `APP_URL`), and `urls::signed_route` for tenant-signed URLs where the framework can sign for the tenant's host.

### Security

The fifth security review (`REVIEW-5.md`, `tests/review5.rs`) covered this release's seven features and found nine issues, none critical or high:

- **R5-1, R5-2 (medium): an orphaned database whose previous owner edited its own marker** (to `provisioning`, or with no identity) **was adopted by the next tenant with its key**, through the `ProvisionTenant` job or `tenants:migrate`. Fixed: the central row is the authority for the identity (see Breaking); a marker's contents are read as untrusted input.
- **R5-7 (medium, MySQL): a look-alike domain resolved another tenant's host**, through the domain column's accent- and case-insensitive collation. Fixed (see Breaking).
- **R5-8 (low): a tenant's MySQL password reached query listeners.** The server now generates it (`IDENTIFIED BY RANDOM PASSWORD`), so no statement carries it, and the tenant connection URL percent-encodes it.
- **R5-9 (low): a tenant whose stored password couldn't be decrypted kept its MySQL account** after deprovisioning. The account is dropped by name; a failed drop is reported in `DeprovisionReport::mysql_user_left` and listed by `tenants:doctor`.
- **R5-4 (low): `tenants:migrate-fresh` brought a tenant out of maintenance.** The state is carried to the new database.
- **R5-5 (low)** and **R5-6 (low)**: see Breaking.
- **R5-3 (low), documented**: a tenant with raw DDL in its own database can interfere with its own marker, so maintenance and readiness aren't enforceable against it. It can't affect another tenant.
- Also documented: on a local disk, a symbolic link inside a tenant's storage prefix is followed.

The fixes were then verified (`REVIEW-5-VERIFY.md`, the end of `tests/review5.rs`): eight findings closed, R5-3 open by design. The verification found one new issue and confirmed one documented limit:

- **V5-2 (medium, MySQL with `mysql_tenant_users`): rotating one tenant's password three or more times in one process could leave its account with an empty password.** Introduced by the fix for R5-8, which ran the rotation through a cached prepared statement; MySQL 9.7.4 mishandles a re-executed prepared `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD` (and 8.4.13, the version CI runs). Fixed: account statements are never prepared, a new password is logged in with before it's stored (the account is locked if it fails), a rotation whose password can't be stored gives the account back its stored one, a failed account statement is followed by an empty-password check that locks the account, and `tenants:doctor` reports empty or missing credentials. A draft bug report for MySQL is in `UPSTREAM_ISSUE.md`.
- **V5-1 (low), documented: two provisioning runs for one tenant at once can, rarely, leave it refused by its own identity.** It fails closed. Recovery steps are on the lifecycle page and in known limits; a compare-and-set identity store is planned for 0.1.0-beta.5.
- Also from the verification: `tenants:record-identity` gained `--dry-run` and says what it adopts, identities come from a cryptographically secure generator, and the docs now say that `tenancy::central` lets tenant-scoped code create an impersonation token: the refusal in a tenant scope catches mistakes, not deliberate code.

### Fixed

- **V-7 (medium): an orphaned database reached the next tenant with its key**, by requests and through `tenants:create-database --migrate`. Closed for tenants that store their database identity; untracked tenants keep the old behaviour and a one-time warning.
- **V-6 (low): within the revalidation interval, a database being provisioned again was served.** Closed for tracked tenants: the next request sees the row's identity change.
- **Dropping a PostgreSQL tenant database retries** when another role's session blocks `DROP DATABASE … WITH (FORCE)` ("permission denied to terminate process", or the database being in use): five attempts over about 1.5 seconds.
- Marker reads name their columns: SQLx's SQLite statement cache kept a `SELECT *` column list from before a column was added, and panicked reading it.

## [0.1.0-beta.3] - 2026-12-02

MySQL and SQLite support in both modes, and a tenant lifecycle API. Requires `laravel-rust` `=0.1.4` and Rust 1.99. The upgrade guide (`UPGRADE.md`) lists what to change.

### Breaking

- **A tenant database without a ready marker isn't ready**, so requests for it fail with `TenantNotReady` (`503`). Each tenant database now carries a `tenant_provisioning` marker, written by `Tenants::provision`, `Tenants::resume_provisioning`, `tenants:create-database --migrate`, `tenants:migrate`, `tenants:mark-ready` and `testing::with_tenant_database`. A PostgreSQL database from an earlier version counts as ready while every registered tenant migration is recorded as applied; **run `tenants:mark-ready` once after upgrading**, before adding a tenant migration (see `UPGRADE.md`).
- **`Tenants::provision` is for new tenants only**: it fails with `DatabaseExists` (`409`) when the tenant's database already exists, instead of adopting it. Continue or repair an existing tenant with `Tenants::resume_provisioning(&tenant, IfReady::Refuse)`. The `ProvisionTenant` job resumes, and refuses a database already marked ready.
- **Reserved keys.** `TenantKey::parse` refuses `www`, `api`, `admin`, `app`, `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs` and `central` inside an application (`ReservedKey`, `404`). Change the list with `TenancyConfig::reserved_keys`.
- **On MySQL and SQLite tenant connections**, statements that name another database (MySQL) and `ATTACH`, `DETACH` and `VACUUM INTO` (SQLite) are refused (`OutsideTenantDatabase`), as is anything the SQL reader can't classify.
- **In single-database mode, inside a tenant scope**, a statement the reader can't read reliably is refused whatever it names, and writes through an alias, or with the target's name used as an alias, are refused.
- **On MySQL, a central connection that names no database** can't create, migrate or drop tenant databases (`CentralDatabaseUnknown`).
- **Tenants are chosen from the `Host` header**, not from `X-Forwarded-Host`, even behind a trusted proxy (V-8, see Security). A proxy must pass `Host` through (nginx: `proxy_set_header Host $host;`). If yours rewrites `Host` and overwrites `X-Forwarded-Host`, set `TenancyConfig::host_source = HostSource::ForwardedHost`; a request with more than one forwarded-host value is then refused (`AmbiguousHost`, `400`).
- **More statements are refused wherever the package reads SQL** (the single-database guard in a tenant scope, the central-connection rule, the MySQL and SQLite tenant-connection backstop), reads included: any statement with a NUL byte (on every driver, PostgreSQL tenant connections too); inside a tenant scope, a statement that starts with `DO` or holds the bare word `PREPARE`, `EXECUTE` or `DEALLOCATE`; on MySQL tenant connections, `SHOW … FROM`/`IN` another database; in single-database mode, a write to a tenant table where `CASE` or `END` is used as a name or doesn't balance. MySQL user variables (`@name`, `@@name`) are now read as one token. `UncheckedTenantWrite`'s message says "statement", not "write", since it also refuses reads.

### Security

- **A client could choose the tenant through `X-Forwarded-Host` (V-8, medium). This affects anyone who trusted a proxy** with `middleware.trust_proxies(..)`, in every version from 0.1.0-beta.1, on every driver and in both modes. With a proxy trusted, the framework's `Request::host()` is the first `X-Forwarded-Host` value, and every resolver and central-domain check read it. A proxy that passes that header through from the client (nginx unless told otherwise; AWS's Application Load Balancer, which doesn't set it) let a request to `acme.example.com` run as `globex`, or as central past `EnsureCentral`, with the browser's cookies for the site; a proxy that appends its own value didn't help, since the first value won. Laravel Herd overwrites the header, so local development behind Herd wasn't affected. The package now reads the `Host` header by default and ignores forwarded hosts; `HostSource::ForwardedHost` opts in, and refuses more than one value. Without a trusted proxy (the default) the framework drops the header, and nothing changes.

Three findings of the fourth security review (REVIEW-4) affected **0.1.0-beta.1 and 0.1.0-beta.2** on PostgreSQL, the only driver those versions supported:

- **A new tenant inherited an orphaned database (R4-13).** When a tenant's row was deleted and its database wasn't, a new tenant with the same key was served the previous owner's database: in beta.1 and beta.2 as soon as its row existed, and through `tenants:create-database --migrate`, which treated the existing database as the new tenant's. `Tenants::provision` now refuses an existing database, and an existing database already marked ready is never adopted without `IfReady::Migrate`. **This is only partly closed (V-7):** a database left behind after its tenant's row is deleted is still served to the next tenant created with that key, as soon as its row exists, and `tenants:create-database --migrate` continues with it. Deprovision before deleting a row, and run `tenants:doctor`, which now reports orphaned databases. The fix, a database identity stored on the tenant row, is planned for 0.1.0-beta.4.
- **Two valid keys stopped every tenant walk (R4-14, availability).** The keyset query the docs recommended for `TenantFinder::chunk` paged in the key column's collation, and PostgreSQL's linguistic collations (such as `en_US.UTF-8`) order `-` and `_` differently from their bytes, so the package's order check failed every walk with `ChunkOutOfOrder`: `tenants:migrate` and the other commands stopped for every tenant, and anyone who could choose a key could cause it. `tenant_finder!` compares and orders with `COLLATE "C"` (`CAST(… AS BINARY)` on MySQL), and `tenants.key` is declared binary. **Hand-written finders must order by bytes too.**
- **The central-connection rule missed table references the reader couldn't parse (R4-8).** Inside a tenant scope, `FROM (notes)`, a vertical tab after `FROM`, `U&"notes"`, or a `--` comment ended by a carriage return read a tenant table on the central connection. The rule now matches declared tables as words anywhere, and refuses what it can't classify.

The review's other findings are in code new in this release, fixed before it: on MySQL a tenant connection could name any tenant's database and on SQLite `ATTACH` its file (R4-7, see Added); the central-database protection didn't fold case where MySQL does (R4-9); readiness wasn't checked again after another process dropped and recreated a database, and on SQLite the deleted file's rows were served (R4-11, R4-12); a half-migrated database with no marker counted as ready (R4-10); six gaps in the single-database write guard, one of them a panic (R4-1 to R4-6); a tenant could claim a central domain (R4-15); and one tenant could hold another's MySQL migration lock indefinitely (R4-16).

A verification of the fixes (REVIEW-4-VERIFY) found eight more. Besides V-8 and V-7 above, six are in code new in this release: two ways past the single-database write guard, a name spelled `case` or `end` (V-1) and a NUL byte in a comment, which SQLite stops reading at (V-2); dynamic SQL (`DO '…'`, `PREPARE … FROM '…'`) that no guard reads (V-3); on MySQL tenant connections, a prepared statement that wrote to another tenant's database (V-4) and `SHOW … FROM` another database (V-5); all fixed (see Breaking). Within the readiness revalidation interval, a tenant re-provisioned under the same key can be served mid-provisioning, never another key's database (V-6); documented, and closed by the database identity on the tenant row in 0.1.0-beta.4.

Four gaps in the single-database write guard, found while adding MySQL. The first three affected **0.1.0-beta.1 and 0.1.0-beta.2** in the experimental single-database mode on PostgreSQL; the fourth only exists on MySQL. Inside a tenant scope, each let a mass update or delete on a tenant table reach other tenants' rows. They're closed on every driver, read from tokens rather than from spaced text:

- **Several statements in one call** (`SELECT 1; DELETE FROM posts`): the guard allowed the call on the strength of its first statement. PostgreSQL runs every statement through the simple protocol (`.unprepared()`), and SQLite always does.
- **`OR(` without a space** (`… WHERE posts.tenant_id = 'acme' AND true OR(true)`): the guard looked for the text ` or `.
- **`BETWEEN … AND`** (`… WHERE title BETWEEN '' AND posts.tenant_id = 't'`): the guard took the `AND` for a conjunction, so the tenant predicate looked like a top-level condition. On PostgreSQL this needed a tenant key that reads as a boolean, such as `t`, `true` or `yes`.
- **`XOR`, and MySQL's `||`**, which are `OR`s there: refused at the top level of a `WHERE`. Not reachable on PostgreSQL, where `XOR` is a syntax error and `||` concatenates.

### Added

- **MySQL and SQLite**, through new `mysql` and `sqlite` features (mapping to the framework's `database-mysql` and `database-sqlite`). `postgres` stays the default. **Database per tenant is supported on PostgreSQL, and experimental on MySQL and SQLite**, where it's application-level isolation: on MySQL every tenant connection logs in as one user that can name any database it was granted, and on SQLite any connection can open any file; the package's refusal of such statements is a backstop, not a boundary (per-tenant MySQL users are planned for 0.2). Single-database mode is experimental on all three. The tenant driver is the template connection's, and mixed central and tenant drivers refuse to boot. MariaDB isn't supported, behind a `mariadb://` URL or a `mysql://` one.
  - `MySqlDatabaseManager`: backtick-quoted names, existence from `information_schema`, a 64-character limit, and `GET_LOCK` for the migrator. MySQL can't roll back schema changes, so a tenant migration that fails part-way is recorded and reported as **partially applied**, and later runs refuse to pass it until it's repaired (`TenancyError::PartiallyApplied`).
  - `SqliteDatabaseManager`: one file per tenant in `TenancyConfig::sqlite_directory`. Every path is proven to be a regular, singly linked file inside the canonical directory before any file operation; symlinks are refused, files are created exclusively, and connections are checked with `PRAGMA database_list`. In-memory, read-only, immutable and custom-VFS templates are refused. The migrator locks with `BEGIN IMMEDIATE` on a lock file beside the tenant's file.
  - `AnyDatabaseManager` picks the manager for the template's driver.
  - The query guards read each driver's dialect (comments, quoting, parameters, MySQL's executable comments and modifiers, SQLite's conflict clauses), and read MySQL every way its `sql_mode` allows.
- **Tenant lifecycle.** `Tenants::provision` creates a new tenant's database, runs its migrations and marks it ready, under the tenant's migration lock, and never adopts a database that exists. `Tenants::resume_provisioning` (with `IfReady`) continues or repairs an existing tenant, safely re-runnable after a partial failure. `Tenants::deprovision` closes its pools and drops its database; deprovision before deleting a tenant's row. The `ProvisionTenant` queued job provisions after signup and fails for good when the row is gone. The console commands run the same code.
- **Not-ready tenants.** A request for a tenant whose row exists but whose database isn't provisioned fails with `TenancyError::TenantNotReady` (`503` by default, `TenancyConfig::not_ready_status`), before any scope is entered. Readiness is a marker in each tenant database, with a random identity, read when a tenant's connection is registered and checked again after `readiness_revalidate_interval` (30 seconds) or a failed query; on SQLite the file's path and inode are checked on every scope entry and by every new pool connection. `tenants:mark-ready` and `provisioning::mark_ready` mark a database made some other way.
- **A backstop on MySQL and SQLite tenant connections** (see Breaking), and `TenancyConfig::migration_lock_timeout` (30 seconds), after which a MySQL migration run waiting for its lock fails with `MigrationLockTimeout`.
- **`TenancyConfig::host_source`** (`HostSource::Host` by default, or `HostSource::ForwardedHost`), `resolvers::request_host` for custom resolvers, and `TenancyError::AmbiguousHost`.
- **`tenants:doctor` reports orphaned databases**: every database under the tenant prefix (on SQLite, every file in the directory) whose key has no tenant, with the command to drop it. It exits with 1 when it finds one.
- **`TenancyConfig::check_tenant_readiness`**, so turning off `verify_tenant_database` (the identity check) no longer turns off the readiness check.
- **`tenant_finder!`** generates a `TenantFinder` (find, and a keyset `chunk` in byte order) for a model whose key is one column.
- **The `default-tenant` feature**: a central `tenants` table (with a binary-collated `key`) and its migration, `TenantRecord` and `TenantRecords`, and an optional `tenant_domains` table that plugs into `DomainResolver` through `default_tenant::find_domain`. `TenantDomain::attach` refuses empty hosts and central domains, and `find_domain` never resolves them.
- **Errors:** `TenantNotReady`, `ProtectedDatabase`, `WrongDriver`, `MixedDrivers`, `DriverNotEnabled`, `UnsupportedDriver`, `SqliteDirectory`, `OutsideDirectory`, `PartiallyApplied`, `DatabaseExists`, `AlreadyProvisioned`, `ReservedKey`, `DomainNotAllowed`, `MigrationLockTimeout`, `CentralDatabaseUnknown` and `OutsideTenantDatabase`.
- **Docs:** a drivers-and-modes support table, a page per driver, "Creating and removing tenants", "Local development with Herd" (including tenant signed URLs behind Herd's HTTPS), what to configure on nginx and a load balancer so the proxy passes `Host` through, which statements the package can't read and refuses, a Roadmap, and the fourth security review and its verification.
- **The example app** signs a team up over HTTP: one call creates its row and provisions its database, and an existing database or a reserved slug is refused cleanly. Its finder is generated by `tenant_finder!`. It shows tenant signed URLs (`/share`), and trusts the proxies in `TRUSTED_PROXIES`.
- **CI** runs every suite on PostgreSQL 18, MySQL 8.4 and SQLite, lints each driver feature on its own, and the daily re-pin check covers all three drivers.

### Changed

- `TenancyConfig::database_name_for(key, driver)` checks a name against the driver's limit; `DatabaseNameTooLong` carries the limit.
- `MigrationStatus` has a `partially_applied` field, and `tenants:migrate:status` reports partially applied migrations.
- `tenants:create-database` without `--migrate` leaves tenants not ready (see Breaking); with it, it provisions them. `tenants:migrate` marks each tenant ready when its run finishes.
- The `testing` feature no longer turns on `postgres`; `testing::with_tenant_database` provisions and deprovisions through the lifecycle API.
- **Statements that are harmless but now refused**, because the package can't read them reliably. In single-database mode inside a tenant scope, any statement, reads included and whatever it names, with a character outside ASCII outside quotes (`SELECT note AS café …`), on PostgreSQL an `E'…'` or dollar-quoted string, and on MySQL a `"…"` string or a backslash in a string (`LIKE '50\%'`). On MySQL in both modes, a table or column whose name has a character outside ASCII can't be used on a tenant connection. Where the central-connection rule applies, a query that mentions a column or alias spelled like a tenant table is refused.
- The example app's local setup uses its own central database (`tenancy_example`) and prefix (`example_tenant_`).
- SQLite tenant connections use write-ahead logging.
- `actions/checkout` is v7 in every workflow.

### Fixed

- The central-database check now reads an SQLite URL's file name percent-decoded, as `SQLx` does.
- The `testing` module's dependency line named 0.1.0-beta.1; it's now generated from the crate's version.

## [0.1.0-beta.2] - 2026-12-02

A documentation and packaging release. **No code changes:** nothing under `src/` changed, and the library is the same as 0.1.0-beta.1. It still requires `laravel-rust` `=0.1.4` and Rust 1.99.

### Added

- **A documentation site** at <https://jonobuilds.github.io/laravel-rust-tenancy/>, built with VitePress from the README, the upgrade guide, the example's README and the working notes. New pages explain how isolation works, summarise the three security reviews, and list the configuration, errors and console commands. Every Rust example on it is compile-checked against the crate. `Cargo.toml`'s `homepage` points to it.
- **A logo**, in the README and on the documentation site.

### Changed

- **A new README:** a short overview with the modes, requirements, version pairing and a minimal quick start, linking to the documentation site for everything else.

### Fixed

- **Install instructions.** They showed `laravel-rust-tenancy = "0.1"`, which Cargo doesn't resolve to a pre-release, so it now names the version in full. The queued-mail example now returns `Ok(())` after `send(..).await?`, which returns the sent message.
- **Packaging.** The `include` patterns in `Cargo.toml` are anchored to the package root. Unanchored, `"README.md"` also matched files elsewhere in the repository, such as the documentation site's dependencies. The package holds only the library, `README.md`, `CHANGELOG.md`, `UPGRADE.md` and `LICENSE`.

## [0.1.0-beta.1] - 2026-12-02

The first release. Requires `laravel-rust` `=0.1.4` and Rust 1.99. Database-per-tenant mode is the supported mode; single-database mode is experimental until row-level security in 0.2.

### Added

- **Tenant scope.** `tenancy::run`, `tenancy::central` and `tenancy::spawn`; `current_key`, `checked_key`, `require_key` and `current::<T>()`; `tenancy::stream` for streamed response bodies. Tenant keys are validated as `[a-z0-9_-]{1,64}` (lowercase only, never folded). Every tenant helper checks that the scope and the active connection agree, and fails closed when they don't.
- **Resolvers and middleware.** `SubdomainResolver`, `DomainResolver`, `PathResolver` and `HeaderResolver`, with one host normalisation for every resolver and central-domain check; `InitializeTenancy`, `EnsureCentral`, `PreventAccessFromCentralDomains` and `BindSessionToTenant`.
- **Database per tenant.** Tenant connections registered on first use from a template connection, with the server's database verified, an idle-connection LRU, and leases that never evict a connection in use. A query on a tenant connection outside that tenant's scope is refused when it executes, and `for_tenant()` pins its query to the tenant's connection. A boot check refuses to start while a database-backed framework driver, or the default cache store, would follow the tenant. An optional rule refuses tenant tables on the central connection (`CentralTableRule`).
- **Tenant migrations.** `TenantMigrations`, run per tenant with a `tenant_migrations` table, one transaction per migration and a PostgreSQL advisory lock. `PostgresDatabaseManager` creates and drops tenant databases, restricted to the configured prefix.
- **Console commands.** `tenants:list`, `tenants:migrate`, `tenants:migrate:status`, `tenants:create-database`, `tenants:drop-database` (a known tenant, or `--orphan`) and `tenants:doctor`.
- **Queued jobs.** `JobTenant` and the `TenantAware` job middleware, which carry the tenant in the job's own data and re-enter it on the worker, including retries; `JobTenant::scope` for `failed` hooks and callbacks; `TenantRef<M>` in place of model fields.
- **Cache.** `TenantStore`, which segments every key, lock and rate-limit key by tenant inside the store, with the `tenancy-memory` driver and, behind the `redis` feature, the `tenancy-redis` driver; `TenantCache` for any store.
- **Tenant-bound signed URLs.** `signed::signed_route`, `signed::temporary_signed_route` and the `ValidateTenantSignature` middleware.
- **Models.** `TenantModel` with `tenant_model!`; for single-database mode, `BelongsToTenant` with `belongs_to_tenant!`, scoped write helpers, `TenantBound<M>` for route binding, and a best-effort write guard.
- **Authentication for single-database mode.** `TenantUser`, the `TenantUsers` provider wrapper and the `EnsureUserBelongsToTenant` middleware.
- **Testing.** The `testing` feature: `testing::as_tenant` and `testing::with_tenant_database`, which creates, migrates and drops a tenant database per test.
- **An example application** in the repository (`examples/saas`), with a smoke script that CI runs.

### Known limitations

- **Single-database mode is experimental.** Reads are scoped only through `for_tenant()`; the write guard is best effort and not a boundary against raw SQL; a model whose key is reassigned can update or delete another tenant's row; a task that loses the scope looks central. Row-level security in 0.2 addresses these.
- **Queued mail and notifications can't be made tenant-aware** in this framework version. Send them from a `TenantAware` job.
- **Job model fields** are reloaded by the framework on the central connection before job middleware runs. Use `TenantRef<M>`.
- **Debounced jobs** dispatched inside a tenant scope aren't debounced.
- **PostgreSQL only** for database-per-tenant mode.
