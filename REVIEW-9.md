# Ninth security review: tenant-aware workflows (0.2.0-beta.6)

Reviewed 5th December 2026: PR #24, branch `workflows-tenancy` at `d951d0b`, against `origin/main`. Independent of the code's author. Nothing under `src/` was changed. The only files added are `tests/review9.rs` and this document, on branch `review-9`.

`laravel-rust` 0.2.0 (`laravel-rust-workflow` 0.2.0), PostgreSQL 18.6, MySQL 9.7.4 (server collation `utf8mb4_0900_ai_ci`, strict mode), SQLite as bundled by SQLx, on macOS.

## Verdict

**There are no high findings.** Seven findings: three medium, four low.

Inside a tenant scope, the store does what it says. I could not make one tenant start, resume, read, cancel, retry or block another tenant's run from tenant code that holds its scope, on any of the three databases, and I could not boot an application with an unwrapped default store. Nothing found is a regression from 0.2.0-beta.5: every finding is a place where the old behaviour survives, not a new hole.

**Release: not as written. Fix or reword three things first, then publish.**

1. **R9-1** (single-database mode). The CHANGELOG's Security note says a start or resume that lost its tenant scope "is refused rather than filed as central". In single-database mode it is filed as central in three ordinary code shapes, silently, and tenants then share one namespace again. Either refuse it there without the log label, or say plainly that single-database mode files such runs as central.
2. **R9-2**. The note and the docs say a tenant's framework-built link "answers `404`" and "fails closed rather than resume anything". It resumes a central run that waits on the same token. Every link sent before the upgrade is such a link. Fix it or reword it.
3. **R9-3** (PostgreSQL and MySQL). An attribute value over 255 characters, which is tenant data in most applications, leaves or turns a tenant's run into a run of no tenant. This one needs a fix, not words.

The four low findings can ship as known limits if the docs say so.

