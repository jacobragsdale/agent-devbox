#!/usr/bin/env bash
# Dumps the agent-devbox control-plane database into DEST_DIR and keeps the newest dumps.
#
#   backup.sh DEST_DIR          (DATABASE_URL in the environment)
#
# Writes adb-<UTC timestamp>.dump (pg_dump custom format, --no-owner) and
# adb-<UTC timestamp>.dump.sha256 (sha256sum format), then deletes all but the newest
# ADB_BACKUP_RETAIN dumps (default 14) with their checksums. A dump only gets its final
# name after pg_dump succeeded and pg_restore could read its table of contents, so a
# failed run never replaces a good dump or counts towards retention.
#
# Environment:
#   DATABASE_URL        required: libpq URL of the database to dump. A password in it is
#                       percent-encoded and goes to pg_dump through a private PGPASSFILE,
#                       never on a command line.
#   ADB_BACKUP_RETAIN   dumps to keep (default 14).
#
# The Helm chart runs this same file (deploy/helm/agent-devbox/files/backup.sh) from a
# CronJob; docs/apps-operations.md shows how to run it against deploy/compose.yaml.
set -euo pipefail

prog="backup.sh"

# --- libpq URL without its password (same block in restore.sh) ---------------------------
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

if [ "$#" -ne 1 ]; then
  echo "usage: DATABASE_URL=postgres://... $0 DEST_DIR" >&2
  exit 2
fi
dest="${1:?DEST_DIR is required}"
retain="${ADB_BACKUP_RETAIN:-14}"
if ! [[ "$retain" =~ ^[1-9][0-9]*$ ]]; then
  echo "$prog: ADB_BACKUP_RETAIN must be a positive integer" >&2
  exit 2
fi
if [ ! -d "$dest" ] || [ ! -w "$dest" ]; then
  echo "$prog: $dest is not a writable directory" >&2
  exit 2
fi

umask 077
use_database_url "${DATABASE_URL:?DATABASE_URL is required}"
cd "${dest:?}"

# Leftovers of an interrupted run are never valid dumps.
shopt -s nullglob
for partial in .adb-*.partial; do
  rm -f -- "${partial:?}"
done

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
name="adb-${stamp}.dump"
if [ -e "$name" ]; then
  echo "$prog: $dest/$name already exists" >&2
  exit 1
fi

echo "$prog: dumping to $dest/$name"
pg_dump --format=custom --no-owner --file=".${name}.partial" --dbname="$conn_url"
# Fails on a truncated or unreadable archive.
pg_restore --list ".${name}.partial" >/dev/null
hash="$(sha256sum <".${name}.partial" | cut -d' ' -f1)"
printf '%s  %s\n' "$hash" "$name" >".${name}.sha256.partial"
mv -- ".${name}.partial" "$name"
mv -- ".${name}.sha256.partial" "${name}.sha256"
echo "$prog: wrote $name ($(wc -c <"$name") bytes) and ${name}.sha256"

# Timestamps sort lexically, so the newest dumps are last.
dumps=(adb-*.dump)
excess=$((${#dumps[@]} - retain))
for ((i = 0; i < excess; i++)); do
  old="${dumps[$i]:?}"
  echo "$prog: removing $old"
  rm -f -- "${old:?}" "${old:?}.sha256"
done
