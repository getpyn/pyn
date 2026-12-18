#!/usr/bin/env bash
# Prints the version the next release should get, as `version=X.Y.Z` and `bump=<kind>` lines (GITHUB_OUTPUT
# format); the reasoning goes to stderr.
#
# Usage: scripts/release/next-version.sh [auto|patch|minor|major]
#
# auto reads the Conventional Commit messages since the last `vX.Y.Z` tag:
#   `type!:` or a `BREAKING CHANGE:` footer -> major, `feat:` -> minor, anything else -> patch.
# Without any tag yet, auto releases the version already in Cargo.toml (the first release).
# A Cargo.toml version raised by hand above the last tag is released as it is; otherwise the last tag is
# bumped (Cargo.toml on main is not kept in step: release builds write the version without committing it).
set -euo pipefail

bump="${1:-auto}"
case "$bump" in auto | patch | minor | major) ;; *)
    echo "unknown bump '$bump' (use auto, patch, minor or major)" >&2
    exit 2
    ;;
esac

cd "$(git rev-parse --show-toplevel)"

current=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)".*/\1/p}' Cargo.toml)
if [[ ! "$current" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    echo "Cargo.toml [workspace.package] version '$current' is not plain X.Y.Z" >&2
    exit 1
fi

last_tag=$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)

# Version ordering without external tools: true when $1 > $2.
version_gt() {
    [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n1)" = "$1" ]
}

bump_version() {
    local kind=$1 major minor patch
    IFS=. read -r major minor patch <<<"$2"
    case "$kind" in
    major) echo "$((major + 1)).0.0" ;;
    minor) echo "$major.$((minor + 1)).0" ;;
    patch) echo "$major.$minor.$((patch + 1))" ;;
    esac
}

if [ -z "$last_tag" ]; then
    if [ "$bump" = auto ]; then
        echo "No release tag yet: first release is the Cargo.toml version $current" >&2
        printf 'version=%s\nbump=%s\n' "$current" "initial"
        exit 0
    fi
    next=$(bump_version "$bump" "$current")
    echo "No release tag yet: $current -> $next ($bump)" >&2
    printf 'version=%s\nbump=%s\n' "$next" "$bump"
    exit 0
fi

released="${last_tag#v}"
if [ -z "$(git rev-list "$last_tag"..HEAD)" ]; then
    echo "Nothing to release: no commits since $last_tag" >&2
    exit 1
fi

if version_gt "$current" "$released"; then
    echo "Cargo.toml was raised by hand to $current (last release $released): releasing it as is" >&2
    printf 'version=%s\nbump=%s\n' "$current" "manual"
    exit 0
fi
# Otherwise Cargo.toml may lag behind the tags (release builds set the version without committing it):
# the tags are the truth, and the next version is bumped from the last one.

if [ "$bump" = auto ]; then
    messages=$(git log "$last_tag"..HEAD --format='%s%n%b')
    if grep -qE '^[a-zA-Z]+(\([^)]*\))?!:' <<<"$messages" || grep -qE '^BREAKING[ -]CHANGE:' <<<"$messages"; then
        bump=major
    elif grep -qE '^feat(\([^)]*\))?:' <<<"$messages"; then
        bump=minor
    else
        bump=patch
    fi
    echo "Commits since $last_tag call for a $bump release:" >&2
    git log "$last_tag"..HEAD --format='  %h %s' >&2
fi

next=$(bump_version "$bump" "$released")
echo "$released -> $next ($bump)" >&2
printf 'version=%s\nbump=%s\n' "$next" "$bump"