Not checked, so not part of this verdict: the docs site build (`scripts/docs-check.sh`, which needs an `npm` install I didn't make), and the rest of the test suite beyond `tests/workflows.rs`. Run both before calling the release ready.

## How to run

```bash
# Findings: each fails today on the drivers named in the table below
TENANCY_TEST_DATABASE_URL=postgres://USER@HOST:5432/postgres \
  cargo test --all-features --test review9 -- --ignored --test-threads=1 --nocapture
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://USER@HOST:3306/information_schema \
  cargo test --all-features --test review9 -- --ignored --test-threads=1 --nocapture
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review9 -- --ignored --test-threads=1 --nocapture

# Attacks that were refused (pass, and run with the suite)
cargo test --all-features --test review9
```

Each `r9_*` test asserts the behaviour the docs promise, so it fails until its finding is fixed. Each prints a line starting `R9-n:` with what happened. On a driver where the attack doesn't exist, the test returns early and passes.

## Summary

Where each finding's test fails, as run on this machine:

| ID | Severity | Finding | Mode | PostgreSQL | MySQL | SQLite |
|---|---|---|---|---|---|---|
| R9-1 | Medium | A start or resume that lost its scope is filed as central once the `tenant` log label is gone; two tenants then meet in the central segment | Single | **fails** (3 tests) | **fails** | **fails** |
| R9-2 | Medium | A tenant's link built with the framework's helper, which is every link sent before the upgrade, resumes a central run on the same token | Both | **fails** | **fails** | **fails** |
| R9-3 | Medium | A failed attribute write leaves a tenant's run with no segment: it escapes maintenance and deprovisioning, and shares unprefixed tokens with other tenants' such runs | Both | **fails** (2 tests) | **fails** | sound |
| R9-4 | Low | Where the scope was lost, `find` and `cancel` aren't refused as `start` and `resume` are: an unwrapped step cancels any tenant's run | Both | fails | fails | fails |
| R9-5 | Low | A tenant resumes a run from before the store when that run's token happens to read `tenant:{key}:…` | Both | fails | fails | fails |
| R9-6 | Low | Maintenance is checked when a run is claimed, not before each step | Database | fails | fails | fails |
| R9-7 | Low | A waiting run outlives its tenant, and a new tenant with the same key reads and resumes it | Single | fails | fails | fails |

R9-1 was run in single-database mode; in database-per-tenant mode a second check refuses all three shapes (`holds_database_per_tenant_mode_refuses_every_lost_scope_shape`). R9-2 to R9-6 were run in database-per-tenant mode; R9-2 to R9-5 are the same code in single-database mode, which I read and did not run. R9-7 was run in single-database mode; its database-per-tenant variant is described, not run.

## Findings

### R9-1: Medium. A lost scope is filed as central when the log label is gone

**Tests:** `r9_1_a_tenant_scope_inside_a_central_transaction_is_filed_as_central_and_crosses_tenants`, `r9_1_b_a_start_inside_a_transaction_is_filed_as_central_when_another_scope_ended_first`, `r9_1_c_a_spawned_task_that_outlives_its_scope_starts_a_central_run`. Single-database mode, every driver.

`caller()` (`src/workflows.rs:312-321`) decides the segment of a start or resume. With no tenant scope it answers `central`, unless `scope_lost()` (`:333-336`) sees the context's `tenant` log label, in which case it refuses with `WorkflowScopeLost`. The label is the only signal. `src/tenancy.rs` documents that label as unreliable ("shows whichever scope wrote last", "never use it to decide what data to touch"), and the Workflows page admits it "is a heuristic", but only names the false refusals. It also misses. The label belongs to the request's shared context and is restored by whichever scope ends, so it is gone in each of these:

- **(a) The tenant scope was entered inside a transaction that central code opened.** A central webhook, a signup or a command opens `db::transaction`, enters the tenant with `tenancy::run`, and starts or resumes. The framework defers both to the commit. By then the scope has ended and taken the label with it.
- **(b) Another tenant's scope ended on the same context first.** This is `Tenants::run_each_concurrent`. globex's scope starts, acme's starts, globex's ends and writes the label back to nothing. acme then does exactly what the docs say is refused, a start inside `db::transaction` inside its own scope, and it isn't refused.
- **(c) A task spawned with `laravel::task::spawn` outlived its scope.** The handler returns, the scope ends, the label goes, and the task's start is filed as central. The docs say "the same refusal catches a start or resume from a task spawned without `tenancy::spawn`".

In all three the start returns `Ok`, and the run carries `tenancy.segment = central`. What follows is the behaviour this release exists to remove, for those runs:

- Their tokens and unique keys are `central:…` for every tenant. In (a) the test starts acme's `expenses.42.decision` run this way, then resumes `expenses.42.decision` from globex in the same shape. Output: `started=Ok(..) resumed=Ok(Pending) central runs=1 seen=[("r9_1_acme_…", "decided: from globex", Some("r9_1_acme_…"))]`. **globex's value decided acme's expense, and acme's step wrote it inside acme's scope.**
- A second tenant's `.unique("expenses.42")` returns `Started::Pending` and then never starts, with no error: the deferred start finds the first tenant's run and drops the result.
- The run's own tenant can't see, resume or cancel it (it looks for `tenant:acme:…`), it isn't held in maintenance, and deprovisioning doesn't delete it.

By the same mechanism, though I didn't run it, a tenant's run whose *stored* context has no label (started under (b)) isn't refused when an unwrapped step of it starts or resumes.

Why medium and not high: it needs single-database mode and one of these code shapes, and the docs tell you to avoid each of them (start and resume outside transactions, spawn with `tenancy::spawn`). Why not low: the docs and the CHANGELOG promise a refusal if you don't, so nobody will look for it, and (b) and (c) are ordinary code. In database-per-tenant mode all three are refused by a different check (`TenantConnectionWithoutTenant`: the deferred work still holds the tenant's connection). With the label check disabled, `a_start_or_resume_that_lost_its_tenant_fails` still passes there, so that mode never depended on the label.

### R9-2: Medium. A tenant's framework-built link resumes a central run

**Test:** `r9_2_a_tenants_framework_link_resumes_a_central_run`. Every driver.

The framework's `/_workflow/resume` is on every host with no middleware. The store treats a request there as central code, so its token becomes `central:{token}`. The docs conclude that a tenant's link built with `workflow::resume_url` "finds no run there and answers `404`, so it fails closed rather than resume anything". That holds only while no central run waits on the same token.

