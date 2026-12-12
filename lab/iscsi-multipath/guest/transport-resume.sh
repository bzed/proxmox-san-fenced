#!/bin/bash
# Runs on the pve-node VM (piped by switch-transport.sh after the new
# transport is set up): activate the VG and start the test VM again if
# transport-quiesce.sh stopped it.
# Environment: VMID VG_NAME
set -euo pipefail
: "${VMID:?}" "${VG_NAME:?}"

vgchange -ay "$VG_NAME"
if [[ -e /root/.transport-vm-running ]]; then
    qm start "$VMID"
    rm -f /root/.transport-vm-running
fi
multipathd show topology
