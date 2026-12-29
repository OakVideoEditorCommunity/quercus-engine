#!/usr/bin/env bash
# The integration suite resets tables. Never pass an inherited database URL
# to it. Use a new cluster and a private Unix socket with no TCP listener.
set -euo pipefail
unset QUERCUS_TEST_PG_URL PGHOST PGHOSTADDR PGDATABASE PGSERVICE PGSERVICEFILE PGPORT PGOPTIONS
bin=${PG_BINDIR:-$(pg_config --bindir)}
work=$(mktemp -d "${TMPDIR:-/tmp}/qpg.XXXXXXXX")
cleanup() {
    if [[ -f $work/data/postmaster.pid ]]; then
        "$bin/pg_ctl" -D "$work/data" -m fast -w stop || return 1
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
# pg_ctl passes options through a shell. Refuse paths requiring quoting.
[[ $work =~ ^/[A-Za-z0-9_./-]+$ && ${#work} -le 86 ]] || exit 2
"$bin/initdb" -D "$work/data" -U quercus --no-locale -E UTF8 --auth-local=trust --auth-host=reject >/dev/null
"$bin/pg_ctl" -D "$work/data" -l "$work/server.log" -w \
    -o "-c listen_addresses='' -k $work -p 55437" start
test -S "$work/.s.PGSQL.55437"
export QUERCUS_TEST_PG_URL="postgres://quercus@localhost:55437/postgres?host=${work//\//%2F}"
cargo test --locked -p quercus-storage --test database_pg_test --test writer_leases "$@" -- --test-threads=1
