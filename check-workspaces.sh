#!/usr/bin/env bash
set -euo pipefail

# Pass Cargo options shared by test and tree, such as --offline.

repo_root="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

test_workspace() (
    local workspace="$1"
    shift
    cd -- "$repo_root/$workspace"
    printf '\nTesting %s\n' "$workspace"
    cargo test --workspace --locked "$@"
)

test_workspace base "$@"
test_workspace protocol --all-features "$@"
test_workspace hvm --all-features "$@"
test_workspace kit "$@"
test_workspace fullnodenext "$@"

printf '\nChecking normal dependencies of node and mainnet\n'
node_tree="$(cd -- "$repo_root/kit" &&
    cargo tree --locked -p node --features execute -e normal --prefix none --format '{p}' "$@")"
if grep -q '^hvm v' <<< "$node_tree"; then
    printf '%s\n' 'node with execute unexpectedly depends on hvm' >&2
    exit 1
fi

mainnet_tree="$(cd -- "$repo_root/fullnodenext" &&
    cargo tree --locked -p mainnet --features execute -e normal --prefix none --format '{p}' "$@")"
if ! grep -q '^hvm v' <<< "$mainnet_tree"; then
    printf '%s\n' 'mainnet with execute must depend on hvm' >&2
    exit 1
fi
