# shellcheck shell=bash
# shellcheck disable=SC2034,SC2029
# Shared helpers of the iSCSI/FCoE multipath lab scripts. Sourced, never executed.
#
# Loads the instance configuration ($LAB_CONF, default lab.conf next to this
# file), validates it, derives addresses and MACs and provides helpers for
# virsh, ssh to the lab VMs, template rendering and waiting.

LAB_SRC_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
LAB_CONF=${LAB_CONF:-$LAB_SRC_DIR/lab.conf}

log() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

[[ -r $LAB_CONF ]] || die "cannot read lab configuration $LAB_CONF"
# shellcheck source=lab.conf
source "$LAB_CONF"

# ---- validation -------------------------------------------------------------
[[ -n ${PREFIX:-} ]] || die "PREFIX must not be empty"
[[ $PREFIX =~ ^[a-z0-9][a-z0-9-]*$ ]] || die "PREFIX '$PREFIX' must match [a-z0-9][a-z0-9-]*"
[[ $MAC_INSTANCE =~ ^[0-9a-f]{2}$ ]] || die "MAC_INSTANCE '$MAC_INSTANCE' must be two hex digits"
case $SAN_TRANSPORT in
iscsi) ;;
fcoe) SAN_MTU=${SAN_MTU:-9000} ;;
*) die "SAN_TRANSPORT '$SAN_TRANSPORT' must be iscsi or fcoe" ;;
esac
[[ -z $SAN_MTU || $SAN_MTU =~ ^[0-9]{4}$ ]] || die "SAN_MTU '$SAN_MTU' must be empty or a number"
if [[ $SAN_TRANSPORT == fcoe ]]; then
    ((SAN_MTU >= 2500)) || die "SAN_MTU '$SAN_MTU' is too small for FCoE (needs >= 2500)"
fi
for _v in HOST_TARGET HOST_PVE; do
    [[ ${!_v} =~ ^[0-9]{2}$ ]] || die "$_v must be two decimal digits"
done
for _v in SUBNET_MGMT SUBNET_A SUBNET_B; do
    [[ ${!_v} =~ ^[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}$ ]] || die "$_v must be the first three octets"
