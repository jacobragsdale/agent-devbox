# shellcheck shell=bash
# Sourced by backup.sh and restore.sh: a libpq URL without its password.
#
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
      echo "${0##*/}: the database URL must start with postgres:// or postgresql://" >&2
      exit 2
      ;;
  esac
  case "$url" in
    *[?\&]password=*)
      echo "${0##*/}: put the password in the URL's user part, not in a password= parameter" >&2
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
  # shellcheck disable=SC2034 # read by the script that sources this
  conn_url="${scheme}://${userinfo%%:*}@${authority##*@}${rest:${#authority}}"
}
