#!/bin/bash
# Define and start the three libvirt networks (mgmt NAT, SAN A, SAN B) with
# DHCP reservations for both VMs. Idempotent. Refuses to continue when a
# foreign libvirt network already uses the same bridge or subnet.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

need_cmd virsh envsubst

# conflict check: <net name> <bridge> <subnet>
check_conflicts() {
    local other xml
    while read -r other; do
        [[ -n $other && $other != "$1" ]] || continue
        xml=$(virsh_ net-dumpxml "$other")
        if grep -q "<bridge name='$2'" <<<"$xml"; then
            die "bridge $2 is already used by libvirt network $other"
        fi
        if grep -q "<ip address='$3\.1'" <<<"$xml"; then
            die "subnet $3.0/24 is already used by libvirt network $other"
        fi
    done < <(virsh_ net-list --all --name)
}

# define_net <name> <bridge> <subnet> <mac net byte> <forward xml>
define_net() {
    local xml=$LAB_DIR/net-$1.xml
    NET_NAME=$1 NET_BRIDGE=$2 NET_SUBNET=$3 NET_FORWARD=$5
    NET_MAC_TARGET=52:54:00:$MAC_INSTANCE:$4:$HOST_TARGET
    NET_MAC_PVE=52:54:00:$MAC_INSTANCE:$4:$HOST_PVE
    export NET_NAME NET_BRIDGE NET_SUBNET NET_FORWARD NET_MAC_TARGET NET_MAC_PVE
    mkdir -p "$LAB_DIR"
    render "$LAB_SRC_DIR/net/net.xml.tmpl" >"$xml"
    if ! net_exists "$1"; then
        check_conflicts "$1" "$2" "$3"
        log "defining network $1 ($2, $3.0/24)"
        virsh_ net-define "$xml" >/dev/null
    else
        log "network $1 exists, keeping its definition"
    fi
    virsh_ net-autostart "$1" >/dev/null
    if [[ $(virsh_ net-info "$1" | awk '/^Active:/ {print $2}') != yes ]]; then
        virsh_ net-start "$1" >/dev/null
    fi
}

define_net "$NET_MGMT" "$BR_MGMT" "$SUBNET_MGMT" 00 "<forward mode='nat'/>"
define_net "$NET_A" "$BR_A" "$SUBNET_A" 01 ""
define_net "$NET_B" "$BR_B" "$SUBNET_B" 02 ""
log "networks ready: $NET_MGMT $NET_A $NET_B"
