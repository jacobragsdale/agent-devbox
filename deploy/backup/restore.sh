#!/usr/bin/env bash
# Restores an agent-devbox control-plane dump written by backup.sh.
#
#   restore.sh [--replace] DUMP_FILE          (TARGET_DATABASE_URL in the environment)
#
# DUMP_FILE is an adb-<timestamp>.dump with its .sha256 next to it. TARGET_DATABASE_URL is
# a libpq URL naming the database to restore into; create it first (createdb). It is read
# from the environment so that its password never appears on a command line; a password in
# it is percent-encoded and reaches psql and pg_restore through a private PGPASSFILE.
#
# The script verifies the checksum and the archive, refuses a database that already holds
# tables unless --replace is given (then it drops and recreates the dumped objects),
# restores in one transaction, then sets the restore_pending marker in its own transaction
# and prints what must happen next. While the marker is set the API admits only app owners
# and refuses new confirmations and grants; `agent-devbox admin reconcile` clears it. A
# restore whose marker cannot be set exits non-zero. It never starts or stops anything.
set -euo pipefail

prog="restore.sh"

# --- libpq URL without its password (same block in backup.sh) ----------------------------
# Every user on a host can read a process's arguments, so the password is split out of the
# URL into a PGPASSFILE in a private directory, and only the rest goes on a command line.
passdir=""
conn_url=""
remove_passdir() {
  if [ -n "$passdir" ]; then
    rm -rf -- "${passdir:?}"
  fi
}
trap remove_passdir EXIT

url_decode() {
  local s="${1//\\/\\\\}"
  printf '%b' "${s//%/\\x}"
}

# Sets conn_url, and PGPASSFILE when the URL carries a password. Call it directly, not in $(...).
use_database_url() {
  local url="${1:?}" scheme rest authority userinfo password escaped
  case "$url" in
    postgres://* | postgresql://*) ;;
    *)
      echo "$prog: the database URL must start with postgres:// or postgresql://" >&2
      exit 2
      ;;
  esac
  case "$url" in
    *[?\&]password=*)
      echo "$prog: put the password in the URL's user part, not in a password= parameter" >&2
      exit 2
      ;;
  esac
  scheme="${url%%://*}"
  rest="${url#*://}"
  authority="${rest%%[/?#]*}"
  conn_url="$url"
  case "$authority" in *@*) ;; *) return 0 ;; esac
  userinfo="${authority%@*}"
  case "$userinfo" in *:*) ;; *) return 0 ;; esac
  password="$(url_decode "${userinfo#*:}")"
  escaped="${password//\\/\\\\}"
  escaped="${escaped//:/\\:}"
  passdir="$(mktemp -d)"
  printf '*:*:*:*:%s\n' "$escaped" >"$passdir/pgpass"
  chmod 0600 "$passdir/pgpass"
  export PGPASSFILE="$passdir/pgpass"
  conn_url="${scheme}://${userinfo%%:*}@${authority##*@}${rest:${#authority}}"
}
# ------------------------------------------------------------------------------------------

usage() {
  echo "usage: TARGET_DATABASE_URL=postgres://... $0 [--replace] DUMP_FILE" >&2
  exit 2
}

replace=0
if [ "${1:-}" = "--replace" ]; then
  replace=1
  shift
fi
[ "$#" -eq 1 ] || usage
dump="${1:?}"
if [ -z "${TARGET_DATABASE_URL:-}" ]; then
  echo "$prog: TARGET_DATABASE_URL is not set" >&2
  usage
fi

if [ ! -f "$dump" ]; then
  echo "$prog: $dump does not exist" >&2
  exit 2
fi
sum="${dump}.sha256"
if [ ! -f "$sum" ]; then
  echo "$prog: $sum is missing; refusing to restore an unverified dump" >&2
  exit 1
fi

echo "$prog: verifying $(basename "$dump")"
(cd "$(dirname "$dump")" && sha256sum --check --strict "$(basename "$sum")")
pg_restore --list "$dump" >/dev/null

umask 077
use_database_url "$TARGET_DATABASE_URL"

# Tables, sequences, views and materialized views outside the system schemas.
existing="$(psql --dbname="$conn_url" --no-psqlrc --tuples-only --no-align --set=ON_ERROR_STOP=1 --command="
  SELECT count(*) FROM pg_catalog.pg_class c
  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
  WHERE c.relkind IN ('r', 'p', 'S', 'v', 'm')
    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND n.nspname NOT LIKE 'pg_toast%'
    AND n.nspname NOT LIKE 'pg_temp%'")"
target_db="$(psql --dbname="$conn_url" --no-psqlrc --tuples-only --no-align --set=ON_ERROR_STOP=1 --command="SELECT current_database()")"

restore_args=(--no-owner --exit-on-error --single-transaction)
if [ "$existing" != "0" ]; then
  if [ "$replace" -ne 1 ]; then
    echo "$prog: database $target_db already holds $existing relations; refusing without --replace" >&2
    exit 1
  fi
  echo "$prog: --replace: dropping and recreating the dumped objects in $target_db"
  restore_args+=(--clean --if-exists)
fi

echo "$prog: restoring into $target_db"
pg_restore "${restore_args[@]}" --dbname="$conn_url" "$dump"

# The marker is what makes the restored database safe to start. It is set after the data,
# because pg_restore --clean would drop a table the dump also holds.
echo "$prog: setting the restore_pending marker in $target_db"
if ! psql --dbname="$conn_url" --no-psqlrc --quiet --set=ON_ERROR_STOP=1 --single-transaction --command="
  CREATE TABLE IF NOT EXISTS adb_control_flags (name text PRIMARY KEY, set_at timestamptz NOT NULL DEFAULT now());
  INSERT INTO adb_control_flags (name) VALUES ('restore_pending') ON CONFLICT (name) DO UPDATE SET set_at = now();"; then
  cat >&2 <<EOF
$prog: FAILED to set the restore_pending marker in $target_db.
$prog: The data is restored, but the database is not safe to start: without the marker the
$prog: API would admit every restored grant before reconcile. Do not point the API at
$prog: $target_db until the marker is set (docs/apps-operations.md, "Restore runbook").
EOF
  exit 1
fi

cat <<EOF

$prog: restored $(basename "$dump") into $target_db and set the restore_pending marker.

Next steps, in this order (docs/apps-operations.md, "Restore runbook"):
  1. Keep both deployers at zero replicas until step 4. The restored desired state is
     older than the cluster until reconcile has run.
  2. Point the API at $target_db (ADB_DATABASE_URL in its Secret) and start it. While the
     marker is set it admits only app owners and refuses new confirmations and grants.
  3. Run:  agent-devbox admin reconcile --after-restore
     (While the marker is set, every reconcile runs as after-restore.) It rediscovers
     apps from the stamped repositories, moves draft pointers to the source host's heads,
     records the releases in the last deployer reports, pauses apps that production
     stopped after this dump, suspends every grant, invalidates every outstanding
     confirmation and, once the pass completes, clears the marker. Read its report.
  4. Scale both deployers back to one replica. After one pass, run
     agent-devbox admin reconcile (without --after-restore) to record releases made
     after this dump.
  5. Owners add their grants again; other viewers are refused until then.
EOF
