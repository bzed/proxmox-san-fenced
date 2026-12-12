#!/bin/bash
# Switch an existing, built lab instance between the two SAN transports. The
# LUN is only ever visible through ONE transport (four paths would be merged
# into one multipath map), so the old transport is torn down on the node
# before the new one comes up.
# usage: switch-transport.sh <iscsi|fcoe>
#
#   fcoe   SAN networks get MTU SAN_MTU (9000; this redefines the libvirt
#          networks, which needs both VMs shut off: the script shuts them
#          down, node first, and starts them again, target first), the target
#          gets the VN2VN FCoE ports and the tcm_fc targets next to its iSCSI
#          target, the node leaves iSCSI (logout, records kept with
#          node.startup manual) and creates the FCoE ports
#   iscsi  the node and the target destroy their FCoE ports and go back to
#          MTU 1500 on the NICs (the libvirt networks keep their MTU, which is
#          only a limit), the node logs in to the two iSCSI sessions again
#
# In both directions the test VM is stopped, the VG deactivated and the
# multipath map removed first, and afterwards restored (VM only if it ran).
# Idempotent. Needs the instance to be built (00..40, and 50 for the VM).
set -euo pipefail
case ${1:-} in
iscsi | fcoe) SAN_TRANSPORT=$1 ;;
*)
    echo "usage: $0 <iscsi|fcoe>" >&2
    exit 2
    ;;
esac
export SAN_TRANSPORT
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
need_cmd virsh ssh

stop_vm() {
    local i
    dom_exists "$1" && [[ $(virsh_ domstate "$1") != "shut off" ]] || return 0
    log "shutting down $1"
    virsh_ shutdown "$1" >/dev/null
    for ((i = 0; i < 600; i += 5)); do
        [[ $(virsh_ domstate "$1") == "shut off" ]] && return 0
        sleep 5
    done
    die "$1 did not shut down"
}

start_vm() {
    [[ $(virsh_ domstate "$1") == running ]] || virsh_ start "$1" >/dev/null
}

if [[ $SAN_TRANSPORT == fcoe ]]; then
    for n in "$NET_A" "$NET_B"; do
        if [[ $(net_mtu "$n") != "$SAN_MTU" ]]; then
            # the node first, the target last (README: Stopping and starting)
            stop_vm "$PVE_VM"
            stop_vm "$TARGET_VM"
            "$LAB_SRC_DIR/10-networks.sh"
            break
        fi
    done
fi

# the target first, the node last (it mounts the SAN storage at boot)
start_vm "$TARGET_VM"
wait_ssh target
start_vm "$PVE_VM"
wait_ssh pve

log "node: leaving the current transport"
run_guest pve transport-quiesce.sh "VMID=$TESTVM_ID" "VG_NAME=$VG_NAME" "MPATH_MAP=$MPATH_MAP"
case $SAN_TRANSPORT in
fcoe)
    "$LAB_SRC_DIR/20-san-target.sh"
    ;;
iscsi)
    run_guest pve fcoe-vn2vn.sh ACTION=down
    run_guest pve san-mtu.sh KIND=pve MTU=
    run_guest target fcoe-vn2vn.sh ACTION=down
    run_guest target san-mtu.sh KIND=target MTU=
    ;;
esac
"$LAB_SRC_DIR/40-storage.sh"
run_guest pve transport-resume.sh "VMID=$TESTVM_ID" "VG_NAME=$VG_NAME"
log "SAN transport is now $SAN_TRANSPORT"
