#!/bin/bash
# Runs on the pve-node VM (piped by switch-transport.sh): make the LUN unused
# so that the SAN transport can be switched. Stops the test VM (and
# remembers that it ran), deactivates the VG, removes the multipath map and
# logs out of all iSCSI sessions (the node records stay, with
# node.startup manual, so that switching back is a login).
# Environment: VMID VG_NAME MPATH_MAP
set -euo pipefail
: "${VMID:?}" "${VG_NAME:?}" "${MPATH_MAP:?}"

# The marker stays when a previous (failed) switch already stopped the VM.
if qm status "$VMID" 2>/dev/null | grep -q running; then
    touch /root/.transport-vm-running
    qm stop "$VMID" --timeout 60
fi
for _ in $(seq 1 10); do
    vgchange -an "$VG_NAME" >/dev/null 2>&1 && break
    sleep 2
done
! lvs --noheadings -o lv_active "$VG_NAME" 2>/dev/null | grep -q active || { echo "$VG_NAME is still active" >&2; exit 1; }
for _ in $(seq 1 10); do
    [[ -e /dev/mapper/$MPATH_MAP ]] || break
    multipath -f "$MPATH_MAP" || sleep 2
done
if iscsiadm -m node >/dev/null 2>&1; then
    iscsiadm -m node -u || true
    iscsiadm -m node -o update -n node.startup -v manual
fi
multipath -ll
