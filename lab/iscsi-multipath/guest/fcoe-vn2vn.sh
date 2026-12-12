#!/bin/bash
# Runs on a lab VM (piped by the host scripts): software FCoE in VN2VN mode on
# the SAN NICs. The same script runs on the target and on the PVE node.
# Environment: ACTION (up|down) IFACES (default "sana0 sanb0")
#
#   up    install fcoe-utils, write /etc/fcoe/cfg-<nic> (FCOE_ENABLE=yes,
#         DCB_REQUIRED=no, AUTO_VLAN=no, MODE=vn2vn), install and start
#         lab-fcoe-vn2vn.service, which creates the VN2VN ports at boot
#   down  stop the service: the FCoE ports (fc_host) are destroyed
#
# Why not fcoemon (fcoe-utils.service): fcoemon 1.0.34 reads MODE=vn2vn but
# creates the controllers in Fabric mode, which stay Offline without FCF.
# Writing the NIC name to /sys/module/libfcoe/parameters/create_vn2vn (what
# "fcoeadm -m vn2vn -c" is meant to do) gives Online VN2VN ports. fcoemon is
# therefore masked, and lab-fcoe-vn2vn reads the same cfg files.
# Safe to repeat.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
: "${ACTION:?}"
IFACES=${IFACES:-sana0 sanb0}

cat >/usr/local/sbin/lab-fcoe-vn2vn <<'EOS'
#!/bin/bash
# usage: lab-fcoe-vn2vn up|down : create or destroy the VN2VN FCoE ports of
# every /etc/fcoe/cfg-<nic> with FCOE_ENABLE="yes" and MODE="vn2vn".
set -euo pipefail
p=/sys/module/libfcoe/parameters
for cfg in /etc/fcoe/cfg-*; do
    nic=${cfg##*/cfg-}
    [[ $nic != ethx ]] || continue
    # shellcheck disable=SC1090
    (source "$cfg" && [[ ${FCOE_ENABLE:-no} == yes && ${MODE:-fabric} == vn2vn ]]) || continue
    case ${1:?} in
    up)
        modprobe fcoe
        # FCoE needs a NIC MTU of at least 2158 bytes
        for _ in $(seq 1 60); do
            [[ -e /sys/class/net/$nic && $(</sys/class/net/$nic/mtu) -ge 2158 ]] && break
            sleep 1
        done
        [[ $(</sys/class/net/$nic/mtu) -ge 2158 ]] || { echo "$nic: MTU too small for FCoE" >&2; exit 1; }
        if ! grep -qs " over $nic\$" /sys/class/fc_host/*/symbolic_name; then
            echo "$nic" >"$p/create_vn2vn"
        fi
        ;;
    down)
        if grep -qs " over $nic\$" /sys/class/fc_host/*/symbolic_name; then
            echo "$nic" >"$p/destroy" || true # ENODEV: already gone
        fi
        ;;
    *) echo "usage: $0 up|down" >&2; exit 2 ;;
    esac
done
EOS
chmod 0755 /usr/local/sbin/lab-fcoe-vn2vn

case $ACTION in
up)
    apt-get -o DPkg::Lock::Timeout=300 install -y fcoe-utils
    systemctl disable --now lldpad.service lldpad.socket 2>/dev/null || true
    systemctl mask --now fcoe-utils.service fcoemon.socket 2>/dev/null || true
    for i in $IFACES; do
        printf 'FCOE_ENABLE="yes"\nDCB_REQUIRED="no"\nAUTO_VLAN="no"\nMODE="vn2vn"\n' >"/etc/fcoe/cfg-$i"
    done
    cat >/etc/systemd/system/lab-fcoe-vn2vn.service <<'EOS'
[Unit]
Description=Lab FCoE VN2VN ports on the SAN NICs
After=network-online.target networking.service systemd-networkd.service multipathd.service
Wants=network-online.target
# On the PVE node the ports must exist before the storage is used and, in
# reverse, go away only after the guests are stopped (ignored where the
# units do not exist).
Before=pve-storage.target pve-guests.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/lab-fcoe-vn2vn up
ExecStop=/usr/local/sbin/lab-fcoe-vn2vn down

[Install]
WantedBy=multi-user.target
EOS
    systemctl daemon-reload
    systemctl enable lab-fcoe-vn2vn.service
    systemctl restart lab-fcoe-vn2vn.service
    for _ in $(seq 1 30); do
        [[ $(grep -l Online /sys/class/fc_host/*/port_state 2>/dev/null | wc -l) -ge $(wc -w <<<"$IFACES") ]] && break
        sleep 1
    done
    for h in /sys/class/fc_host/host*; do
        echo "${h##*/} $(<"$h/port_name") $(<"$h/port_id") $(<"$h/port_state") $(<"$h/symbolic_name")"
    done
    ;;
down)
    systemctl disable --now lab-fcoe-vn2vn.service 2>/dev/null || true
    # also when the unit was never installed
    [[ ! -x /usr/local/sbin/lab-fcoe-vn2vn ]] || /usr/local/sbin/lab-fcoe-vn2vn down
    ;;
*)
    echo "bad ACTION $ACTION" >&2
    exit 2
    ;;
esac
