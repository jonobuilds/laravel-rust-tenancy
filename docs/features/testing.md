# Testing

## Introduction

Tests for a tenant-aware application need tenants: a database for each one, migrated, and code that runs as that tenant. The package's `testing` feature gives you two helpers for that, so a test can make a tenant, work in it and throw it away.

This page also shows how to run the example application and its tests, and how to run the package's own test suite if you're contributing.

## Testing your application {#testing-your-application}

Enable the `testing` feature in your dev-dependencies:

```toml
[dev-dependencies]
laravel-rust-tenancy = { version = "0.2.0-beta.7", features = ["testing"] }
```

Use the same version and driver feature as your main dependency on the package. Then write a test:

```rust
use laravel::Application;
use laravel_rust_tenancy::Tenant;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::testing::{as_tenant, with_tenant_database};

use app::models::Project;

/// A tenant for tests. Any type that implements `Tenant` will do.
#[derive(Clone)]
struct TestTeam(String);

impl Tenant for TestTeam {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

#[laravel::test(app = create)]
async fn each_team_keeps_its_projects_apart(_app: Application) {
    let team = TestTeam(format!("test_one_{}", std::process::id()));   // unique per test run

    with_tenant_database(&team, async {
        as_tenant(&team, Project::create().name("Rocket skates")).await.unwrap().unwrap();
        let projects = as_tenant(&team, async { Project::for_tenant()?.get().await }).await.unwrap().unwrap();
        assert_eq!(projects.len(), 1);
    })
    .await
    .unwrap();
}
```

- **`testing::with_tenant_database(&tenant, body)`** provisions the tenant (creates its database, runs your registered `TenantMigrations` and marks it ready), runs `body`, and drops the database afterwards, even if `body` panics. `body` runs outside the tenant scope, so use `as_tenant` inside it.
- **`testing::as_tenant(&tenant, future)`** runs anything awaitable as a tenant, like `tenancy::run`, and boxes it so large framework futures don't overflow a test's stack.

Any type that implements `Tenant` works as a test tenant, so you don't need to build `Team` rows. Give each test its own key, with its name and `std::process::id()`, so tests that run in parallel never share a database.

`with_tenant_database` works in database-per-tenant mode only, and fails with `RequiresDatabaseMode` otherwise. It touches only names with your `database_prefix`, and refuses a database that already exists (`TestDatabaseExists`) rather than reuse leftover data. Drop a leftover with `tenants:drop-database --tenant=KEY --force --orphan`.

The example app's [`tests/tenants.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/tests/tenants.rs) uses both helpers, including through HTTP.

## Running the example app {#running-the-example-app}

The example is a small Laravel Rust application that uses `laravel-rust-tenancy` in **database-per-tenant mode**, the supported mode. Each team (`acme`, `globex`) gets its own PostgreSQL database, and a request to `acme.localhost` runs inside the `acme` tenant.

