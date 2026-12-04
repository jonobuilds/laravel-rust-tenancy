#!/usr/bin/env bash
# Runs the example end to end and checks its responses: migrate, create and migrate the tenant
# databases, serve, create projects in two tenants, and check that each sees only its own; then
# sign a new team up over HTTP (its row and its provisioned database in one call), and check it.
#
# Expects a .env (copied from .env.example) whose DATABASE_URL names an existing, empty central
# database, and a role that may create databases. Drops the tenant databases it created when it
# finishes. CI runs it; you can too.
set -euo pipefail
cd "$(dirname "$0")"

port="${SMOKE_PORT:-8765}"
run() { cargo run -q -- "$@"; }
fail() { echo "smoke: $*" >&2; exit 1; }
expect() { # expect <description> <haystack> <needle>
    grep -qF -- "$3" <<<"$2" || fail "$1: expected '$3' in: $2"
}

server=
cleanup() {
    if [ -n "$server" ]; then
        kill "$server" 2>/dev/null || true
        wait "$server" 2>/dev/null || true
    fi
    for team in acme globex initech; do run tenants:drop-database --tenant="$team" --force >/dev/null 2>&1 || true; done
    rm -rf storage/app/private/tenants/acme/exports
}
trap cleanup EXIT

cargo build -q
run migrate
run tenants:create-database --migrate
# Console messages go to standard error.
expect "doctor" "$(run tenants:doctor 2>&1)" "No tenant table also exists"
# Standard output is JSON only: messages go to standard error.
listed=$(run tenants:list --json 2>/dev/null)
expect "the tenants as JSON" "$listed" '"key":"acme"'
expect "acme's database exists" "$listed" '"database_exists":true'

SERVER_PORT="$port" cargo run -q &
server=$!
for _ in $(seq 1 120); do
    curl -s -o /dev/null "http://127.0.0.1:$port/" && break
    sleep 1
done

# curl resolves *.localhost to the loopback address without /etc/hosts entries.
url() { echo "http://$1.localhost:$port$2"; }
post() { curl -sf -X POST -H 'content-type: application/json' -d "{\"name\":\"$2\"}" "$(url "$1" /projects)"; }

expect "central landing" "$(curl -sf "http://localhost:$port/")" "Acme at"
post acme "Rocket skates" >/dev/null
post globex "Doomsday device" >/dev/null
acme=$(curl -sf "$(url acme /projects)")
globex=$(curl -sf "$(url globex /projects)")
expect "acme's projects" "$acme" "Rocket skates"
expect "globex's projects" "$globex" "Doomsday device"
grep -qF "Doomsday device" <<<"$acme" && fail "acme sees globex's project"
grep -qF "Rocket skates" <<<"$globex" && fail "globex sees acme's project"

curl -sf "$(url acme /visits)" >/dev/null
expect "acme's visits" "$(curl -sf "$(url acme /visits)")" "visits to this team: 2"
expect "globex's visits" "$(curl -sf "$(url globex /visits)")" "visits to this team: 1"

# Each team's own settings: set for acme, unchanged for globex.
settings() { curl -sf -X POST -H 'content-type: application/json' -d "$2" "$(url "$1" /settings)"; }
expect "acme's settings" "$(settings acme '{"app_name":"Acme Portal","mail_from":"hello@acme.test"}')" "app name: Acme Portal"
expect "acme's sender" "$(curl -sf "$(url acme /settings)")" "Acme Portal <hello@acme.test>"
grep -qF "Acme Portal" <<<"$(curl -sf "$(url globex /settings)")" && fail "globex sees acme's settings"

status() { curl -s -o /dev/null -w "%{http_code}" "$@"; }

# Each team's usage: acme exports a CSV to its own directory of the `local` disk, and
# `tenants:usage` counts it, with each team's database size.
curl -sf "$(url acme /export)" >/dev/null
usage=$(run tenants:usage --disk=local --json --tenant=acme 2>/dev/null)
expect "acme's files" "$usage" '"local":{"files":1,'
expect "acme's database size" "$usage" '"database_bytes":'
grep -qF '"database_bytes":null' <<<"$usage" && fail "acme's database has no size"
[ "$(status -X POST -H 'content-type: application/json' -d '{"app_name":"A\nBcc: x"}' "$(url acme /settings)")" = 422 ] || fail "a name with a line break was accepted"
[ "$(status "$(url umbrella /projects)")" = 404 ] || fail "an unknown team wasn't a 404"

# Sign a team up: one call creates its row and provisions its database.
signup() { curl -s -X POST -H 'content-type: application/json' -d "{\"slug\":\"$1\",\"name\":\"$2\"}" "http://localhost:$port/signup"; }
expect "signup" "$(signup initech Initech)" "signed up initech: created database"
expect "initech's projects" "$(curl -sf "$(url initech /projects)")" "Initech's projects"
post initech "TPS reports" >/dev/null
expect "initech's new project" "$(curl -sf "$(url initech /projects)")" "TPS reports"
grep -qF "TPS reports" <<<"$(curl -sf "$(url acme /projects)")" && fail "acme sees initech's project"
expect "the landing page lists initech" "$(curl -sf "http://localhost:$port/")" "Initech at"
[ "$(status -X POST "http://localhost:$port/signup")" != 200 ] || fail "an empty signup succeeded"
[ "$(status -X POST -H 'content-type: application/json' -d '{"slug":"../x","name":"Bad"}' "http://localhost:$port/signup")" = 404 ] || fail "a slug that isn't a tenant key was accepted"
[ "$(status -X POST -H 'content-type: application/json' -d '{"slug":"www","name":"Reserved"}' "http://localhost:$port/signup")" = 422 ] || fail "a reserved slug was accepted"
[ "$(status -X POST -H 'content-type: application/json' -d '{"slug":"initech","name":"Again"}' "http://localhost:$port/signup")" != 200 ] || fail "a taken slug was signed up again"
[ "$(status "$(url initech /projects)")" = 200 ] || fail "initech isn't ready after signup"
[ "$(status "http://localhost:$port/projects")" = 404 ] || fail "a tenant route answered on the central domain"
[ "$(status "$(url acme /)")" = 404 ] || fail "a central route answered on a tenant domain"

# Scheduled deletion: initech closes its account with no grace period; the sweep the scheduler
# runs every hour drops its database and deletes its row, and its subdomain is gone.
run tenants:schedule-deletion --tenant=initech >/dev/null
expect "the due teams" "$(run tenants:delete-due --dry-run)" "initech"
expect "the sweep" "$(run tenants:delete-due)" "Deleted tenant \`initech\`"
[ "$(status "$(url initech /projects)")" = 404 ] || fail "a deleted team is still served"
grep -qF "Initech at" <<<"$(curl -sf "http://localhost:$port/")" && fail "the landing page still lists initech"
[ "$(status "$(url acme /projects)")" = 200 ] || fail "acme went with initech"

echo "smoke: ok"
