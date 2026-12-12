#!/bin/bash
# Drive one capture scenario of RUNBOOK.md from the host.
# usage: run-scenario.sh <1-24>
# Runs as the normal user on the host, never needs root here. Results end up
# in <lab dir>/captures/<run dir>/ with operator-actions.log and a 1 s
# transport state log added next to the pve-san-capture output: with the
# iSCSI transport iscsi-sessions.log (+ iscsiadm-session-P3.txt), with FCoE
# (switch-transport.sh fcoe) fc-state.log (+ fc-sysfs.txt). The transport is
# detected on the node (fc_host present = FCoE). The iSCSI-only timer
# scenarios (11-13) then skip the NOP-Out part: fast_io_fail_tmo of the
# variant applies to the FC remote ports.
# Scenarios 16-19 also run pve-san-fenced with --record-dir next to the
# capture; its recording, log and status file end up in the run directory
# under fenced/.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

OUT=$CAPTURE_DIR
VMID=$TESTVM_ID
mkdir -p "$OUT"

pve() { ssh_node pve "$@"; }

# TRANSPORT: what the node really uses right now (not the lab.conf value, the
# lab can be switched with switch-transport.sh).
if pve 'ls /sys/class/fc_host/host* >/dev/null 2>&1'; then
	TRANSPORT=fcoe
	STATE_LOG='fc'
else
	TRANSPORT=iscsi
	STATE_LOG=iscsi
fi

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
	# The variant from this checkout, so a variant added after 40-storage.sh
	# is available on the node too.
	pve "mkdir -p /root/mpconf && cat > /root/mpconf/$1.conf" <"$LAB_SRC_DIR/mpconf/$1.conf"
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
	pve "mkdir -p /root/captures && rm -f /root/captures/$SCENARIO.$STATE_LOG.log"
	case $TRANSPORT in
	iscsi)
		# 1 s iSCSI session state log: pve-san-capture only knows FC sysfs.
		pve "nohup bash -c 'while :; do printf \"%s\" \"\$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)\"; for s in /sys/class/iscsi_session/session*; do printf \" %s=%s\" \"\${s##*/}\" \"\$(cat \$s/state)\"; done; for d in /sys/block/sd*; do printf \" %s=%s\" \"\${d##*/}\" \"\$(cat \$d/device/state)\"; done; echo; sleep 1; done' >/root/captures/$SCENARIO.iscsi.log 2>&1 </dev/null & echo \$! >/root/captures/$SCENARIO.state.pid"
		;;
	fcoe)
		# 1 s FC state log: fc_host port_state, rport port_state/roles and the
		# sd devices (a removed path device disappears from the line).
		pve "nohup bash -c 'while :; do printf \"%s\" \"\$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)\"; for h in /sys/class/fc_host/host*; do printf \" %s=%s\" \"\${h##*/}\" \"\$(cat \$h/port_state)\"; done; for r in /sys/class/fc_remote_ports/rport-*; do printf \" %s=%s/%s\" \"\${r##*/}\" \"\$(cat \$r/port_state)\" \"\$(tr -d , <\$r/roles | tr \" \" _)\"; done; for d in /sys/block/sd*; do printf \" %s=%s\" \"\${d##*/}\" \"\$(cat \$d/device/state)\"; done; echo; sleep 1; done' >/root/captures/$SCENARIO.fc.log 2>&1 </dev/null & echo \$! >/root/captures/$SCENARIO.state.pid"
		;;
	esac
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
	pve "kill \$(cat /root/captures/$SCENARIO.state.pid) 2>/dev/null || true"
	all_links_up
	local dir
	dir=$(pve "ls -d /root/captures/*-$SCENARIO | tail -1")
	pve "cp /root/captures/$SCENARIO.log $dir/capture-stdout.log"
	case $TRANSPORT in
	iscsi) pve "cp /root/captures/$SCENARIO.iscsi.log $dir/iscsi-sessions.log; iscsiadm -m session -P 3 > $dir/iscsiadm-session-P3.txt 2>&1 || true" ;;
	fcoe) pve "cp /root/captures/$SCENARIO.fc.log $dir/fc-state.log; grep -H . /sys/class/fc_host/host*/{port_name,port_id,port_state,port_type,speed,symbolic_name} /sys/class/fc_remote_ports/rport-*/{port_name,port_id,port_state,roles,dev_loss_tmo,fast_io_fail_tmo} > $dir/fc-sysfs.txt 2>&1 || true" ;;
	esac
	if [ -n "${FENCED_DIR:-}" ]; then
		pve "cp -a $FENCED_DIR $dir/fenced"
	fi
	pve "tar -C /root/captures -cf - ${dir##*/}" | tar -C "$OUT" -xf -
	log_action "fetched to $OUT/${dir##*/}"
	mv "$ACTIONS" "$OUT/${dir##*/}/operator-actions.log"
	# Restore steps of an EXIT trap are logged after the fetch; keep them in
	# the run's log.
	ACTIONS=$OUT/${dir##*/}/operator-actions.log
	grep -E '"leak_check"|"stop_reason"' "$OUT/${dir##*/}/meta.json" || true
}

