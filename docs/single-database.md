# Single-database mode (experimental)

::: danger Experimental. For strong isolation, use database-per-tenant mode.
Laravel Rust has no global query scopes, so the package can only check writes it can see, and can't scope reads it doesn't start. On PostgreSQL, **database-enforced isolation is planned, through row-level security**. On MySQL and SQLite, **none is planned**: scoping stays at the application level, which protects code that goes through the package and **cannot stop a raw or unscoped query from crossing tenants**. Known limits, on every driver until then:

- Reads are scoped only where you use `for_tenant()`. `Post::query()`, `find`, relations and eager loads read every tenant's rows.
- The write guard is best effort, and **not a boundary against raw SQL** (below).
- A task that loses the tenant scope (for example one started with `laravel::task::spawn`) looks like central code, because no connection identifies the tenant. A job it builds with `JobTenant::current()` is recorded as central.
- **Never assign a model's key.** The update and delete hooks check the tenant column of the instance in memory, and the framework writes `… WHERE id = $1` with the instance's key. A loaded post with `post.id = input.id` assigned would update or delete whichever row has that key, in any tenant. Load the row you mean to change with `for_tenant()` instead.
:::

```rust
config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase;  // `tenant_column` defaults to `tenant_id`
```

## Models, reads and writes

```rust
#[model(hooks)]
pub struct Post { pub id: i64, pub tenant_id: String, pub slug: String, pub title: String }

belongs_to_tenant!(Post, tenant_id);
```

**Reads.** `Post::for_tenant()?` is a query of the current tenant's rows, and errors with `NoTenant` outside a tenant scope. Everything else reads **every tenant's** rows: `Post::query()`, `find`, `all`, `first_or_create`, relation methods such as `post.comments()`, and eager loads with `with(..)`. Use `for_tenant()` wherever tenant data is read. For relations, add a tenant condition yourself, or use composite foreign keys `(tenant_id, post_id)` so that a child can't point at another tenant's parent.

**Writes.** In single-database mode, use `TenantUsers` for the session guard (see [Sessions](/features/sessions)). The framework's own provider writes remember tokens with a bare update, which the guard refuses inside a tenant scope.
- **Single-model writes** (create, update, `delete`, `destroy`, `increment`, `update_or_create`) run the model hooks that `belongs_to_tenant!` installs. A create fills `tenant_id`. Creating a row for another tenant, updating or deleting another tenant's row, and changing a row's `tenant_id` are all refused with `WrongTenant` (a 404). Outside a tenant scope, every write is refused.
- **`for_tenant()` filters which rows a query matches. It does not check the values a query writes**, and `truncate` ignores its filter entirely. So in a tenant scope, a query guard works as an **allowlist** on tables registered by `belongs_to_tenant!`. A write is allowed only when the guard can positively recognise it as tenant-checked:
  - a single-model create, update or delete whose hook checked the row. The hook authorises exactly the next statement its task runs, on that table; any other next statement discards the authorisation. If your model has hooks of its own, call the tenant helper (`tenant_creating`, `tenant_updating`, `tenant_deleting`) **last**, so nothing in the hook can fail after it authorises the write
  - a mass update or delete whose `WHERE` clause has the current tenant's predicate as a top-level condition and no top-level `OR`, and that doesn't set the tenant column. `for_tenant()` writes the key into the SQL as a literal so the guard can see it.

  Everything else the query builder can produce on a tenant table is refused inside a tenant scope, including `insert`, `insert_get_id`, `upsert`, `truncate`, updates through a table alias, and writes in a CTE. Central code isn't restricted. Reads aren't restricted either, so scope them with `for_tenant()`.

  ::: warning The guard is best effort, and it is not a boundary against raw SQL.
  It reads the statement's text, without its bound values, with a small lexer (comments are stripped, strings and dollar quotes skipped) and refuses what it can't recognise, including `UPDATE ONLY`, `DELETE FROM ONLY`, `table*` and row assignments such as `SET (a, b) = (…)`. But SQL has more ways to write a statement than the guard can read, so **raw SQL on a tenant table is not safe because the guard let it through**, whether or not it spells out the tenant. Native SQLx queries through `laravel::db::sqlx` bypass the guard entirely. Write tenant data with models and `for_tenant()`. Row-level security, which is planned, would replace the guard.
  :::
- **Use the scoped helpers** that `belongs_to_tenant!` adds:

  | Instead of | Use |
  |---|---|
  | `Post::insert(rows)` | `Post::insert_for_tenant([Post::create()..., ...])`: checked creates in one transaction |
  | `Post::upsert(rows, unique_by, updates)` | `Post::upsert_for_tenant([(condition, Post::create()...), ...])`: a scoped `update_or_create` per row, in one transaction |
  | `Post::first_or_create(condition, values)` | `Post::first_or_create_for_tenant(condition, values)?` |
  | `Post::update_or_create(condition, values)` | `Post::update_or_create_for_tenant(condition, values)?` |

**Route model binding.** Laravel's binding (a handler argument of type `Post`, or `Bound<Post>`) finds the row by key alone, so **in single-database mode it returns another tenant's row**. Take `TenantBound<Post>` instead. It responds 404 unless the row belongs to the current tenant:

```rust
async fn show(TenantBound(post): TenantBound<Post>) -> String { post.title }
```

## Keep users inside their tenant

Users of every tenant share one table, so without these layers tenant A's user can sign in on tenant B's host with a password, a remember-me cookie, or an API token.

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
   - A user ID from the session or a remember-me cookie (`find`) resolves only to a user of the current tenant.
   - Outside a tenant scope (central routes), it finds no one.

2. **`EnsureUserBelongsToTenant::<User>`** runs **after** authentication and checks the signed-in user from **any** guard: session, remember-me, or a request guard behind `Authenticate::via`, such as an API-token guard. On a mismatch it logs the user out (rotating their remember token), invalidates the session, and responds `403`. It does nothing in database-per-tenant mode.

The order:

```text
web group (StartSession) → InitializeTenancy → BindSessionToTenant → Authenticate / Authenticate::via::<G>() → EnsureUserBelongsToTenant → handler
```

`TenantUsers` stops logins and lookups across tenants at the source. `EnsureUserBelongsToTenant` is the backstop, and it's the only layer that covers request guards the package doesn't control.

## Tenant-scoped uniqueness validation

Laravel's `unique` rule checks the whole table. In single-database mode, scope it to the current tenant with `filter`, and back it with a composite unique index:

```rust
use laravel::validation::{DatabaseRules, Rule, Rules};

let tenant = tenancy::require_key()?;
let rules = Rules::new().field(
    "slug",
    (Rule::required(), Rule::unique(Post::slug).filter(Post::tenant_id.eq(tenant))),
);
```

```sql
CREATE UNIQUE INDEX posts_tenant_slug ON posts (tenant_id, slug);
```

- When updating, add `.ignore(post.id)`, or `.ignore_route::<Post>("post")`, as usual.
- `exists` rules need the same `filter`, or a request could reference another tenant's row by ID.
