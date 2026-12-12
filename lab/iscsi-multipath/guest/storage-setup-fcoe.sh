#!/bin/bash
# Runs on the pve-node VM (piped by 40-storage.sh, followed by
# storage-common.sh in the same shell): FCoE initiator in VN2VN mode, one
# FCoE port per SAN NIC. storage-common.sh adds multipath, the LVM volume
# group and the PVE storage.
#
# Steps: fcoe.ko check (fcoe-vn2vn.sh is piped first and does the MTU check,
# fcoe-utils and the ports), wait for two fc_remote_ports with the FCP target role Online, check
# that the LUN shows up as two sd devices.
# Environment: INITIATOR_WWPNS (the WWPNs the target ACLs were made for;
#   checked against the fc_host port names) plus those of fcoe-vn2vn.sh and
#   storage-common.sh
# Safe to repeat.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
: "${INITIATOR_WWPNS:?}"

apt-get -o DPkg::Lock::Timeout=300 install -y multipath-tools sg3-utils
# fcoe.ko and its dependencies must exist for the running (PVE) kernel
modinfo -k "$(uname -r)" fcoe >/dev/null || { echo "no fcoe.ko for kernel $(uname -r)" >&2; exit 1; }

for w in $INITIATOR_WWPNS; do
    grep -qix "0x$(tr -d ':' <<<"$w")" /sys/class/fc_host/*/port_name || { echo "no FCoE port with WWPN $w (the target ACLs would not match)" >&2; exit 1; }
done

for _ in $(seq 1 60); do
    n=0
    for r in /sys/class/fc_remote_ports/rport-*; do
        [[ -e $r/port_state ]] || continue
        [[ $(<"$r/port_state") == Online && $(<"$r/roles") == *"FCP Target"* ]] && n=$((n + 1))
    done
    [[ $n -eq 2 ]] && break
    sleep 1
done
[[ $n -eq 2 ]] || { grep -H . /sys/class/fc_remote_ports/*/{port_name,port_state,roles} >&2 || true; echo "expected 2 online FCP target rports, found $n" >&2; exit 1; }

# The FC transport class scans a new rport by itself; scan the hosts once more
# in case the LUN was mapped after the rports came up.
for h in /sys/class/fc_host/host*; do
    echo '- - -' >"/sys/class/scsi_host/${h##*/}/scan"
done
fc_disks() { # names of the sd devices that sit behind an fc_remote_port
    local d
    for d in /sys/block/sd*; do
        [[ -e $d && $(readlink -f "$d/device") == */rport-* ]] && echo "${d##*/}"
    done
    return 0
}
for _ in $(seq 1 30); do
    [[ $(fc_disks | wc -l) -eq 2 ]] && break
    sleep 1
done
[[ $(fc_disks | wc -l) -eq 2 ]] || { echo "expected 2 FC path devices, found: $(fc_disks | tr '\n' ' ')" >&2; exit 1; }
# One path device of the LUN, for multipath -a in storage-common.sh.
# shellcheck disable=SC2034 # used by storage-common.sh, piped after this script
disk=$(fc_disks)
disk=${disk%%$'\n'*}
echo "FC path devices: $(fc_disks | tr '\n' ' ')"
