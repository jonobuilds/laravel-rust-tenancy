# Pending databases

## Introduction

A new tenant normally waits for its database to be created and every tenant migration to run. With a **pending pool**, the package makes and migrates databases ahead of time, and a new tenant gets one by a rename. Signup then takes about as long as one `ALTER DATABASE … RENAME` (on SQLite a hard link, on MySQL a `RENAME TABLE`) plus any migration added since the database was made.

Pending databases work in database-per-tenant mode, on every driver. **MySQL can't rename a database**, so there the tenant's database is made empty and every table moves to it in one `RENAME TABLE`. That moves tables, with their indexes and foreign keys, but not views, triggers, routines or events, so on MySQL filling the pool refuses tenant migrations that make one (`PendingDatabases`).

## Setting it up {#setting-it-up}

1. Register the central tables and run `migrate`. The pool's table is `pending::migrations()`. On a PostgreSQL or MySQL central database its locks are rows of `tenant_database_user_locks`, from `tenant_users::migrations()`:

   ```rust
   Application::configure()
       .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
       .with_migrations(laravel_rust_tenancy::pending::migrations())
   ```

2. Turn the pool on:

   ```rust
   let tenancy = config.section_mut::<TenancyConfig>();
   tenancy.pending_pool_size = 10;
   // The default. Neither it nor `database_prefix` may start with the other.
   tenancy.pending_database_prefix = "pending_".into();
   ```

3. Schedule the top-up. This one line runs `tenants:pending-create --fill` every five minutes:

   ```rust
   Application::configure().with_schedule(|schedule, _config| {
       laravel_rust_tenancy::pending::schedule_top_up(schedule);
   });
   ```

4. Provision new tenants with `Tenants::provision_from_pending` instead of `Tenants::provision`:

   ```rust
   let report = tenants.provision_from_pending(&team).await?;
   if !report.from_pool {
       // The pool was empty: the database was created and migrated now, as `provision` does.
   }
   ```