# start_fenced <live|test>: start pve-san-fenced with recording next to the
# capture (call after start_capture). Live mode kills the QEMU processes of
# the dead map's VMs; test mode only logs and records the decisions.
start_fenced() {
	local mode_arg=
	[ "$1" = test ] && mode_arg=--test-mode
	FENCED_DIR=/root/captures/$SCENARIO.fenced
	pve "rm -rf $FENCED_DIR && mkdir -p $FENCED_DIR"
	FENCED_PID=$(pve "cd $FENCED_DIR; RUST_LOG=info nohup pve-san-fenced $mode_arg --record-dir $FENCED_DIR/recording --status-file $FENCED_DIR/status >$FENCED_DIR/fenced.log 2>&1 </dev/null & echo \$!")
	log_action "pve-san-fenced started ($1 mode) pid $FENCED_PID, recording to $FENCED_DIR/recording"
}

# stop_fenced: stop pve-san-fenced (call before finish); finish copies its
# directory into the run directory as fenced/.
stop_fenced() {
	pve "pve-san-fenced --status --status-file $FENCED_DIR/status >$FENCED_DIR/status-query.txt 2>&1; echo \$? >>$FENCED_DIR/status-query.txt"
	pve "kill -TERM $FENCED_PID 2>/dev/null; for i in \$(seq 1 20); do kill -0 $FENCED_PID 2>/dev/null || break; sleep 0.5; done"
	log_action "pve-san-fenced stopped: $(pve "tail -1 $FENCED_DIR/status-query.txt; head -1 $FENCED_DIR/status-query.txt")"
}

kill_args() { echo "--kill-pid $QEMU_PID --kill-map $MPATH_MAP $*"; }

# iscsi_noop <interval> <timeout>: set the NOP-Out timers of both node records
# and log in again, one session at a time, so the map keeps a path throughout.
# The timers only take effect on login.
iscsi_noop() {
	[ "$TRANSPORT" = iscsi ] || { log_action "transport $TRANSPORT: no iSCSI NOP-Out timers to set"; return 0; }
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
# as the iSCSI recovery_tmo or the FC rport fast_io_fail_tmo, and with iSCSI
# NOP-Out 2/2 s); restored to 5/5 afterwards.
short_timeouts() {
	trap 'iscsi_noop "$ISCSI_NOOP_OUT_INTERVAL" "$ISCSI_NOOP_OUT_TIMEOUT"; pve "cp /root/mpconf/$MPATH_VARIANT.conf /etc/multipath.conf && multipathd reconfigure >/dev/null"' EXIT
	prepare "$1"
	iscsi_noop 2 2
	case $TRANSPORT in
	iscsi) log_action "recovery_tmo: $(pve "grep -h . /sys/class/iscsi_session/*/recovery_tmo | tr '\n' ' '")" ;;
	fcoe) log_action "rport dev_loss_tmo/fast_io_fail_tmo: $(pve "grep -H . /sys/class/fc_remote_ports/rport-*/{dev_loss_tmo,fast_io_fail_tmo} | tr '\n' ' '")" ;;
	esac
}

# log_timers: log the transport timers the node really has (rports with FCoE,
# iSCSI sessions/connections otherwise).
log_timers() {
	case $TRANSPORT in
	iscsi) log_action "$1 iSCSI ping_tmo/recv_tmo/recovery_tmo: $(pve "grep -H . /sys/class/iscsi_connection/*/ping_tmo /sys/class/iscsi_connection/*/recv_tmo /sys/class/iscsi_session/*/recovery_tmo 2>&1 | sed 's#/sys/class/##' | tr '\n' ' '")" ;;
	fcoe) log_action "$1 rport timers: $(pve "grep -H . /sys/class/fc_remote_ports/rport-*/{port_state,dev_loss_tmo,fast_io_fail_tmo} 2>&1 | sed 's#/sys/class/fc_remote_ports/##' | tr '\n' ' '")" ;;
	esac
}

# restore_variant: put the default multipath.conf variant back on exit.
restore_variant() {
	pve "cp /root/mpconf/$MPATH_VARIANT.conf /etc/multipath.conf && multipathd reconfigure >/dev/null"
	log_action "multipath.conf variant $MPATH_VARIANT restored"
}

