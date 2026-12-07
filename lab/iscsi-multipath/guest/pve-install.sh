#!/bin/bash
# Runs on the pve-node VM (piped by 30-pve-node.sh): turn the Debian 13 cloud
# image into Proxmox VE 9 (no-subscription). Two phases around reboots.
#
#   PHASE=1  grub-efi, PVE repo + keyring, full-upgrade, PVE kernel   (reboot)
#   PHASE=2  proxmox-ve and friends, remove Debian kernel, networking (reboot)
#   PHASE=3  verify
#
# Environment: PHASE HOSTNAME_SHORT FQDN MGMT_IP GW_IP MGMT_PREFIX_LEN
#   MAC_MGMT MAC_A MAC_B IP_A IP_B PVE_KEYRING_URL PVE_REPO_URL
# All steps are safe to repeat.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
: "${PHASE:?}" "${HOSTNAME_SHORT:?}" "${FQDN:?}" "${MGMT_IP:?}" "${GW_IP:?}"
: "${MAC_MGMT:?}" "${MAC_A:?}" "${MAC_B:?}" "${IP_A:?}" "${IP_B:?}"
: "${PVE_KEYRING_URL:?}" "${PVE_REPO_URL:?}"
APT=(apt-get -y -o Dpkg::Options::=--force-confold -o Dpkg::Options::=--force-confdef)

write_hosts() {
    # The hostname must resolve to the mgmt IP, not to 127.0.1.1, or PVE fails.
    printf '127.0.0.1 localhost\n%s %s %s\n' "$MGMT_IP" "$FQDN" "$HOSTNAME_SHORT" >/etc/hosts
}

phase1() {
    write_hosts
    # UEFI boot is required for the cloud image. A full-upgrade would
    # otherwise pull grub-pc, which fails without BIOS boot partition.
    "${APT[@]}" update
    "${APT[@]}" install grub-efi-amd64 curl ca-certificates
    curl -fsSL -o /usr/share/keyrings/proxmox-archive-keyring.gpg "$PVE_KEYRING_URL"
    cat >/etc/apt/sources.list.d/pve-install-repo.sources <<EOC
Types: deb
URIs: $PVE_REPO_URL
Suites: trixie
Components: pve-no-subscription
Signed-By: /usr/share/keyrings/proxmox-archive-keyring.gpg
EOC
    "${APT[@]}" update
    "${APT[@]}" full-upgrade
    "${APT[@]}" install proxmox-default-kernel
}

phase2() {
    case $(uname -r) in
    *-pve) ;;
    *)
        echo "not booted into a PVE kernel ($(uname -r))" >&2
        exit 1
        ;;
    esac
    printf 'postfix postfix/main_mailer_type select Local only\npostfix postfix/mailname string %s\n' "$FQDN" |
        debconf-set-selections
    "${APT[@]}" install proxmox-ve postfix open-iscsi chrony
    "${APT[@]}" remove os-prober
    "${APT[@]}" remove linux-image-amd64 'linux-image-6.12*' || true
    rm -f /etc/apt/sources.list.d/pve-enterprise.sources /etc/apt/sources.list.d/ceph.sources
    update-grub

    # Networking, strictly AFTER proxmox-ve: the package rewrites
    # /etc/network/interfaces. cloud-init and netplan must stop touching it.
    echo 'network: {config: disabled}' >/etc/cloud/cloud.cfg.d/99-disable-network-config.cfg
    "${APT[@]}" purge netplan.io || true
    rm -rf /etc/netplan
    systemctl disable systemd-networkd systemd-networkd-wait-online systemd-resolved 2>/dev/null || true
    # NIC names pinned by MAC (the cloud-init set-name does not survive).
    local n mac
    for n in mgmt0:"$MAC_MGMT" sana0:"$MAC_A" sanb0:"$MAC_B"; do
        mac=${n#*:}
        printf '[Match]\nMACAddress=%s\n\n[Link]\nName=%s\n' "$mac" "${n%%:*}" >"/etc/systemd/network/10-${n%%:*}.link"
    done
    # resolv.conf static: dns-nameservers needs resolvconf, which is absent.
    rm -f /etc/resolv.conf
    printf 'search %s\nnameserver %s\n' "${FQDN#*.}" "$GW_IP" >/etc/resolv.conf
    write_hosts
    cat >/etc/network/interfaces <<EOC
auto lo
iface lo inet loopback

auto mgmt0
iface mgmt0 inet manual

auto vmbr0
iface vmbr0 inet static
	address $MGMT_IP/24
	gateway $GW_IP
	dns-nameservers $GW_IP
	bridge-ports mgmt0
	bridge-stp off
	bridge-fd 0

auto sana0
iface sana0 inet static
	address $IP_A/24

auto sanb0
iface sanb0 inet static
	address $IP_B/24

source /etc/network/interfaces.d/*
EOC
    cp /etc/network/interfaces /root/interfaces.good
    # proxmox-ve leaves a converted /etc/network/interfaces.new behind;
    # pvenetcommit.service moves it over interfaces at the next boot, which
    # would silently replace the file written above (no vmbr0, node offline).
    rm -f /etc/network/interfaces.new
}

phase3() {
    local rc=0
    case $(uname -r) in *-pve) ;; *) echo "FAIL: kernel $(uname -r)"; rc=1 ;; esac
    grep -q "address $MGMT_IP/24" /etc/network/interfaces || { echo "FAIL: /etc/network/interfaces was rewritten (see /root/interfaces.good)"; rc=1; }
    ip -br addr
    pveversion -v | head -5
    systemctl is-active pve-cluster pvedaemon pveproxy || rc=1
    pvesm status || rc=1
    return "$rc"
}

case $PHASE in
1) phase1 ;;
2) phase2 ;;
3) phase3 ;;
*) echo "bad PHASE $PHASE" >&2; exit 2 ;;
esac
