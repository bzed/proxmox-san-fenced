#!/bin/bash
# Runs on the pve-node VM (piped by 40-storage.sh): iSCSI initiator with two
# portal-bound sessions, multipath, LVM volume group and PVE storage.
# Environment: INITIATOR_IQN PORTAL_A PORTAL_B REPLACEMENT_TIMEOUT
#   NOOP_OUT_INTERVAL NOOP_OUT_TIMEOUT MPATH_VARIANT MPATH_MAP VG_NAME PVE_STORAGE
# Safe to repeat.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
: "${INITIATOR_IQN:?}" "${PORTAL_A:?}" "${PORTAL_B:?}" "${REPLACEMENT_TIMEOUT:?}"
: "${NOOP_OUT_INTERVAL:?}" "${NOOP_OUT_TIMEOUT:?}" "${MPATH_VARIANT:?}"
: "${MPATH_MAP:?}" "${VG_NAME:?}" "${PVE_STORAGE:?}"

# ---- open-iscsi -------------------------------------------------------------
apt-get install -y open-iscsi multipath-tools sg3-utils
echo "InitiatorName=$INITIATOR_IQN" >/etc/iscsi/initiatorname.iscsi
conf=/etc/iscsi/iscsid.conf
set_iscsid() { # <key> <value>: drop all (commented) lines of the key, append ours
    awk -v k="$1" '{ l = $0; sub(/^#?[ \t]*/, "", l); i = index(l, "=")
        if (i > 0) { n = substr(l, 1, i - 1); sub(/[ \t]+$/, "", n); if (n == k) next } print }' \
        "$conf" >"$conf.new"
    cat "$conf.new" >"$conf"
    rm -f "$conf.new"
    printf '%s = %s\n' "$1" "$2" >>"$conf"
}
set_iscsid node.startup automatic
set_iscsid node.session.timeo.replacement_timeout "$REPLACEMENT_TIMEOUT"
set_iscsid 'node.conn[0].timeo.noop_out_interval' "$NOOP_OUT_INTERVAL"
set_iscsid 'node.conn[0].timeo.noop_out_timeout' "$NOOP_OUT_TIMEOUT"
systemctl enable iscsid open-iscsi
systemctl restart iscsid

# One discovery per portal; the node records keep the portal they were found
# on, which gives one session per SAN network.
iscsiadm -m node -o delete 2>/dev/null || true
iscsiadm -m discovery -t sendtargets -p "$PORTAL_A:3260"
iscsiadm -m discovery -t sendtargets -p "$PORTAL_B:3260"
records=$(iscsiadm -m node | wc -l)
[[ $records -eq 2 ]] || { echo "expected 2 node records, found $records" >&2; iscsiadm -m node >&2; exit 1; }
iscsiadm -m node -L all || true
for _ in $(seq 1 30); do
    [[ $(iscsiadm -m session 2>/dev/null | wc -l) -eq 2 ]] && break
    sleep 1
done
[[ $(iscsiadm -m session | wc -l) -eq 2 ]] || { echo "expected 2 iSCSI sessions" >&2; exit 1; }

# ---- multipath --------------------------------------------------------------
# The variant files are copied to /root/mpconf by 40-storage.sh.
cp "/root/mpconf/$MPATH_VARIANT.conf" /etc/multipath.conf
systemctl enable --now multipathd
disk=$(iscsiadm -m session -P 3 | awk '/Attached scsi disk/ {print $4; exit}')
[[ -n $disk ]] || { echo "no iSCSI disk attached" >&2; exit 1; }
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
