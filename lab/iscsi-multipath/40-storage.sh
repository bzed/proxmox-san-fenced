#!/bin/bash
# Configure the PVE node as iSCSI initiator with two sessions, dm-multipath,
# an LVM volume group on the multipath device and the PVE lvm storage.
# Also copies mpconf/*.conf to /root/mpconf on the node (used by
# run-scenario.sh). Idempotent.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd ssh tar
[[ -f $LAB_SRC_DIR/mpconf/$MPATH_VARIANT.conf ]] || die "unknown multipath variant $MPATH_VARIANT"

log "copying multipath.conf variants to the node"
tar -C "$LAB_SRC_DIR/mpconf" -cf - . | ssh_node pve 'mkdir -p /root/mpconf && tar -C /root/mpconf --no-same-owner -xf -'

run_guest pve storage-setup.sh \
    "INITIATOR_IQN=$INITIATOR_IQN" "PORTAL_A=$TARGET_IP_A" "PORTAL_B=$TARGET_IP_B" \
    "REPLACEMENT_TIMEOUT=$ISCSI_REPLACEMENT_TIMEOUT" \
    "NOOP_OUT_INTERVAL=$ISCSI_NOOP_OUT_INTERVAL" "NOOP_OUT_TIMEOUT=$ISCSI_NOOP_OUT_TIMEOUT" \
    "MPATH_VARIANT=$MPATH_VARIANT" "MPATH_MAP=$MPATH_MAP" "VG_NAME=$VG_NAME" \
    "PVE_STORAGE=$PVE_STORAGE"
log "storage ready: $MPATH_MAP -> $VG_NAME -> PVE storage $PVE_STORAGE"
