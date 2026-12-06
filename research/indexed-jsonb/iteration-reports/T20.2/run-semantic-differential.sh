#!/usr/bin/env bash
set -euo pipefail

here="$(cd -- "$(dirname -- "$0")" && pwd)"
sql="$here/semantic-differential.sql"
suffix="$$"

run_version() {
  local version="$1"
  local image="docker.io/library/postgres:$version"
  local name="t20-semantic-${version//./-}-$suffix"
  podman run -d --rm --name "$name" -e POSTGRES_HOST_AUTH_METHOD=trust "$image" >/dev/null
  trap 'podman rm -f "$name" >/dev/null 2>&1 || true' RETURN
  local ready=0
  for _ in $(seq 1 60); do
    if podman exec "$name" pg_isready -U postgres >/dev/null 2>&1; then
      ready=1
      break
    fi
    sleep 1
  done
  if [[ "$ready" != 1 ]]; then
    podman logs "$name" >&2
    return 1
  fi
  podman exec "$name" psql -X -U postgres -At -c 'select version()' >"$here/postgresql-$version-container-version.txt"
  podman exec -i "$name" psql -X -U postgres -v ON_ERROR_STOP=1 -f - <"$sql" \
    >"$here/postgresql-$version-semantic-differential.raw.txt" \
    2>"$here/postgresql-$version-semantic-differential.stderr.txt"
  sed -n '/^[a-z_0-9]*|/p' "$here/postgresql-$version-semantic-differential.raw.txt" \
    >"$here/postgresql-$version-semantic-differential.txt"
}

run_version 17.6
run_version 19
diff -u "$here/postgresql-17.6-semantic-differential.txt" \
  "$here/postgresql-19-semantic-differential.txt" \
  >"$here/semantic-differential.diff"
printf 'MATCH: %s cases\n' "$(wc -l <"$here/postgresql-17.6-semantic-differential.txt")"
