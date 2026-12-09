#!/bin/bash
# Build static (musl) binaries of pve-san-fenced, pve-san-replay,
# pve-san-capture, mpath-query and pve-san-query from this repository and install them with their man pages
# under /usr/local on the PVE node. The cargo target directory lives in the
# lab dir, never in $HOME. Idempotent.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd cargo ssh tar
if command -v rustup >/dev/null 2>&1 && ! rustup target list --installed | grep -qx "$RUST_TARGET"; then
    die "rust target $RUST_TARGET missing: rustup target add $RUST_TARGET"
fi

repo=$(cd -- "$LAB_SRC_DIR/../.." && pwd)
target_dir=$LAB_DIR/cargo-target
stage=$LAB_DIR/stage
bins=(pve-san-fenced pve-san-replay pve-san-capture mpath-query pve-san-query)
jobs=$(($(nproc) / 2))
((jobs >= 1)) || jobs=1

log "building ${bins[*]} for $RUST_TARGET (target dir $target_dir, $jobs jobs)"
args=()
for b in "${bins[@]}"; do
    args+=(-p "$b")
done
(cd "$repo" && CARGO_TARGET_DIR=$target_dir nice -n 19 \
    cargo build --release --target "$RUST_TARGET" --jobs "$jobs" "${args[@]}")

rm -rf "${stage:?}"
mkdir -p "$stage/bin" "$stage/share/man/man1" "$stage/share/man/man8"
for b in "${bins[@]}"; do
    install -m 0755 "$target_dir/$RUST_TARGET/release/$b" "$stage/bin/$b"
done
install -m 0644 "$repo/man/pve-san-fenced.8" "$repo/man/pve-san-capture.8" "$stage/share/man/man8/"
install -m 0644 "$repo/man/pve-san-replay.1" "$repo/man/mpath-query.1" "$repo/man/pve-san-query.1" "$stage/share/man/man1/"

log "installing to /usr/local on the node"
tar -C "$stage" -cf - . | ssh_node pve 'tar -C /usr/local --no-same-owner -xf -'
ssh_node pve 'pve-san-fenced --version; pve-san-replay --version; pve-san-capture --version; mpath-query --version; pve-san-query --version' || true