If several applications share one database server, give each its own `pending_database_prefix`: see [Clearing the pool](#checking-and-clearing).

## Writing migrations the pool can run {#migrations-the-pool-can-run}

A pending database is migrated before any tenant owns it, outside any tenant scope. So **a tenant migration that needs a tenant refuses the pool**: one that calls a tenant-scoped helper, such as `tenancy::require_key`, fails, and `tenants:pending-create` fails with an error that names it. Make the migration work without a tenant, or leave the pool off.

While a pending database is built, a query on any connection other than the one it's built on is refused, so a migration that ignores its transaction and uses the default connection can't reach the central database.

**Seeders don't run** on pending databases, just as `Tenants::provision` runs none. Seed a tenant after it's provisioned, as you would without the pool.

## Provisioning from the pool {#provisioning-from-the-pool}

`Tenants::provision_from_pending` is for a **new** tenant: one with no database identity stored. A tenant with an identity stored is refused; use `Tenants::resume_provisioning` for one whose provisioning stopped part-way.

It takes the oldest available database, checks that nothing has touched it, renames it to the tenant's name (`tenant_acme`), runs any migration added since it was built, and marks the tenant ready. [Claiming one](#claiming-one) has every step.

- **An existing database is never adopted.** If the tenant's database already exists, the claim fails with `DatabaseExists`, and nothing falls back.
- **An empty pool falls back** to ordinary provisioning, and the report has `from_pool: false`. So does a pool whose every candidate was stale (built with a migration since removed, renamed or reordered) or spoiled (changed by something other than the package): those are dropped.
- **With the pool off** (`pending_pool_size = 0`), `provision_from_pending` is `provision`.

### Alerting on spoiled databases {#alerting-on-spoiled-databases}

```rust
#[derive(Debug, Clone, laravel::event::Event)]
pub struct PendingDatabaseDiscarded {
    pub database: String,
    pub reason: String,
}
```

A spoiled database is dropped with a warning and a `PendingDatabaseDiscarded` event. Listen for it to alert: a pending database whose marker changed was touched by something other than the package.

If it can't be dropped, `reason` says so, and its row stays in state `claiming`. `tenants:pending-clear --stale=MINUTES` drops both.

## Checking and clearing the pool {#checking-and-clearing}

```bash
cargo run -- tenants:pending-list
```

`tenants:pending-list` prints each pending database with its state, when it was made and what's wrong with it, then a count per state. `tenants:doctor` prints the same with the pool on, and with the pool off only what the pool left behind. It warns about rows whose database is missing, databases built with stale migrations, and databases under the pending prefix that no row records. It never calls a pending database an orphan.

```bash
cargo run -- tenants:pending-clear
```

`tenants:pending-clear` drops every pending database that isn't being claimed.

- `--stale=MINUTES` also clears claims older than that which never finished, and says what to do for the tenant that made them.
- `--unrecorded` also drops databases under the pending prefix that no row records, but only those whose marker says `pending`. A database that merely has the prefix, such as one made by hand, is left as it is and reported, and the command exits `1`. Another application's pool on the same server with the same prefix does carry pending markers, so give each application its own `pending_database_prefix`.

**One database the pool can't use never stops the rest.** A file that isn't a plain SQLite file with one name (a symlink, or a file with another hard link) is refused by every path. `tenants:pending-list` and `tenants:doctor` list it with the reason and go on; `tenants:pending-clear` leaves it as it is, says why, clears everything else, and exits `1`. Remove such a file by hand once you know what it is.

### Finishing a SQLite claim that stopped {#finishing-a-sqlite-claim}

```bash
cargo run -- tenants:pending-clear --stale=30
```

```bash
cargo run -- tenants:migrate --tenant=acme
```

SQLite's rename is a hard link to the tenant's name, then the removal of the pending name. A claim killed between the two leaves one file under both names, which every other path refuses. `tenants:pending-list` shows the row as "stopped in the middle of its rename". Once the claim is older than `--stale`, `tenants:pending-clear` finishes the rename by removing the pending name; then finish the tenant with `tenants:migrate --tenant=KEY`. See [Under the hood](#a-sqlite-claim-stopped-in-its-rename) for the exact state it recognises.

## Under the hood

### What a pending database is {#what-a-pending-database-is}

A pending database is named `pending_database_prefix` followed by 24 random lowercase letters and digits. Neither prefix may start with the other, compared without case. A tenant's database is always `{database_prefix}{key}`, so no key can name a pending database, and no request, command, orphan check or tenant account ever reaches one: `tenants:list` and `tenants:usage` list tenants, never pending databases, and [scheduled deletion](/features/scheduled-deletion) drops only the tenant's own database, which, once claimed, is the renamed pending one. Only the pool's own code may create, drop or rename a database under the pending prefix.

Each one has a row in `tenant_pending_databases` with:

- its **state**: `creating`, `available` or `claiming`
- the **identity** its marker carries
- the tenant migrations it was **built with**
- while it's claimed, the key of the tenant **claiming** it, and nothing else

Its marker says `pending`. **A pending marker is never ready.** Requests refuse it, and provisioning, `tenants:migrate` and `tenants:mark-ready` won't continue it. That holds even if someone renames a pending database to a tenant's name by hand.

### Making them {#making-them}

`tenants:pending-create COUNT` makes `COUNT` databases. `tenants:pending-create --fill` makes as many as the pool lacks; with the pool off it does nothing and succeeds. Both run under the pool's lock (`pending:pool` in the central lock table), so two runs can't overshoot. For each database:

1. A row, state `creating`, before the database exists.
2. The database. With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant), `PUBLIC` loses `CONNECT` and `TEMPORARY` on it at once. A pending database has no tenant roles: they are made when it's claimed.
3. Under its migration lock: the `pending` marker, then the tenant migrations, outside any tenant scope.
4. With a role per tenant, the checks a grant run makes first: `EXECUTE` default-deny for `PUBLIC`, and a refusal for an unpinned `SECURITY DEFINER` routine or an object another role owns.
5. The state becomes `available`.

A failure at any step drops the database and the row. A run killed after it recorded a row leaves it in `creating`, which `--fill` counts: see [Known limits](/project/known-limits).

### Claiming one {#claiming-one}

Under the tenant's claim lock (`claim:{key}` in the central lock table, and with a role per tenant its `roles:{key}` lock as well):

1. If the tenant's database already exists, it fails with `DatabaseExists`.
2. It takes the oldest `available` row with one conditional update to `claiming`, so two claims never take the same one.
3. **Stale:** a database built with tenant migrations that aren't the start of today's list, in order (one was removed, renamed or reordered), is dropped and the next one is tried. A database built before a migration was *added* is fine: the claim runs the new one.
4. A new identity is stored on the tenant's row before the database is the tenant's.
5. **Spoiled:** under its migration lock, its marker must still say `pending`, with exactly the identity its row recorded, compared byte for byte. It then says `provisioning` with the tenant's identity. Otherwise it's spoiled: dropped with a warning and a `PendingDatabaseDiscarded` event, and the next one is tried.
6. It's renamed to `{database_prefix}{key}`. If a database with that name appeared meanwhile, the claim fails with `DatabaseExists`, the stored identity is removed again, and the pending database is dropped. A pending database's row goes only once its database has: one that couldn't be dropped keeps it, for `tenants:pending-clear --stale=MINUTES`.
7. The tenant's row is read again. If it no longer stores the identity the claim stored (something that doesn't take the claim lock changed it, such as the application's own code), the database is dropped and the claim fails with `IdentityConflict`: it never reports a tenant whose identity is gone.
8. With a role per tenant, the tenant's roles are created inside the tenant's lock. The step ends by logging in with the stored credential.
9. Provisioning then continues as `Tenants::resume_provisioning` would: migrations added since the database was built, the grant run (with its checks again), and `ready`.

### Locks {#locks}

| Central database | The pool's lock | A claim's lock |
|---|---|---|
| PostgreSQL, MySQL | the row `pending:pool` of `tenant_database_user_locks` | the tenant's row, `claim:{key}` |
| SQLite | a lock file, `{pending_database_prefix}pool-lock`, in `sqlite_directory` | one lock file for every claim, `{pending_database_prefix}claims-lock` |

On a SQLite central database the lock table can't be locked by row, so claims there are serialised through one file.

**A deprovision waits for a claim.** While the pool is on (`pending_pool_size` above `0`), `Tenants::deprovision`, `tenants:drop-database`, scheduled deletion and `tenants:migrate-fresh` take the tenant's claim lock before they read its row, and hold it until the database is dropped. A claim and a deprovision of one tenant therefore never interleave: one runs wholly before the other. A deprovision that can't take the lock within `migration_lock_timeout` fails having changed nothing, and can be run again.

### A SQLite claim stopped in its rename {#a-sqlite-claim-stopped-in-its-rename}

`tenants:pending-clear --stale=MINUTES` recognises exactly this state: one regular file with these two names and no others, and no `-wal`, `-shm` or `-journal` beside it. If the claim was killed before it marked the database as the tenant's, which only a database changed by hand can be, the database is dropped instead and the tenant provisioned again.

### With a role per tenant {#with-a-role-per-tenant}

On PostgreSQL with `tenant_database_users`:

- A pending database has no tenant roles, and `PUBLIC` can't connect to it.
- The `EXECUTE` default-deny and the `SECURITY DEFINER` check run when it's migrated, and again at claim.
- The tenant's roles are created at claim, inside the tenant's lock, and the claim ends by logging in with the stored credential.
