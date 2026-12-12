#!/bin/bash
# Runs on the san-target VM (piped by 20-san-target.sh / switch-transport.sh):
# export the LUN over FCoE with the LIO tcm_fc fabric, next to the iSCSI
# target. Run it after fcoe-vn2vn.sh (the FCoE ports must exist).
# Environment: LUN_DEV INITIATOR_WWPNS (space separated, one per SAN NIC, in
#   the order of IFACES; "20:00:..." or "naa.2000...")
#   IFACES (default "sana0 sanb0")
#
# One tcm_fc target per FCoE port, named after the WWPN of the port, LUN0 =
# the same block backstore (lun0) the iSCSI target uses, one ACL per
# initiator WWPN of the NIC pair. Safe to repeat.
set -euo pipefail
: "${LUN_DEV:?}" "${INITIATOR_WWPNS:?}"
IFACES=${IFACES:-sana0 sanb0}

modprobe tcm_fc
read -ra inits <<<"$INITIATOR_WWPNS"
n=0
for nic in $IFACES; do
    host=$(grep -l " over $nic\$" /sys/class/fc_host/*/symbolic_name | head -1)
    [[ -n $host ]] || { echo "no FCoE port on $nic" >&2; exit 1; }
    wwpn=naa.$(cut -c3- "${host%/*}/port_name")
    ini=${inits[$n]:?}
    ini=naa.$(tr -d ':' <<<"${ini#naa.}")
    n=$((n + 1))
    if ! targetcli "/tcm_fc/$wwpn" ls >/dev/null 2>&1; then
        [[ -b $LUN_DEV ]] || { echo "$LUN_DEV is not a block device" >&2; exit 1; }
        targetcli /tcm_fc create "$wwpn"
        targetcli "/tcm_fc/$wwpn/luns" create /backstores/block/lun0 lun=0
        targetcli "/tcm_fc/$wwpn/acls" create "$ini"
    fi
    echo "$nic: target $wwpn, initiator $ini"
done
targetcli saveconfig
# restore the saved configuration after the FCoE ports exist
mkdir -p /etc/systemd/system/rtslib-fb-targetctl.service.d
printf '[Unit]\nAfter=lab-fcoe-vn2vn.service\n' >/etc/systemd/system/rtslib-fb-targetctl.service.d/fcoe.conf
systemctl daemon-reload
systemctl enable rtslib-fb-targetctl
targetcli ls /tcm_fc