The test: a central run waits on `invoices.7.paid` (the platform billing its tenants). acme, which bills its own customers with the same workflow shape, builds a link for *its* invoice 7 with the framework's helper. A GET of that link answers `202`, and the central run completes with `"paid, says acme's link"`.

Who holds such links: until this release the framework's helpers were the only way to build one, so **every resume and webhook link sent before the upgrade** now points at the central segment, for as long as its signature is valid (forever, unless it was given an expiry). A webhook link is worse than a resume link, because its holder chooses the body. So after the upgrade, a tenant's customer holding an old callback URL for `invoices.7.paid` can post any JSON into the platform's own run for that token. Before the upgrade the same link reached whichever run owned the token; what's left is the tenant-to-central direction, and the docs say it's closed.

It needs a central workflow and a tenant workflow that share a token name, which is likely exactly where the same workflow is used at both levels.

### R9-3: Medium. A failed attribute write leaves a run with no tenant

**Tests:** `r9_3_a_failed_attribute_write_leaves_a_tenants_run_with_no_segment`, `r9_3_b_a_failed_set_attribute_strips_a_running_runs_segment`. PostgreSQL and MySQL. SQLite doesn't enforce the column's length; the tests return early there.

A run's segment exists only as a row in `workflow_attributes`. The framework writes that table in a statement of its own, after the run exists, and `workflow_attributes.value` is `VARCHAR(255)`. The store stamps the segment into the same map as the application's attributes (`src/workflows.rs:451-454`, `:534-545`), so one bad attribute takes the segment down with it:

- **At start.** `.attribute("customer", name)` with a 300-character name: the framework inserts the run, claims its tokens, then fails on the attributes insert. `start()` returns the error, but the run row stays, pending, with no attributes. The scheduled `workflow:recover` queues it and it advances. Test output on PostgreSQL: both tenants' starts fail with `value too long for type character varying(255)`, `runs with no segment=2`, and after `workflow:recover` the wait table holds the **unprefixed** token `expenses.4.decision`.
- **During a run.** `run.set_attribute("customer", long)`: the framework deletes all the run's attributes, then fails to insert the new set. Test output: `runs with no segment=1`. The worker that ran it still remembers the segment in memory; every other process, and that one after a restart, sees a run of no tenant.
- **On MySQL, by name.** The primary key `(run_id, name)` uses a case-insensitive collation, so an application attribute named `Tenant` collides with the store's own `tenant`: `Duplicate entry '…-tenant' for key 'workflow_attributes.PRIMARY'`, and the same orphan.

To the store such a run is "from before the store" (`Segment::Unsegmented`), so:

- its tenant can't see or cancel it, it isn't held while the tenant is down, it isn't cancelled when the tenant is gone, and deprovisioning doesn't find it, so its input outlives the tenant;
- its waits use unprefixed tokens, one namespace for every tenant. In the test, globex's orphan fails with "waits for the token `expenses.4.decision`, which the unfinished run `01a2…` owns": acme's orphan blocked globex's run, and the error handed globex acme's run ID.

The failed write is the framework's, and without this package it also leaves a run behind. But the tenant boundary now rests on that write, and the value that breaks it is usually tenant data.

### R9-4: Low. A lost scope refuses `start` and `resume`, but not `find` and `cancel`

**Test:** `r9_4_an_unwrapped_step_finds_and_cancels_another_tenants_run`. Every driver.

`create`, `resume` and `waiting` ask `caller()`, which refuses where the scope was lost. `find`, `entries`, `list`, `cancel` and `retry` ask `viewer()` (`src/workflows.rs:324-329`), which doesn't: no scope means central, and central sees every run.

The test hands globex's run ID to acme. In acme's scope it finds nothing and cancels nothing. A step of acme's own run that isn't wrapped in `as_tenant` is then given the same ID: `found=true cancelled=true`, and globex's run is `Cancelled`. The same holds for `handle` outside steps, the `failed` method, run listeners, after-commit work and tasks spawned without `tenancy::spawn`.

