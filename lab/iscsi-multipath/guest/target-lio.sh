#!/bin/bash
# Runs on the san-target VM (piped by 20-san-target.sh): export one block LUN
# over iSCSI with LIO on the two SAN portals only, ACL for the initiator.
# Environment: TARGET_IQN INITIATOR_IQN PORTAL_A PORTAL_B LUN_DEV
set -euo pipefail
: "${TARGET_IQN:?}" "${INITIATOR_IQN:?}" "${PORTAL_A:?}" "${PORTAL_B:?}" "${LUN_DEV:?}"

if targetcli ls "/iscsi/$TARGET_IQN" >/dev/null 2>&1; then
    echo "target $TARGET_IQN already configured, nothing to do"
    exit 0
fi

[[ -b $LUN_DEV ]] || { echo "$LUN_DEV is not a block device" >&2; exit 1; }

targetcli /backstores/block create name=lun0 "dev=$LUN_DEV"
targetcli /iscsi create "$TARGET_IQN"
targetcli "/iscsi/$TARGET_IQN/tpg1" set attribute generate_node_acls=0 authentication=0
targetcli "/iscsi/$TARGET_IQN/tpg1/portals" delete 0.0.0.0 3260
targetcli "/iscsi/$TARGET_IQN/tpg1/portals" create "$PORTAL_A" 3260
targetcli "/iscsi/$TARGET_IQN/tpg1/portals" create "$PORTAL_B" 3260
targetcli "/iscsi/$TARGET_IQN/tpg1/acls" create "$INITIATOR_IQN"
targetcli "/iscsi/$TARGET_IQN/tpg1/luns" create /backstores/block/lun0 lun=0 add_mapped_luns=false
targetcli "/iscsi/$TARGET_IQN/tpg1/acls/$INITIATOR_IQN" create mapped_lun=0 tpg_lun_or_backstore=0 write_protect=0
targetcli saveconfig
systemctl enable rtslib-fb-targetctl
targetcli ls /
