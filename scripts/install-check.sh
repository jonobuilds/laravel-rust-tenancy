#!/usr/bin/env bash
# `tenancy:install` end to end: make a new application with the package's `Installer`, run
# `tenancy:install`, make the edits it prints, build, migrate, add a tenant, and list it (in
# database-per-tenant mode, after creating its database). Fails if any step does.
#
# usage: scripts/install-check.sh postgres|mysql|sqlite [single|users]
#        scripts/install-check.sh postgres starter
#
# It also checks the default cache store is the persistent `tenancy-database` one, with the
# central migration for its tables, in either mode. `users` is database mode with `--users`:
# each tenant's database gets the `users` table.
#
# `starter` starts instead from Laravel's default Rust starter kit (github.com/laravel/rust,
# branch 0.x, at STARTER_REF, a pinned commit by default): it adds the package beside the
# starter's own `laravel-rust` line, runs `tenancy:install`, makes the edits it prints to
# `src/lib.rs`, `src/app.rs` and `.env` (changing existing lines in place, as it says), adds a
# central and a tenant route on `/`, and serves both hosts. PostgreSQL only, like the starter.
#
# For PostgreSQL and MySQL, DATABASE_URL must name an existing, empty central database, on a
# server where its user may create databases; tenant databases are named
# `install_check_<key>` (TENANCY_DATABASE_PREFIX overrides it) and dropped at the end. SQLite
# works in a temporary directory. CI runs it; set CARGO_TARGET_DIR to share a build.
set -euo pipefail

driver=${1:?usage: install-check.sh postgres|mysql|sqlite [single|users|starter]}
mode=${2:-database}
repo=$(cd "$(dirname "$0")/.." && pwd)
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
fail() { echo "install-check: $*" >&2; exit 1; }
run() { cargo run -q -- "$@"; }

case $driver in
    postgres | mysql) url=${DATABASE_URL:?DATABASE_URL must name an empty central database} ;;
    sqlite) url="sqlite://$app/central.sqlite?mode=rwc" ;;
    *) fail "unknown driver $driver" ;;
esac

if [ "$mode" = starter ]; then
    [ "$driver" = postgres ] || fail "the starter mode is PostgreSQL only"
    ref=${STARTER_REF:-2b825621c61a6118256dcc3186a084f18ef2da4b}
    git -C "$app" init -q
    git -C "$app" fetch -q --depth 1 https://github.com/laravel/rust "$ref"
    git -C "$app" checkout -q FETCH_HEAD
    cd "$app"
    # The starter's `.cargo/config.toml` puts the build directory under Cargo's home; keep it
    # with the rest of the build.
    export CARGO_BUILD_BUILD_DIR="${CARGO_TARGET_DIR:-$app/target}"
    grep -q '^laravel-rust = { version = "0.5"' Cargo.toml || fail "the starter isn't on laravel-rust 0.5"
    cp "$repo/examples/saas/Cargo.lock" Cargo.lock
    # The one Cargo.toml line the documentation gives for a starter.
    sed -i.bak "/^laravel-rust = /a\\
