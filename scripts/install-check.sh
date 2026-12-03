#!/usr/bin/env bash
# `tenancy:install` end to end: make a new application with the package's `Installer`, run
# `tenancy:install`, make the edits it prints, build, migrate, add a tenant, and list it (in
# database-per-tenant mode, after creating its database). Fails if any step does.
#
# usage: scripts/install-check.sh postgres|mysql|sqlite [single]
#
# For PostgreSQL and MySQL, DATABASE_URL must name an existing, empty central database, on a
# server where its user may create databases; tenant databases are named
# `install_check_<key>` (TENANCY_DATABASE_PREFIX overrides it) and dropped at the end. SQLite
# works in a temporary directory. CI runs it; set CARGO_TARGET_DIR to share a build.
set -euo pipefail

driver=${1:?usage: install-check.sh postgres|mysql|sqlite [single]}
mode=${2:-database}
repo=$(cd "$(dirname "$0")/.." && pwd)
app=$(mktemp -d)
trap 'rm -rf "$app"' EXIT
fail() { echo "install-check: $*" >&2; exit 1; }

case $driver in
    postgres | mysql) url=${DATABASE_URL:?DATABASE_URL must name an empty central database} ;;
    sqlite) url="sqlite://$app/central.sqlite?mode=rwc" ;;
    *) fail "unknown driver $driver" ;;
esac

mkdir -p "$app/src"
cat >"$app/Cargo.toml" <<TOML
[package]
name = "install-check"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-$driver"] }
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
run() { cargo run -q -- "$@"; }

flags=""
if [ "$mode" = single ]; then flags=--single-database; fi
# shellcheck disable=SC2086 # empty or one flag
run tenancy:install $flags >install.out || fail "tenancy:install failed"
[ -f src/tenancy.rs ] || fail "no src/tenancy.rs"
grep -qF 'laravel::db::migrations!(fn central_migrations = "database/tenancy_migrations");' src/tenancy.rs ||
    fail "src/tenancy.rs doesn't register its migrations with migrations!"
# What it writes is already formatted.
rustfmt --edition 2024 --check src/tenancy.rs database/tenancy_migrations/*.rs ||
    fail "the files it wrote aren't formatted"
# shellcheck disable=SC2086
if run tenancy:install $flags >/dev/null 2>&1; then fail "a second run succeeded"; fi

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
if [ "$driver" = sqlite ] && [ "$mode" = database ]; then mkdir -p database/tenants; fi

# A tenant, added by one more central migration.
cat >database/tenancy_migrations/9999_12_31_000000_add_acme.rs <<'RS'
use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("INSERT INTO teams (slug, name) VALUES ('acme', 'Acme')")
        .statement()
        .await?;
    Ok(())
}
RS

cargo build -q
run migrate >/dev/null
if [ "$mode" = database ]; then
    run tenants:create-database --migrate >/dev/null 2>&1 || fail "acme wasn't provisioned"
    listed=$(run tenants:list --json 2>/dev/null)
    grep -qF '"key":"acme"' <<<"$listed" || fail "acme isn't listed: $listed"
    grep -qF '"database_exists":true' <<<"$listed" || fail "acme has no database: $listed"
    run tenants:drop-database --tenant=acme --force >/dev/null 2>&1
else
    listed=$(run tenants:list --json 2>/dev/null)
    grep -qF '"key":"acme","connection":"tenant_acme","server":null,"database":null' <<<"$listed" ||
        fail "acme isn't listed: $listed"
fi
echo "install-check: ok ($driver, $mode)"
