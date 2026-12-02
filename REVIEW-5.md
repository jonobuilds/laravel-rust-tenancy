# Fifth security review: the seven features of 0.1.0-beta.4

Reviewed 2nd December 2026, on branch `beta-4` at `93efa14`, against `origin/main` (0.1.0-beta.3): 77 files. Independent of the code's author. Nothing under `src/` was changed. The only files added are `tests/review5.rs` and this document, on branch `review-5`.

`laravel-rust` 0.1.4, SQLx 0.9.1, PostgreSQL 18.6, MySQL 9.7.4 (`lower_case_table_names=2`, server collation `utf8mb4_0900_ai_ci`), SQLite as bundled by SQLx, on macOS (APFS).

## Verdict

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Publish.** Nothing found that crosses tenants from a tenant's connection. Fix or document R5-1 and R5-2 first: they are the orphan protection's stated guarantee, and it doesn't hold against a tenant that edits its own marker | **Publish, with per-tenant users as "Supported" and without them as experimental**, as labelled. As a tenant's own MySQL user I could not reach another tenant's database or the central one. Fix R5-7 first if the built-in domains table is in use; fix or document R5-1, R5-2, R5-8 and R5-9 | **Publish as labelled** (experimental). R5-1 and R5-2 apply |
| **Single database** | Publish as labelled (experimental). R5-5 and R5-6 apply | Publish as labelled (experimental). R5-5, R5-6 and R5-7 apply | Publish as labelled (experimental). R5-5 and R5-6 apply |

Nine findings: three medium, six low. **None is critical or high**: none gives cross-tenant access, another user's session or out-of-prefix file access with default configuration and ordinary application code.

## How to run

```bash
# Findings: each fails today on the drivers named in the table below
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review5 -- --ignored
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://USER@HOST:3306/information_schema \
  cargo test --all-features --test review5 -- --ignored
TENANCY_TEST_DATABASE_URL=postgres://USER@HOST:5432/postgres \
  cargo test --all-features --test review5 -- --ignored

# Areas attacked and found sound (pass, and run with the suite)
cargo test --all-features --test review5
```

Each `r5_*` test asserts the safe behaviour, so it fails until the finding is fixed, and its message says what happened instead. On a driver where the attack doesn't exist, the test returns early and passes. The MySQL tests need the test user to hold `CREATE USER`, as `tests/mysql_users.rs` does.

## Summary

Where each finding's test fails, as run on this machine:

| ID | Severity | Finding | Mode | PostgreSQL | MySQL | SQLite |
|---|---|---|---|---|---|---|
| R5-1 | Medium | An orphaned database whose marker says `provisioning` is adopted by the next tenant with its key, through the `ProvisionTenant` job | Database | **fails** | **fails** | **fails** |
| R5-2 | Medium | An orphaned database whose marker has no identity is adopted through `tenants:migrate` | Database | **fails** | **fails** | **fails** |
| R5-7 | Medium | A look-alike domain resolves another tenant's host, and blocks its owner from attaching it | Both | sound | **fails** | sound |
| R5-3 | Low | A tenant makes itself immune to `tenants:down` with a trigger on its marker | Database | fails | fails | fails |
| R5-4 | Low | `tenants:migrate-fresh` brings a tenant out of maintenance | Database | fails | fails | fails |
| R5-5 | Low | Tenant URLs are built on a central domain, or on another tenant's subdomain | Both | fails | fails | fails |
| R5-6 | Low | Code in one tenant's scope can mint an impersonation token for any tenant | Both | fails | fails | fails |
| R5-8 | Low | A tenant's MySQL password is passed to query listeners in clear text | Database, per-tenant users | n/a | fails | n/a |
| R5-9 | Low | A tenant whose stored password can't be decrypted is deprovisioned without its MySQL account | Database, per-tenant users | n/a | fails | n/a |

R5-5 touches no database: it fails identically under each `TENANCY_TEST_DRIVER`. R5-5 was run with the application in single-database mode and R5-6 in database-per-tenant mode; both are the same code in the other mode, which I read and did not run.

## Findings

