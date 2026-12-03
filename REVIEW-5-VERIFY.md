# Verification of the REVIEW-5 fixes

2nd December 2026. Branch `beta-4` at `1db0e58`, compared with `review-5` at `d743173` (the state REVIEW-5 reviewed, plus its tests). `laravel-rust` 0.1.4, PostgreSQL 18.6, MySQL 9.7.4 (`lower_case_table_names=2`), SQLite as bundled by SQLx 0.9.1.

This is a check of the fixes, not a new review. Nothing under `src/` was changed. New tests are at the end of `tests/review5.rs`, under "Verification of the fixes".

## Verdict

| Driver | Mode | Label in the docs | Publish 0.1.0-beta.4? |
|---|---|---|---|
| PostgreSQL | Database per tenant | Supported | **Yes.** Every orphan and tampered-marker attack I tried is refused |
| PostgreSQL | Single database | Experimental | **Yes, as labelled** |
| MySQL | Database per tenant, with `mysql_tenant_users` | Supported | **Not yet: fix V5-2 first.** The fix for R5-8 made rotation able to leave a tenant's account with an empty password. It is a small fix |
| MySQL | Database per tenant, without them | Experimental | **Yes, as labelled** |
| MySQL | Single database | Experimental | **Yes, as labelled.** R5-7 is closed |
| SQLite | Database per tenant | Experimental | **Yes, as labelled** |
| SQLite | Single database | Experimental | **Yes, as labelled** |

Of the nine findings, eight are closed and one (R5-3) is open by design and documented. There is **one new finding, V5-2 (medium, MySQL with per-tenant users)**, introduced by the fix for R5-8, and one documented limit I confirmed with a test (V5-1, low).

## How to run

```bash
# SQLite
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review5 -- --include-ignored
# MySQL
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://USER@HOST:3306/information_schema \
  cargo test --all-features --test review5 -- --include-ignored
# PostgreSQL
TENANCY_TEST_DATABASE_URL=postgres://USER@HOST:5432/postgres \
  cargo test --all-features --test review5 -- --include-ignored
```

With `--include-ignored`, three tests fail and the rest pass: `r5_3` and `v5_1` on every driver (both documented limits), and `v5_2` on MySQL.

## The nine findings

| ID | Was | Now | PostgreSQL | MySQL | SQLite | Evidence |
|---|---|---|---|---|---|---|
| R5-1 | Medium | **Closed** | passes | passes | passes | `r5_1`, `fixed_no_marker_gets_an_orphan_adopted`, `fixed_a_run_that_stops_part_way_is_finished_only_by_its_own_tenant` |
| R5-2 | Medium | **Closed** | passes | passes | passes | `r5_2`, and the same two |
| R5-3 | Low | **Open by design, documented** | fails | fails | fails | `r5_3` still fails. The maintenance page and known limits now say that maintenance and readiness don't bind a tenant with raw SQL, and to suspend one centrally. That is accurate |
| R5-4 | Low | **Closed** | passes | passes | passes | `r5_4`. The state is read before the drop and written to the new marker before migrating (`src/commands.rs:513-556`) |
| R5-5 | Low | **Closed** | passes | passes | passes | `r5_5`, `fixed_tenant_urls_stay_on_the_tenants_hosts_in_every_spelling` |
| R5-6 | Low | **Closed** as a guard against mistakes | passes | passes | passes | `r5_6`, `documents_impersonation_is_minted_only_where_code_says_central` |
| R5-7 | Medium | **Closed** | passes | passes | passes | `r5_7`, `fixed_one_host_is_one_tenant_however_it_is_spelled`, `fixed_mysql_a_loose_collation_resolves_no_lookalike`, `fixed_a_finder_that_answers_with_another_tenant_runs_nothing` |
| R5-8 | Low | **Closed**, and its fix introduced V5-2 | n/a | passes | n/a | `r5_8`, `fixed_mysql_generated_passwords_reach_only_the_credentials_table` |
| R5-9 | Low | **Closed** | n/a | passes | n/a | `r5_9`. `drop` reads only the user name (`src/mysql_users.rs:314`); a failure is reported in `DeprovisionReport::mysql_user_left` and listed by `tenants:doctor` |