done
for _v in BR_MGMT BR_A BR_B; do
    _b=${!_v}
    ((${#_b} <= 15)) || die "$_v '$_b' is longer than 15 characters"
done
unset _v _b

# ---- derived values ---------------------------------------------------------
TARGET_IP_MGMT=$SUBNET_MGMT.$HOST_TARGET
TARGET_IP_A=$SUBNET_A.$HOST_TARGET
TARGET_IP_B=$SUBNET_B.$HOST_TARGET
PVE_IP_MGMT=$SUBNET_MGMT.$HOST_PVE
PVE_IP_A=$SUBNET_A.$HOST_PVE
PVE_IP_B=$SUBNET_B.$HOST_PVE
GW_MGMT=$SUBNET_MGMT.1
TARGET_MAC_MGMT=52:54:00:$MAC_INSTANCE:00:$HOST_TARGET
TARGET_MAC_A=52:54:00:$MAC_INSTANCE:01:$HOST_TARGET
TARGET_MAC_B=52:54:00:$MAC_INSTANCE:02:$HOST_TARGET
PVE_MAC_MGMT=52:54:00:$MAC_INSTANCE:00:$HOST_PVE
PVE_MAC_A=52:54:00:$MAC_INSTANCE:01:$HOST_PVE
PVE_MAC_B=52:54:00:$MAC_INSTANCE:02:$HOST_PVE

NET_MTU=

SSH_DIR=$LAB_DIR/ssh
SSH_KEY=$SSH_DIR/id_ed25519
SEED_DIR=$LAB_DIR/seed
CAPTURE_DIR=$LAB_DIR/captures

# Volume names in the libvirt pool.
TARGET_VOL_ROOT=$TARGET_VM.qcow2
TARGET_VOL_LUN=$TARGET_VM-lun0
TARGET_VOL_SEED=$TARGET_VM-seed.iso
PVE_VOL_ROOT=$PVE_VM.qcow2
PVE_VOL_SEED=$PVE_VM-seed.iso

# Variables substituted into the cloud-init and libvirt templates.
RENDER_VARS=(PREFIX TARGET_VM PVE_VM DOMAIN_TARGET DOMAIN_PVE
    TARGET_IP_MGMT TARGET_IP_A TARGET_IP_B PVE_IP_MGMT PVE_IP_A PVE_IP_B GW_MGMT
    TARGET_MAC_MGMT TARGET_MAC_A TARGET_MAC_B PVE_MAC_MGMT PVE_MAC_A PVE_MAC_B
    PVE_ROOT_PASSWORD SSH_PUBKEY
    HOST_TARGET HOST_PVE
    NET_NAME NET_BRIDGE NET_SUBNET NET_FORWARD NET_MTU NET_MAC_TARGET NET_MAC_PVE)
export "${RENDER_VARS[@]}"

# ---- helpers ----------------------------------------------------------------
need_cmd() {
    local c
    for c in "$@"; do
        command -v "$c" >/dev/null 2>&1 || die "required command '$c' not found (see README prerequisites)"
    done
}

virsh_() { virsh -c "$LIBVIRT_URI" "$@"; }

# net_mtu <net name>: configured MTU of a network (1500 when it has none).
net_mtu() {
    local m
    m=$(virsh_ net-dumpxml "$1" | sed -n "s/.*<mtu size='\([0-9]*\)'.*/\1/p")
    printf '%s\n' "${m:-1500}"
}

net_exists() { virsh_ net-info "$1" >/dev/null 2>&1; }
dom_exists() { virsh_ dominfo "$1" >/dev/null 2>&1; }
vol_exists() { virsh_ vol-info --pool "$LIBVIRT_POOL" "$1" >/dev/null 2>&1; }

# render <template> : write the template to stdout with RENDER_VARS substituted.
render() {
    local spec="" v
    for v in "${RENDER_VARS[@]}"; do
        spec+="\${$v} "
    done
    need_cmd envsubst
    export SSH_PUBKEY
    envsubst "$spec" <"$1"
}

load_pubkey() {
    [[ -r $SSH_KEY.pub ]] || die "no ssh key in $SSH_DIR, run 00-prepare.sh first"
    SSH_PUBKEY=$(<"$SSH_KEY.pub")
    export SSH_PUBKEY
}

SSH_OPTS=(-i "$SSH_KEY" -o "UserKnownHostsFile=$SSH_DIR/known_hosts"
    -o StrictHostKeyChecking=accept-new -o BatchMode=yes -o IdentitiesOnly=yes
    -o VisualHostKey=no -o LogLevel=ERROR -o ConnectTimeout=5
    -o ServerAliveInterval=15 -o ServerAliveCountMax=8)

node_ip() {
    case $1 in
    target) printf '%s\n' "$TARGET_IP_MGMT" ;;
    pve) printf '%s\n' "$PVE_IP_MGMT" ;;
    *) die "unknown node '$1' (use target or pve)" ;;
    esac
}

# ssh_node <target|pve> [command...] : ssh as root to a lab VM.
ssh_node() {
    local node=$1
    shift
    ssh "${SSH_OPTS[@]}" "root@$(node_ip "$node")" "$@"
}

# run_guest <target|pve> <script[,script...]> [VAR=value...] : run scripts
# from guest/ on the VM with the given environment. The scripts are piped to
# one bash -s, in the given order, so later ones see the variables of earlier
# ones (storage-setup.sh,storage-common.sh).
run_guest() {
    local node=$1 kv s
    local files=() names=()
    IFS=, read -ra names <<<"$2"
    for s in "${names[@]}"; do
        files+=("$LAB_SRC_DIR/guest/$s")
    done
    shift 2
    local envs=()
    for kv in "$@"; do
        envs+=("$(printf '%q' "$kv")")
    done
    ssh_node "$node" "env ${envs[*]} bash -s" < <(cat "${files[@]}")
}

# initiator_wwpn <a|b> : WWPN of the FCoE port the PVE node gets on a SAN NIC.
# fcoe derives it from the NIC MAC: port name 20:00:<mac>, node name 10:00:<mac>
# (verified on the lab VMs, see README).
initiator_wwpn() { printf '20:00:%s\n' "$(mac_of pve "$1")"; }