### R5-1: Medium. An orphan whose marker says `provisioning` is adopted by the next tenant

**Test:** `r5_1_an_orphan_whose_marker_says_provisioning_is_adopted_by_the_next_tenant`. Every driver.

The database identity exists so that a database left behind by one tenant never reaches the next tenant with its key. `Owner::check` (`src/provisioning.rs:522-542`) decides whether a provisioning run may continue an existing database. For a tenant with no identity stored it allows any database that isn't marked ready (`:529`), on the reasoning that it's the tenant's own earlier attempt. `docs/project/known-limits.md` records this and adds: "Such a database never served a request."

That last sentence is the assumption, and the marker's owner can break it. The marker is a row in the tenant's own database. The test:

1. provisions a tracked tenant and writes a row to it;
2. as that tenant, on its own connection, runs `UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1`;
3. deletes the tenant's row without deprovisioning and creates a new row with the key (the orphan);
4. dispatches `ProvisionTenant` for the new row, which is the documented signup flow.

The job returns `Ok`. The new row now stores the old database's identity, and a request for the new tenant reads `the previous owner's secret`.

**Reach.** It needs a tenant with raw SQL in its own database (its own code, or an injection), an operator who deletes the row before deprovisioning (which the docs warn against), and the key to be taken again. The previous owner chooses what the next owner inherits: rows, users, triggers. Medium, as V-7 was, of which this is the next member; Low if orphans are counted as operator error.

**Direction.** Don't let the tenant's own database vouch for itself. Record "provisioning started for this row" centrally: store the identity (or a pending marker) on the row *before* the database is created, so a run continues only a database whose identity the row already holds, and a row with nothing stored never continues anything that exists. Failing that, correct the sentence in the known limits and in `docs/database/database-identity.md` ("one whose provisioning stopped part-way is continued").

### R5-2: Medium. An orphan whose marker has no identity is adopted through `tenants:migrate`

**Test:** `r5_2_an_orphan_whose_marker_has_no_identity_is_adopted_by_tenants_migrate`. Every driver.

`Owner::check` returns `Ok` at once when the marker has no identity (`src/provisioning.rs:523-525`), whatever the tenant stored and whatever the marker's status. The run then calls `mark_ready`, which gives the database a new identity, and `Owner::store` writes it to the tenant's row (`:627-637`).

The test is R5-1 with step 2 changed to `UPDATE tenant_provisioning SET identity = NULL WHERE id = 1`. A request for the new tenant is refused, correctly. Then `tenants:migrate --tenant=KEY` exits 0, the row stores a fresh identity, and the next request reads the previous owner's row. `tenants:create-database --migrate`, `Tenants::resume_provisioning(.., IfReady::Migrate)` and `tenants:mark-ready` go through the same check (read, not run); the `ProvisionTenant` job doesn't adopt it (it refuses a ready database). Deployments run `tenants:migrate` for every tenant.

The same state exists without tampering: a PostgreSQL database from before 0.1.0-beta.3 has no marker, counts as ready, and has no identity. The docs say such a tenant "needs `tenants:mark-ready` first"; by my reading `tenants:migrate` adopts it silently, orphan or not. I didn't build a pre-beta.3 database to run that.

`docs/database/database-identity.md` says of provisioning: "With none stored, a database that is already ready is refused." For a marker without an identity that isn't so.

**Direction.** A tracked tenant with nothing stored should be refused any existing database that is ready, identity or not; a marker without an identity should be adopted only by the explicit commands (`tenants:mark-ready`, `tenants:record-identity`), which say that they adopt.

### R5-7: Medium on MySQL. A look-alike domain resolves another tenant's host

**Test:** `r5_7_a_lookalike_domain_resolves_another_tenants_host`. MySQL; sound on PostgreSQL and SQLite.

`tenant_domains.domain` is created with the server's default collation (`src/default_tenant/migrations/domains/…create_tenant_domains_table.rs:17`), and `find_domain` returns whichever row the database says is equal (`src/default_tenant/mod.rs:156-168`). MySQL's default, `utf8mb4_0900_ai_ci`, ignores accents as well as case. `TenantDomain::attach` normalises case, port and trailing dot, and accepts any characters.

In the test one tenant attaches `àcmé-N.test`. Then:

- `find_domain("acme-N.test")` returns that tenant: every request whose `Host` is `acme-N.test` runs as the tenant that attached the look-alike;
- the owner of `acme-N.test` can't attach it: "Duplicate entry 'acme-N.test' for key 'tenant_domains_domain_unique'".

`àcmé-N.test` is a domain someone can register and prove ownership of (as `xn--…`), so an application that verifies domains before attaching them doesn't stop this if it stores what the customer typed. The tenant key column got a binary collation after R4-14, and the impersonation selector got one in this branch; this column is the member of the class that was missed.

**Direction.** Declare the column `utf8mb4_bin` (and `C` on PostgreSQL, for symmetry), compare the returned row's `domain` with the host in Rust as `consume` does for the selector, and have `attach` refuse a host that isn't ASCII letters, digits, `.` and `-` (store IDNs as A-labels), as `urls::primary_host` already does.

### R5-3: Low. A tenant makes itself immune to maintenance mode

**Test:** `r5_3_a_tenant_makes_itself_immune_to_maintenance_with_a_trigger`. Every driver.

The maintenance state is three columns of the marker row, in the tenant's own database (`src/maintenance.rs:212-242`). A tenant with raw SQL creates a trigger on `tenant_provisioning` that sets `maintenance_since` back to `NULL` on every update. One statement on MySQL and SQLite, two on PostgreSQL; MySQL's backstop lets it through, since it names nothing outside the tenant's database.

`tenants:down --tenant=KEY` then exits 0. The process that ran it refuses the tenant, because it notes the state in memory (`note_locally`). Every other process reads the marker, at registration, at revalidation, or per request with `check_tenant_maintenance_per_request`, and finds the tenant up. The web servers and workers go on serving it. Without a trigger, tenant code still running in another process during the revalidation interval can do the same once, with one `UPDATE`.

Only the tenant itself is affected, hence Low. But "taken down while it's restored" and "suspended" are the feature's uses, and the tenant decides whether either happens.

**Direction.** Keep the state where the tenant can't write it: a central table keyed by tenant (read with the tenant's row, like the identity), or the tenant's row itself through the finder. Or say plainly in `docs/features/maintenance.md` that maintenance is a courtesy to a cooperating tenant, not a control over a hostile one.

### R5-4: Low. `tenants:migrate-fresh` brings a tenant out of maintenance

**Test:** `r5_4_migrate_fresh_brings_a_tenant_out_of_maintenance`. Every driver.

`fresh` (`src/commands.rs:512`) drops the database that holds the maintenance state and provisions a new one, and `provision` records the new marker's (empty) maintenance on the registration (`src/provisioning.rs:659-667`). A tenant that answered 503 before the command answers 200 straight after it: before `--seed` has run, and before the operator's `tenants:up`. Other processes follow at their next revalidation. A restore done by dropping and recreating the database by hand has the same effect.

**Direction.** Have `fresh` read the state before the drop and write it to the new marker before marking it ready; or, with R5-3's direction, keep it centrally.

### R5-5: Low. Tenant URLs on a host the tenant doesn't own

**Test:** `r5_5_tenant_urls_point_at_hosts_the_tenant_does_not_own`.

`urls::origin` checks a primary domain against the central domains and nothing else (`src/urls.rs:86-101`), and doesn't check the subdomain it builds at all (`:76-80`).

- With `portal.saas.test` among the central domains, the tenant `portal` (a valid key, not reserved by default) gets `https://portal.saas.test`: links mailed to that tenant's users lead to the central application.
- A tenant whose stored primary domain is `globex.saas.test` gets its links on tenant `globex`'s subdomain.

