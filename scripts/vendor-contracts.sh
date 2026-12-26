#!/usr/bin/env bash
# Vendor the artifacts the pinned libid-contracts crates embed.
#
# Cargo.toml pins the crate twice, for the relayer and for the local stack. Its
# artifacts/, artifacts-testing/ and abi/ are gitignored in that repo, so cargo's
# checkouts lack them and the crates do not compile. This script finds the
# checkouts with `cargo metadata` and fills them:
#
#   scripts/vendor-contracts.sh           # runs each pinned commit's own vendor
#                                         # scripts there (forge, jq, curl)
#   scripts/vendor-contracts.sh <tree>    # copies one pin's from <tree>, a
#                                         # libid-contracts clone at that commit
#                                         # that already ran them
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ $# -eq 1 ]]; then
    TREE="$(cd "$1" && pwd)" # relative to where the script runs
    set -- "$TREE"
fi
cd "$ROOT"
cargo fetch --locked --quiet
MANIFESTS="$(cargo metadata --locked --format-version 1 |
    jq -r '.packages[] | select(.name == "libid-contracts") | .manifest_path')"

if [[ $# -gt 1 ]]; then
    echo "usage: $0 [libid-contracts tree at a pinned commit]" >&2
    exit 2
elif [[ $# -eq 1 ]]; then
    FROM="$(git -C "$1" rev-parse HEAD)"
    for dir in artifacts artifacts-testing abi; do
        [[ -d "$1/rust/contracts/$dir" ]] || { echo "no rust/contracts/$dir in $1; run its scripts/vendor-artifacts.sh" >&2; exit 1; }
    done
fi

VENDORED=
for MANIFEST in $MANIFESTS; do
    CRATE="$(dirname "$MANIFEST")"
    CHECKOUT="$(cd "$CRATE/../.." && pwd)"
    REV="$(git -C "$CHECKOUT" rev-parse HEAD)"
    if [[ $# -eq 0 ]]; then
        "$CHECKOUT/scripts/vendor-circuit-verifiers.sh"
        "$CHECKOUT/scripts/vendor-artifacts.sh"
    elif [[ "$FROM" == "$REV" ]]; then
        for dir in artifacts artifacts-testing abi; do
            rm -rf "${CRATE:?}/$dir"
            cp -R "$1/rust/contracts/$dir" "$CRATE/$dir"
        done
    else
        continue
    fi
    VENDORED=1
    echo "==> vendored libid-contracts $REV artifacts into $CRATE"
done
[[ -n "$VENDORED" ]] || { echo "$1 is at $FROM, which Cargo.toml does not pin" >&2; exit 1; }
