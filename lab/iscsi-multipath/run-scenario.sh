#!/bin/bash
# Drive one capture scenario of RUNBOOK.md from the host.
# usage: run-scenario.sh <1-15>
# Runs as the normal user on the host, never needs root here. Results end up
# in <lab dir>/captures/<run dir>/ with operator-actions.log and
# iscsi-sessions.log added next to the pve-san-capture output.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

OUT=$CAPTURE_DIR
VMID=$TESTVM_ID
mkdir -p "$OUT"

pve() { ssh_node pve "$@"; }

ACTIONS=$(mktemp "$OUT/actions.XXXXXX")
log_action() {
	printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" "$*" | tee -a "$ACTIONS"
}

# link <target|pve> <a|b> <up|down>
link() {
	local dom mac
	dom=$(vm_of "$1")
	mac=$(mac_of "$1" "$2")
	virsh_ domif-setlink "$dom" "$mac" "$3" >/dev/null
	log_action "link $1 path-$2 ($dom $mac) $3"
}

all_links_up() {
	local side p
	for side in target pve; do
		for p in a b; do
			link "$side" "$p" up
		done
	done
}

# prepare <multipath.conf variant>
prepare() {
	all_links_up
	pve "cp /root/mpconf/$1.conf /etc/multipath.conf && multipathd reconfigure >/dev/null"
	log_action "multipath.conf variant $1 installed, multipathd reconfigured"
	local i
	for i in $(seq 1 60); do
		if [ "$(pve "multipathd show paths format '%d %t %T' | grep -c 'active ready'")" = 2 ]; then
			break
		fi
		[ "$i" = 60 ] && { echo "paths did not recover" >&2; exit 1; }
		sleep 2
	done
	if ! pve "qm status $VMID | grep -q running"; then
		pve "qm start $VMID"
		log_action "qm start $VMID"
		sleep 40
	fi
	QEMU_PID=$(pve "cat /var/run/qemu-server/$VMID.pid")
	log_action "ready: 2 paths active, VM $VMID running as PID $QEMU_PID"
}

# start_capture <scenario> <args...>
start_capture() {
	SCENARIO=$1
	shift
	pve "mkdir -p /root/captures && rm -f /root/captures/$SCENARIO.iscsi.log"
	# 1 s iSCSI session state log: pve-san-capture only knows FC sysfs.
	pve "nohup bash -c 'while :; do printf \"%s\" \"\$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)\"; for s in /sys/class/iscsi_session/session*; do printf \" %s=%s\" \"\${s##*/}\" \"\$(cat \$s/state)\"; done; for d in /sys/block/sd*; do printf \" %s=%s\" \"\${d##*/}\" \"\$(cat \$d/device/state)\"; done; echo; sleep 1; done' >/root/captures/$SCENARIO.iscsi.log 2>&1 </dev/null & echo \$! >/root/captures/$SCENARIO.iscsi.pid"
	CAP_PID=$(pve "cd /root/captures; nohup pve-san-capture --scenario $SCENARIO --output-dir /root/captures --interval 1 --slow-interval 5 --probe-timeout 30 $* >/root/captures/$SCENARIO.log 2>&1 </dev/null & echo \$!")
	T0=$(date +%s)
	log_action "capture started: scenario $SCENARIO pid $CAP_PID args: $*"
}

# at <seconds after capture start>
at() {
	local now
	now=$(date +%s)
	if [ $((T0 + $1)) -gt "$now" ]; then
		sleep $((T0 + $1 - now))
	fi
}

capture_running() { pve "kill -0 $CAP_PID 2>/dev/null"; }

