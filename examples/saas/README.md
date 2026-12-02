# Example: one database per team

A small Laravel Rust application that uses `laravel-rust-tenancy` in **database-per-tenant mode**, the supported mode. Each team (`acme`, `globex`) gets its own PostgreSQL database, and a request to `acme.localhost` runs inside the `acme` tenant.

| Where | What it shows |
|---|---|
| [`src/app.rs`](src/app.rs) | The provider, the template connection, pinning framework drivers to the central connection, the tenant cache store, central and tenant route groups |
| [`.env.example`](.env.example) | The settings the boot check requires |
| [`src/models.rs`](src/models.rs) | `Team` (central, the tenant) and `Project` (in each tenant's database, `tenant_model!`) |
| [`src/tenants.rs`](src/tenants.rs) | A `TenantFinder` with a keyset `chunk`, and the tenant migrations |
| [`src/handlers.rs`](src/handlers.rs) | Reading and writing tenant data, `tenancy::current`, and a per-tenant cache counter |

## Run it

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

## Its tests

[`tests/tenants.rs`](tests/tenants.rs) uses the package's `testing` feature: each test creates the tenant databases it needs with `with_tenant_database`, works in them with `as_tenant`, and drops them afterwards. They need the `.env` and the central migrations from steps 3 and 4:

```bash
cargo test
```

## Check it automatically

[`smoke.sh`](smoke.sh) runs steps 4 to 6, checks every response above, and drops the tenant databases afterwards. CI runs it against a fresh PostgreSQL. With a `.env` and an empty central database in place:

```bash
./smoke.sh
```
