#!/bin/bash
# Create VM 100 on the SAN storage inside PVE and check that its write load
# runs. Idempotent: an existing VM is only started.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd ssh virsh
run_guest pve test-vm.sh \
    "VMID=$TESTVM_ID" "VM_NAME=$TESTVM_NAME" "RAM_MIB=$TESTVM_RAM_MIB" \
    "CORES=$TESTVM_CORES" "DISK_GIB=$TESTVM_DISK_GIB" "PVE_STORAGE=$PVE_STORAGE" \
    "IMAGE_URL=$DEBIAN_IMAGE_BASE_URL" "IMAGE_NAME=$TESTVM_IMAGE_NAME"

# net0 has a random MAC and gets a DHCP lease from the mgmt network.
mac=$(ssh_node pve "qm config $TESTVM_ID" | sed -n 's/^net0: virtio=\([0-9A-Fa-f:]*\),.*/\1/p' | tr 'A-F' 'a-f')
[[ -n $mac ]] || die "cannot determine the MAC of VM $TESTVM_ID"
log "waiting for the DHCP lease of $mac"
ip=
for _ in $(seq 1 60); do
    ip=$(virsh_ net-dhcp-leases "$NET_MGMT" --mac "$mac" 2>/dev/null | awk '/ipv4/ {split($5, a, "/"); print a[1]; exit}')
    [[ -n $ip ]] && break
    sleep 5
done
[[ -n $ip ]] || die "test VM got no DHCP lease"
log "test VM $TESTVM_ID at $ip, checking the write load"
for _ in $(seq 1 30); do
    if ssh_node pve "ssh -i /root/.ssh/lab_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o BatchMode=yes -o ConnectTimeout=5 root@$ip systemctl is-active diskload.service" 2>/dev/null | grep -qx active; then
        log "diskload.service active in VM $TESTVM_ID ($ip); from the node: ssh -i /root/.ssh/lab_ed25519 root@$ip"
        exit 0
    fi
    sleep 10
done
die "diskload.service did not become active in the test VM"
