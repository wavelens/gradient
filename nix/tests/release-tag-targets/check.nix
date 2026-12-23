/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs }:
pkgs.runCommand "release-tag-targets-check" { nativeBuildInputs = [ pkgs.git ]; } ''
  export HOME=$TMPDIR
  git config --global user.name test
  git config --global user.email test@example.com
  git config --global init.defaultBranch main
  git init -q --bare server
  git clone -q server work 2> /dev/null
  cd work

  script() { bash ${../../../.github/scripts/release_tags.sh} "$@"; }
  release() {
    mkdir -p backend
    printf '[workspace.package]\nversion     = "%s"\n' "''${2-$1}" > backend/Cargo.toml
    git add backend
    git commit -q --allow-empty -m "$1"
    git tag "v$1"
    git push -q origin "HEAD:refs/heads/$(git branch --show-current)" "v$1"
    git fetch -q --prune
  }
  move() { script move-branches; git fetch -q; }
  expect_on() {
    test "$(git rev-parse "origin/$1")" = "$(git rev-parse "$2^{commit}")" || { echo "$1 is not on $2"; exit 1; }
  }
  refuses() {
    if script check "$1" > refusal; then echo "$1 passed the check"; exit 1; fi
    grep -qF "$2" refusal || { cat refusal; exit 1; }
  }

  release 1.9.0
  release 1.10.0
  script check v1.10.0
  move
  expect_on latest v1.10.0
  expect_on beta v1.10.0

  release 2.0.0-rc.9
  release 2.0.0-rc.10
  script check v2.0.0-rc.10
  move
  expect_on latest v1.10.0
  expect_on beta v2.0.0-rc.10

  release 2.0.0
  test "$(script newest-stable)" = v2.0.0
  move
  expect_on latest v2.0.0
  expect_on beta v2.0.0

  git checkout -q -b release/1.10 v1.10.0
  release 1.10.1
  script check v1.10.1
  test "$(script newest-stable)" = v2.0.0
  move
  expect_on latest v2.0.0
  expect_on beta v2.0.0

  git checkout -q -b side v2.0.0
  release 2.0.1
  refuses v2.0.1 "is not on main or on a release/* branch"
  test "$(script newest-stable)" = v2.0.0
  move
  expect_on latest v2.0.0
  expect_on beta v2.0.0

  git push -q origin v2.0.1^{commit}:refs/heads/latest
  git checkout -q main
  release 2.1.0
  if script move-branches > refusal; then echo "latest left its history without an error"; exit 1; fi
  grep -qF "latest cannot move to v2.1.0" refusal
  git fetch -q
  expect_on latest v2.0.1
  expect_on beta v2.1.0
  git push -q --force origin v2.1.0^{commit}:refs/heads/latest

  release 3.0.0rc1
  refuses v3.0.0rc1 "is not a release tag"
  release 3.0.0 2.1.0
  refuses v3.0.0 "does not match version 2.1.0"
  move
  expect_on latest v2.1.0
  expect_on beta v2.1.0
  touch $out
''
