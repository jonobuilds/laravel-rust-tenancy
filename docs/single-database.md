# Single database {#single-database-mode-experimental}

## Introduction

In single-database mode every tenant shares one database and the same tables, and each tenant table has a tenant column, `tenant_id` by default, that says whose row it is. There's one database to migrate and back up, however many tenants you have.

**On PostgreSQL with [row-level security](/database/row-level-security), single-database mode is supported.** Without it, and on MySQL and SQLite, it's experimental because Laravel Rust has no global query scopes, so the package can check only the writes it sees, and can't scope reads it doesn't start. For the strongest isolation, use [a database per tenant](/database/choosing-a-mode).

## Before you choose it {#before-you-choose-it}

::: danger Raw or unscoped queries can cross tenants.
The package protects code that goes through it, but without row-level security a raw query, or a read that doesn't use `for_tenant()`, can reach every tenant's rows. Use database-per-tenant mode if tenants must not be able to reach each other's data.
:::

These hold on every driver without [row-level security](/database/row-level-security). With it, on PostgreSQL, the server keeps all four to the tenant's own rows:

- **Reads are scoped only where you use `for_tenant()`.** `Project::query()`, `find`, relations and eager loads read every tenant's rows.
- **The write guard is best effort**, and not a boundary against raw SQL: see [the guard](#the-write-guard).
- **A task that loses the tenant scope looks like central code** (one started with `laravel::task::spawn`, say), because no connection identifies the tenant. A job it builds with `JobTenant::current()` is recorded as central.
- **Never assign a model's key.** The update and delete hooks check the tenant column of the instance in memory, and the framework writes `… WHERE id = $1` with the instance's key. A loaded project with `project.id = input.id` assigned would update or delete whichever row has that key, in any tenant. Load the row you mean to change with `for_tenant()` instead.

On PostgreSQL, turn on [row-level security](/database/row-level-security), so the server adds the tenant to every query. On MySQL and SQLite **no database-enforced isolation is planned**: scoping stays at the application level. See [Known limits](/project/known-limits#single-database-experimental).

## Turning it on {#turning-it-on}

```rust
use laravel::config::cache::StoreConfig;

config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase;  // `tenant_column` defaults to `tenant_id`
// Every tenant's cache entries, locks and rate limits kept apart, in the central `cache` tables.
config.cache.add_store("tenant", StoreConfig::custom(laravel_rust_tenancy::cache::DATABASE_DRIVER));
config.cache.default = "tenant".into();
```

The default cache store must be a `TenantStore`, as in database-per-tenant mode, or the application refuses to boot with `SharedDefaultCacheStore`: a shared store would let tenants share login throttling counts (a successful login on one tenant resets another's) and isolated commands' locks. The `tenancy-database` store needs the framework's `cache` tables (`laravel::cache::tables!()` in a central migration). See [Cache, locks and rate limits](/features/cache#tenantstore) for the other stores, and `allow_shared_default_cache` to share it deliberately.

## Scoping models {#models-reads-and-writes}

```rust
#[model(hooks)]
pub struct Project { pub id: i64, pub tenant_id: String, pub slug: String, pub name: String }

belongs_to_tenant!(Project, tenant_id);
```

`belongs_to_tenant!` registers `projects` as a tenant table, installs the model hooks that check every single-model write, and adds the scoped helpers below.

### Reading {#reading}

`Project::for_tenant()?` is a query of the current tenant's rows, and errors with `NoTenant` outside a tenant scope. Everything else reads **every tenant's** rows: `Project::query()`, `find`, `all`, `first_or_create`, relation methods such as `project.tasks()`, and eager loads. Use `for_tenant()` wherever tenant data is read.

::: danger Don't filter a tenant column with `eq_if_some`.
`eq_if_some(None)` adds no condition at all. Outside a tenant scope `current_key()` is `None`, so this reads every tenant's projects instead of failing:

```rust
Project::query().filter(Project::tenant_id.eq_if_some(tenancy::current_key())) // wrong
Project::for_tenant()?                                                         // right
```
:::

### Relations {#relations}

`for_tenant()` filters the rows the query starts from, and not the related rows it loads. If a task of `globex` points at a project of `acme`, `acme` sees it. These all load or count related rows of every tenant:

- `with`, `with_where`, `with_required`, `with_required_where`, `with_count`, `with_exists`, `with_sum`, `with_avg`, `with_min` and `with_max` on a query;
- `load`, `load_where`, `load_missing`, `load_count`, `load_exists`, `load_sum`, `load_avg`, `load_min` and `load_max` on a model or a list of models;
- relation methods such as `project.tasks()`.

Put the tenant in the condition. `with_where`, `with_required_where`, `with_count_where` and `load_where` take one:

```rust
let tenant = tenancy::current_key().ok_or_else(|| TenancyError::NoTenant.into_error())?;

let projects = Project::for_tenant()?
    .with_where(Project::tasks, Task::tenant_id.eq(tenant))
    .get()
    .await?;
```

For a sum, average, minimum or maximum, narrow the relation itself:

```rust
use laravel::model::Relation as _;

let tasks = Project::tasks.query(|query| query.filter(Task::tenant_id.eq(tenant)));
let projects = Project::for_tenant()?.with_sum(tasks, Task::hours).get().await?;
```

**Linking has the same gap.** `attach_missing`, like `attach`, `sync` and `toggle`, writes whichever IDs you give it to the join table, without checking whose they are. Read them through the tenant first:

```rust
let labels = Label::for_tenant()?.filter(Label::id.is_in(input.label_ids)).get().await?;
project.labels().attach_missing(labels.keys()).await?;
```

To have the database refuse a link between tenants, use composite foreign keys, such as `(tenant_id, project_id)`, so that a child can't point at another tenant's parent.

### Writing {#writing}

**Single-model writes** (create, update, `delete`, `destroy`, `increment`, `update_or_create`) run the model hooks. A create fills `tenant_id`. Creating a row for another tenant, updating or deleting another tenant's row, and changing a row's `tenant_id` are all refused with `WrongTenant` (a 404). Outside a tenant scope, every one of these writes is refused.

If your model has hooks of its own, declare it with `own_hooks` and implement `Hooks` yourself. Call the tenant helper (`tenant_creating`, `tenant_updating`, `tenant_deleting`) **last** in each, so nothing in the hook can fail after it authorises the write:

```rust
belongs_to_tenant!(Project, tenant_id, own_hooks);

impl Hooks for Project {
    async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
        // Your own work first.
        Self::tenant_creating(draft)
    }

    async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
        self.tenant_updating(changes)
    }

    async fn deleting(&self) -> laravel::Result<()> {
        self.tenant_deleting()
    }
}
```

**Mass updates and deletes** are allowed through `for_tenant()`: `Project::for_tenant()?.filter(Project::slug.eq("roadmap")).update().name("Roadmap").await`. Anything else the query builder can write to a tenant table inside a tenant scope is refused, including `insert`, `insert_get_id`, `upsert` and `truncate`. Use the scoped helpers instead:

| Instead of | Use |
|---|---|
| `Project::insert(rows)` | `Project::insert_for_tenant([Project::create()..., ...])`: checked creates in one transaction |
| `Project::upsert(rows, unique_by, updates)` | `Project::upsert_for_tenant([(condition, Project::create()...), ...])`: a scoped `update_or_create` per row, in one transaction |
| `Project::first_or_create(condition, values)` | `Project::first_or_create_for_tenant(condition, values)?` |
| `Project::update_or_create(condition, values)` | `Project::update_or_create_for_tenant(condition, values)?` |

**Updating from other rows** with `update_from` works through `for_tenant()` too, on PostgreSQL and SQLite. The rows it reads aren't scoped, so add their tenant to the condition:

```rust
let ours = col("restocks.product_id").eq(Product::id) & col("restocks.tenant_id").eq(tenancy::require_key()?);
Product::for_tenant()?
    .update_from("restocks", ours, values! { stock: col("restocks.quantity") })
    .await?;
```

On MySQL the guard refuses every `update_from` inside a tenant scope, because MySQL's joined update can write to each table it names. Update the rows one by one there, in a transaction.

Central code isn't restricted. In single-database mode, also use `TenantUsers` for the session guard (see [below](#keep-users-inside-their-tenant) and [Sessions](/features/sessions)): the framework's own provider writes remember tokens with a bare update, which the guard refuses inside a tenant scope.

### Route model binding {#route-model-binding}

```rust
async fn show(TenantBound(project): TenantBound<Project>) -> String { project.name }
```

Laravel's binding (a handler argument of type `Project`, or `Bound<Project>`) finds the first row with the key, so **in single-database mode it returns another tenant's row**. Take `TenantBound<Project>` instead. It looks only among the current tenant's rows, and responds 404 when none has the key.

The rest works as in Laravel. `/projects/{project:slug}` finds the project by its slug, which another tenant may use too. `/projects/{project:slug}/tasks/{task:slug}` finds the task among that project's tasks, and looks the project up inside the tenant as well:

```rust
async fn show(
    TenantBound(project): TenantBound<Project>,
    TenantBound(task): TenantBound<Task>,
) -> String {
    format!("{}: {}", project.name, task.title)
}
```

Take **every** model in the route that belongs to a tenant as a `TenantBound`. A plain `Project` argument beside a `TenantBound<Task>` is still any tenant's.

Declare each tenant model with `belongs_to_tenant!`, the parents too. The package can't tell that a model has a tenant column if you implement `BelongsToTenant` by hand, so a task under such a project is a 404 when another tenant's project has the same slug.

### Models without a tenant column {#models-without-a-tenant-column}

Some tables hold a tenant's rows without saying so: a comment belongs to a task, and the task has the `tenant_id`. Declare such a model with `tenant_child!`, and take it as a `TenantBound` as well:

```rust
#[model]
pub struct Comment { pub id: i64, pub task_id: i64, pub slug: String }

tenant_child!(Comment);

// GET /tasks/{task:slug}/comments/{comment:slug}
async fn show(
    TenantBound(task): TenantBound<Task>,
    TenantBound(comment): TenantBound<Comment>,
) -> String {
    format!("{}: {}", task.title, comment.slug)
}
```

The comment is found among the comments of the tenant's own task. The route must name the task before it, and scope the comment to it, as Laravel does for a key such as `{comment:slug}` and for any route with `scope_bindings()`. Otherwise the request is a 500, because the comment could be any tenant's. Do the same for a central model that a route finds through a tenant's, such as the badges attached to a project.

::: danger Don't take such a model as a plain argument.
For a plain `Comment`, Laravel looks the task up again by its slug alone. If Globex has a task with the same slug, Acme gets **Globex's comment** beside its own task. When the handler also takes a `TenantBound`, the package refuses the request with a 500 that says what to change. A handler that takes only a plain `Comment` isn't checked.
:::

Outside route binding, read these rows through their parent: `task.comments().get()`, on a task you found with `for_tenant()` or a `TenantBound`.

### Rules and policies {#rules-and-policies}

A form's rules and its authorisation often need the route's model too. Load it from the request with `TenantBound::load`, which finds the row a `TenantBound` argument does:

```rust
impl ValidatesRequest for UpdateProject {
    async fn authorize(request: &Request) -> laravel::Result<bool> {
        let project = TenantBound::<Project>::load(request).await?;
        request.authorize(ProjectPolicy::update, &project).await?;
        Ok(true)
    }

    async fn rules(&self, request: &Request, rules: Rules) -> laravel::Result<Rules> {
        let project = TenantBound::<Project>::load(request).await?;
        let slug = Rule::unique(Project::slug).filter(Project::tenant_id.eq(project.tenant_id.clone()));
        Ok(rules.field("slug", (Rule::required(), slug.ignore(project.id))))
    }
}
```

`TenantBound::<Project>::load_as(request, "source")` reads another parameter than the model's own.

::: danger Don't authorise a tenant's model with `authorize(ProjectPolicy::update, route)`.
`#[validate(authorize(…, route))]`, `request.bound()` and `request.model("project")` load the first row with the key, whichever tenant owns it, even when the handler takes a `TenantBound<Project>`. If Acme and Globex both have a project `website`, the policy can be asked about Globex's and its answer applied to Acme's. Load the project with `TenantBound::load`, as above.
:::

Check the tenant in the policy as well, so that a project loaded any other way is refused:

```rust
#[policy]
impl ProjectPolicy {
    pub fn update(user: &User, project: &Project) -> bool {
        project.ensure_current_tenant().is_ok() && project.owner_id == user.id
    }
}
```

This is a second check, not a replacement for `TenantBound::load`: with `authorize(…, route)`, it would refuse Acme's owner whenever Globex's row is found first.

A handler's arguments are read in order, and the form comes last. So with `TenantBound<Project>` before `Valid<UpdateProject>`, a request for another tenant's project gets its 404 before the form's authorisation or rules run. Precognition (live validation) requests read the arguments the same way.

## Keep users inside their tenant {#keep-users-inside-their-tenant}

Users of every tenant share one table, so without these layers Acme's user could sign in on `globex.example.com` with a password, a remember-me cookie, or an API token.

1. **`TenantUsers`** scopes the session guard's lookups. Implement `TenantUser` on the user model, and wrap the provider:

   ```rust
   impl TenantUser for User {
       fn user_tenant_key(&self) -> Option<&str> { Some(&self.tenant_id) }
   }

   Application::configure().with_auth(|auth, _| {
       auth.session::<TenantUsers<model::Users<User>>>();
   });
   ```

   - A password login (`find_for_login`) searches only the current tenant's users, through `for_tenant()`, by `TenantUser::LOGIN_COLUMN` (default `email`). The same email can exist in two tenants, and each user signs in to their own tenant only.
   - A password reset (`find_by_email`, which Laravel Rust 0.4's `Passwords` broker calls) searches the same way, by `TenantUser::EMAIL_COLUMN` (default `email`), whatever column users log in by. Outside a tenant scope it finds no one.
   - A user ID from the session or a remember-me cookie (`find`) resolves only to a user of the current tenant.
   - Outside a tenant scope (central routes), it finds no one.

2. **`EnsureUserBelongsToTenant::<User>`** runs **after** authentication and checks the signed-in user from **any** guard: session, remember-me, or a request guard behind `Authenticate::via`, such as an API-token guard. On a mismatch it logs the user out (rotating their remember token), invalidates the session, and responds `403`. It does nothing in database-per-tenant mode.

The order:

```text
web group (StartSession) → InitializeTenancy → BindSessionToTenant → Authenticate / Authenticate::via::<G>() → EnsureUserBelongsToTenant → handler
```

The guard fallbacks need the same order: `Authenticate::via::<G>().or::<G2>()`, `.or_session()` and `.optional()` go where `Authenticate` goes, before `EnsureUserBelongsToTenant`. With `.optional()` or an `Option<Authenticated<User>>` handler argument, another tenant's user is refused with a `403`, not treated as a guest.

`TenantUsers` stops logins and lookups across tenants at the source. `EnsureUserBelongsToTenant` is the backstop, and it's the only layer that covers request guards the package doesn't control.

## AI conversations {#ai-conversations}

The AI SDK's conversation tables have no tenant column. Pass `ai::participant(..)` to `for_user` or `conversation`, and prune with the package's `ai::prune_conversations`: see [AI SDK](/features/ai#single-database).

## Tenant-scoped uniqueness validation {#tenant-scoped-uniqueness-validation}

```rust
use laravel::validation::{DatabaseRules, Rule, Rules};

let tenant = tenancy::require_key()?;
let rules = Rules::new().field(
    "slug",
    (Rule::required(), Rule::unique(Project::slug).filter(Project::tenant_id.eq(tenant))),
);
```

```sql
CREATE UNIQUE INDEX projects_tenant_slug ON projects (tenant_id, slug);
```

Laravel's `unique` rule checks the whole table. Scope it to the current tenant with `filter`, as above, and back it with a composite unique index.

- When updating, add `.ignore(project.id)`, with the project [loaded inside the tenant](#rules-and-policies). Don't use `.ignore_route::<Project>("project")` or `ignore = route`: they skip the first row with the key, which can be another tenant's, and then the project's own slug counts as taken. A `filter` that reads `route::<Project>("project")` has the same gap.
- `exists` rules need the same `filter`, or a request could reference another tenant's row by ID.
- Precognition (live validation) requests run the same rules inside the tenant's scope, so they need the same filters.

## Under the hood

### The write guard {#the-write-guard}

`for_tenant()` filters which rows a query matches. **It doesn't check the values a query writes**, and `truncate` ignores its filter entirely. So in a tenant scope, a query guard works as an **allowlist** on tables registered by `belongs_to_tenant!`. A write is allowed only when the guard can positively recognise it as tenant-checked:

- a single-model create, update or delete whose hook checked the row. The hook authorises exactly the next statement its task runs, on that table; any other next statement discards the authorisation;
- a mass update or delete whose `WHERE` clause has the current tenant's predicate as a top-level condition and no top-level `OR`, and that doesn't set the tenant column. `for_tenant()` writes the key into the SQL as a literal so the guard can see it.

Everything else the query builder can produce on a tenant table is refused inside a tenant scope, including `insert`, `insert_get_id`, `upsert`, `truncate`, updates through a table alias, and writes in a CTE. Reads aren't restricted, so scope them with `for_tenant()`.

The guard reads the statement's text, without its bound values, with a small lexer (comments are stripped, strings and dollar quotes skipped) and refuses what it can't recognise, including `UPDATE ONLY`, `DELETE FROM ONLY`, `table*` and row assignments such as `SET (a, b) = (…)`. But SQL has more ways to write a statement than the guard can read, so **raw SQL on a tenant table isn't safe because the guard let it through**, whether or not it spells out the tenant. A connection from a database manager other than the application's bypasses the guard entirely (see [Connections](/database/connections#what-the-checks-don-t-see)). Write tenant data with models and `for_tenant()`. With [row-level security](/database/row-level-security), the server checks each statement as well.

Each driver's page lists the forms its guard refuses: [PostgreSQL](/database/postgresql#the-query-guards), [MySQL](/database/mysql#the-query-guards), [SQLite](/database/sqlite#the-query-guards).
