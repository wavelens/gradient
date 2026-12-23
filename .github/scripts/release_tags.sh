#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

set -euo pipefail

stable='v[0-9]+\.[0-9]+\.[0-9]+'
prerelease='(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?'

fail() {
    echo "::error::$1"
    exit 1
}

newest() {
    git -c versionsort.suffix=- tag --list 'v*' --sort=-v:refname | grep -xE -m1 "$1" || true
}

check() {
    local tag=$1 version commit
    grep -qxE "$stable$prerelease" <<< "$tag" \
        || fail "$tag is not a release tag. Use vX.Y.Z or vX.Y.Z-<pre-release>."

    version=$(git show "$tag:backend/Cargo.toml" | sed -n 's/^version *= *"\(.*\)"$/\1/p' | sed 1q)
    [ "$tag" = "v$version" ] \
        || fail "$tag does not match version $version in backend/Cargo.toml."

    commit=$(git rev-parse "$tag^{commit}")
    [ -n "$(git for-each-ref --contains "$commit" refs/remotes/origin/main 'refs/remotes/origin/release/*')" ] \
        || fail "The commit of $tag is not on main or on a release/* branch."
}

move_branches() {
    local branch tag commit current refused=
    for branch in latest beta; do
        tag=$(newest "$stable$([ "$branch" = latest ] || echo "$prerelease")")
        [ -n "$tag" ] || continue
        commit=$(git rev-parse "$tag^{commit}")
        current=$(git rev-parse --verify --quiet "origin/$branch" || true)

        if [ "$current" = "$commit" ]; then
            echo "$branch is on $tag"
        elif [ -z "$current" ] || git merge-base --is-ancestor "$current" "$commit"; then
            git push origin "$commit:refs/heads/$branch"
        elif [ "$branch" = beta ]; then
            git push --force origin "$commit:refs/heads/$branch"
        else
            refused="$branch cannot move to $tag because its current commit is not part of the history of $tag. Move the branch by hand."
        fi
    done
    [ -z "$refused" ] || fail "$refused"
}

case "${1-}" in
    check) check "$2" ;;
    newest-stable) newest "$stable" ;;
    move-branches) move_branches ;;
    *) fail "Usage: $0 check <tag> | newest-stable | move-branches" ;;
esac
