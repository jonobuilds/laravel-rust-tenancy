# Settings {#tenant-settings}

## Introduction

Each tenant can keep named settings of its own: the name it shows for the application, the address its emails come from, or a footer for its invoices. The `settings` module stores them in one central table and reads them inside the tenant's scope.

You'd want it whenever something that is configuration in a single-tenant app should differ per tenant. The framework reads its configuration once, at boot, for the whole process, so it can't yet change `APP_NAME` or `MAIL_FROM_ADDRESS` for one tenant. **Until it can, this store is the package's answer to per-tenant configuration**: keep what varies by tenant here, and read it where your code would otherwise read `laravel::config()`.

It works on PostgreSQL, MySQL and SQLite, in both modes.

## Setting up {#set-up}

Register the migration, then run `migrate`. It creates the central `tenant_settings` table:

```rust
laravel::Application::configure()
    .with_migrations(laravel_rust_tenancy::settings::migrations());
```

```bash
cargo run -- migrate
```

## Reading and writing settings {#read-and-write}

```rust
use laravel_rust_tenancy::settings;

// Inside a tenant scope: a request, a job, or a command run with `tenants:run`.
settings::set("invoice.footer", "Thanks for your business")?.await?;
let footer: Option<String> = settings::get("invoice.footer").await?;
let reminders: u32 = settings::get_or("invoice.reminders", 3).await?;
let everything = settings::all().await?;   // name to JSON value
settings::forget("invoice.footer").await?;
```

Every function works on the current tenant's settings, and **fails with `NoTenant` outside a tenant scope**. Tenant code can't name another tenant's settings, and central code can't read settings without entering a tenant.

- **Values are any `serde` type**, stored as JSON, up to 60,000 bytes. Reading a value as the wrong type fails with `InvalidSetting` (`422`) rather than returning a default.
- **Names** are 1 to 191 bytes with no control characters, and are compared byte for byte.
- `set` checks the name and value and serialises the value at once, inside the current scope, then returns the write for you to await.

### From central code

An admin screen that manages a tenant's settings enters the tenant first:

```rust
let acme = tenants.find(&TenantKey::parse("acme")?).await?.expect("acme exists");
acme.run(async { settings::set_app_name("Acme Portal").await }).await?;
```

### When you delete a tenant

Call `settings::forget_all()` inside the tenant's scope before you delete it, or delete its `tenant_settings` rows centrally, as the [scheduled deletion](/features/scheduled-deletion#set-up) example does.

## Per-tenant application name and mail sender {#the-application-name-and-the-mail-sender}

```rust
use laravel::mail::Message;
use laravel_rust_tenancy::settings;

let name = settings::app_name().await?;   // the tenant's `app.name`, or `APP_NAME`
let from = settings::mail_from().await?;  // a `laravel::mail::Address`

Message::new().from(from).subject(format!("Welcome to {name}"));
```

These two are the most common per-tenant values, so they have helpers that fall back to the configured values.

- `settings::set_app_name(name)` sets `app.name`.
- `settings::set_mail_from(address, Some(name))` sets `mail.from.address` and `mail.from.name`. Without a name, the stored name is removed and the sender's name is the tenant's application name.
- Without `mail.from.address`, `mail_from()` returns the configured sender (`MAIL_FROM_ADDRESS` and `MAIL_FROM_NAME`) unchanged.

**These values end up in email headers and page titles, so they're checked.** No control characters are allowed, so a line break can't start another header. The address must look like a single address: one `@`, a dot in the domain, and no spaces, commas or angle brackets. A value written past the helpers, with `settings::set` or directly in the table, is checked again when it's read, and fails with `InvalidSetting` rather than reaching a header.

### Sending from the tenant's address {#sending}

`mail::from_tenant` puts the tenant's sender on any mailable, so you don't pass the address around:

```rust
use laravel_rust_tenancy::mail::from_tenant;
use laravel_rust_tenancy::settings;

settings::set_mail_reply_to(Some("help@acme.com")).await?;

// Inside the tenant's scope:
let invoice = from_tenant(InvoiceMail { total }).await?;
laravel::mail::to(&customer.email).queue(invoice).await?;
```

- The tenant's own `mail.from.address` replaces the mailable's sender, and its `mail.reply_to.address` is added. What the tenant hasn't set stays as the mailable has it.
- **It works queued too.** The framework renders a queued email when you queue it, inside the tenant's scope. The worker only delivers it, [outside any tenant](/features/queued-jobs#sending-mail-and-notifications).
- In tests, a mail fake records `FromTenant<InvoiceMail>`.

Your mail provider still decides what it will send from. Most send only from domains you've verified with them.

## Per-tenant configuration {#per-tenant-configuration}

Anything else that varies by tenant works the same way: pick a name, `set` it once (from your signup flow or an admin screen), and `get_or` it with the configured value as the default where your code would read `laravel::config()`.

## How changes reach other processes {#caching}

Each tenant's settings are read from the table once and cached as one map in the tenant's cache ([`TenantCache`](./cache) on the default store), for up to five minutes (`settings::CACHE_TTL`).

- **A write through the module takes effect at once**, in every process that shares the cache store.
- **A row changed directly in the database** shows up within `CACHE_TTL`.
- With the in-memory store (`tenancy-memory`), each process has its own cache, so a write in one process reaches the others within `CACHE_TTL`. Use the Redis store (`tenancy-redis`) to share it.
- A cache that fails is skipped: settings are read from the table.

## Under the hood

Each write gives the tenant's settings a new version in the cache, and readers look for the map under the current version. A reader that loaded the table just before a write caches what it read under the old version, which nothing reads again. That's why a write through the module is seen at once, with no stale map left behind.
