# Workflows under laravel-rust-tenancy: investigation

5th December 2026, branch `workflows-investigation` from `main` (73ffcba). Framework: `laravel-rust`
0.2.0 (`laravel-rust-workflow` 0.2.0, `docs/workflows.md`). Nothing was built; this is the
evidence and a design to approve.

**Since 0.2.0-beta.6** the reproductions are regression tests in [`tests/workflows.rs`](tests/workflows.rs), each asserting that its finding is fixed; the file below is the original, as it ran against 0.2.0-beta.5 (`git show 65aa73e:tests/workflows_investigation.rs`).

Reproductions: [`tests/workflows_investigation.rs`](tests/workflows_investigation.rs), seven tests.
They run real runs through the framework's `database` workflow store and `database` queue, worked
by `queue:work`, in a database-per-tenant app whose workflow store is pinned to a central
connection, as the boot check requires. **All seven pass on PostgreSQL, MySQL and SQLite.** Each
asserts today's behaviour, so a `finding_*` test fails once its finding is fixed and then flips
into a regression test.

```bash
cargo test --all-features --test workflows_investigation -- --nocapture
```

## 1. Findings

| # | Question | Verdict | Crosses tenants | Test |
| --- | --- | --- | --- | --- |
| 1 | Tenant scope inside an advance | **Broken**: there is no scope on any advance, not only after a sleep | No: it reaches the central database | `finding_an_advance_runs_without_the_tenant_scope_but_with_its_log_label` |
| 2 | Shared wait token `expenses.42.decision` | **Broken** | **Yes** | `finding_wait_tokens_are_shared_by_every_tenant` |
| 3 | `resume_url` / `webhook_url` built in acme | **Broken** | **Yes** | `finding_resume_and_webhook_urls_built_in_acme_resume_globex` |
| 4 | `unique("expenses.42")` in acme then globex | **Broken** | **Yes** | `finding_a_unique_key_returns_another_tenants_run` |
| 5 | Find or cancel another tenant's run by ID | **Broken** | **Yes** | `finding_any_tenant_can_find_and_cancel_any_run_by_id` |
| 6 | Deprovision and scheduled deletion | **Broken**: runs keep running | No | `finding_a_deprovisioned_tenants_run_keeps_running` |
| 7 | Maintenance mode | **Broken**: runs keep advancing | No | `finding_a_tenant_in_maintenance_keeps_advancing_its_runs` |

Nothing tested was safe except for one thing: `for_tenant()` fails closed inside an advance.

### 1. No tenant scope inside an advance

The package's tenant scope is a `tokio` task-local (`src/tenancy.rs`, `SCOPE`). The framework
knows nothing about it. `workflow::advance` (`advance.rs:69-95`) restores only the
**context values** captured at `start()`. The package mirrors the tenant key into the context
value `tenant`, but that value is a log label only (see the `src/tenancy.rs` module docs), and
the package never reads the tenant from it.

Observed in every step of every advance, both the first advance and the one after a sleep:

- `tenancy::current_key()` is `None`.
- The default connection is the **central** database, so a plain `Model::query()` or
  `db::default_connection()` reads and writes central tables. The central-table rule doesn't
  refuse it: its default, `WhileInTenantScope`, applies only inside a scope.
- `Note::for_tenant()` fails with "no tenant is set". **This is the one safe behaviour.**
- The context's `tenant` label is restored, so log lines say `tenant=acme` while the queries run
  on the central connection. The label is captured from the shared request context, so it can
  also name the wrong tenant when one request starts runs for several tenants at once. That is
  the same mechanism `tests/jobs.rs` shows mislabelling jobs; it was not tested separately for
  workflows.
- **Workaround that works today:** a step that wraps its own body in `tenancy::run(&tenant, ..)`,
  with the key carried in the workflow's input, gets the scope, the tenant's database and
  `for_tenant()` (the `ReenterProbe` in the same test).

The framework's docs promise more than this: "Laravel captures the current context values, like
the active tenant, and restores them on every advance". With this package, only the log label
comes back.

