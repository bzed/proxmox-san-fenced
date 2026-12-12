#!/bin/bash
# Configure the PVE node as initiator with two paths (SAN_TRANSPORT iscsi: two
# iSCSI sessions; fcoe: two VN2VN FCoE ports), dm-multipath, an LVM volume
# group on the multipath device and the PVE lvm storage.
# Also copies mpconf/*.conf to /root/mpconf on the node (used by
# run-scenario.sh). Idempotent.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd ssh tar
[[ -f $LAB_SRC_DIR/mpconf/$MPATH_VARIANT.conf ]] || die "unknown multipath variant $MPATH_VARIANT"

log "copying multipath.conf variants to the node"
tar -C "$LAB_SRC_DIR/mpconf" -cf - . | ssh_node pve 'mkdir -p /root/mpconf && tar -C /root/mpconf --no-same-owner -xf -'

common=("MPATH_VARIANT=$MPATH_VARIANT" "MPATH_MAP=$MPATH_MAP" "VG_NAME=$VG_NAME" "PVE_STORAGE=$PVE_STORAGE")
case $SAN_TRANSPORT in
iscsi)
    run_guest pve storage-setup.sh,storage-common.sh \
        "INITIATOR_IQN=$INITIATOR_IQN" "PORTAL_A=$TARGET_IP_A" "PORTAL_B=$TARGET_IP_B" \
        "REPLACEMENT_TIMEOUT=$ISCSI_REPLACEMENT_TIMEOUT" \
        "NOOP_OUT_INTERVAL=$ISCSI_NOOP_OUT_INTERVAL" "NOOP_OUT_TIMEOUT=$ISCSI_NOOP_OUT_TIMEOUT" \
        "${common[@]}"
    ;;
fcoe)
    run_guest pve san-mtu.sh KIND=pve "MTU=$SAN_MTU"
    run_guest pve fcoe-vn2vn.sh,storage-setup-fcoe.sh,storage-common.sh ACTION=up \
        "INITIATOR_WWPNS=$(initiator_wwpn a) $(initiator_wwpn b)" "${common[@]}"
    ;;
esac
log "storage ready ($SAN_TRANSPORT): $MPATH_MAP -> $VG_NAME -> PVE storage $PVE_STORAGE"