## New finding

### V5-2. Rotating a tenant's MySQL password again in one process can leave its account with no password

**Medium. MySQL with `mysql_tenant_users`. Introduced by the fix for R5-8.** Test: `v5_2_mysql_rotating_again_in_one_process_leaves_an_account_without_a_password` (fails on MySQL; returns early on PostgreSQL and SQLite).

`generated_password` (`src/mysql_users.rs:221-222`) runs its statement with `select()`, which prepares it and caches the prepared statement on the connection. For rotation the statement is `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD` (`src/mysql_users.rs:343`), and its text is the same every time one tenant is rotated. On the server I tested, MySQL 9.7.4, executing that one prepared statement repeatedly goes wrong:

| Execution on one connection | What the server does |
|---|---|
| 1st, 2nd | Correct |
| 3rd | Reports success and returns a password the account doesn't accept |
| 4th | Fails with error 1396, and the account now accepts a login with **no password** |

This is the server's behaviour, not SQLx's: `PREPARE s FROM "ALTER USER … RANDOM PASSWORD RETAIN CURRENT PASSWORD"` followed by four `EXECUTE s` in the `mysql` client does the same. A statement prepared afresh each time, or sent as text, was correct every time (forty in a row), and so was the statement without `RETAIN CURRENT PASSWORD` (three hundred in a row).

Through the package, in one process:

- the third `tenants:db-users --rotate` for a tenant exits 0 and stores a password that doesn't work, so the tenant can't open a new connection;
- the fourth exits 1 with "Operation ALTER USER failed", and the tenant's account, with its grant on the tenant's database, is open to anyone who can reach the server from a host the account's host pattern allows. Nothing says so. Later rotations fail with "Empty password can not be retained".

**Who is affected.** `tenants:db-users --rotate` run from a shell is a new process each time, prepares the statement once, and is not affected; nor is rotating many tenants in one run (each account is a different statement). It takes one process rotating the same tenant three or more times on the same central connection: a long-running process that calls the command (a scheduler or an admin action that runs it in-process), or a test suite. I rate it medium because of that condition; the outcome when it happens is a tenant database with no password on it.

I could only test MySQL 9.7.4. The docs say CI runs 8.4; I don't know whether 8.4 behaves the same.

**Fix direction.** Don't reuse a prepared statement for these: send them without the statement cache (a non-persistent query, or the text protocol if the result row can still be read). Then, before storing a generated password, log in with it once, and treat a failed `ALTER USER` as "the account's state is unknown": set a fresh password again rather than leaving it. A test that rotates one tenant five times in one process and tries an empty password after each would have caught it.

## A documented limit, confirmed

### V5-1. Two provisioning runs for one tenant can leave it refused by its own identity

**Low. Every driver, database-per-tenant mode, tenants that track identities.** Test: `v5_1_two_provisioning_runs_leave_a_tenant_refused_by_its_own_identity` (fails on all three).

The identity is stored by a plain write before the database is created (`src/provisioning.rs:590`), and a run that loses the race leaves the row alone (`src/provisioning.rs:595`). If the loser's store lands after the winner has created the database, written its marker and stored its identity a second time, the row holds an identity no database carries. The tenant is ready and is refused with `DatabaseIdentityMismatch` on every path, `tenants:record-identity` included.

It fails closed: nobody else gets in. The window is narrow (the loser's one central write must take longer than the winner's whole create-and-mark), and the test holds that write open to force the order. Known limits already says this can happen. It doesn't say how to recover: drop the new database and provision again, or put the marker's identity on the row by hand. A compare-and-set in `store_database_identity` (store only if the row still holds what this run read) would close it.

## R5-1 and R5-2 in detail

