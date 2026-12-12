#!/bin/bash
# Create the san-target VM (Debian 13, UEFI) with a second disk as LUN and
# configure LIO: always the iSCSI target, with SAN_TRANSPORT=fcoe also the
# tcm_fc FCoE target (MTU of the SAN NICs, fcoe-utils, VN2VN ports, ACLs for
# the WWPNs the PVE node gets). Idempotent: existing volumes and domain are
# kept.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd virsh virt-install qemu-img xorriso envsubst ssh
image=$IMAGE_CACHE_DIR/$DEBIAN_IMAGE_NAME
[[ -f $image ]] || die "$image missing, run 00-prepare.sh"
for n in "$NET_MGMT" "$NET_A" "$NET_B"; do
    net_exists "$n" || die "libvirt network $n missing, run 10-networks.sh"
done

if ! dom_exists "$TARGET_VM"; then
    make_seed target
    upload_volume "$TARGET_VOL_ROOT" "$image" qcow2 "${TARGET_DISK_GIB}G"
    # The upload replaced the volume by the (3 GiB) image: grow it.
    virsh_ vol-resize --pool "$LIBVIRT_POOL" "$TARGET_VOL_ROOT" "${TARGET_DISK_GIB}G" >/dev/null || log "warning: could not grow $TARGET_VOL_ROOT"
    if ! vol_exists "$TARGET_VOL_LUN"; then
        virsh_ vol-create-as "$LIBVIRT_POOL" "$TARGET_VOL_LUN" "${LUN_GIB}G" --format qcow2 >/dev/null
    fi
    iso=$SEED_DIR/target/seed.iso
    upload_volume "$TARGET_VOL_SEED" "$iso" raw "$(stat -c %s "$iso")b"
    forget_hostkey target
    log "creating domain $TARGET_VM"
    # --boot uefi: with BIOS the Debian cloud image reboot-loops in GRUB.
    virt-install --connect "$LIBVIRT_URI" --name "$TARGET_VM" --import \
        --memory "$TARGET_RAM_MIB" --vcpus "$TARGET_CPUS" \
        --cpu host-passthrough --machine q35 --boot uefi \
        --osinfo "$(osinfo_id)" \
        --disk "vol=$LIBVIRT_POOL/$TARGET_VOL_ROOT,bus=virtio" \
        --disk "vol=$LIBVIRT_POOL/$TARGET_VOL_LUN,bus=virtio" \
        --disk "vol=$LIBVIRT_POOL/$TARGET_VOL_SEED,device=cdrom,bus=sata" \
        --network "network=$NET_MGMT,mac=$TARGET_MAC_MGMT,model=virtio" \
        --network "network=$NET_A,mac=$TARGET_MAC_A,model=virtio" \
        --network "network=$NET_B,mac=$TARGET_MAC_B,model=virtio" \
        --graphics none --console pty,target.type=serial \
        --rng /dev/urandom --noautoconsole
else
    log "domain $TARGET_VM exists, not recreating"
    [[ $(virsh_ domstate "$TARGET_VM") == running ]] || virsh_ start "$TARGET_VM" >/dev/null
fi

wait_ssh target 600
wait_cloud_init target
ssh_node target 'command -v targetcli >/dev/null' || die "targetcli missing on the target (cloud-init package install failed?)"
run_guest target target-lio.sh \
    "TARGET_IQN=$TARGET_IQN" "INITIATOR_IQN=$INITIATOR_IQN" \
    "PORTAL_A=$TARGET_IP_A" "PORTAL_B=$TARGET_IP_B" LUN_DEV=/dev/vdb
log "san-target ready: $TARGET_IQN on $TARGET_IP_A:3260 and $TARGET_IP_B:3260"
if [[ $SAN_TRANSPORT == fcoe ]]; then
    run_guest target san-mtu.sh KIND=target "MTU=$SAN_MTU"
    run_guest target fcoe-vn2vn.sh ACTION=up
    run_guest target target-fcoe.sh LUN_DEV=/dev/vdb "INITIATOR_WWPNS=$(initiator_wwpn a) $(initiator_wwpn b)"
    log "san-target ready for FCoE (VN2VN) on sana0 and sanb0, MTU $SAN_MTU"
fi
