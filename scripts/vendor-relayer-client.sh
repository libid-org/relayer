#!/usr/bin/env bash
# Fetch @libid/relayer-client's source, ts/packages/relayer-client of the libID
# commit below, into ts/vendor/relayer-client, where ts/package.json links it.
# Its @libid/contracts is the one scripts/vendor-contracts-ts.sh links.
#
#   scripts/vendor-contracts-ts.sh
#   scripts/vendor-relayer-client.sh
#   pnpm -C ts install
set -euo pipefail

LIBID_REV=0a3c6e4e00a89c14473bb212ef89a2f2d095d1e5

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="$ROOT/ts/vendor/relayer-client"
STAMP="$TARGET/.rev"
if [[ "$(cat "$STAMP" 2>/dev/null)" == "$LIBID_REV" ]]; then
    exit 0
fi

FETCH="$(mktemp -d)"
trap 'rm -rf "$FETCH"' EXIT
curl -fsSL "https://codeload.github.com/libid-org/libID/tar.gz/$LIBID_REV" |
    tar -xz -C "$FETCH" --strip-components=4 \
        "libID-$LIBID_REV/ts/packages/relayer-client/src" \
        "libID-$LIBID_REV/ts/packages/relayer-client/test"
# The source itself, not its dist/: tsc and vitest read it as they read the tests.
cat > "$FETCH/package.json" <<'JSON'
{ "name": "@libid/relayer-client", "type": "module", "exports": { ".": "./src/index.ts" } }
JSON
echo "$LIBID_REV" > "$FETCH/.rev"
rm -rf "$TARGET"
mkdir -p "$(dirname "$TARGET")"
mv "$FETCH" "$TARGET"
trap - EXIT
echo "==> fetched @libid/relayer-client at libID $LIBID_REV to ts/vendor/relayer-client"