### 2. Wait tokens are global

`workflow_waits.token` is the primary key of one central table, so every tenant shares one
token namespace. In the test:

1. acme's run waits on `expenses.42.decision`.
2. globex's run for its own expense 42 **fails** with "the token `expenses.42.decision`, which the
   unfinished run `01a2…` owns". It is denied service, and the error leaks acme's run ID.
3. From globex's scope, `workflow::waiting_for(token)` returns **acme's `RunInfo`**.
4. `workflow::resume(token, "from globex")` called in globex's scope returns `Delivered`, and
   **acme's run records the decision "from globex"**.
5. The reverse also happens: once acme's run finishes, globex's next run owns the token, and a
   resume from acme's scope decides **globex's** expense.

### 3. Resume and webhook URLs are not bound to a tenant

URLs built inside acme's scope with `workflow::resume_url("expenses.7.decision", ..)` and
`workflow::webhook_url("expenses.8.decision")` resumed **globex's** runs: the GET and the POST
answered `202`, and globex's runs recorded acme's values. The framework mounts
`/_workflow/resume` on every host with no middleware (`laravel-rust` `foundation/mod.rs:1190`)
and resumes by token alone.

The signature covers the URL's origin. In a real acme request that origin is acme's host, so the
link only validates there, but the lookup is still global. The test built its links outside a
request, so their origin is `localhost`; that difference doesn't change the result.

### 4. Unique keys are global

`workflow_runs.unique_key` has one unique index across all tenants. globex's
`unique("expenses.42")` returned `Started::Existing(<acme's RunId>)`. As a result, globex's run
silently never starts, and globex now holds acme's run ID to use with finding 5.

### 5. Find, cancel and waiting_for ignore the tenant

Inside globex's scope, `workflow::find(acme_run)` returned acme's run with its attributes
(`customer = "acme's secret customer"`); `RunInfo` also exposes steps, output and error.
`workflow::cancel(acme_run)` returned `true` and the run became `Cancelled`. Run IDs are UUIDv7
(time-ordered, with random bits), so they aren't practical to guess, but they leak through
findings 2 and 4 and through any model or URL that stores one. `workflow:list`, `workflow:show`
and `workflow:cancel` are operator commands that run centrally, so seeing every run there is
expected.

### 6. Deprovision and scheduled deletion

A sleeping run whose tenant was deprovisioned woke up, ran its next step on the **central**
connection, and **completed**. Nothing in `src/deletion*`, `src/provisioning.rs` or
`src/maintenance.rs` touches the workflow tables. `tenants:delete-due` deprovisions through the
same path, so scheduled deletion behaves the same way; that follows from the code and was not
tested separately. Afterwards the runs, their inputs, step outputs and attributes stay in the
central tables until `workflow:prune`.

### 7. Maintenance mode

With the tenant down (`tenants:down`), a run started for it ran both of its steps and completed.
A `TenantAware` job in the same situation is released and waits (`tests/maintenance.rs`).

### Affected versions

**Every tagged release: 0.1.0-beta.1 through 0.2.0-beta.5, 15 releases.**

- Every tag pins the workflow store to the central connection through the boot check.
- Every tag mirrors the tenant into the context label.
- None of them integrates with workflows.
- The framework's workflow store hasn't changed in behaviour across the pins those releases use
  (0.1.4, 0.1.5, 0.1.6, 0.2.0). NOTES.md records that `-workflow` changed only its version number
  in each re-pin.