# forget_hostkey <target|pve> : drop a stale known_hosts entry after a rebuild.
forget_hostkey() {
    [[ -f $SSH_DIR/known_hosts ]] && ssh-keygen -q -R "$(node_ip "$1")" -f "$SSH_DIR/known_hosts" >/dev/null 2>&1 || true
}

# wait_ssh <target|pve> [timeout seconds]
wait_ssh() {
    local node=$1 timeout=${2:-600} i
    log "waiting for ssh on $node ($(node_ip "$node"))"
    for ((i = 0; i < timeout; i += 5)); do
        if ssh_node "$node" true 2>/dev/null; then
            return 0
        fi
        sleep 5
    done
    die "ssh to $node did not come up within ${timeout}s"
}

# wait_cloud_init <target|pve> : cloud-init exits 2 for "recoverable errors".
wait_cloud_init() {
    log "waiting for cloud-init on $1"
    ssh_node "$1" 'cloud-init status --wait' >/dev/null 2>&1 || true
}

# reboot_wait <target|pve> : reboot the VM and wait until it is back.
reboot_wait() {
    local node=$1 old new i
    old=$(ssh_node "$node" 'cat /proc/sys/kernel/random/boot_id')
    log "rebooting $node"
    ssh_node "$node" 'systemctl reboot' >/dev/null 2>&1 || true
    sleep 15
    for ((i = 0; i < 600; i += 5)); do
        if new=$(ssh_node "$node" 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null) && [[ $new != "$old" ]]; then
            return 0
        fi
        sleep 5
    done
    die "$node did not come back after reboot"
}

# mac_of <target|pve> <mgmt|a|b>
mac_of() {
    case $1/$2 in
    target/mgmt) printf '%s\n' "$TARGET_MAC_MGMT" ;;
    target/a) printf '%s\n' "$TARGET_MAC_A" ;;
    target/b) printf '%s\n' "$TARGET_MAC_B" ;;
    pve/mgmt) printf '%s\n' "$PVE_MAC_MGMT" ;;
    pve/a) printf '%s\n' "$PVE_MAC_A" ;;
    pve/b) printf '%s\n' "$PVE_MAC_B" ;;
    *) die "bad node/path '$1/$2'" ;;
    esac
}

# vm_of <target|pve> : libvirt domain name
vm_of() {
    case $1 in
    target) printf '%s\n' "$TARGET_VM" ;;
    pve) printf '%s\n' "$PVE_VM" ;;
    *) die "unknown node '$1'" ;;
    esac
}

# upload_volume <name> <file> <format> <capacity>: create a volume in the
# pool (if missing) and upload the file. The pool directory is not readable
# for normal users, hence no direct file access.
upload_volume() {
    local name=$1 file=$2 format=$3 capacity=$4
    if vol_exists "$name"; then
        log "volume $name exists, keeping it"
        return 0
    fi
    log "creating volume $name ($capacity, $format)"
    virsh_ vol-create-as "$LIBVIRT_POOL" "$name" "$capacity" --format "$format" >/dev/null
    virsh_ vol-upload --pool "$LIBVIRT_POOL" "$name" "$file"
}

# osinfo_id : debian13 if libosinfo knows it, else debian12.
osinfo_id() {
    if virt-install --osinfo list 2>/dev/null | tr ',' '\n' | tr -d ' ' | grep -qx "$OSINFO"; then
        printf '%s\n' "$OSINFO"
    else
        printf 'debian12\n'
    fi
}

# make_seed <target|pve> : build the cloud-init NoCloud seed ISO in $SEED_DIR.
make_seed() {
    local node=$1 dir=$SEED_DIR/$1 tmpl f
    case $node in
    target) tmpl=san-target ;;
    pve) tmpl=pve-node ;;
    *) die "unknown node '$node'" ;;
    esac
    need_cmd xorriso
    load_pubkey
    mkdir -p "$dir"
    for f in user-data meta-data network-config; do
        render "$LAB_SRC_DIR/cloud-init/$tmpl/$f.tmpl" >"$dir/$f"
    done
    xorriso -as mkisofs -quiet -o "$dir/seed.iso" -V cidata -J -r \
        "$dir/user-data" "$dir/meta-data" "$dir/network-config" >/dev/null
}
