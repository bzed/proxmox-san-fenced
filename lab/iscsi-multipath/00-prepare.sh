#!/bin/bash
# Prepare the lab directory: per-instance ssh key and the sha512 verified
# Debian 13 generic cloud image. Idempotent.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd ssh-keygen curl sha512sum virsh virt-install qemu-img xorriso envsubst

mkdir -p "$LAB_DIR" "$SSH_DIR" "$IMAGE_CACHE_DIR" "$CAPTURE_DIR"
chmod 700 "$SSH_DIR"

if [[ ! -f $SSH_KEY ]]; then
    log "generating ssh key $SSH_KEY"
    ssh-keygen -q -t ed25519 -N '' -C "$PREFIX-lab" -f "$SSH_KEY"
fi
touch "$SSH_DIR/known_hosts"

image=$IMAGE_CACHE_DIR/$DEBIAN_IMAGE_NAME
sums=$IMAGE_CACHE_DIR/$DEBIAN_IMAGE_NAME.SHA512SUMS

verify() {
    (cd "$IMAGE_CACHE_DIR" && awk -v n="$DEBIAN_IMAGE_NAME" '$2 == n' "$sums" | sha512sum --check --status -)
}

# "latest" moves: always fetch the current checksum, re-download on mismatch.
curl -fsSL --retry 3 -o "$sums" "$DEBIAN_IMAGE_BASE_URL/SHA512SUMS"
if [[ ! -f $image ]] || ! verify; then
    log "downloading $DEBIAN_IMAGE_BASE_URL/$DEBIAN_IMAGE_NAME"
    curl -fL --retry 3 -o "$image.part" "$DEBIAN_IMAGE_BASE_URL/$DEBIAN_IMAGE_NAME"
    mv "$image.part" "$image"
    verify || die "sha512 mismatch for $image"
fi
log "image $image verified (sha512)"

virsh_ uri >/dev/null || die "cannot connect to $LIBVIRT_URI (group libvirt?)"
virsh_ pool-info "$LIBVIRT_POOL" >/dev/null || die "libvirt pool $LIBVIRT_POOL not found"
[[ -c /dev/kvm ]] || log "warning: /dev/kvm missing on the host"
nested=/sys/module/kvm_amd/parameters/nested
[[ -r $nested ]] || nested=/sys/module/kvm_intel/parameters/nested
if [[ -r $nested ]]; then
    case $(<"$nested") in
    1 | Y | y) ;;
    *) log "warning: nested virtualisation looks disabled ($nested)" ;;
    esac
fi
log "prepared lab directory $LAB_DIR"