In both cases the application had to accept the key or the domain first. `SubdomainResolver` never resolves the central host to the tenant, so this is misdirected links (password resets, invitations, the impersonation link the docs suggest building with these helpers), not a tenant running on the central domain.

**Direction.** Refuse an origin whose host is a central domain, however it was built, and refuse a primary domain that is a subdomain of `tenant_url_domain` other than the tenant's own. `TenantDomain::attach` should refuse the latter too.

### R5-6: Low. Any code can mint an impersonation token for any tenant

**Test:** `r5_6_code_in_one_tenants_scope_mints_a_token_for_another_tenant`. Every driver.

`Impersonation::create` wraps its insert in `tenancy::central` (`src/impersonation.rs:205`), so it succeeds in any scope. Inside tenant A's scope the test creates a token for tenant B's user 1 and consumes it on B's host: `b@globex.test impersonated by tenant a's code`.

The docs and the doc comment say "call it from central code". Nothing enforces that, and nothing can tell an operator's request from a tenant's unless the application does. That is by design, and the brief asks the question, so here is the answer: **nothing stops tenant code from calling the central-side function.** A tenant handler that reaches `create` with a tenant or user it doesn't own (an "open as" feature for a tenant's own admins that takes the tenant from input, say) signs in to another tenant. It needs application code the docs tell you not to write, hence Low.

In single-database mode the token table is in the one database, so raw SQL in any tenant's request can also insert a row with a hash it chose. That mode is experimental and its guard isn't a boundary against raw SQL; I note it and didn't count it.

**Direction.** Refuse `create` inside a tenant scope (the caller can wrap it in `tenancy::central` deliberately), or at least inside the scope of a tenant other than the token's. And see the note on the docs page below.

### R5-8: Low. A tenant's MySQL password reaches query listeners in clear text

**Test:** `r5_8_mysql_a_tenants_database_password_reaches_query_listeners`. MySQL.

The password is encrypted in the table and hidden from `Debug`. It is also interpolated into `CREATE USER … IDENTIFIED BY '…'` (`src/mysql_users.rs:176-181`) and `ALTER USER … IDENTIFIED BY '…'` (`:244-250`), and the framework gives every statement's text to `laravel::db::listen` callbacks, whose documented example logs `query.sql`. The test registers such a listener, provisions a tenant and rotates its password: two statements carrying a live password are heard. An application that logs its queries logs every tenant's database password.

**Direction.** There's no hook to mark a statement as secret, and MySQL doesn't accept a placeholder there, so: create the account with `IDENTIFIED BY RANDOM PASSWORD` and read the generated password from the result set (which listeners don't see), or say on the MySQL page that query logging must exclude these statements.

### R5-9: Low. A tenant whose password can't be decrypted keeps its MySQL account

**Test:** `r5_9_mysql_a_tenant_whose_password_cannot_be_decrypted_keeps_its_account`. MySQL.

`mysql_users::drop` reads the tenant's credentials with `credentials()`, which decrypts the password (`src/mysql_users.rs:216-221`, `:109-127`), though dropping an account needs only its name. `drop_database` calls it after the database is dropped (`src/provisioning.rs:947-956`). When the row doesn't decrypt (the application key was replaced without `APP_PREVIOUS_KEYS`, or the row is damaged), `Tenants::deprovision` drops the database, then returns the decryption error. The account and its row stay. MySQL keeps a database-level grant when the database is dropped, so the account can open whatever is next created under that name.

It fails closed for the application (a later provision with the key fails the same way, until someone repairs the table by hand), and nobody is known to hold the old password, hence Low. It is the "user left behind after a failed deprovision" the brief asks about.

**Direction.** Read only `username` in `drop`. Drop the account before the database, or at least don't let its failure skip the rest.

## Per-tenant MySQL users: does it deserve "Supported"?

**Yes.** `sound_mysql_a_tenants_user_reaches_its_own_database_and_nothing_else` connects as a tenant's own MySQL user on a raw connection, with `sql_backstop` off and no package code in between, and runs against another tenant's database and the central one:

- qualified names in `SELECT`, `INSERT`, `UPDATE`, `DELETE`, in upper case, `USE`, `PREPARE`, `CREATE VIEW`, `CREATE TABLE … AS SELECT`, `RENAME TABLE`, `HANDLER`, `LOCK TABLES`, `SHOW TABLES FROM`, `SHOW CREATE`, `DROP` and `ALTER DATABASE`, `GRANT` to itself;
- a trigger and stored procedures with `SQL SECURITY DEFINER` and `INVOKER` that reach out (they're created, and refused when they run);
- a routine and a view with another account's `DEFINER`;
- `mysql.user`, `mysql.db`, four `performance_schema` tables, `sys.session`;
- `CREATE USER`, `ALTER USER`, `SHOW GRANTS FOR` and `DROP USER` on another tenant's account, `SET GLOBAL`, `SET PERSIST`, `CREATE DATABASE`, `FLUSH PRIVILEGES`, `SHOW BINARY LOGS`.

The server refused every one. `information_schema` showed it one prefixed schema (its own), no tables or columns of the others, no other account's sessions, grants or attributes; its privileges were `USAGE` and its own database. The two tenants' names were chosen so that one is the other read as a `LIKE` pattern (`…_1` and `…x1`): the grant's `_` is escaped, and it held.

`sound_mysql_tampered_credentials_fail_closed` covers the credentials table: two tenants' rows swapped (each is refused by the server, since the other's user has no grant on its database), a password that doesn't decrypt, a missing row (refused with `MySqlTenantUsers`, never the template's user), and rotation (both passwords work until `--discard-old`, then only the new one).

What the label should say:

- **With `mysql_tenant_users`: "Supported. The server enforces the boundary."** Add two things to the MySQL page under this heading: named locks are still server-wide, so one tenant can delay another's migrations (R4-16, already there under "Migrations"); and R5-8 and R5-9 until they're fixed.
- **Without it: what the README says now** is right: experimental, one shared user, the backstop is not a boundary.
- Turning the setting **on** for existing tenants refuses each tenant until `tenants:db-users` has run (tested for a tenant with no row). Turning it **off** again makes every tenant connection the template's user, silently, while the accounts and their rows stay; the page should say so. I read that path and didn't run it.

## Earlier fixes that no longer hold

| Earlier finding | Status |
|---|---|
| V-7 (an orphaned database reaches the next tenant with its key) | **Closed for an orphan nobody touched, on every path** (`sound_an_untampered_orphan_reaches_nobody`: requests, the job, both `resume_provisioning` modes, `provision`, and `tenants:migrate`, `create-database`, `mark-ready`, `down`, `up`, `seed`, `migrate-fresh` with and without `--seed`, each failing with "no database identity recorded" and storing nothing). **Open again for an orphan whose previous owner edited its marker: R5-1 and R5-2.** Unchanged for tenants that don't track identities, as documented |
| V-6 (a database being provisioned again is served inside the interval) | Holds for tenants that track identities: `tests/identity.rs` and `v6_…` pass on all three drivers. Unchanged for untracked tenants, as documented |
| R4-14 and the selector fix (compare security-relevant strings by bytes) | Hold where they were applied. **The same problem is open on `tenant_domains.domain`: R5-7** |
| R4-16 (one tenant holds another's migration lock) | Unchanged: mitigated by the timeout, not closed, and per-tenant users don't change it |

One change to earlier tests matters. `v6_…` and `v7_…` in `tests/review4_verify.rs` were un-ignored and rewritten to use a tenant that stores its identity, with a finder that writes it. That is fair: the fix is opt-in, and the docs say so. It means those two tests no longer say anything about the default (`Untracked`) tenant, for which both findings are exactly as they were.

Every other earlier finding's test passes on all three drivers in the full run below, with the new code in place. I did not re-run them with each new feature switched on, beyond what the branch's own suites do (`tests/mysql_users.rs` re-runs R4-7 with per-tenant users and no backstop; `tests/identity.rs` and `tests/default_tenant.rs` re-run V-6 and V-7 with identities).

## Unverified suspicions

No failing test for these.

1. **Timing tells whether a selector exists.** `consume` returns at once for an unknown selector and runs bcrypt for a known one (`src/impersonation.rs:351-358`). The selector alone opens nothing (the verifier is 48 random characters), so I didn't measure it. The two refusals are byte-identical in the response (tested).
2. **An impersonated session can do anything the user can**, including `Auth::update_password`, which needs no current password, after which the operator can sign in as a real, unmarked session. The package gives `is_impersonating`; whether sensitive actions check it is the application's choice. Read in the framework's guard; not run.
3. **A token made for an untracked tenant isn't bound to a database**, so it works on a database provisioned again under the key within its lifetime (60 seconds by default). By reading.
4. **The guard is `type_name::<U>()`.** Two user types whose type names are equal (the same path in two versions of a crate) would share tokens. By reading.
5. **A crash between `CREATE USER` and the insert of its row** leaves an account with a grant and no record of it; nothing lists accounts that have no row. `tenants:doctor` doesn't look. Not reproducible without killing the process.
6. **The token is in the consume URL's path**, so it's in access logs, and in the session's `previous_url` until the next page (the second is tested, in the sound test below). It's spent by then, unless consumption failed for a reason that doesn't spend it (another tenant's host, a tenant in maintenance), in which case a live token sits in a log for up to its lifetime. The logs weren't tested.
7. **A registered connection keeps its credentials and identity until it's revalidated.** After a credentials row is removed, a process that had the tenant registered goes on using it (seen while writing the tests). It's the tenant's own database either way.
8. **`maintenance_of` answers "not down" when the registration changed** between entering the scope and asking (`src/connections.rs:381-392`). A race; it fails open, for one request.
9. **A tenant changing its own MySQL account's password.** MySQL lets an account change its own password without a privilege. A tenant with raw SQL would lock the application out of its database until `tenants:db-users --rotate`, and hold credentials the application doesn't know; combined with R5-9 the account would outlive the tenant. Not run.
10. **PostgreSQL with `dblink` or `postgres_fdw`**, carried over from REVIEW-4-VERIFY: unchanged, still untested.

## Areas attacked and found sound

| Area | What was tried | Evidence |
|---|---|---|
| Impersonation, consume side | A token for A on B's host, on B's host with A's host in `X-Forwarded-Host`, on the central host with a forwarded tenant host; reuse on either tenant; a session planted before the sign-in (a guest's afterwards: the ID changes); the impersonated session replayed on B (refused by `BindSessionToTenant`); a tenant in maintenance (503, and the token isn't spent); wrong selector and wrong secret answer identically | `sound_a_token_works_once_on_its_own_tenants_host_and_nowhere_else` |
| Impersonation, the rest | Tampering, case-changed selectors, expiry, two consumptions racing, another guard, a user that doesn't exist, a stored redirect altered to `//host`, single-database mode with another tenant's user ID | `tests/impersonation.rs` (the author's; read and run on all three drivers). `check_redirect` read against scheme-relative, backslash, encoded and control-character forms |
| Redirects | `Redirect::to` gets only a path that starts with one `/`; the token's stored path is checked again at consumption | reading, and the unit test in `src/impersonation.rs` |
| MySQL per-tenant users | See the section above | two `sound_mysql_*` tests |
| Database identity | An untouched orphan on every path; a tenant whose drop failed; a tenant that copies another's identity into its own marker (it reaches only its own database, with its real row or a forged one) | `sound_an_untampered_orphan_reaches_nobody`, `sound_a_tenant_whose_drop_failed_…`, `sound_copying_another_tenants_identity_…` |
| The PostgreSQL drop retry | The state after every retry fails: the identity is already cleared, so the tenant is refused on requests, `resume_provisioning`, `provision`, `tenants:migrate`, `migrate-fresh` and `seed`; a second deprovision drops it; provisioning then makes a new, empty database. `retry_while_in_use` retries only SQLSTATE 55006 and the "terminate" form of 42501, five attempts | `sound_a_tenant_whose_drop_failed_…` (the failed drop is simulated by its resulting state), the unit tests in `src/database/postgres.rs`, reading. `tests/drop_retry.rs` needs a second role and skips on this machine |
| Storage paths | 17 paths that climb, are absolute, hold `.`/empty segments, backslashes, NUL or control characters, through `get`, `put`, `delete`, `url`, `copy`, `move_to`, `delete_directory`, `files` and `storage::path`: all refused. Encoded and look-alike separators (`%2e%2e`, `..%2f`, fullwidth dots, U+2215) are file names inside the prefix, and `url()` encodes `%` again. Listings are relative and the tenant's own. A disk carried to another scope or out of one is refused | `sound_no_path_leaves_a_tenants_storage_prefix` |
| Storage prefixes | `acme`, `acme2`, `acme-x`, `acme_x`: purging one leaves the others, through `delete_all` and through a real deprovision. The framework's bucket driver lists and deletes with a trailing `/` (`storage/bucket.rs`), read, not run | the same test, `sound_the_deprovision_purge_deletes_one_tenants_files_only` |
| Symlinks on a local disk | One leaving the disk's root isn't followed (the framework opens paths through `cap-std`). Listings skip links; the purge removes links, not targets. **One pointing at another tenant's directory inside the same disk is followed.** The package never creates links and the disk API can't, so this needs write access to the disk's directory; recorded, not counted | `documents_symlinks_inside_a_tenants_prefix` |
| Maintenance | Refused before the handler on every request; another tenant unaffected; console commands and `tenancy::run` still reach it, as documented | `sound_a_tenant_in_maintenance_is_refused_until_it_is_brought_up`, `tests/maintenance.rs` |
| `tenants:migrate-fresh` and `tenants:seed` | Without `--force`; outside `local` and `testing` without `--production`; single-database mode; the central database; an orphan (with and without `--seed`: nothing dropped, nothing seeded) | `tests/seed_and_fresh.rs`, `sound_an_untampered_orphan_reaches_nobody`. The template database goes through the same `protected::refuse`; read, not run separately |
| Tenant URLs | 18 primary domains carrying a scheme, user, port, path, query, fragment, space, non-ASCII, CR LF, an IPv6 literal, or a central domain in other spellings: refused. Reserved and invalid keys: refused. Ten paths that would name another host: refused. The scheme comes from configuration only, never from a request header | `sound_tenant_data_cannot_bend_a_tenant_url` |
| String equality elsewhere | Tenant keys: validated to `[a-z0-9_-]` before every lookup, so no two valid keys are equal under any collation, and `tenant_finder!` compares by bytes. `tenant_database_users.tenant_key` and `.username`: default collation, but only validated keys and lower-case random names are ever written or looked up. Selector: binary, and compared again in Rust. Token `tenant_key` and `guard`: compared in Rust. Marker and maintenance rows: `id = 1`. SQLite compares by bytes by default. The gap is the domain column: R5-7 | reading |

