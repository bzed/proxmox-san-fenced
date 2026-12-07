#!/bin/bash
# Create the pve-node VM (nested KVM, UEFI) and install Proxmox VE 9 on it.
# Takes 15-30 minutes. The install can be repeated: if the domain exists, only
# the guest install phases are (re)run.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd virsh virt-install qemu-img xorriso envsubst ssh
image=$IMAGE_CACHE_DIR/$DEBIAN_IMAGE_NAME
[[ -f $image ]] || die "$image missing, run 00-prepare.sh"
for n in "$NET_MGMT" "$NET_A" "$NET_B"; do
    net_exists "$n" || die "libvirt network $n missing, run 10-networks.sh"
done

if ! dom_exists "$PVE_VM"; then
    make_seed pve
    upload_volume "$PVE_VOL_ROOT" "$image" qcow2 "${PVE_DISK_GIB}G"
    virsh_ vol-resize --pool "$LIBVIRT_POOL" "$PVE_VOL_ROOT" "${PVE_DISK_GIB}G" >/dev/null || log "warning: could not grow $PVE_VOL_ROOT"
    iso=$SEED_DIR/pve/seed.iso
    upload_volume "$PVE_VOL_SEED" "$iso" raw "$(stat -c %s "$iso")b"
    forget_hostkey pve
    log "creating domain $PVE_VM"
    # --boot uefi is required (BIOS reboot-loops in GRUB). host-passthrough
    # exposes svm/vmx so that VM 100 inside PVE can use KVM.
    virt-install --connect "$LIBVIRT_URI" --name "$PVE_VM" --import \
        --memory "$PVE_RAM_MIB" --vcpus "$PVE_CPUS" \
        --cpu host-passthrough --machine q35 --boot uefi \
        --osinfo "$(osinfo_id)" \
        --disk "vol=$LIBVIRT_POOL/$PVE_VOL_ROOT,bus=virtio" \
        --disk "vol=$LIBVIRT_POOL/$PVE_VOL_SEED,device=cdrom,bus=sata" \
        --network "network=$NET_MGMT,mac=$PVE_MAC_MGMT,model=virtio" \
        --network "network=$NET_A,mac=$PVE_MAC_A,model=virtio" \
        --network "network=$NET_B,mac=$PVE_MAC_B,model=virtio" \
        --graphics none --console pty,target.type=serial \
        --rng /dev/urandom --watchdog itco,action=reset --noautoconsole
else
    log "domain $PVE_VM exists, not recreating"
    [[ $(virsh_ domstate "$PVE_VM") == running ]] || virsh_ start "$PVE_VM" >/dev/null
fi

guest_env=("HOSTNAME_SHORT=$PVE_VM" "FQDN=$PVE_VM.$DOMAIN_PVE" "MGMT_IP=$PVE_IP_MGMT"
    "GW_IP=$GW_MGMT" "MAC_MGMT=$PVE_MAC_MGMT" "MAC_A=$PVE_MAC_A" "MAC_B=$PVE_MAC_B"
    "IP_A=$PVE_IP_A" "IP_B=$PVE_IP_B" "PVE_KEYRING_URL=$PVE_KEYRING_URL" "PVE_REPO_URL=$PVE_REPO_URL")

wait_ssh pve 600
wait_cloud_init pve

if ssh_node pve 'dpkg -s proxmox-ve >/dev/null 2>&1 && test -f /root/interfaces.good'; then
    log "proxmox-ve and networking already installed, skipping phases 1 and 2"
else
    log "phase 1: repository, full-upgrade, PVE kernel"
    run_guest pve pve-install.sh PHASE=1 "${guest_env[@]}"
    reboot_wait pve
    log "phase 2: proxmox-ve, networking"
    run_guest pve pve-install.sh PHASE=2 "${guest_env[@]}"
    reboot_wait pve
fi
log "phase 3: verification"
run_guest pve pve-install.sh PHASE=3 "${guest_env[@]}"
log "pve-node ready: https://$PVE_IP_MGMT:8006 (root@pam, password in lab.conf)"
