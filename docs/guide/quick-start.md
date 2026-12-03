# Quick start: database per tenant

The [example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas) is a complete, runnable version of these steps, with instructions.

**1. Add the package and its provider.**

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.6", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.10"
```

These steps use PostgreSQL. For MySQL or SQLite, swap the features as [MySQL](/database/mysql) and [SQLite](/database/sqlite) show; SQLite also needs `sqlite_directory`.

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

**2. Say what a tenant is, and how to find one.** A tenant's key is `[a-z0-9_-]{1,64}`. Implement `chunk` too, as a keyset query, so the `tenants:*` commands can walk every tenant. (For a key in one column, [`tenant_finder!`](/database/creating-and-removing-tenants#the-row-and-the-finder) writes this for you.)

```rust
impl Tenant for Team {
    fn tenant_key(&self) -> String { self.slug.clone() }
}

impl TenantFinder for Teams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Team::query().filter(col("slug").eq(key.as_str().to_owned())).first().await
    }

    async fn chunk(&self, after: Option<&TenantKey>, limit: NonZeroUsize) -> laravel::Result<Vec<Team>> {
        let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
        Team::query().filter(col("slug").gt(after)).order_by("slug").limit(limit.get() as u64).get().await
    }
}
```

**3. Configure it.** The application **refuses to boot** in database-per-tenant mode until the configuration is safe: a template connection for tenant databases, every database-backed framework driver pinned to the central connection (so sessions and queued jobs aren't written into tenant databases), a non-empty database prefix, and a default cache store that keeps tenants apart.

```rust
.with_config(|config, _env| {
    let central = config.database.default.clone();             // the connection DATABASE_URL defines
    let template = config.database.connections[&central].clone();
    config.database.add_connection("tenant_template", template);  // tenant connections copy it

    config.queue.batches.connection = Some(central.clone());    // the rest via .env, below
    config.cache.add_store("tenant", StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER));
    config.cache.default = "tenant".into();

    let tenancy = config.section_mut::<TenancyConfig>();
    tenancy.central_connection = Some(central);
    tenancy.central_domains = vec!["example.com".into()];
    tenancy.database_prefix = "tenant_".into();                 // acme → tenant_acme
})
```

```dotenv
DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
SESSION_CONNECTION=postgres
```

**4. Register the finder and the tenant migrations.**

```rust
.with_services(|app| {
    app.instance(Tenants::new(Teams));
    app.instance(TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    ));
})
```

**5. Route central and tenant requests.** `InitializeTenancy` resolves the tenant and runs the rest of the request inside it; an unknown tenant is a 404. `EnsureCentral` keeps central routes on the central domains. Add `BindSessionToTenant` to both groups in the `web` group (see [Sessions](/features/sessions)):

```rust
routing.web(|route| {
    route.middleware(EnsureCentral).middleware(BindSessionToTenant).group(|route| {
        route.get("/", landing);
    });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/projects", projects);
        });
});
```

**6. Declare tenant models, and read with `for_tenant()`.**

```rust
#[model]
pub struct Project { pub id: i64, pub name: String }

tenant_model!(Project);

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;   // the tenant's own database
    // ...
}
```

**7. Create the tenant databases and migrate them.**

```bash
cargo run -- migrate
```

```bash
cargo run -- tenants:create-database --migrate
```

Other resolvers: `DomainResolver` (a lookup from the full host, for tenant-owned domains), `PathResolver` and `HeaderResolver` (read [its warning](/features/resolvers-and-middleware#headerresolver) first).

## Next

Read [How isolation works](./how-isolation-works), and in particular its [Essentials](./how-isolation-works#essentials), before writing tenant code.