**Adoption.** Seven markers a departing tenant can leave (`provisioning`; identity `NULL`; both; another well-formed identity; an empty identity; no marker row; no marker table), each tried against a new tenant with no identity stored and against one that stores an identity of its own, through sixteen paths: a request, `resume_provisioning` (both `IfReady`), `Tenants::provision`, the `ProvisionTenant` job, `testing::with_tenant_database`, `testing::as_tenant`, and `tenants:migrate`, `create-database`, `create-database --migrate`, `mark-ready`, `down`, `up`, `seed`, `migrate-fresh` and `migrate-fresh --seed`. Every one refused on every driver, nothing was stored on the row, and the old data was neither read nor changed.

**`tenants:record-identity`.** It is the one path that adopts.

- What stops a mistake: it needs `--tenant=KEY` or `--all` and refuses both together; it refuses a database that isn't ready (so R5-1's database is not adopted even by an operator) and a marker whose identity is malformed; a tenant that already stores an identity is only checked.
- What it tells the operator before it acts: **nothing.** There is no confirmation and no dry run. Afterwards it prints "recorded …'s identity", the same line whether the marker carried an identity or had none and was given one (`documents_record_identity_adopts_any_ready_database_without_asking`). A ready marker with no identity is normal once, on upgrade, and suspicious ever after: it is exactly what R5-2's database looks like.
- `--all` adopts every ready database under a tracked tenant's name whose row stores none. The docs say to run it once after upgrading, after `tenants:doctor`, and not again. That is honest. `tenants:doctor` lists such tenants but can't tell a tenant's own database from an orphan under a retaken key; nothing can.

Not a finding. I would add a `--dry-run` that lists what would be adopted, and say in the output when a marker had no identity.

**Crash windows.**

| The run stopped after | State left | The tenant finishes by | Anyone else |
|---|---|---|---|
| Storing the identity | Row has an identity, no database | Provisioning again: a new identity, a new database | No. A database made under the name can't carry an identity that exists only on the row |
| Creating the database | Database with no marker (or a marker table with no row) | `deprovision`, then `provision`. Every path that continues refuses it, with the identity stored or without | No |
| Writing the marker | Marker says `provisioning` with the stored identity | `resume_provisioning`; requests get `TenantNotReady` until then | No: a row without that identity is refused |

The second row is a cost of the fix: before, such a run could be resumed. It is in known limits.

**Can a tenant learn an identity?** Another tenant's: not through the package. It is in that tenant's row and that tenant's marker, and in no error message, log line or console output I found. A tenant that can read the central database or other tenants' databases (MySQL without per-tenant users) can read it, and gains nothing: which database a key reaches never depends on the identity (`sound_copying_another_tenants_identity_reaches_only_your_own_database`). Its own next one: it is made only when no database exists under the name, from `std::hash::RandomState` (SipHash with per-process random keys) over a counter, the time and the process ID (`src/provisioning.rs:143`). I can't predict it, but `RandomState` isn't documented as a cryptographic generator; `laravel::str::random` is already used elsewhere in the package and would be the plainer choice.

## R5-7 in detail

- **At attach.** Capitals, a trailing dot, a port and padding all normalise to one row. Refused: non-ASCII letters (accented, full-width, the Kelvin sign), a zero-width space, an ideographic full stop, `_`, `/`, `@`, `%`, a space, an IPv6 literal. Punycode is accepted as it is. Another tenant's subdomain of a central domain is refused in every spelling.
- **At lookup.** Every spelling of an attached host resolves to its one tenant. Rows planted around `attach` with each refused string resolve for nobody and take nothing from the real host. The column is `utf8mb4_bin` on MySQL and `C` on PostgreSQL, and kept its unique index.
- **A loose collation.** With the column put back to `utf8mb4_0900_ai_ci` and a look-alike row planted, the database says the two hosts are equal and `find_domain` still resolves neither spelling.
- **`FinderReturnedOtherTenant`.** With a finder that answers `KEY-x` with tenant `KEY`: refused by a request, the `ProvisionTenant` job, and `tenants:migrate`, `create-database`, `create-database --migrate`, `mark-ready`, `record-identity`, `down`, `up`, `seed`, `migrate-fresh` and `drop-database`; no database was created under either key.
- **Lookups the audit missed: none.** Every `find` by key goes through `find_exact` (`src/resolvers.rs:752`): the middleware, both job paths, and `Tenants::find` through `Directory`. The credentials table checks the row's key and compares by bytes; the impersonation selector already did.

