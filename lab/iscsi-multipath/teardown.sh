#!/bin/bash
# Destroy ONE lab instance: its two domains, their volumes and its three
# libvirt networks. Nothing else is touched. Dry run unless --yes is given.
# usage: teardown.sh [--yes] [--purge-labdir]
#   --purge-labdir  also remove the lab dir (ssh key, seeds, captures!)
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

yes=
purge=
for a in "$@"; do
    case $a in
    --yes) yes=1 ;;
    --purge-labdir) purge=1 ;;
    *) die "unknown option $a (usage: $0 [--yes] [--purge-labdir])" ;;
    esac
done
[[ -n $PREFIX ]] || die "refusing to run with an empty PREFIX"

doms=("$TARGET_VM" "$PVE_VM")
vols=("$TARGET_VOL_ROOT" "$TARGET_VOL_LUN" "$TARGET_VOL_SEED" "$PVE_VOL_ROOT" "$PVE_VOL_SEED")
nets=("$NET_MGMT" "$NET_A" "$NET_B")

echo "instance $PREFIX ($LAB_CONF) would remove:"
printf '  domain  %s\n' "${doms[@]}"
for v in "${vols[@]}"; do
    echo "  volume  $LIBVIRT_POOL/$v"
done
printf '  network %s\n' "${nets[@]}"
[[ -z $purge ]] || echo "  lab dir $LAB_DIR"
if [[ -z $yes ]]; then
    echo "dry run: pass --yes to do it"
    exit 1
fi

for d in "${doms[@]}"; do
    dom_exists "$d" || continue
    # A domain called san-target may belong to someone else: only touch it
    # when it is attached to this instance's networks.
    if ! virsh_ domiflist "$d" | awk 'NR > 2 {print $3}' | grep -qx "$NET_MGMT"; then
        log "domain $d is not attached to $NET_MGMT, leaving it alone"
        continue
    fi
    log "removing domain $d"
    [[ $(virsh_ domstate "$d") == "shut off" ]] || virsh_ destroy "$d" >/dev/null
    virsh_ undefine "$d" --nvram --managed-save --snapshots-metadata >/dev/null
done
for v in "${vols[@]}"; do
    if vol_exists "$v"; then
        log "removing volume $v"
        virsh_ vol-delete --pool "$LIBVIRT_POOL" "$v" >/dev/null
    fi
done
for n in "${nets[@]}"; do
    net_exists "$n" || continue
    log "removing network $n"
    if [[ $(virsh_ net-info "$n" | awk '/^Active:/ {print $2}') == yes ]]; then
        virsh_ net-destroy "$n" >/dev/null
    fi
    virsh_ net-undefine "$n" >/dev/null
done
if [[ -n $purge ]]; then
    case $LAB_DIR in
    /var/tmp/?* | /tmp/?*) ;;
    *) die "refusing to remove $LAB_DIR (outside /var/tmp and /tmp)" ;;
    esac
    log "removing $LAB_DIR"
    rm -rf -- "${LAB_DIR:?}"
fi
log "instance $PREFIX removed"
