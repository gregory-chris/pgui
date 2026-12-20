#!/bin/bash
set -euo pipefail

if [[ $# != 1 || ! "$1" =~ ^postgresql@[0-9]+$ ]]; then
    printf 'Usage: bash scripts/test-postgres.sh postgresql@18\n' >&2
    exit 2
fi

cd "$(dirname "$0")/.."
postgres="$(brew --prefix "$1")"
bin="$postgres/bin"
libpq="$(brew --prefix libpq)"
if [[ ! -x "$bin/initdb" || ! -x "$bin/pg_config" || ! -f "$libpq/lib/libpq.dylib" ]]; then
    printf 'Install libpq and %s with Homebrew first.\n' "$1" >&2
    exit 1
fi

links=()
cleanup() {
    local link
    for link in ${links[@]+"${links[@]}"}; do
        if [[ -L "$link" && "$(readlink "$link")" == "$postgres/"* ]]; then
            unlink "$link"
        fi
    done
}
trap cleanup EXIT

# Some keg-only bottles look for server resources in the global Homebrew prefix.
link_resource() {
    local destination="$1" source="$2" marker="$3"
    if [[ -f "$destination/$marker" ]]; then
        return
    fi
    if [[ ! -f "$source/$marker" || -e "$destination" || -L "$destination" ]]; then
        printf 'Cannot resolve PostgreSQL server resource %s/%s\n' "$destination" "$marker" >&2
        exit 1
    fi
    ln -s "$source" "$destination"
    links+=("$destination")
}
link_resource "$("$bin/pg_config" --sharedir)" "$postgres/share/postgresql" postgres.bki
module=dict_snowball.so
if [[ -f "$postgres/lib/postgresql/dict_snowball.dylib" ]]; then
    module=dict_snowball.dylib
fi
link_resource "$("$bin/pg_config" --pkglibdir)" "$postgres/lib/postgresql" "$module"

export PQ_LIB_DIR="$libpq/lib"
export PG_CONFIG_AARCH64_APPLE_DARWIN="$libpq/bin/pg_config"
export PGUI_TEST_POSTGRES_BIN="$bin"
unset PGHOST PGHOSTADDR PGPORT PGDATABASE PGPASSWORD PGPASSFILE PGSERVICE PGSERVICEFILE PGOPTIONS
unset PGTARGETSESSIONATTRS PGREQUIREAUTH PGCHANNELBINDING
export PGUSER=pgui_fixture PGSSLMODE=disable PGGSSENCMODE=disable

cargo test --locked db::tests:: -- --ignored --list |
    awk '/^db::tests::.*: test$/ { found = 1 } END { exit !found }'
cargo test --locked db::tests:: -- --ignored
