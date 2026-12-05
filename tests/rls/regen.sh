#!/bin/bash
# Regenerate the RLS goldens from the real gqlize.
#
#   GQLIZE_SRC=/path/to/gqlize tests/rls/regen.sh [tests/rls/fixtures/<name>.json ...]
#
# GQLIZE_SRC is a checkout of github.com/Azerothian/gqlize at GQLIZE_COMMIT with
# `pnpm install` and `pnpm build` done. With no arguments every fixture is run.
set -euo pipefail
GQLIZE_COMMIT=1da633259e3f403a2247b7223a98fb773c061ac0
here=$(cd "$(dirname "$0")" && pwd)
src=${GQLIZE_SRC:?set GQLIZE_SRC to a gqlize checkout}
actual=$(git -C "$src" rev-parse HEAD)
if [ "$actual" != "$GQLIZE_COMMIT" ]; then
  echo "gqlize checkout is at $actual, expected $GQLIZE_COMMIT" >&2
  exit 1
fi
image=${NODE_IMAGE:-node:24-bookworm}
if [ $# -eq 0 ]; then set -- "$here"/fixtures/*.json; fi
for fixture in "$@"; do
  name=$(basename "$fixture" .json)
  out="$here/golden/$name.json"
  docker run --rm -u "$(id -u):$(id -g)" \
    -v "$src:/src:ro" -v "$here:/rls:ro" -e HOME=/tmp \
    -e NODE_PATH=/src/packages/gqlize/node_modules:/src/examples/gqlize-basic/node_modules \
    -w /src/packages/gqlize "$image" \
    ./node_modules/.bin/tsx /rls/harness.ts "/rls/fixtures/$name.json" > "$out.tmp"
  mv "$out.tmp" "$out"
  echo "wrote $out"
done
