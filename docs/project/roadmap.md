# Roadmap

## Introduction

What's planned, and the [known limits](/project/known-limits) each step closes. Nothing here is in a released version yet. Planned work isn't given a version number until it's released: a release that only re-pins `laravel-rust` can come first and take the next number. See the [changelog](/project/changelog) for what each release contains.

Pending tenant databases, tenants on their own database servers, lifecycle events, `tenants:restore` with per-tenant accounts, and the follow-ups to the seventh review's verification (each with a test in `tests/review7_followups.rs`) are finished and released: the changelog describes each.

## Next feature release {#next-feature-release}

- **Large objects made before the switch to a role per tenant**: `tenants:db-users` gives the admin account's large objects in a tenant's database to the tenant's group, and `tenants:doctor` reports any left. Today they stay unreadable to the tenant's role: see [Known limits](/project/known-limits#database-per-tenant).
- **Bounded per-tenant lock connections**: lock connections drawn from a pool of their own with a configurable size, so a burst of account changes can't exhaust the server's connections. Today they aren't bounded by the central pool: see [Known limits](/project/known-limits#database-per-tenant).
- **An expired PostgreSQL password named as such**: `tenants:doctor` and `--rotate` read `VALID UNTIL` and say a password has expired, instead of treating it as one the tenant changed.
- **Moving a tenant between servers**: a command that copies a tenant's database to another registered server while it's down, then switches it. Refused today: see [Moving a tenant between servers](/database/database-servers#moving-a-tenant-between-servers).
- **Pending pools on registered servers**: the pool is on the default server only.

## Later: isolation the database enforces {#later-isolation-the-database-enforces}

- **A per-tenant owner role on PostgreSQL**. With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), what tenant migrations create would belong to a `NOLOGIN` role of the tenant's own instead of the admin account, so a `SECURITY DEFINER` routine runs with no more than that tenant's own privileges. The [unpinned-routine check](/database/postgresql#functions-that-run-as-the-admin-account) and default-deny `EXECUTE` stay beside it. See [Known limits](/project/known-limits#database-per-tenant).
- **Temporary tables for tenant roles on PostgreSQL**, with the owner role. Tenant roles get no `TEMPORARY` today, because a temporary object can shadow what a routine owned by the admin account looks up; once migrations no longer create such routines as the admin account, `TEMPORARY` can be granted again.

On MySQL and SQLite in single-database mode, and on SQLite in database per tenant, no database-enforced isolation is planned.

## Framework support it would build on {#framework-support}

If Laravel Rust adds them, the package would build on:

- middleware a package can add to every job and every workflow advance, so both enter the tenant on their own (drafts 10 and 13 in [UPSTREAM_ISSUE.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md));
- storage drivers a package can register, for a tenant's disk on another service (draft 14);
- broadcast credentials chosen for each event, so `event.dispatch()` uses a tenant's own Reverb application (draft 15);
- a hook before `migrate:fresh` (draft 16);
- a way to sign a URL for another host, for tenant-signed links on custom domains from jobs;
- named session guards, for impersonation of more than one user type per application.
