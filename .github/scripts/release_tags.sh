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

tag_reject_reason() {
    local tag=$1 version commit
    if ! grep -qxE "$stable$prerelease" <<< "$tag"; then
        echo "$tag is not a release tag. Use vX.Y.Z or vX.Y.Z-<pre-release>."
        return
    fi

    version=$(git show "$tag:backend/Cargo.toml" 2> /dev/null | sed -n 's/^version *= *"\(.*\)"$/\1/p' | sed 1q || true)
    if [ "$tag" != "v$version" ]; then
        echo "$tag does not match version $version in backend/Cargo.toml."
        return
    fi

    commit=$(git rev-parse "$tag^{commit}")
    if [ -z "$(git for-each-ref --contains "$commit" refs/remotes/origin/main 'refs/remotes/origin/release/*')" ]; then
        echo "The commit of $tag is not on main or on a release/* branch."
    fi
}

newest() {
    local tag reason
    for tag in $(git -c versionsort.suffix=- tag --list 'v*' --sort=-v:refname | grep -xE "$1" || true); do
        reason=$(tag_reject_reason "$tag")
        if [ -z "$reason" ]; then
            echo "$tag"
            return
        fi
    done
}

check() {
    local reason
    reason=$(tag_reject_reason "$1")
    [ -z "$reason" ] || fail "$reason"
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