The cross-tenant findings (2–5) affect any app that starts or resumes workflows from tenant code,
or exposes run IDs to it. The package's docs mention workflows only in
`docs/database/pinning-central-drivers.md`, as a driver to pin, with no warning. **Suggested
immediate step:** add a docs warning ("workflows are not tenant-aware: namespace tokens and unique
keys yourself, never pass run IDs to tenant code, enter the tenant inside each step") and a
CHANGELOG security note in the next release. Treat it as a security note rather than a quiet fix.

## 2. Design (for approval)

### What the framework allows without a change

| Need | Hook today? |
| --- | --- |
| Replace the store | **Yes**. `Store` is public, `DatabaseStore::new` is public, and `app.workflow().extend(driver, factory)` registers a driver from a provider. |
| Namespace tokens and unique keys | **Yes**, in a wrapping store: `create` receives `unique` and `tokens`, and `resume` and `waiting` receive the token. They run in the caller's task, so they can read the scope. One thing to verify: `resume` inside `db::transaction` defers to `after_commit`, and the task-local must still be set there. |
| Scoped find, cancel, waiting_for, retry | **Yes**, in the wrapping store: compare the run's stored tenant with the caller's scope. |
| Re-enter the tenant around the **whole** advance (`handle`, `failed`, events) | **No.** Job middleware is per job type, `Advance` is the framework's own job, and there is no global middleware. `handle` can't wrap itself either: the drive loop fails a run that awaits anything outside a step, and entering a scope does I/O. |
| Re-enter the tenant per **step** | **Yes** (proven): `tenancy::run` inside the step. |
| Hold runs during maintenance | **Yes**, a workaround: the store's `claim` returns `Claim::Held` for a tenant that is down, and the `Advance` job re-queues itself every 10 s (`HELD_RETRY`). |
| Resume links on the tenant's own domain | **Partly**: `ResumeUrl::respond(handler, params)` points a link at an app route, which can sit under `InitializeTenancy`. The global `/_workflow/resume` stays mounted on every host. |

### Package design, buildable now: `laravel_rust_tenancy::workflows`

1. **`TenantWorkflowStore`**, driver `tenancy-database`, wrapping `DatabaseStore`:
   - `create`: reads the caller's scope. In a tenant scope it prefixes the unique key and every
     claimed token with `t:{key}:`; in a central scope it prefixes them with `c:`. It writes a
     reserved attribute `tenancy.tenant = {key}`, or `tenancy.central`.
   - `wait` and `stop_waiting`: run during an advance, which has no scope. They take the run's
     tenant from its stored attribute (immutable, so cached by run ID) and prefix the same way.
   - `resume` and `waiting`: prefix with the **caller's** scope. A resume from globex can only
     reach `t:globex:` tokens, which fixes findings 2 and 3.
   - `set_attributes`: refuses to change or drop `tenancy.*`.
   - `find`, `cancel`, `retry` and `list`: inside a tenant scope, a run with another tenant
     appears not to exist (`None` / `false` / filtered out). The central scope sees everything,
     so the operator commands keep working. This fixes findings 4 and 5.
   - `claim`: returns `Held` while the run's tenant is in maintenance, and `Ended` after
     cancelling the run when the tenant no longer exists. This fixes finding 7, and finding 6 as
     a backstop.
2. **Boot check:** in database-per-tenant mode, refuse (or, opted into, warn about) a default
   workflow store that isn't `tenancy-database`, the same way the cache-store check works.
3. **`WorkflowTenant`** input field, which is `JobTenant` reused, plus a step helper:
   `self.tenant.step(run, "charge card", self.charge())` resolves the tenant through the
   finder and runs the work inside `tenancy::run`, inside the step. It works today; it scopes
   steps only.
4. **Tenant resume routes:** `workflows::routes(route)` mounts a handler inside the app's
   `InitializeTenancy` group, and `workflows::resume_url` / `webhook_url` build links with
   `.respond(..)` on the tenant's primary domain. A tenant link that reaches the global route
   resumes in the `c:` namespace and returns 404: it fails closed.
5. **Lifecycle hooks:** `deprovision` and `tenants:delete-due` cancel the tenant's unfinished
   runs, found with the `tenancy.tenant` attribute, with the reason "tenant deprovisioned", and
   optionally purge them.
6. **Migration:** existing in-flight runs have unprefixed keys. The store reads unprefixed
   tokens as `c:` only when an opt-in `legacy_unprefixed` setting is on, so apps can drain them.

What this design doesn't fix without the framework: `handle`'s own code, the `failed` hook and
`RunCompleted` / `RunFailed` listeners still run without the tenant scope (they fail closed for
`for_tenant()` and reach central for plain queries). The docs would say so, and the store would
reject nothing there.

### Upstream proposal (draft, not filed)

> **Workflows: a hook around each advance, and opt-out of the global resume route**
>
> Packages that keep request-scoped state outside `Context` (for example, a multi-tenancy
> package holding the tenant in a task-local, deliberately not in the shared context) can't
> restore it for workflow advances. `advance()` restores context values only, `Advance` is the
> framework's job so job middleware can't be attached, and `handle` can't wrap itself because the
> drive loop rejects awaits outside steps.
>
> Proposal:
>
> 1. **Advance middleware**, registered by a provider:
>    `app.workflow().middleware(|advance: &AdvanceInfo, next: NextAdvance| ..)`, where
>    `AdvanceInfo` carries the run's ID, workflow name, attributes and restored context. It runs
>    inside the context scope around `advance_claimed`: replay, `failed` hook and events. Awaits
>    in the middleware happen outside the drive loop, so they are allowed. The middleware may
>    return `Held(retry_at)` to put the advance off (maintenance) or an error to fail the
>    attempt.
> 2. **A config flag to not mount `/_workflow/resume`** (`workflow.routes = false`) plus the
>    existing public `workflow::routes`, so apps can mount it inside their own middleware
>    (tenancy, auth).
> 3. **Docs:** "restores context values" shouldn't say "like the active tenant" without noting
>    that state kept outside `Context` isn't restored. Mention token and unique-key namespacing
>    for multi-tenant apps.
>
> Backwards compatible: no middleware and the flag unset give today's behaviour.

With (1), item 3 of the package design becomes automatic for the whole advance, and the store's
`claim` workaround for maintenance goes away.

### Features built on workflows

Each needs the safety work above only where noted.

- **Rolling `tenants:migrate` with a canary batch:** a central workflow,
  `MigrateTenants { batch, canary }`, `unique("tenancy.migrate")`. Step "snapshot keys" → step
  "migrate canary" (the first *n*, each with `tenancy::run` inside the step) → sleep or
  `wait_for("tenancy.migrate.approve").timeout(..)` → steps "migrate batch k" → it stops on the
  first failure, and `workflow:retry` resumes from the failed batch. Progress lives in attributes
  (`phase`, `done`) for `workflow:list`. **It runs centrally and needs none of the scoping
  fixes**: the per-step `tenancy::run` it relies on is proven.
- **Durable tenant provisioning:** `ProvisionTenant { key }`, `unique("tenancy.provision.{key}")`.
  Steps: create the database (or `provision_from_pending`) → migrate → seed → mark ready → attach
  the domain. A compensating step drops the database on permanent failure. It runs centrally,
  needs no scoping fixes, and must coexist with pending tenants.
- **Scheduled deletion as a workflow:** `DeleteTenant { key }`, unique per key. It waits on
  `wait_for("tenancy.delete.{key}.cancel").timeout(grace)`, where a resume means "cancelled".
  Then the steps: backup → cancel the tenant's runs → deprovision → `TenantDeletions` handler.
  Keep `tenant_deletions` as the source of truth at first; the workflow adds visibility and
  retries. Central.
- **Custom domain verification:** a tenant-scoped run. Step "issue TXT token" → loop of sleep
  (backoff) plus step "check DNS {n}", up to N days → step "mark verified" → notify. A "check
  now" button resumes an inbox. **It needs the tenant-aware store and the tenant resume routes.**
- **Webhook URLs on a tenant's own domain:** design item 4. It is a prerequisite for every
  tenant-scoped wait that an outside service calls back.

**Recommendation:** first, the safety work: a docs warning now, then the tenant-aware store,
boot check and lifecycle hooks, because they fix released behaviour. File the upstream proposal
alongside. For the first feature, build **rolling `tenants:migrate` with a canary batch**: it is
central, uses only what already works, and pays off on every deploy. Durable provisioning comes
second; it needs a design pass against pending tenants.