## Not tested, and why

- **A real failed `DROP DATABASE` on PostgreSQL.** It needs a session of another role, and the rules allow one role. I tested the state it leaves.
- **Two real processes.** Other processes are modelled by what they would read (the marker) or by forgetting this process's registration.
- **S3 and Laravel Cloud disks.** No bucket; I read the driver's prefix handling.
- **A case-sensitive file system, Windows, MariaDB, MySQL 8.4, `lower_case_table_names` 0 or 1.** Only this machine's servers, and nothing was installed.
- **Switching `mysql_tenant_users` off again**, and **an `APP_KEY` rotation with `APP_PREVIOUS_KEYS`.** Read only.
- **Timing of the two token refusals.** See suspicion 1.
- **Redis.** Not in this diff; the suite's Redis tests ran with `TENANCY_TEST_REDIS_URL` and passed.
- **The example application's own tests and `smoke.sh`.** Its `.env` points at the developer's own databases.

## The new docs pages

| Page | Honest? |
|---|---|
| `features/impersonation.md` | Accurate about the mechanism. **It doesn't say who decides when impersonation is allowed.** It says "central code creates a token" and shows an admin panel's handler; it never says that the package performs no authorisation at all, that `create` works from any scope for any tenant (R5-6), or that the application must check the operator before calling it. It also says nothing about what an impersonated session should be barred from (changing the password or email, minting further tokens): `is_impersonating` is offered for a banner, not as a guard. Both should be stated in a section of their own. "Don't log it" should mention the consume URL in access logs |
| `database/database-identity.md` | Two sentences are wrong: "With none stored, a database that is already ready is refused" (R5-2), and the reasoning that a half-provisioned database is "most likely this tenant's own earlier attempt" without saying its owner can fake that state (R5-1). "It can make itself unreachable, but it can't make another database pass as its own" is true and tested; add that it can make its own database pass to the next holder of its key |
| `database/mysql.md`, per-tenant users | The central claim is true as tested. Missing: R5-8, R5-9, named locks under this heading, and what turning the setting off does |
| `features/storage.md` | Accurate. Worth one sentence on symlinks inside a local disk |
| `features/maintenance.md` | Accurate about requests, jobs, commands and the interval. It presents maintenance as taking a tenant offline; it should say the state is kept where the tenant can change it (R5-3) and that `tenants:migrate-fresh` clears it (R5-4) |
| `database/seeding-and-fresh.md` | Accurate; each refusal it lists is tested |
| `features/tenant-urls.md` | Accurate as far as it goes; "refused when it's … a central domain" covers the primary domain only (R5-5) |
| `project/known-limits.md` | "Such a database never served a request" is not true (R5-1) |
| `project/security-reviews.md` | Says beta.4 hasn't been reviewed. Update it |