Low because the code is already wrong (the step isn't wrapped) and run IDs can't be guessed. But "`workflow::find` and `workflow::cancel` see only the tenant's own runs" is a headline of the fix, and R9-3's error message is one way an ID crosses.

### R9-5: Low. A tenant resumes a run from before the store whose token looks segmented

**Test:** `r9_5_a_tenant_resumes_a_run_from_before_the_store_whose_token_looks_segmented`. Every driver.

A run with no segment keeps its tokens unprefixed (`src/workflows.rs:262`), in the same column as the segmented tokens, which are ordinary strings. So an old run whose token reads `tenant:{key}:expenses.9.decision` is exactly what tenant `{key}`'s `resume("expenses.9.decision")` asks for. In the test, acme's old run holds such a token naming globex, and globex's resume returns `Delivered`. The docs say of these runs: "tenant code can't see, resume or cancel them".

It needs a token with user-chosen text in front (the workaround in the earlier docs put the tenant key first as `{key}.expenses…`, which doesn't collide). R9-3 makes new unsegmented runs after the upgrade, so this isn't only about old ones. Keys can't contain `:`, so two *segmented* tokens never collide; this is only the unprefixed namespace.

### R9-6: Low. Maintenance is checked at claim, not before each step

**Test:** `r9_6_an_advance_in_flight_keeps_running_steps_after_tenants_down`. Database-per-tenant mode, every driver.

`claim` asks whether the tenant is down (`src/workflows.rs:481-488`). `as_tenant` is `JobTenant::scope`, which doesn't. An advance that was claimed before `tenants:down` runs every remaining step up to its next sleep or wait as the tenant. In the test, the tenant is put down between two steps of one advance, and the second step runs in the tenant's scope: `seen=[(…, "one", Some(acme)), (…, "two", Some(acme))]`.

So `tenants:down` followed straight away by `tenants:migrate` can meet a workflow step still writing to that tenant. The docs say "a run whose tenant is down isn't advanced".

### R9-7: Low. A waiting run outlives its tenant, and a reused key inherits it

**Test:** `r9_7_a_new_tenant_with_a_reused_key_inherits_the_old_tenants_runs`. Single-database mode, every driver.

A tenant's runs are deleted in two places only: `Tenants::deprovision` and `tenants:delete-due`. Single-database mode has no `deprovision` (it refuses), and `forget_tenant` (`src/workflows.rs:882`) is private, so an application that removes tenants its own way can't delete their runs. "A run whose tenant the finder no longer knows is cancelled" happens only when a worker claims it, and a run waiting on a token with no timeout is never claimed.

In the test, acme's run waits; the finder stops knowing acme; `workflow:recover` and the worker run; the run is still `Waiting`. A new tenant then takes the key `acme`: `workflow::find` returns the old run with `customer = "the first acme's customer"`, and its `resume` is `Delivered` into the old tenant's run.

By reading, not run: in database-per-tenant mode, a run started by a request still in flight after `deprovision` has purged the tenant's runs is cancelled at its next claim but not deleted, and is inherited the same way.

## Claims checked

**True, as tested:**

- `tests/workflows.rs` passes on all three drivers: 17 tests each on PostgreSQL, MySQL and SQLite.
- "Each finding has a regression test … that fails with the fix removed": with prefixing, visibility, the maintenance hold, the lost-scope check and `forget_tenant` disabled in a local copy, 11 of the 17 fail. Those that still pass are the boot and config tests, the step-scope test (`as_tenant` isn't removable), and the database-mode lost-scope test (see R9-1).
- Tokens and unique keys are per tenant; `find`, `cancel`, `waiting_for` and listing inside a tenant scope see only that tenant's runs; central runs are apart.
- The provider wraps the default store in both modes, and the application refuses to boot with any other default.
- A tenant link is refused with `403` on another tenant, and `deprovision` and `tenants:delete-due` cancel and delete the tenant's runs.

**False or overstated:**

| Claim | Where | Why |
|---|---|---|
| "A start or resume that lost its tenant scope … is refused rather than filed as central" | CHANGELOG, docs, module docs | R9-1, single-database mode |
| "The same refusal catches a start or resume from a task spawned without `tenancy::spawn`" | docs | R9-1 (c) |
| A tenant's framework-built link "answers `404`", "fails closed rather than resume anything" | CHANGELOG, docs, Known limits | R9-2 |
| "links already sent for them answer `404` on both routes" | CHANGELOG, UPGRADE, docs | R9-2: on the framework's route they reach central runs |
| "A run can't change either" attribute | docs | R9-3: it can lose both |
| "tenant code can't see, resume or cancel" runs from before the store | docs, CHANGELOG | R9-5 |
| "Runs are held while their tenant is in maintenance" | docs introduction | R9-6. Also only when the application's `Tenants` is registered as a service: the store resolves it once with `.ok()` (`src/workflows.rs:696`) and silently does without. The module docs say so; the page doesn't |
| Runs are "cancelled and deleted with the tenant" | docs introduction | R9-7: only through `deprovision` and `tenants:delete-due` |
| "`workflow::retry`" sees only the tenant's runs | docs | `laravel-rust` 0.2.0 has no `workflow::retry` function, only the `workflow:retry` command. The store's `retry` is scoped |

## Attacked and found sound

Each line is a passing test in `tests/review9.rs` unless it says "read".

- **Tokens and unique keys** (`holds_separators_prefix_keys_and_long_tokens_stay_in_their_segment`): a key that is a prefix of another (`k` and `k-2`) writing the rest of the longer key into its token or unique key; central code and another tenant naming the full stored token; upper-case and accented forms of it on MySQL; a 400-character token (an error or nothing, never another run).
- **Links** (`holds_edited_expired_moved_and_replayed_links_are_refused`): an expired link; the tenant edited; the value edited; replayed on another tenant, with no tenant, and on `/_workflow/resume`; a second `_tenant` appended. All `403`, or not `202` with no tenant, and nothing resumed. The same link on its own tenant answers `202`.
- **Lost scopes in database-per-tenant mode** (`holds_database_per_tenant_mode_refuses_every_lost_scope_shape`): R9-1's three shapes, and a resume in shape (a), are refused with `TenantConnectionWithoutTenant`.
- **Boot check** (`holds_no_workflow_store_value_or_config_boots_an_unwrapped_default`): `WORKFLOW_STORE` set to `database`, `memory`, an empty value or `null` boots wrapped; `tenancy`, `Database` and `MEMORY` don't boot; nor does a config that sets the default back, replaces the whole section, replaces the `tenancy` store with a `database` store, wraps the store in itself, or wraps a store on the tenant template. Both modes.
- **Deprovision racing an advance** (read): the purge cancels, then deletes the rows; an advance in flight fails its lease check on its next write and stops. What's left is R9-7's variant.
- **Parallel steps** (read): the framework's `Run` has no parallel-step API in 0.2.0; steps joined in one task share that task's scope, and each `as_tenant` enters its own.
- **A step not wrapped in `as_tenant`**: no tenant scope; a plain query reads and writes the **central** database; `for_tenant()` fails with `NoTenant`; `start` and `resume` are refused while the run's label is there (R9-1); `find` and `cancel` act as central (R9-4). The docs say the first three.

## Notes, not findings

No test for these.

- **Memory.** `segments` (`src/workflows.rs:359`) keeps an entry for every run a process has seen, and `MEMORY_RUNS` (`:372`, `:469`) one for every run it started, including with the `database` store, where it's never read. Neither is ever trimmed. A long-lived worker or web process grows by roughly 100 to 200 bytes per run.
- **A finder that hides suspended tenants** (returns `None` for them) gets their runs cancelled for good the next time a worker claims one (`:413-418`). Worth a line in the docs.
- **`as_tenant` trusts the input's `JobTenant`**, not the run's segment. A run started from central code with a tenant's `JobTenant` is a central run that does tenant work: not held in maintenance, not deleted with the tenant.
- **Token length.** The prefix takes up to 72 of the column's 255 characters, so a token or unique key that fitted before can now fail on PostgreSQL and strict MySQL.
- **MySQL collation.** Within one tenant, tokens that differ only in case or accents are one token there. That's the framework's column, and it doesn't cross tenants.

## Not covered

- Real hosts: every HTTP test identifies the tenant with a header, as `tests/workflows.rs` does. Subdomain and path identification were read, not run.
- The `sync` queue, where an advance runs inside the caller's task, and Redis.
- The docs site build and the full test suite.
