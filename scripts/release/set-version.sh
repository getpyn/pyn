#!/usr/bin/env bash
# Writes a release version everywhere it lives: Cargo.toml ([workspace.package]), Cargo.lock (the workspace
# crates only, so `cargo build --locked` keeps working) and the fallback in setup.iss.
#
# Usage: scripts/release/set-version.sh X.Y.Z
set -euo pipefail

version="${1:-}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "usage: $0 X.Y.Z (got '$version')" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"

sed -i '/^\[workspace\.package\]/,/^\[/{s/^version *= *"[^"]*"/version = "'"$version"'"/}' Cargo.toml
written=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)".*/\1/p}' Cargo.toml)
if [ "$written" != "$version" ]; then
    echo "could not set the version in Cargo.toml (found '$written')" >&2
    exit 1
fi

sed -i 's/^\([[:space:]]*#define MyAppVersion "\)[^"]*"/\1'"$version"'"/' setup.iss
grep -q "#define MyAppVersion \"$version\"" setup.iss || {
    echo "could not set MyAppVersion in setup.iss" >&2
    exit 1
}

# Only rewrites the workspace members' entries; no dependency is upgraded.
cargo update --workspace --quiet

echo "Version set to $version"
