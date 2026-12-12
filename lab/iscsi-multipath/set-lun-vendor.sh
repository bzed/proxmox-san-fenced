#!/bin/bash
# Change the SCSI vendor ID of the lab LUN (README, scenario 7). iSCSI transport
# only (the tcm_fc export of the FCoE transport is not touched).
# usage: set-lun-vendor.sh <vendor, max 8 chars>   e.g. PVESANLB, or LIO-ORG to revert
#
# Stops the test VM, deactivates the VG, logs the initiator out, recreates the
# LUN on the target with the new vendor (LIO refuses to change wwn/vendor_id
# while the LUN is exported), logs in again, reactivates the VG and starts
# the test VM.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

[[ $# -eq 1 && -n $1 && ${#1} -le 8 ]] || die "usage: $0 <vendor, 1-8 characters>"
vendor=$1
if ssh_node pve 'ls /sys/class/fc_host/host* >/dev/null 2>&1'; then
    die "the node uses FCoE: this script only handles the iSCSI LUN export, run ./switch-transport.sh iscsi first"
fi

ssh_node pve "set -e
qm stop $TESTVM_ID --timeout 60 || true
vgchange -an $VG_NAME
iscsiadm -m node -u
multipath -f $MPATH_MAP 2>/dev/null || true
sleep 2
multipath -ll"

ssh_node target "set -e
targetcli /iscsi/$TARGET_IQN/tpg1/luns delete lun0
for f in /sys/kernel/config/target/core/*/lun0/wwn/vendor_id; do echo '$vendor' > \$f; cat \$f; done
targetcli /iscsi/$TARGET_IQN/tpg1/luns create /backstores/block/lun0 add_mapped_luns=false
targetcli /iscsi/$TARGET_IQN/tpg1/acls/$INITIATOR_IQN create mapped_lun=0 tpg_lun_or_backstore=lun0
targetcli saveconfig
targetcli ls /iscsi/$TARGET_IQN/tpg1"

ssh_node pve "set -e
iscsiadm -m node -l
for i in \$(seq 1 30); do [ \"\$(multipathd show paths format '%d %t %T' | grep -c 'active ready')\" = 2 ] && break; sleep 2; done
for d in /sys/block/sd*; do cat \$d/device/vendor; done
multipathd show maps format '%n %w %d %s %Q'
vgchange -ay $VG_NAME
qm start $TESTVM_ID
sleep 40
qm status $TESTVM_ID"