# save_mpath_journal: multipathd journal since the capture start, into the
# fenced/ directory (call before finish).
save_mpath_journal() {
	pve "journalctl -u multipathd --no-pager -o short-iso-precise --since @$T0 >$FENCED_DIR/multipathd-journal.log 2>&1; journalctl -k --no-pager -o short-iso-precise --since @$T0 >$FENCED_DIR/kernel-journal.log 2>&1"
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
16)
	# Scenario 3 with the daemon in live mode doing the kill: numeric
	# no_path_retry, the map stops queueing after 60 s, the daemon kills the
	# test VM after the kill margin and verifies it is gone.
	prepare recommended
	start_capture fenced-all-paths-kill-off --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 200; link target a up; link target b up
	at 240; stop_fenced
	finish 480
	;;
17)
	# Scenario 6 with the daemon in live mode: no_path_retry fail, I/O
	# errors at once, the daemon kills the VM after the debounce.
	prepare fail
	start_capture fenced-fail-all-paths --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 120; link target a up; link target b up
	at 160; stop_fenced
	finish 300
	;;
18)
	# Scenario 5 with the daemon in TEST mode only: no_path_retry queue
	# queues forever, so the daemon escalates to the SysRq reset, which
	# would reset the PVE node in live mode.
	prepare queue
	start_capture fenced-queue-kill-dead --stop-when-settled
	start_fenced test
	at 20; link target a down; link target b down
	at 150; link target a up; link target b up
	at 190; stop_fenced
	finish 450
	;;
19)
	# Scenario 2 with the daemon in live mode: the paths come back after
	# 25 s, before the debounce and the queueing end, so nothing is killed.
	prepare recommended
	start_capture fenced-all-paths-recover --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 45; link target a up; link target b up
	at 120; stop_fenced
	finish 300
	;;
20)
	# The PR #1 test case: the maintainer's multipath.conf (no_path_retry 15,
	# dev_loss_tmo 30, fast_io_fail_tmo 5, find_multipaths strict,
	# group_by_prio) with the daemon live: the map queues for 75 s, then the
	# daemon kills the test VM.
	prepare pr1
	start_capture fenced-pr1-all-paths-kill-off --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 200; link target a up; link target b up
	at 240; stop_fenced
	finish 480
	;;
21)
	# The PR #1 multipath.conf with the paths back after 25 s, inside the
	# 75 s queueing window: nothing may be killed.
	prepare pr1
	start_capture fenced-pr1-all-paths-recover --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 45; link target a up; link target b up
	at 120; stop_fenced
	finish 300
	;;
22)
	# Question A (FCoE): the pr1 variant with dev_loss_tmo infinity, both
	# paths cut 240 s, daemon live. Does vgs block longer than detection +
	# queueing, are the path devices ever removed?
	trap restore_variant EXIT
	prepare pr1-dlt-infinity
	log_timers "before the cut:"
	start_capture fenced-pr1-dlt-infinity-all-paths-240s --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 140; log_timers "cut +120 s:"
	at 260; link target a up; link target b up
	at 330; stop_fenced
	save_mpath_journal
	finish 600
	;;
23)
	# Question B (FCoE): dev_loss_tmo infinity and fast_io_fail_tmo off, both
	# paths cut 300 s, daemon live.
	trap restore_variant EXIT
	prepare pr1-dlt-infinity-ffio-off
	log_timers "before the cut:"
	start_capture fenced-pr1-ffio-off-all-paths-300s --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 140; log_timers "cut +120 s:"
	at 320; link target a up; link target b up
	at 390; stop_fenced
	save_mpath_journal
	finish 660
	;;
24)
	# Question C (iSCSI): NOP-Outs disabled (interval 0, timeout 0), the
	# recommended variant, both paths cut 300 s, daemon live. VM 100 writes
	# 1 MiB with fsync every second (diskload.service), so I/O is outstanding.
	# The NOP-Out timers and the variant are restored on exit.
	[ "$TRANSPORT" = iscsi ] || { echo "scenario 24 needs the iSCSI transport (switch-transport.sh iscsi)" >&2; exit 1; }
	trap 'iscsi_noop "$ISCSI_NOOP_OUT_INTERVAL" "$ISCSI_NOOP_OUT_TIMEOUT"; log_timers "restored:"; restore_variant' EXIT
	prepare recommended
	log_timers "NOP-Out 5/5 (comparison):"
	iscsi_noop 0 0
	log_timers "NOP-Out disabled:"
	start_capture fenced-iscsi-noop-off-all-paths-300s --stop-when-settled
	start_fenced live
	at 20; link target a down; link target b down
	at 320; link target a up; link target b up
	at 390; stop_fenced
	save_mpath_journal
	finish 660
	;;
*)
	echo "usage: $0 <1-24>" >&2
	exit 2
	;;
esac