laravel-rust-tenancy = { path = \"$repo\" }
" Cargo.toml && rm Cargo.toml.bak
    python3 - <<'PY'
import pathlib
app = pathlib.Path("src/app.rs"); s = app.read_text()
s = s.replace("    Application::configure()\n", "    Application::configure()\n        .with_providers(|providers| {\n            providers.add(laravel_rust_tenancy::install::Installer);\n        })\n", 1)
app.write_text(s)
PY
    cp .env.example .env
    sed -i.bak "s#^DATABASE_URL=.*#DATABASE_URL=$url#" .env && rm .env.bak
    printf 'TENANCY_DATABASE_PREFIX=%s\n' "${TENANCY_DATABASE_PREFIX:-install_check_}" >>.env
    run key:generate >/dev/null
    run tenancy:install >install.out || fail "tenancy:install failed"
    for expected in "one of Laravel's starter kits (\`laravel-rust-skeleton\`)" \
        "In \`src/lib.rs\`, add \`pub mod tenancy;\`" "Change these lines where they are." \
        "Move it from the \`web\` group" "route.domain(\"localhost\")" "guide/starter-kits"; do
        grep -qF "$expected" install.out || fail "tenancy:install didn't print: $expected"
    done
    if grep -qF key:generate install.out; then fail "it asked for an APP_KEY the starter has"; fi
    # The agent skill, beside the starter's own skills.
    grep -qF 'name: laravel-rust-tenancy' .agents/skills/laravel-rust-tenancy/SKILL.md ||
        fail "no agent skill beside the starter's"
    # The edits it prints.
    python3 - <<'PY'
import pathlib, re
lib = pathlib.Path("src/lib.rs"); lib.write_text(lib.read_text().replace("mod app;\n", "mod app;\npub mod tenancy;\n", 1))
app = pathlib.Path("src/app.rs"); s = app.read_text()
s = s.replace("    Application::configure()\n        .with_providers(|providers| {\n            providers.add(laravel_rust_tenancy::install::Installer);\n        })\n", "    crate::tenancy::configure(Application::configure())\n", 1)
app.write_text(s)
# `.env`: each printed line replaces the first assignment of its key, or is added.
env = pathlib.Path(".env"); lines = env.read_text().splitlines()
for line in re.findall(r"^ +((?:DB_|SESSION_)[A-Z_]+=\S*)$", pathlib.Path("install.out").read_text(), re.M):
    key = line.split("=")[0]
    for i, existing in enumerate(lines):
        if existing.startswith(key + "="):
            lines[i] = line
            break
    else:
        lines.append(line)
env.write_text("\n".join(lines) + "\n")
PY
    cat >src/routes/web.rs <<'RS'
use laravel::prelude::*;
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;

use crate::http::handlers::welcome;
use crate::tenancy::Teams;

pub fn routes(route: &mut Router) {
    route
        .domain("localhost")
        .middleware(EnsureCentral)
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/", welcome::show);
        });

    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/", async || laravel_rust_tenancy::tenancy::require_key());
        });

    route.fallback(async || laravel::abort(404));
}
RS
    cat >database/tenancy_migrations/9999_12_31_000000_add_acme.rs <<'RS'
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("INSERT INTO teams (slug, name) VALUES ('acme', 'Acme')")
        .statement()
        .await?;
    Ok(())
}
RS
    cargo build -q
    run migrate >/dev/null
    run tenants:create-database --migrate >/dev/null 2>&1 || fail "acme wasn't provisioned"
    port=${STARTER_PORT:-18765}
    target=$(cargo metadata -q --format-version 1 --no-deps |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
    # The binary itself, so that killing it stops the server.
    "$target/debug/laravel-rust-skeleton" serve --port "$port" >serve.log 2>&1 &
    server=$!
    trap 'kill "$server" 2>/dev/null; rm -rf "$app"' EXIT
    for _ in $(seq 1 60); do curl -fs -o /dev/null "http://127.0.0.1:$port/up" && break; sleep 1; done
    # `*.localhost` is this machine; curl resolves it without DNS.
    tenant=$(curl -s "http://acme.localhost:$port/")
    [ "$tenant" = acme ] || fail "acme.localhost/ answered: $tenant ($(tail -5 serve.log))"
    central=$(curl -s -o /dev/null -w '%{http_code}' "http://localhost:$port/")
    [ "$central" = 200 ] || fail "the central / answered $central"
    unknown=$(curl -s -o /dev/null -w '%{http_code}' "http://umbrella.localhost:$port/")
    [ "$unknown" = 404 ] || fail "an unknown tenant answered $unknown"
    run tenants:drop-database --tenant=acme --force >/dev/null 2>&1
    echo "install-check: ok ($driver, starter at $ref)"
    exit 0
fi

mkdir -p "$app/src"
cat >"$app/Cargo.toml" <<TOML
[package]
name = "install-check"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
laravel = { package = "laravel-rust", version = "=0.5.0", default-features = false, features = ["database-$driver"] }
laravel-rust-tenancy = { path = "$repo", default-features = false, features = ["$driver"] }

[workspace]
TOML
# The example's lock file, so the check builds what the example builds.
cp "$repo/examples/saas/Cargo.lock" "$app/Cargo.lock"
cat >"$app/src/main.rs" <<'RS'
use std::process::ExitCode;

fn main() -> ExitCode {
    laravel::Application::configure()
        .with_providers(|providers| {
            providers.add(laravel_rust_tenancy::install::Installer);
        })
        .run()
}
RS
printf 'APP_ENV=local\nDATABASE_URL=%s\nTENANCY_DATABASE_PREFIX=%s\n' \
    "$url" "${TENANCY_DATABASE_PREFIX:-install_check_}" >"$app/.env"
cd "$app"

flags=""
if [ "$mode" = single ]; then flags=--single-database; fi
if [ "$mode" = users ]; then flags=--users; fi
# shellcheck disable=SC2086 # empty or one flag
run tenancy:install $flags >install.out || fail "tenancy:install failed"
[ -f src/tenancy.rs ] || fail "no src/tenancy.rs"
grep -qF 'laravel::db::migrations!(fn central_migrations = "database/tenancy_migrations");' src/tenancy.rs ||
    fail "src/tenancy.rs doesn't register its migrations with migrations!"
# What it writes is already formatted.
# shellcheck disable=SC2046 # the tenant migrations, if any
rustfmt --edition 2024 --check src/tenancy.rs database/tenancy_migrations/*.rs \
    $(ls database/tenant_migrations/*.rs 2>/dev/null) ||
    fail "the files it wrote aren't formatted"
# shellcheck disable=SC2086
if run tenancy:install $flags >/dev/null 2>&1; then fail "a second run succeeded"; fi
# In either mode: persistent and per tenant, with the migration for its tables; in-memory only
# for tests. The application refuses to boot with a shared default store.
grep -qF 'laravel_rust_tenancy::cache::DATABASE_DRIVER' src/tenancy.rs ||
    fail "the default cache store isn't tenancy-database"
ls database/tenancy_migrations/*_create_cache_table.rs >/dev/null 2>&1 ||
    fail "no migration for the cache tables"
if [ "$mode" = users ]; then
    ls database/tenant_migrations/*_create_users_table.rs >/dev/null 2>&1 ||
        fail "--users wrote no tenant migration for users"
    grep -qF 'tenancy.tenant_tables = vec!["users".into()];' src/tenancy.rs ||
        fail "--users didn't declare users a tenant table"
fi

# The edits it prints: `mod tenancy;`, `tenancy::configure(..)` for the Installer, and the
# environment.
cat >src/main.rs <<'RS'
use std::process::ExitCode;

mod tenancy;

fn main() -> ExitCode {
    tenancy::configure(laravel::Application::configure()).run()
}
RS
# Single-database mode prints none.
{ grep -E '^ +(DB_|SESSION_)[A-Z_]+=' install.out || true; } | sed 's/^ *//' >>.env
if [ "$driver" = sqlite ] && [ "$mode" != single ]; then mkdir -p database/tenants; fi

# A tenant, added by one more central migration.
cat >database/tenancy_migrations/9999_12_31_000000_add_acme.rs <<'RS'
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("INSERT INTO teams (slug, name) VALUES ('acme', 'Acme')")
        .statement()
        .await?;
    Ok(())
}
RS

