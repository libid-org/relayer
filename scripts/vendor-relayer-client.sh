#!/usr/bin/env bash
# Fetch @libid/relayer-client's source, ts/packages/relayer-client of the libID
# commit below, into ts/vendor/relayer-client, where ts/package.json links it.
# Its @libid/contracts is the one scripts/vendor-contracts-ts.sh links.
#
#   scripts/vendor-contracts-ts.sh
#   scripts/vendor-relayer-client.sh           # from GitHub
#   scripts/vendor-relayer-client.sh <clone>   # from a libID clone that has it
#   pnpm -C ts install
set -euo pipefail

LIBID_REV=2f9e11da9b71cee60231a2e6e59baf5196d2bfd0

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="$ROOT/ts/vendor/relayer-client"
STAMP="$TARGET/.rev"
if [[ "$(cat "$STAMP" 2>/dev/null)" == "$LIBID_REV" ]]; then
    exit 0
fi

FETCH="$(mktemp -d)"
trap 'rm -rf "$FETCH"' EXIT
PATHS=(ts/packages/relayer-client/src ts/packages/relayer-client/test)
if [[ $# -eq 1 ]]; then
    git -C "$1" archive --format=tar.gz --prefix="libID-$LIBID_REV/" "$LIBID_REV" "${PATHS[@]}"
else
    curl -fsSL "https://codeload.github.com/libid-org/libID/tar.gz/$LIBID_REV"
fi | tar -xz -C "$FETCH" --strip-components=4 "${PATHS[@]/#/libID-$LIBID_REV/}"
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