## Quality bar with `tests/review5.rs` added

Run after the last change to `tests/review5.rs`, on each driver, with `TENANCY_TEST_REDIS_URL` set:

| Check | Result |
|---|---|
| `cargo fmt --check` | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | clean |
| `cargo clippy --lib --no-default-features --features "<driver>,testing,default-tenant" -- -D warnings`, each driver | clean |
| `cargo test --all-features` on SQLite | 458 passed, 0 failed, 13 ignored |
| `cargo test --all-features` on MySQL | 458 passed, 0 failed, 13 ignored |
| `cargo test --all-features` on PostgreSQL | 458 passed, 0 failed, 13 ignored |
| `cargo test --doc --all-features` | 95 passed |
| `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features` | clean |

The 13 ignored tests are this review's nine findings and the four that were ignored before (F12, R3-2 twice, F13). Run with `--ignored`, `r5_1` to `r5_6` fail on all three drivers and `r5_7` to `r5_9` fail on MySQL and pass on the other two, as the summary table says. `tests/review5.rs` adds 11 passing tests (10 `sound_*`, 1 `documents_*`); the two `sound_mysql_*` tests return early off MySQL.

## Databases on this machine

Everything ran as the `tenancy_test` role and user, as the brief's rules require.

- **PostgreSQL.** Listed before the first run and after the last. No `tenancy_test_*` database existed before or remains after. The example application's databases are as they were. Ten databases belonging to an unrelated project appeared between the two listings; none carries the test prefix, and I neither investigated nor touched them.
- **MySQL.** The two listings of databases are identical (the test user sees none of its own left). The accounts visible to the test user (`information_schema.USER_ATTRIBUTES`) are the same two before and after: **no `tenancy_test_u*` account remains.** Twice during the review a test of mine failed before it deprovisioned, leaving two such accounts each time; the suite's sweep dropped them at the start of the next run, and the final listing confirms it.
- **SQLite and storage.** Only inside each test process's own temporary directory. The "outside" targets of the traversal and symlink tests are directories inside that same temporary directory.
- **Redis.** Used only by the suite's own Redis tests, in database 15. A scan for `tenancy_test_*` afterwards found no keys.
- Nothing was installed or started.

## Would I publish 0.1.0-beta.4?

- **PostgreSQL, database per tenant: yes**, as supported. Fix or document R5-1 and R5-2 first.
- **PostgreSQL, single database: yes**, as experimental.
- **MySQL, database per tenant with `mysql_tenant_users`: yes**, as supported. The server held against everything I tried. Fix R5-7 before recommending the built-in domains table on MySQL, and fix or document R5-1, R5-2, R5-8 and R5-9.
- **MySQL, database per tenant without them: yes**, as experimental, as labelled.
- **MySQL, single database: yes**, as experimental, with R5-7 fixed or stated.
- **SQLite, database per tenant: yes**, as experimental, as labelled. R5-1 and R5-2 apply.
- **SQLite, single database: yes**, as experimental.

In every case: add the paragraph on who authorises impersonation to its docs page before publishing.
