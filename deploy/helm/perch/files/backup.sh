#!/usr/bin/env bash
# Dumps the perch control-plane database into DEST_DIR and keeps the newest dumps.
#
#   backup.sh DEST_DIR          (DATABASE_URL in the environment)
#
# Writes perch-<UTC timestamp>.dump (pg_dump custom format, --no-owner) and
# perch-<UTC timestamp>.dump.sha256 (sha256sum format), then deletes all but the newest
# PERCH_BACKUP_RETAIN dumps (default 14) with their checksums. A dump only gets its final
# name after pg_dump succeeded and pg_restore could read its table of contents, so a
# failed run never replaces a good dump or counts towards retention.
#
# Environment:
#   DATABASE_URL        required: libpq URL of the database to dump. A password in it is
#                       percent-encoded and goes to pg_dump through a private PGPASSFILE,
#                       never on a command line.
#   PERCH_BACKUP_RETAIN   dumps to keep (default 14).
#
# The chart runs this from a CronJob; docs/apps-operations.md shows how to run it against
# deploy/compose.yaml.
set -euo pipefail

prog="backup.sh"

# shellcheck source-path=SCRIPTDIR
source "$(dirname "$0")/database-url.sh"

if [ "$#" -ne 1 ]; then
  echo "usage: DATABASE_URL=postgres://... $0 DEST_DIR" >&2
  exit 2
fi
dest="${1:?DEST_DIR is required}"
retain="${PERCH_BACKUP_RETAIN:-14}"
if ! [[ "$retain" =~ ^[1-9][0-9]*$ ]]; then
  echo "$prog: PERCH_BACKUP_RETAIN must be a positive integer" >&2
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
for partial in .perch-*.partial; do
  rm -f -- "${partial:?}"
done

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
name="perch-${stamp}.dump"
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
dumps=(perch-*.dump)
excess=$((${#dumps[@]} - retain))
for ((i = 0; i < excess; i++)); do
  old="${dumps[$i]:?}"
  echo "$prog: removing $old"
  rm -f -- "${old:?}" "${old:?}.sha256"
done
