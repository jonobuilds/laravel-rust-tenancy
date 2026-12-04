# Tenant settings

Each tenant can keep named settings of its own, such as the name it shows for the application, the address its emails come from, or a footer for its invoices. The `settings` module stores them in one central table and reads them inside the tenant's scope. It works on PostgreSQL, MySQL and SQLite, in both modes.

## Per-tenant configuration

The framework reads its configuration once, at boot, for the whole process. It can't yet change a value such as `APP_NAME` or `MAIL_FROM_ADDRESS` for one tenant's scope. **Until it can, this store is the package's answer to per-tenant configuration.** Keep what varies by tenant here, and read it where your code would otherwise read `laravel::config()`. The two most common cases have helpers, `settings::app_name()` and `settings::mail_from()`, which fall back to the configured values.

## Set up

Register the migration and run `migrate`. It creates the central `tenant_settings` table:

```rust
laravel::Application::configure()
    .with_migrations(laravel_rust_tenancy::settings::migrations());
```

```bash
cargo run -- migrate
```

## Read and write

Every function works on the current tenant's settings, and **fails with `NoTenant` outside a tenant scope**. Tenant code can't name another tenant's settings, and central code can't read settings without entering a tenant.

```rust
use laravel_rust_tenancy::settings;

// Inside a tenant scope: a request, a job, or a command run with `tenants:run`.
settings::set("invoice.footer", "Thanks for your business")?.await?;
let footer: Option<String> = settings::get("invoice.footer").await?;
let reminders: u32 = settings::get_or("invoice.reminders", 3).await?;
let everything = settings::all().await?;   // name to JSON value
settings::forget("invoice.footer").await?;
```

- **Values are any `serde` type**, stored as JSON, up to 60,000 bytes. Reading a value as the wrong type fails with `InvalidSetting` (`422`) rather than returning a default.
- **Names** are 1 to 191 bytes with no control characters, and are compared byte for byte.
- `set` checks the name and value and serialises the value at once, inside the current scope, then returns the write for you to await.

Central code that manages a tenant's settings, such as an admin screen, enters the tenant first:

```rust
let acme = tenants.find(&TenantKey::parse("acme")?).await?.expect("acme exists");
acme.run(async { settings::set_app_name("Acme Portal").await }).await?;
```

When you delete a tenant, call `settings::forget_all()` inside its scope first.

## The application name and the mail sender

```rust
let name = settings::app_name().await?;   // the tenant's `app.name`, or `APP_NAME`
let from = settings::mail_from().await?;  // a `laravel::mail::Address`

Message::new().from(from).subject(format!("Welcome to {name}"));
```

- `settings::set_app_name(name)` sets `app.name`.
- `settings::set_mail_from(address, Some(name))` sets `mail.from.address` and `mail.from.name`. Without a name, the stored name is removed and the sender's name is the tenant's application name.
- Without `mail.from.address`, `mail_from()` returns the configured sender (`MAIL_FROM_ADDRESS` and `MAIL_FROM_NAME`) unchanged.

**These values end up in email headers and page titles, so they're checked.** No control characters are allowed, so a line break can't start another header. The address must look like a single address: one `@`, a dot in the domain, and no spaces, commas or angle brackets. A value written past the helpers, with `settings::set` or directly in the table, is checked again when it's read, and fails with `InvalidSetting` rather than reaching a header.

Your mail provider still decides what it will send from. Most send only from domains you've verified with them.

## Caching

Each tenant's settings are read from the table once and cached as one map in the tenant's cache ([`TenantCache`](./cache) on the default store), for up to five minutes (`settings::CACHE_TTL`).

- **A write through the module takes effect at once**, in every process that shares the cache store. Each write gives the tenant's settings a new version in the cache, and readers look for the map under the current version. A reader that loaded the table just before a write caches what it read under the old version, which nothing reads again.
- **A row changed directly in the database** shows up within `CACHE_TTL`.
- With the in-memory store (`tenancy-memory`), each process has its own cache, so a write in one process reaches the others within `CACHE_TTL`. Use the Redis store (`tenancy-redis`) to share it.
- A cache that fails is skipped: settings are read from the table.