| Where | What it shows |
|---|---|
| [`src/app.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/src/app.rs) | The provider, the template connection, pinning framework drivers to the central connection, the tenant cache store, central and tenant route groups |
| [`.env.example`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/.env.example) | The settings the boot check requires |
| [`src/models.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/src/models.rs) | `Team` (central, the tenant) and `Project` (in each tenant's database, `tenant_model!`) |
| [`src/tenants.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/src/tenants.rs) | A `TenantFinder` with a keyset `chunk`, and the tenant migrations |
| [`src/handlers.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/src/handlers.rs) | Reading and writing tenant data, `tenancy::current`, and a per-tenant cache counter |

You need Rust 1.99 or newer, and PostgreSQL with a role that may create databases. From a fresh clone:

1. **Start PostgreSQL.** The repository's `compose.yaml` runs one on port 54329, with user and password `tenancy`:

   ```bash
   docker compose up -d postgres
   ```

2. **Create the central database:**

   ```bash
   docker compose exec postgres createdb -U tenancy tenancy_example
   ```

   With your own server, create an empty database and put its URL in `DATABASE_URL` in the next step.

3. **Configure the example:**

   ```bash
   cd examples/saas
   cp .env.example .env
   ```

4. **Run the central migrations** (the `teams` table, with `acme` and `globex`):

   ```bash
   cargo run -- migrate
   ```

5. **Create and migrate the tenant databases** (`example_tenant_acme`, `example_tenant_globex`):

   ```bash
   cargo run -- tenants:create-database --migrate
   ```

6. **Serve it:**

   ```bash
   cargo run
   ```

Then, in another terminal:

```bash
curl http://localhost:8000/
```

```bash
curl -X POST -H 'content-type: application/json' -d '{"name":"Rocket skates"}' http://acme.localhost:8000/projects
```

```bash
curl -X POST -H 'content-type: application/json' -d '{"name":"Doomsday device"}' http://globex.localhost:8000/projects
```

```bash
curl http://acme.localhost:8000/projects
```

```bash
curl http://acme.localhost:8000/visits
```

Acme sees only its own projects, and each team counts its own visits under the same cache key. `http://initech.localhost:8000/projects` (no such team), `http://localhost:8000/projects` (a tenant route on the central domain) and `http://acme.localhost:8000/` (a central route on a tenant's domain) are all 404s. Browsers and curl send `*.localhost` to your machine without any `/etc/hosts` entries.

Other commands to try: `cargo run -- tenants:list`, `cargo run -- tenants:migrate:status`, `cargo run -- tenants:doctor`, and `cargo run -- tenants:drop-database --tenant=acme --force`.

### Running its tests {#its-tests}

```bash
cargo test
```

[`tests/tenants.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/tests/tenants.rs) uses the package's `testing` feature: each test creates the tenant databases it needs with `with_tenant_database`, works in them with `as_tenant`, and drops them afterwards. They need the `.env` and the central migrations from steps 3 and 4.

### Checking it automatically {#check-it-automatically}

```bash
./smoke.sh
```

[`smoke.sh`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/examples/saas/smoke.sh) runs steps 4 to 6, checks every response above, and drops the tenant databases afterwards. CI runs it against a fresh PostgreSQL. Run it with a `.env` and an empty central database in place.

## Testing this package {#testing-this-package}

```bash
cargo test --all-features
```

Every suite runs on each driver. **`TENANCY_TEST_DRIVER`** selects it: `postgres` (the default), `mysql` or `sqlite`. No test is copied per driver; a small helper translates the SQL that differs.

Tests that need a server read it from **`TENANCY_TEST_DATABASE_URL` only**, never `DATABASE_URL`. If it's unset, they print `SKIPPED …` and pass locally, and they fail when `CI=true`. SQLite needs no server: each test process works in a fresh temporary directory and nowhere else.

The `tenancy-redis` tests work the same way with **`TENANCY_TEST_REDIS_URL`**. Use a spare database number, such as `redis://127.0.0.1:6379/15`. They only write keys starting with `tenancy_test_`, and check that the store's `flush` leaves a key outside its prefix alone.

The tests only create, migrate and drop databases named `tenancy_test_*`. Each run first sweeps leftovers with that prefix, and each test drops its databases even when it fails. The test database manager is restricted to the prefix, so it refuses to touch anything else.

### PostgreSQL {#set-up-a-test-role}

```sql
CREATE ROLE tenancy_test LOGIN CREATEDB;
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features
```

Use a dedicated, non-superuser role. The tests need only `LOGIN` and `CREATEDB`; needing more would be a package bug. With a local PostgreSQL (for example Laravel Herd's), run the `CREATE ROLE` above once as an admin.

The example URL assumes local trust authentication. Add a password to the role and the URL if your server needs one.

### MySQL

```sql
CREATE USER 'tenancy_test'@'127.0.0.1' IDENTIFIED BY '';
GRANT ALL PRIVILEGES ON `tenancy\_test\_%`.* TO 'tenancy_test'@'127.0.0.1';
```

```bash
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://tenancy_test@127.0.0.1:3306/information_schema cargo test --all-features
```

Use a dedicated user whose grants cover only `tenancy_test_*` databases. In a grant `_` is a wildcard, so escape it, as above. The tests connect to `information_schema`, which every user can read, as their central database.

### SQLite

```bash
TENANCY_TEST_DRIVER=sqlite cargo test --all-features
```

### Docker

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

[compose.yaml](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/compose.yaml) starts PostgreSQL on port 54329.

## Contributing

Enable the pre-commit hook once per clone. It runs `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings` and rustdoc with warnings as errors, as CI does:

```bash
git config core.hooksPath .githooks
```

The tests that need PostgreSQL are described under [Testing this package](#testing-this-package).

## Under the hood

### What CI runs {#what-ci-runs}

CI ([.github/workflows/ci.yml](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/.github/workflows/ci.yml)) runs the full quality bar, with the tests once per driver against PostgreSQL 16 and 18 and MySQL 8.4 service containers and a temporary SQLite directory:

- `fmt --check`
- clippy with `-D warnings`, with all features and with each driver feature on its own
- tests, on PostgreSQL 16, PostgreSQL 18, MySQL and SQLite
- doc tests
- rustdoc with `-D warnings`
- the example app, from a fresh clone with its documented steps, and its tests
- `tenancy:install` in a new application
- the documentation site, for dead links and anchors
- a build check on Rust 1.99
