# Pending databases

A new tenant normally waits for its database to be created and every tenant migration to run. With a **pending pool**, the package makes and migrates databases ahead of time, and a new tenant gets one by a rename. Signup then takes about as long as one `ALTER DATABASE … RENAME` (or, on SQLite, a hard link) plus any migration added since the database was made.

Pending databases work in database-per-tenant mode with **PostgreSQL and SQLite** tenants. MySQL can't rename a database, so on MySQL every part of it refuses with `PendingDatabases`, and the application refuses to boot with the pool on.

## Setting it up

1. Register the central tables and run `migrate`. The pool's table is `pending::migrations()`. On a PostgreSQL or MySQL central database its locks are rows of `tenant_database_user_locks`, from `mysql_users::migrations()`:

   ```rust
   Application::configure()
       .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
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

## What a pending database is

A pending database is named `pending_database_prefix` followed by 24 random lowercase letters and digits. Neither prefix may start with the other, compared without case. A tenant's database is always `{database_prefix}{key}`, so no key can name a pending database, and no request, command, orphan check or tenant account ever reaches one: `tenants:list` and `tenants:usage` list tenants, never pending databases, and [scheduled deletion](/features/scheduled-deletion) drops only the tenant's own database, which, once claimed, is the renamed pending one. Only the pool's own code may create, drop or rename a database under the pending prefix.

Each one has a row in `tenant_pending_databases` with:

- its **state**: `creating`, `available` or `claiming`
- the **identity** its marker carries
- the tenant migrations it was **built with**
- while it's claimed, the key of the tenant **claiming** it, and nothing else

Its marker says `pending`. **A pending marker is never ready.** Requests refuse it, and provisioning, `tenants:migrate` and `tenants:mark-ready` won't continue it. That holds even if someone renames a pending database to a tenant's name by hand.

## Making them

`tenants:pending-create COUNT` makes `COUNT` databases. `tenants:pending-create --fill` makes as many as the pool lacks; with the pool off it does nothing and succeeds. Both run under the pool's lock (`pending:pool` in the central lock table), so two runs can't overshoot. For each database:

1. A row, state `creating`, before the database exists.
2. The database. With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant), `PUBLIC` loses `CONNECT` and `TEMPORARY` on it at once. A pending database has no tenant roles: they are made when it's claimed.
3. Under its migration lock: the `pending` marker, then the tenant migrations, outside any tenant scope.
4. With a role per tenant, the checks a grant run makes first: `EXECUTE` default-deny for `PUBLIC`, and a refusal for an unpinned `SECURITY DEFINER` routine or an object another role owns.
5. The state becomes `available`.

A failure at any step drops the database and the row.

**A tenant migration that needs a tenant refuses the pool.** A migration that calls a tenant-scoped helper, such as `tenancy::require_key`, fails outside a tenant scope. `tenants:pending-create` then fails with an error that names it. Make the migration work without a tenant, or leave the pool off. While a pending database is built, a query on any connection other than the one it's built on is refused. A migration that ignores its transaction and uses the default connection can't reach the central database.

**Seeders don't run** on pending databases, just as `Tenants::provision` runs none. Seed a tenant after it's provisioned, as you would without the pool.

## Claiming one

`Tenants::provision_from_pending` is for a **new** tenant: one with no database identity stored. A tenant with an identity stored is refused; use `Tenants::resume_provisioning` for one whose provisioning stopped part-way. Under the tenant's claim lock (`claim:{key}` in the central lock table, and with a role per tenant its `roles:{key}` lock as well):

1. If the tenant's database already exists, it fails with `DatabaseExists`. **An existing database is never adopted**, and nothing falls back.
2. It takes the oldest `available` row with one conditional update to `claiming`, so two claims never take the same one.
3. **Stale:** a database built with tenant migrations that aren't the start of today's list, in order (one was removed, renamed or reordered), is dropped and the next one is tried. A database built before a migration was *added* is fine: the claim runs the new one.
4. A new identity is stored on the tenant's row before the database is the tenant's.
5. **Spoiled:** under its migration lock, its marker must still say `pending`, with exactly the identity its row recorded, compared byte for byte. It then says `provisioning` with the tenant's identity. Otherwise it's spoiled: dropped with a warning and a `PendingDatabaseDiscarded` event, and the next one is tried.
6. It's renamed to `{database_prefix}{key}`. If a database with that name appeared meanwhile, the claim fails with `DatabaseExists`, the stored identity is removed again, and the pending database is dropped.
7. The tenant's row is read again. If it no longer stores the identity the claim stored (something that doesn't take the claim lock changed it, such as the application's own code), the database is dropped and the claim fails with `IdentityConflict`: it never reports a tenant whose identity is gone.
8. With a role per tenant, the tenant's roles are created inside the tenant's lock. The step ends by logging in with the stored credential.
9. Provisioning then continues as `Tenants::resume_provisioning` would: migrations added since the database was built, the grant run (with its checks again), and `ready`.

**An empty pool falls back** to ordinary provisioning, and the report has `from_pool: false`. So does a pool whose every candidate was stale or spoiled. With the pool off (`pending_pool_size = 0`), `provision_from_pending` is `provision`.

```rust
#[derive(Debug, Clone, laravel::event::Event)]
pub struct PendingDatabaseDiscarded {
    pub database: String,
    pub reason: String,
}
```

Listen for it to alert on spoiled databases: a pending database whose marker changed was touched by something other than the package.

## Locks

| Central database | The pool's lock | A claim's lock |
|---|---|---|
| PostgreSQL, MySQL | the row `pending:pool` of `tenant_database_user_locks` | the tenant's row, `claim:{key}` |
| SQLite | a lock file, `{pending_database_prefix}pool-lock`, in `sqlite_directory` | one lock file for every claim, `{pending_database_prefix}claims-lock` |

On a SQLite central database the lock table can't be locked by row, so claims there are serialised through one file.

**A deprovision waits for a claim.** While the pool is on (`pending_pool_size` above `0`), `Tenants::deprovision`, `tenants:drop-database`, scheduled deletion and `tenants:migrate-fresh` take the tenant's claim lock before they read its row, and hold it until the database is dropped. A claim and a deprovision of one tenant therefore never interleave: one runs wholly before the other. A deprovision that can't take the lock within `migration_lock_timeout` fails having changed nothing, and can be run again.

## Checking and clearing

- `tenants:pending-list` prints each row with its state, when it was made and what's wrong with it, then a count per state.
- `tenants:doctor` prints the same with the pool on. With the pool off, it prints only what the pool left behind. It reports:
  - rows whose database is missing
  - databases built with stale migrations
  - databases under the pending prefix that no row records

  These are warnings: doctor never calls a pending database an orphan.
- `tenants:pending-clear` drops every pending database that isn't being claimed. `--stale=MINUTES` also clears claims older than that which never finished, and says what to do for the tenant that made them. `--unrecorded` also drops databases under the pending prefix that no row records, but only those whose marker says `pending`: a database that merely has the prefix, such as one made by hand, is left as it is and reported, and the command exits `1`. Another application's pool on the same server with the same prefix does carry pending markers, so give each application its own `pending_database_prefix`.

**One database the pool can't use never stops the rest.** A file that isn't a plain SQLite file with one name (a symlink, or a file with another hard link) is refused by every path, as it always was. `tenants:pending-list` and `tenants:doctor` now list it with the reason and go on; `tenants:pending-clear` leaves it as it is, says why, clears everything else, and exits `1`. Remove such a file by hand once you know what it is.

**A SQLite claim stopped in the middle of its rename.** SQLite's rename is a hard link to the tenant's name, then the removal of the pending name. A claim killed between the two leaves one file under both names, which every other path refuses. `tenants:pending-list` shows the row as "stopped in the middle of its rename", and `tenants:pending-clear --stale=MINUTES` (once the claim is older than that) recognises exactly this state, one regular file with these two names and no others, no `-wal`, `-shm` or `-journal` beside it, and finishes the rename by removing the pending name. Then finish the tenant with `tenants:migrate --tenant=KEY`. If the claim was killed before it marked the database as the tenant's, which only a database changed by hand can be, the database is dropped instead and the tenant provisioned again.

## With a role per tenant

On PostgreSQL with `tenant_database_users`:

- A pending database has no tenant roles, and `PUBLIC` can't connect to it.
- The `EXECUTE` default-deny and the `SECURITY DEFINER` check run when it's migrated, and again at claim.
- The tenant's roles are created at claim, inside the tenant's lock, and the claim ends by logging in with the stored credential.
