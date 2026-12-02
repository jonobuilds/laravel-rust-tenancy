#!/usr/bin/env bash
# V5-2, reproduced with the `mysql` client alone: no driver, no package.
#
# One server-side prepared statement, `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT
# PASSWORD`, executed four times in one session. A correct server returns four passwords, and
# afterwards the fourth (current) and third (retained) log in and an empty password doesn't.
# MySQL 9.7.4 returns a password on the third execution that doesn't log in, fails the fourth
# with error 1396, and leaves the account accepting an empty password.
#
# For contrast, the same statement prepared afresh for each execution.
#
# Usage: MYSQL_HOST=127.0.0.1 MYSQL_PORT=3306 ADMIN_USER=root [ADMIN_PASSWORD=…] \
#          [PROBE_USER=tenancy_test_uprobe] scripts/mysql-retain-prepared-repro.sh
# The admin user needs CREATE USER. The probe account is created and dropped; nothing else is
# touched. Always exits 0: it reports, it doesn't judge.
set -u

host=${MYSQL_HOST:-127.0.0.1}
port=${MYSQL_PORT:-3306}
probe=${PROBE_USER:-tenancy_test_uprobe}
account="'${probe}'@'%'"
quoted="''${probe}''@''%''"

admin() {
  MYSQL_PWD=${ADMIN_PASSWORD:-} mysql -h "$host" -P "$port" -u "$ADMIN_USER" --force -N -B "$@"
}

# Whether the probe logs in with "$1" (empty: no password at all).
logs_in() {
  if [ -z "$1" ]; then
    mysql -h "$host" -P "$port" -u "$probe" --skip-password -N -B -e "SELECT 1" >/dev/null 2>&1
  else
    MYSQL_PWD="$1" mysql -h "$host" -P "$port" -u "$probe" -N -B -e "SELECT 1" >/dev/null 2>&1
  fi
}

report() {
  local label=$1
  shift
  local n=0
  for password in "$@"; do
    n=$((n + 1))
    if logs_in "$password"; then echo "  $label: password $n logs in"; else echo "  $label: password $n does NOT log in"; fi
  done
  if logs_in ""; then echo "  $label: an EMPTY password logs in"; else echo "  $label: an empty password is refused"; fi
}

run() {
  local label=$1 sql=$2
  admin -e "DROP USER IF EXISTS ${account}; CREATE USER ${account} IDENTIFIED BY 'v5-Initial-Password-0123'" >/dev/null
  local output
  output=$(admin -e "$sql" 2>&1)
  echo "== $label"
  echo "$output" | awk -F'\t' -v OFS='\t' 'NF >= 3 { $3 = "<password>" } { print "  server: " $0 }'
  local passwords=()
  while IFS=$'\t' read -r _user _host generated _factor; do
    [ -n "${generated:-}" ] && passwords+=("$generated")
  done < <(echo "$output" | awk -F'\t' 'NF >= 3')
  echo "  ${#passwords[@]} password(s) returned"
  report "$label" "${passwords[@]}"
}

echo "server: $(admin -e 'SELECT VERSION()')"

run "one prepared statement, executed four times" \
  "PREPARE s FROM 'ALTER USER ${quoted} IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD';
   EXECUTE s; EXECUTE s; EXECUTE s; EXECUTE s;
   DEALLOCATE PREPARE s;"

fresh=""
for _ in 1 2 3 4; do
  fresh+="PREPARE s FROM 'ALTER USER ${quoted} IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD'; EXECUTE s; DEALLOCATE PREPARE s; "
done
run "prepared afresh for each execution" "$fresh"

admin -e "DROP USER IF EXISTS ${account}" >/dev/null
exit 0
