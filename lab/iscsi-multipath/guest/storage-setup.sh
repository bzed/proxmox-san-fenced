#!/bin/bash
# Runs on the pve-node VM (piped by 40-storage.sh, followed by
# storage-common.sh in the same shell): iSCSI initiator with two
# portal-bound sessions. storage-common.sh adds multipath, the LVM volume
# group and the PVE storage.
# Environment: INITIATOR_IQN PORTAL_A PORTAL_B REPLACEMENT_TIMEOUT
#   NOOP_OUT_INTERVAL NOOP_OUT_TIMEOUT (and the variables of storage-common.sh)
# Safe to repeat.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
: "${INITIATOR_IQN:?}" "${PORTAL_A:?}" "${PORTAL_B:?}" "${REPLACEMENT_TIMEOUT:?}"
: "${NOOP_OUT_INTERVAL:?}" "${NOOP_OUT_TIMEOUT:?}"

# ---- open-iscsi -------------------------------------------------------------
apt-get -o DPkg::Lock::Timeout=300 install -y open-iscsi multipath-tools sg3-utils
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

# One path device of the LUN, for multipath -a in storage-common.sh.
disk=$(iscsiadm -m session -P 3 | awk '/Attached scsi disk/ {print $4; exit}')
[[ -n $disk ]] || { echo "no iSCSI disk attached" >&2; exit 1; }