# finish <max seconds after start to wait for a self-stop, then SIGINT>
finish() {
	local deadline=$((T0 + $1))
	while capture_running && [ "$(date +%s)" -lt "$deadline" ]; do
		sleep 5
	done
	if capture_running; then
		pve "kill -INT $CAP_PID"
		log_action "SIGINT sent to capture"
		while capture_running; do sleep 2; done
	else
		log_action "capture stopped by itself"
	fi
	pve "kill \$(cat /root/captures/$SCENARIO.iscsi.pid) 2>/dev/null || true"
	all_links_up
	local dir
	dir=$(pve "ls -d /root/captures/*-$SCENARIO | tail -1")
	pve "cp /root/captures/$SCENARIO.log $dir/capture-stdout.log; cp /root/captures/$SCENARIO.iscsi.log $dir/iscsi-sessions.log; iscsiadm -m session -P 3 > $dir/iscsiadm-session-P3.txt 2>&1 || true"
	pve "tar -C /root/captures -cf - ${dir##*/}" | tar -C "$OUT" -xf -
	log_action "fetched to $OUT/${dir##*/}"
	mv "$ACTIONS" "$OUT/${dir##*/}/operator-actions.log"
	# Restore steps of an EXIT trap are logged after the fetch; keep them in
	# the run's log.
	ACTIONS=$OUT/${dir##*/}/operator-actions.log
	grep -E '"leak_check"|"stop_reason"' "$OUT/${dir##*/}/meta.json" || true
}

kill_args() { echo "--kill-pid $QEMU_PID --kill-map $MPATH_MAP $*"; }

# iscsi_noop <interval> <timeout>: set the NOP-Out timers of both node records
# and log in again, one session at a time, so the map keeps a path throughout.
# The timers only take effect on login.
iscsi_noop() {
	pve "set -e
for rec in \$(iscsiadm -m node | tr ' ' ','); do
	portal=\${rec%%,*}; target=\${rec##*,}
	iscsiadm -m node -T \$target -p \$portal -o update -n 'node.conn[0].timeo.noop_out_interval' -v $1
	iscsiadm -m node -T \$target -p \$portal -o update -n 'node.conn[0].timeo.noop_out_timeout' -v $2
	iscsiadm -m node -T \$target -p \$portal -u
	iscsiadm -m node -T \$target -p \$portal -l
	for i in \$(seq 1 30); do
		[ \"\$(multipathd show paths format '%d %t %T' | grep -c 'active ready')\" = 2 ] && break
		sleep 2
	done
done"
	log_action "iSCSI noop_out_interval $1 noop_out_timeout $2, sessions logged in again: $(pve "grep -h . /sys/class/iscsi_connection/*/ping_tmo /sys/class/iscsi_connection/*/recv_tmo | tr '\n' ' '")"
}

# lvm_sd_filter <off|on>: remove or restore the "r|/dev/sd.*|" entry of the
# LVM global_filter, so LVM sees the iSCSI path devices again (or not).
lvm_sd_filter() {
	case "$1" in
	off) pve "sed -i 's#\"r|/dev/sd\.\*|\",##' /etc/lvm/lvm.conf" ;;
	on) pve "grep -q 'r|/dev/sd' /etc/lvm/lvm.conf || sed -i 's#^\([[:space:]]*global_filter[[:space:]]*=[[:space:]]*\[\)#\1\"r|/dev/sd.*|\",#' /etc/lvm/lvm.conf" ;;
	*) echo "bad filter state $1" >&2; exit 2 ;;
	esac
	log_action "LVM sd filter $1: $(pve "lvmconfig devices/global_filter; pvs --noheadings -o pv_name,vg_name 2>&1 | tr -s ' \n' ' '")"
}

