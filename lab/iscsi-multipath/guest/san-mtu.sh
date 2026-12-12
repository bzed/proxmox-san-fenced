#!/bin/bash
# Runs on a lab VM (piped by the host scripts): set or reset the MTU of the two
# SAN NICs, live and persistent.
# Environment: KIND (target|pve) IFACES (default "sana0 sanb0") MTU (empty:
#   back to the default 1500 and drop the persistent setting)
# target: netplan overlay /etc/netplan/60-san-mtu.yaml, merged by NIC id
#   (sana, sanb) into the cloud-init generated 50-cloud-init.yaml.
# pve: an "mtu" line in the sana0/sanb0 stanzas of /etc/network/interfaces
#   (and its copy /root/interfaces.good).
# Safe to repeat.
set -euo pipefail
: "${KIND:?}"
IFACES=${IFACES:-sana0 sanb0}
MTU=${MTU:-}

case $KIND in
target)
    overlay=/etc/netplan/60-san-mtu.yaml
    if [[ -n $MTU ]]; then
        {
            printf 'network:\n  version: 2\n  ethernets:\n'
            for i in $IFACES; do
                printf '    %s:\n      mtu: %s\n' "${i%0}" "$MTU"
            done
        } >"$overlay"
        chmod 600 "$overlay"
    else
        rm -f "$overlay"
    fi
    netplan generate
    ;;
pve)
    for f in /etc/network/interfaces /root/interfaces.good; do
        [[ -f $f ]] || continue
        awk -v mtu="$MTU" -v ifaces="$IFACES" '
            BEGIN { n = split(ifaces, a, " "); for (k = 1; k <= n; k++) want[a[k]] = 1 }
            /^iface / { insan = ($2 in want); print
                if (insan && mtu != "") print "\tmtu " mtu
                next }
            /^[^ \t]/ { insan = 0 }
            insan && /^[ \t]+mtu[ \t]/ { next }
            { print }' "$f" >"$f.new"
        cat "$f.new" >"$f"
        rm -f "$f.new"
    done
    ;;
*)
    echo "bad KIND $KIND" >&2
    exit 2
    ;;
esac
for i in $IFACES; do
    ip link set dev "$i" mtu "${MTU:-1500}"
    ip -br link show "$i"
done
