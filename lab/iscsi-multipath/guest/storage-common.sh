#!/bin/bash
# Runs on the pve-node VM after storage-setup.sh (iSCSI) or
# storage-setup-fcoe.sh (FCoE) in the same shell (40-storage.sh pipes both):
# multipath, LVM volume group and PVE storage on top of the LUN.
# Needs $disk: the name of one path device (sdX) of the LUN.
# Environment: MPATH_VARIANT MPATH_MAP VG_NAME PVE_STORAGE
# Safe to repeat.
set -euo pipefail
: "${MPATH_VARIANT:?}" "${MPATH_MAP:?}" "${VG_NAME:?}" "${PVE_STORAGE:?}" "${disk:?}"

# ---- multipath --------------------------------------------------------------
# The variant files are copied to /root/mpconf by 40-storage.sh.
cp "/root/mpconf/$MPATH_VARIANT.conf" /etc/multipath.conf
systemctl enable --now multipathd
multipath -a "/dev/$disk" || true
multipathd reconfigure
for _ in $(seq 1 30); do
    [[ $(multipathd show paths format '%d %t %T' | grep -c 'active ready') -eq 2 ]] && break
    sleep 2
done
[[ $(multipathd show paths format '%d %t %T' | grep -c 'active ready') -eq 2 ]] || { multipathd show topology >&2; echo "multipath map does not have 2 active paths" >&2; exit 1; }
multipathd show topology
udevadm settle --timeout=30 || true
for _ in $(seq 1 30); do
    [[ -e /dev/mapper/$MPATH_MAP ]] && break
    sleep 1
done
[[ -e /dev/mapper/$MPATH_MAP ]] || { echo "/dev/mapper/$MPATH_MAP missing" >&2; exit 1; }

# ---- LVM --------------------------------------------------------------------
# The PVE package ships a global_filter that hides zd*, rbd* and nbd* but not
# the sd* path devices; add sd* by rewriting that line in place (a second
# global_filter line only produces "duplicate config value" warnings), so that
# LVM only scans the multipath device.
if ! grep -q '^[[:space:]]*global_filter[[:space:]]*=.*sd' /etc/lvm/lvm.conf; then
    if grep -q '^[[:space:]]*global_filter[[:space:]]*=' /etc/lvm/lvm.conf; then
        sed -i 's#^\([[:space:]]*global_filter[[:space:]]*=[[:space:]]*\[\)#\1"r|/dev/sd.*|",#' /etc/lvm/lvm.conf
    else
        printf 'devices {\n     global_filter=["r|/dev/sd.*|","r|/dev/zd.*|","r|/dev/rbd.*|","r|/dev/nbd.*|"]\n}\n' >>/etc/lvm/lvm.conf
    fi
fi
if ! vgs --noheadings "$VG_NAME" >/dev/null 2>&1; then
    pvcreate "/dev/mapper/$MPATH_MAP"
    vgcreate "$VG_NAME" "/dev/mapper/$MPATH_MAP"
fi

# ---- PVE storage ------------------------------------------------------------
pvesm set local --content snippets,iso,vztmpl,backup,images
if ! pvesm status --storage "$PVE_STORAGE" >/dev/null 2>&1; then
    pvesm add lvm "$PVE_STORAGE" --vgname "$VG_NAME" --content images,rootdir --shared 0
fi
pvesm status
multipathd show maps json | head -c 600
echo
multipathd show config local | grep -E 'no_path_retry|polling_interval' || true
