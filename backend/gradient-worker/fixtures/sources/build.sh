#!/usr/bin/env bash
set -euo pipefail

sources=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fixtures=$(dirname "$sources")
repository=$(cd "$fixtures/../../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -r "$sources/rust" "$sources/go" "$work"

with_packages() {
    local packages=()
    while [ "$1" != -- ]; do
        packages+=("nixpkgs#$1")
        shift
    done
    shift
    nix shell --inputs-from "$repository" "${packages[@]}" -c "$@"
}

cd "$work/rust"
export CARGO_HOME="$work/cargo-home" CARGO_TARGET_DIR="$work/target"
export RUSTFLAGS="-C link-arg=-nostartfiles -C link-arg=-nostdlib -C link-arg=-static -C relocation-model=static --remap-path-prefix $work=/build"
with_packages cargo rustc gcc cargo-auditable -- cargo auditable build --release --locked

cd "$work/go"
export GOPATH="$work/gopath" GOCACHE="$work/gocache" GOFLAGS="-modcacherw -mod=readonly" CGO_ENABLED=0
with_packages go -- go build -trimpath -buildvcs=false -ldflags="-s -w" -o go-hello .
with_packages binutils -- objcopy \
    -R .text -R .rodata -R .gopclntab -R .go.type -R .go.func \
    -R .noptrdata -R .data -R .bss -R .noptrbss \
    go-hello go-hello-without-code

install -m 0755 "$work/target/release/rust-hello" "$fixtures/rust-hello"
install -m 0755 go-hello-without-code "$fixtures/go-hello"