One nit, not a finding (`documents_attach_stores_hosts_with_empty_labels`): `attach` strips one trailing dot, so `acme.test..` is stored as `acme.test.`, and hosts with empty labels or a leading `-` are stored too. None resolves for a real host, and a central domain written that way is still refused.

## R5-8 in detail

`fixed_mysql_generated_passwords_reach_only_the_credentials_table`, on MySQL:

- A listener and a `before_executing` hook, given every statement's text and bindings on every connection, never saw a password: at create, at rotation, or at a rotation that failed after the server had changed the password. The commands print none. The only binding that carries one is the ciphertext.
- A rotation that fails between the `ALTER USER` and storing the result leaves the tenant working on the password it has stored (the retained one).
- A password of every printable ASCII character plus `%4f%00%2F+%` reaches the server exactly through the package's URL: the tenant connects.
- With the account locked, and with a wrong password stored, the error and its debug output carry no password, encoded or not, and no URL.
- Three hundred passwords from this server's generator used 83 characters, `%`, `@`, `:`, `/`, `;`, `+` and `&` among them, all printable ASCII and never under 20 long. So the percent-encoding is needed, and it is right.

The rotation window where both passwords work is as documented (`sound_mysql_tampered_credentials_fail_closed`), subject to V5-2.

## The changed tests

| Test | Change | View |
|---|---|---|
| `r5_1`, `r5_2`, `r5_4`, `r5_5`, `r5_6`, `r5_8`, `r5_9` | `#[ignore]` removed, nothing else | **Fair.** The assertions are the ones I wrote |
| `r5_3` | Ignore reason now says "documented, not fixed" | **Fair.** It still fails, and the docs say why |
| `r5_7` | `#[ignore]` removed. `attach(lookalike)` now must be refused with the punycode message, and the look-alike row is then inserted with the model directly before the original assertions run | **Fair, and stronger than mine.** The original would panic on the refusal, so it had to change. Planting the row keeps the original property under test (the real host doesn't resolve to the look-alike's tenant, and its owner can attach it) against the second layer. What it doesn't cover is `find_domain`'s own check, since the migrated column no longer calls the two equal; `fixed_mysql_a_loose_collation_resolves_no_lookalike` adds that |

None is a weakening.

## Docs

The impersonation page now says the package performs no authorisation and that the application decides who may impersonate whom, which was my one docs request. The identity, maintenance, MySQL, custom-domains and known-limits pages match what the code does, with one exception: the MySQL page's description of `--rotate` is true only for the first two rotations a process makes for a tenant (V5-2).

## Not tested

- V5-2 on any MySQL but 9.7.4.
- A real failed `CREATE DATABASE` after the identity was stored (`owner.restore`, `src/provisioning.rs:603`): read, not run.
- Log output. I checked errors, console output, listeners and hooks, and read the code for `tracing` calls: none logs a password, a URL or an identity.
- `tests/drop_retry.rs` still skips here (no second PostgreSQL role).

## Quality bar

With the tests added, on each of SQLite, MySQL and PostgreSQL: `cargo test --all-features` gives 485 passed, 0 failed, 7 ignored. The seven are `r5_3`, `v5_1`, `v5_2` and the four that were ignored before REVIEW-5.

`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, clippy on the library with each driver feature alone, `cargo doc` with warnings as errors, and the doc tests (95 passed) are clean.

## Databases

Listed before the first run and after the last. PostgreSQL: the same databases before and after, no test database left, and the example application's databases untouched. MySQL: the same databases and the same accounts before and after; **no per-tenant test account remains**. Redis: no test keys. Nothing was installed or started.

The MySQL experiments for V5-2 outside the test suite used one probe account with the test accounts' prefix, created and dropped by the test user.