cargo build -q
run migrate >/dev/null
if [ "$mode" != single ]; then
    run tenants:create-database --migrate >/dev/null 2>&1 || fail "acme wasn't provisioned"
    listed=$(run tenants:list --json 2>/dev/null)
    grep -qF '"key":"acme"' <<<"$listed" || fail "acme isn't listed: $listed"
    grep -qF '"database_exists":true' <<<"$listed" || fail "acme has no database: $listed"
    if [ "$driver" = sqlite ]; then
        # The cache tables are central; with --users, `users` is in acme's database.
        python3 - "$mode" <<'PY' || fail "a table is missing"
import glob, sqlite3, sys
tables = lambda path: {r[0] for r in sqlite3.connect(path).execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
assert {"cache", "cache_locks"} <= tables("central.sqlite"), "no central cache tables"
if sys.argv[1] == "users":
    tenant = glob.glob("database/tenants/*acme.sqlite")
    assert tenant and "users" in tables(tenant[0]), f"no users table in {tenant}"
PY
    fi
    run tenants:drop-database --tenant=acme --force >/dev/null 2>&1
else
    listed=$(run tenants:list --json 2>/dev/null)
    grep -qF '"key":"acme","connection":"tenant_acme","server":null,"database":null' <<<"$listed" ||
        fail "acme isn't listed: $listed"
fi
echo "install-check: ok ($driver, $mode)"