# Scenarios 11-13: short timeouts (fast_io_fail_tmo 2, which multipathd applies
# as the iSCSI recovery_tmo, and NOP-Out 2/2 s); restored to 5/5 afterwards.
short_timeouts() {
	trap 'iscsi_noop "$ISCSI_NOOP_OUT_INTERVAL" "$ISCSI_NOOP_OUT_TIMEOUT"; pve "cp /root/mpconf/$MPATH_VARIANT.conf /etc/multipath.conf && multipathd reconfigure >/dev/null"' EXIT
	prepare "$1"
	iscsi_noop 2 2
	log_action "recovery_tmo: $(pve "grep -h . /sys/class/iscsi_session/*/recovery_tmo | tr '\n' ' '")"
}

# Scenarios 14-15: LVM without the sd filter; the filter and the default
# multipath variant are restored afterwards.
no_lvm_filter() {
	trap 'lvm_sd_filter on; pve "cp /root/mpconf/$MPATH_VARIANT.conf /etc/multipath.conf && multipathd reconfigure >/dev/null"' EXIT
	prepare "$1"
	lvm_sd_filter off
}

case "${1:-}" in
1)
	prepare recommended
	start_capture single-path --stop-when-settled
	at 20; link target a down
	at 60; link target a up
	finish 300
	;;
2)
	prepare recommended
	start_capture all-paths-recover --stop-when-settled
	at 20; link target a down; link target b down
	at 45; link target a up; link target b up
	finish 300
	;;
3)
	prepare recommended
	start_capture all-paths-kill-off --stop-when-settled "$(kill_args --kill-when queueing-off)"
	at 20; link target a down; link target b down
	at 200; link target a up; link target b up
	finish 480
	;;
4)
	prepare recommended
	start_capture all-paths-initiator-side --stop-when-settled
	at 20; link pve a down; link pve b down
	at 45; link pve a up; link pve b up
	finish 300
	;;
5)
	prepare queue
	start_capture queue-kill-dead --stop-when-settled "$(kill_args --kill-when dead --kill-delay 10)"
	at 20; link target a down; link target b down
	at 150; link target a up; link target b up
	finish 450
	;;
6)
	prepare fail
	start_capture fail-all-paths --stop-when-settled
	at 20; link target a down; link target b down
	at 60; link target a up; link target b up
	finish 300
	;;
7)
	# "unset" has no devices entry, so no_path_retry is only undefined when
	# the LUN's SCSI vendor has no kernel hwtable entry (README, scenario 7).
	if [ -z "${SKIP_VENDOR_CHECK:-}" ] && pve "multipathd show maps format '%s'" | grep -q 'LIO-ORG'; then
		echo "LUN vendor is still LIO-ORG: run set-lun-vendor.sh PVESANLB first (SKIP_VENDOR_CHECK=1 overrides)" >&2
		exit 1
	fi
	prepare unset
	start_capture unset-all-paths --stop-when-settled
	at 20; link target a down; link target b down
	at 110; link target a up; link target b up
	finish 400
	;;
8)
	prepare recommended
	start_capture paths-sequential --stop-when-settled
	at 20; link target a down
	at 40; link target b down
	at 60; link target b up
	at 80; link target a up
	finish 360
	;;
9)
	prepare features
	start_capture config-features-queue-if-no-path
	finish 15
	;;
10)
	prepare qwd
	start_capture config-queue-without-daemon
	finish 15
	;;
11)
	short_timeouts fastio2
	start_capture short-timeouts-single-path --stop-when-settled
	at 20; link target a down
	at 60; link target a up
	finish 300
	;;
12)
	short_timeouts fastio2-fail
	start_capture short-timeouts-fail-all-paths --stop-when-settled
	at 20; link target a down; link target b down
	at 60; link target a up; link target b up
	finish 300
	;;
13)
	short_timeouts fastio2
	start_capture short-timeouts-all-paths-recover --stop-when-settled
	at 20; link target a down; link target b down
	at 45; link target a up; link target b up
	finish 300
	;;
14)
	no_lvm_filter recommended
	start_capture no-lvm-filter-single-path --stop-when-settled
	at 20; link target a down
	at 60; link target a up
	finish 300
	;;
15)
	no_lvm_filter fail
	start_capture no-lvm-filter-fail-all-paths --stop-when-settled
	at 20; link target a down; link target b down
	at 60; link target a up; link target b up
	finish 300
	;;
*)
	echo "usage: $0 <1-15>" >&2
	exit 2
	;;
esac
