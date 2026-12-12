# iSCSI / FCoE dual-path lab

A reproducible libvirt lab that stands in for an FC SAN, to record
`pve-san-capture` test data for the VM-level fencing work (see
`docs/superpowers/specs/2026-10-22-vm-level-fencing-design.md`, section
"Required test data"): failure sequences with the recommended multipath
configuration, `no_path_retry queue`, `fail` and unset, `features
"1 queue_if_no_path"`, `queue_without_daemon`, including the kill of the
QEMU process, from a real Proxmox VE node with real dm-multipath.

Everything is scripted: `00-` to `60-` build the lab from nothing, a second
independent instance can run next to the first one (different `PREFIX`).
The SAN transport is iSCSI (default) or software FCoE in VN2VN mode, which
gives the node real FC transport class sysfs (`fc_host`, `fc_remote_ports`);
a built lab is switched between the two with `switch-transport.sh`, see
[FCoE transport](#fcoe-transport).
No script uses sudo; libvirt is used as a normal user.

## Topology

```text
                       libvirt host (your machine)
   +------------------------------------------------------------------+
   |  virbr-psmgmt 192.168.150.1  (NAT, ssh + apt)                    |
   |  virbr-psana  10.150.1.1     (isolated, iSCSI path A)            |
   |  virbr-psanb  10.150.2.1     (isolated, iSCSI path B)            |
   +--------+-----------------+-----------------+---------------------+
            |                 |                 |
   .10 mgmt0|        .10 sana0|        .10 sanb0|
   +--------+-----------------+-----------------+--------+
   | san-target (Debian 13, 1 vCPU, 1 GiB)               |
   |  LIO target iqn.2026-12.lab.pvesan:san-target       |
   |  portals 10.150.1.10:3260  10.150.2.10:3260         |
   |  LUN0 = /dev/vdb (8 GiB), ACL for the initiator     |
   +-----------------------------------------------------+
            |  session A (path A)   session B (path B)
   .20 mgmt0|        .20 sana0|        .20 sanb0|
   +--------+-----------------+-----------------+--------+
   | pve-node (Proxmox VE 9, 4 vCPU, 8 GiB, nested KVM)  |
   |  open-iscsi: 2 sessions --> sda + sdb               |
   |  dm-multipath: mpatha (2 paths, LUN0)               |
   |  LVM: PV mpatha -> VG vg-san -> PVE storage san-lvm |
   |  VM 100 test-vm: disk on san-lvm, dd write load     |
   |  /usr/local/bin/pve-san-capture (static binary)     |
   +-----------------------------------------------------+
```

mgmt0 of pve-node is enslaved to `vmbr0` (192.168.150.20/24); VM 100 hangs on
`vmbr0` and gets a DHCP lease from the mgmt network.

Defaults (all in `lab.conf`):

| item | name | bridge | subnet |
|------|------|--------|--------|
| mgmt (NAT) | `pvesan-mgmt` | `virbr-psmgmt` | 192.168.150.0/24 |
| SAN path A | `pvesan-a` | `virbr-psana` | 10.150.1.0/24 |
| SAN path B | `pvesan-b` | `virbr-psanb` | 10.150.2.0/24 |

| VM | mgmt | san-a | san-b |
|----|------|-------|-------|
| san-target | 52:54:00:15:00:10 / .10 | 52:54:00:15:01:10 / .10 | 52:54:00:15:02:10 / .10 |
| pve-node | 52:54:00:15:00:20 / .20 | 52:54:00:15:01:20 / .20 | 52:54:00:15:02:20 / .20 |

MAC scheme: `52:54:00:<MAC_INSTANCE>:0<net>:<host>`. The addresses are DHCP
reservations in the libvirt networks, the guests configure them statically
(pve-node) or via DHCP (san-target).

## Prerequisites

On the host (Debian/Linux):

- libvirt system instance (`qemu:///system`), your user in group `libvirt`
  (`virsh -c qemu:///system list` works without sudo), storage pool
  `default`. Its directory is not readable for users; the scripts use
  `virsh vol-create-as` and `vol-upload`.
- nested KVM (`/sys/module/kvm_{amd,intel}/parameters/nested` = 1) and
  `/dev/kvm`; the VMs use `host-passthrough`.
- packages: `virtinst` (`virt-install`), `qemu-utils` (`qemu-img`),
  `xorriso`, `gettext-base` (`envsubst`), `openssh-client`, `curl`, `libvirt-clients`.
- for `60-tools.sh`: `cargo` and the Rust target
  `rustup target add x86_64-unknown-linux-musl` (pure Rust, no musl-gcc).
- about 12 GiB free RAM (9 GiB for the VMs), about 50 GiB disk
  (sparse, 10 + 8 + 32 GiB plus images).
- internet access for the VMs through the NAT network.

## Setup

All scripts read `lab.conf` (override with `LAB_CONF=/path/to/file`). Run them
in order; each can be repeated.

```sh
cd lab/iscsi-multipath
./00-prepare.sh     # lab dir /var/tmp/pvesan-lab, ssh key, Debian 13 image + sha512
./10-networks.sh    # the three libvirt networks
./20-san-target.sh  # san-target VM, LIO target with the LUN
./30-pve-node.sh    # pve-node VM + Proxmox VE 9 install (15-30 min, reboots)
./40-storage.sh     # iSCSI sessions (SAN_TRANSPORT=fcoe: FCoE ports), multipath, VG, PVE storage
./50-test-vm.sh     # VM 100 with write load on the SAN storage
./60-tools.sh       # build + install pve-san-capture, mpath-query, pve-san-query
```

Shell access: `./lssh target` / `./lssh pve` (optionally with a command).
The PVE web UI is `https://192.168.150.20:8006`, `root@pam`, password
`PVE_ROOT_PASSWORD` (default `pvesanlab`).

Check the result on the node: `./lssh pve 'multipathd show topology; iscsiadm -m session; qm status 100'`.

### What the install steps do and why

- `30-pve-node.sh` + `guest/pve-install.sh`: Debian 13 generic cloud image
  with UEFI, `grub-efi-amd64`, Proxmox no-subscription repository (deb822
  file, keyring from enterprise.proxmox.com), `full-upgrade`,
  `proxmox-default-kernel`, reboot, `proxmox-ve postfix open-iscsi chrony`,
  Debian kernels and os-prober removed, reboot, verification.
- `40-storage.sh` + `guest/storage-setup.sh`: `iscsid.conf` with
  `node.startup automatic`, `replacement_timeout 5`, `noop_out_interval 5`,
  `noop_out_timeout 5`; discovery on both portals gives exactly two node
  records, one session per SAN network; `multipath.conf` = `mpconf/recommended.conf`;
  PVE's `global_filter` (hides `/dev/sd*`) is verified; VG `vg-san`;
  `pvesm add lvm san-lvm`; `local` storage gets `snippets` content.
- `50-test-vm.sh`: Debian genericcloud image (sha512 verified on the node)
  imported onto `san-lvm`, cicustom snippet with `diskload.service`
  (`dd oflag=direct conv=fsync`, 1 MiB per second to `/var/tmp/load`),
  `onboot 1`. The node gets its own ssh key `/root/.ssh/lab_ed25519` to log in
  to the guest (`ssh -i /root/.ssh/lab_ed25519 root@<guest ip>`; the lease is
  shown by `virsh net-dhcp-leases pvesan-mgmt`).
- `60-tools.sh`: static musl builds of `pve-san-fenced`, `pve-san-replay`,
  `pve-san-capture`, `mpath-query` and `pve-san-query` with
  `CARGO_TARGET_DIR=<lab dir>/cargo-target`, half of the CPU cores, installed to `/usr/local/bin` with the man pages
  (`/usr/local/share/man`) on the node.

## Running scenarios and fetching results

```sh
./run-scenario.sh <1-24>
```

The driver runs on the host: it brings all links up, installs the
multipath variant (`cp /root/mpconf/<variant>.conf /etc/multipath.conf` plus
`multipathd reconfigure`), waits for 2 active paths and a running VM 100,
starts `pve-san-capture` on the node (plus a 1 s transport state log: iSCSI
sessions, or with FCoE the `fc_host`/rport/sd states), cuts
and restores paths at fixed times, waits for the capture to stop (SIGINT after
a timeout), brings the links up again and fetches the capture directory to
`<lab dir>/captures/<UTC stamp>-<scenario>/`, with `operator-actions.log`
(host timestamps of every cut) and, depending on the transport the node uses
(detected on the node), `iscsi-sessions.log` + `iscsiadm-session-P3.txt` or
`fc-state.log` + `fc-sysfs.txt` next to the pve-san-capture output. Check
`meta.json` (`leak_check`, `stop_reason`) before copying anything into
`test-data/`; captures are anonymised, never run with `--raw`.

After every scenario that kills the VM (3, 5, 16, 17): restore the paths (the driver
does), let the capture settle, and the next run restarts VM 100 (`qm start`).

Recorded sets go to `test-data/captures/`, one directory per session with a
`README.md` that lists the runs, their timelines and how they cover the
"Required test data" items. `test-data/captures/iscsi-lab-2026-12-07/` is
the first set, `iscsi-lab-2026-12-09/` holds scenarios 16-21,
`fcoe-lab-2026-12-11/` and `fcoe-lab-2026-12-12/` the FCoE runs (the latter
scenarios 20, 22 and 23 with the 0.5.0 daemon) and `iscsi-lab-2026-12-12/`
scenarios 24 and 1.
The files the driver adds (`operator-actions.log`, `iscsi-sessions.log`,
`iscsiadm-session-P3.txt`, `fc-state.log`, `fc-sysfs.txt`,
`capture-stdout.log`) are not anonymized; they only
contain lab names and addresses.

### Scenarios

Common capture options: `--interval 1 --slow-interval 5 --probe-timeout 30`.
`t` = seconds after capture start.

| # | name | multipath variant | actions | kill |
|---|------|-------------------|---------|------|
| 1 | single-path | recommended | t=20 cut A (target side), t=60 restore A, `--stop-when-settled` | no |
| 2 | all-paths-recover | recommended | t=20 cut A+B, t=45 restore both (inside the 60 s countdown), settled | no |
| 3 | all-paths-kill-off | recommended | t=20 cut A+B, wait for `off` + kill, t=200 restore, settle | `--kill-when queueing-off` |
| 4 | all-paths-initiator-side | recommended | like 2, but cut on the pve-node NICs (carrier loss), restore t=45 | no |
| 5 | queue-kill-dead | queue | t=20 cut A+B, kill 10 s after `dead`, t=150 restore, settle | `--kill-when dead --kill-delay 10` |
| 6 | fail-all-paths | fail | t=20 cut A+B, t=60 restore, settle | no |
| 7 | unset-all-paths | unset (+ vendor switch) | t=20 cut A+B, t=110 restore, settle | no |
| 8 | paths-sequential | recommended | t=20 cut A, t=40 cut B, t=60 restore B, t=80 restore A, settle | no |
| 9 | config-features-queue-if-no-path | features | baseline only, SIGINT after 15 s | no |
| 10 | config-queue-without-daemon | qwd | baseline only, SIGINT after 15 s | no |
| 11 | short-timeouts-single-path | fastio2 + NOP-Out 2/2 | like 1 | no |
| 12 | short-timeouts-fail-all-paths | fastio2-fail + NOP-Out 2/2 | like 6 | no |
| 13 | short-timeouts-all-paths-recover | fastio2 + NOP-Out 2/2 | like 2 | no |
| 14 | no-lvm-filter-single-path | recommended, LVM without the sd filter | like 1 | no |
| 15 | no-lvm-filter-fail-all-paths | fail, LVM without the sd filter | like 6 | no |
| 16 | fenced-all-paths-kill-off | recommended | like 3, `pve-san-fenced` **live** kills the VM; daemon stopped at t=240 | daemon |
| 17 | fenced-fail-all-paths | fail | t=20 cut A+B, t=120 restore, `pve-san-fenced` **live**; daemon stopped at t=160 | daemon |
| 18 | fenced-queue-kill-dead | queue | t=20 cut A+B, t=150 restore, `pve-san-fenced` in **test mode** (live would reset the node); daemon stopped at t=190 | no (logged) |
| 19 | fenced-all-paths-recover | recommended | like 2, `pve-san-fenced` **live**, nothing may be killed; daemon stopped at t=120 | no |
| 20 | fenced-pr1-all-paths-kill-off | pr1 | like 16 with the PR #1 `multipath.conf` (`no_path_retry 15`: 75 s queueing) | daemon |
| 21 | fenced-pr1-all-paths-recover | pr1 | like 19 with the PR #1 `multipath.conf` | no |
| 22 | fenced-pr1-dlt-infinity-all-paths-240s | pr1-dlt-infinity | FCoE: cut A+B at t=20 for 240 s (restore t=260), daemon **live**, stopped at t=330 | daemon |
| 23 | fenced-pr1-ffio-off-all-paths-300s | pr1-dlt-infinity-ffio-off | FCoE: cut A+B at t=20 for 300 s (restore t=320), daemon **live**, stopped at t=390 | daemon |
| 24 | fenced-iscsi-noop-off-all-paths-300s | recommended + NOP-Out 0/0 | iSCSI only: cut A+B at t=20 for 300 s (restore t=320), daemon **live**, stopped at t=390; NOP-Out 5/5 restored on exit | daemon |

Scenarios 22-24 answer "what if `dev_loss_tmo` is `infinity`" (22),
"`fast_io_fail_tmo off`" (23, multipathd then limits `dev_loss_tmo` to 600:
`rport-6:0-0: limiting dev_loss_tmo to 600, since fast_io_fail is not set`) and
"no iSCSI NOP-Outs" (24). 22 and 23 need the FCoE transport, 24 the iSCSI
transport; each logs the transport timers before the cut and saves the
multipathd and kernel journal as `fenced/multipathd-journal.log` and
`fenced/kernel-journal.log` (the multipathd lines about `dev_loss_tmo` are
written when the variant is installed, before the capture starts: see
`journalctl -u multipathd` on the node).

Scenarios 11-13 compare shorter device timeouts. They set `fast_io_fail_tmo 2`
in the `devices` entry; multipathd applies it to iSCSI as the session
`recovery_tmo`, and ignores `dev_loss_tmo` on iSCSI (with FCoE both go to the
FC remote ports, see below; the NOP-Out part is skipped there). They also set the iSCSI
NOP-Out interval and timeout to 2 s on both node records and log the sessions
in again, one at a time, because the timers only take effect on login. On exit
the driver restores NOP-Out 5/5 (logging in again) and the default multipath
variant. Scenarios 14-15 drop `"r|/dev/sd.*|"` from the LVM `global_filter`
for the run, so `vgs` sees the iSCSI path devices too, and restore it on exit.
`operator-actions.log` records the effective values (`ping_tmo`, `recv_tmo`,
`recovery_tmo`, the filter and `pvs`).

Scenarios 16-21 run `pve-san-fenced` (defaults, `RUST_LOG=info`) next to the
capture with `--record-dir /root/captures/<scenario>.fenced/recording` and
`--status-file /root/captures/<scenario>.fenced/status`; the driver logs the
daemon's start and, before stopping it with SIGTERM, the exit code and
headline of `pve-san-fenced --status`. The whole `<scenario>.fenced/`
directory (raw recording, `fenced.log`, status) is fetched as `fenced/` in the
run directory. It is **not anonymized**: publish only the
`pve-san-replay export` of the recording (into `test-data/recordings/`, see
`test-data/recordings/iscsi-lab-2026-12-09/README.md`), never `fenced/`
itself. Check the export with `pve-san-replay run <export>` (exit code 0).

### multipath.conf variants (`mpconf/`)

The kernel hwtable has a `(LIO-ORG|SUSE)` entry with `no_path_retry 12`, and
device entries take precedence over `defaults`. So, like the production
configuration in `test-data` (a `HUAWEI XSG1` device entry), the variants set
`no_path_retry` in a user `devices` entry for vendor `LIO-ORG`, not in
`defaults`: `recommended` (12, `polling_interval 5` in defaults), `queue`,
`fail`, `features` (recommended + `overrides { features "1 queue_if_no_path" }`),
`qwd` (recommended + `queue_without_daemon yes`), `fastio2` and
`fastio2-fail` (recommended and fail, each with `fast_io_fail_tmo 2`), and
`pr1-dlt-infinity` and `pr1-dlt-infinity-ffio-off` (`pr1` with `dev_loss_tmo infinity`, the second also with `fast_io_fail_tmo off`; scenarios 22 and 23), and
`pr1` (the PR #1 review test case: a production-style configuration with
`find_multipaths "strict"`, `group_by_prio`, `no_path_retry 15`,
`dev_loss_tmo 30` and `fast_io_fail_tmo 5`). `run-scenario.sh` copies the
variant from the checkout to the node before installing it. The
`blacklist` must be multi-line: the one-line form makes multipath.conf fail to
parse.

### Scenario 7: vendor without hwtable entry

`unset` has no `devices` section, but `no_path_retry` only stays undefined
(`"-"` in `show maps json`) when no hwtable entry matches the LUN. LIO
reports vendor `LIO-ORG`, which matches, so scenario 7 needs a different
vendor on the target:

```sh
./set-lun-vendor.sh PVESANLB   # stops VM 100, recreates the LUN with the new vendor, restarts VM 100
./run-scenario.sh 7            # refuses to run while the vendor is still LIO-ORG
./set-lun-vendor.sh LIO-ORG    # revert
```

iSCSI transport only (it refuses to run while the node uses FCoE). The script
does what the runbook describes: `qm stop`, `vgchange -an`,
`iscsiadm -m node -u`, `multipath -f`; on the target delete LUN 0 (LIO refuses
to change `wwn/vendor_id` while the LUN is exported), write
`.../iblock_*/lun0/wwn/vendor_id`, recreate the LUN and the mapped LUN, save
the config; then login, check, `vgchange -ay`, `qm start`.

### Cutting paths

`virsh domif-setlink <domain> <MAC> down|up`, run on the host as the normal
user:

- target side (array port / fabric failure, the initiator keeps carrier):
  the san-target interface of path A or B (`run-scenario.sh` does this);
- initiator side (local HBA link loss, carrier goes down on pve-node):
  the pve-node interface (scenario 4).

`virsh net-destroy` is deliberately not used: destroying a libvirt network
detaches the guests' tap devices, and `net-start` does not re-attach them, so
the path never comes back without restarting the VM.

## Differences to a real FC SAN

With the **iSCSI transport**:

- No `fc_host` / `fc_remote_ports` in sysfs: the FC samples of
  `pve-san-capture` (`/sys/class/fc_remote_ports/rport-*/{dev_loss_tmo,
  fast_io_fail_tmo}`, required test data item 1) are empty. The iSCSI
  equivalents (`replacement_timeout`, noop timeouts, session state) are
  recorded by `iscsiadm -m session -P 3` and `iscsi-sessions.log`.
  **The FCoE transport closes this gap.**
- Timeouts: multipathd applies `fast_io_fail_tmo` to iSCSI as the session
  `recovery_tmo` (iscsid's `replacement_timeout` sets the same value) and
  ignores `dev_loss_tmo` on iSCSI. Together with the NOP-Out timers this
  decides when a path counts as failed (about 15 s with 5/5/5). The path
  devices are never removed (they stay `transport-offline`), so the maps and
  their paths never vanish; only path states change. **With FCoE `dev_loss_tmo`
  applies and the path devices are removed.**
- **`vgs` blocks until the queueing ends.** With queueing active, `vgs`
  blocks until queueing ends or a path returns; it returns because queueing
  ends after `no_path_retry x polling_interval` and the queued I/O fails,
  not because `dev_loss_tmo` removes the path devices (the FC paths fail
  through `fast_io_fail_tmo` and the queueing starts at the last path
  failure). The iSCSI lab reproduces this; the FCoE lab additionally
  reproduces the device removal after `dev_loss_tmo`.
- Path devices are `sd*` behind iSCSI sessions; their order (sda/sdb) is not
  stable across boots.
- The link state of the LIO ports is not visible to the initiator. A cut on
  the target side is noticed through NOP-Out timeouts. A cut on the
  initiator side drops the carrier, but in `all-paths-initiator-side` the
  paths were still marked failed only after 15.4 s, as with a target-side cut.

Still different with **either transport**:

- No PVE cluster and no HA: the HA journals and cluster data are empty or absent.
- Everything is virtual: no real HBA firmware, no real FC speed, no `speed`
  in `fc_host`, no `issue_lip`/LUN reset behaviour of a real array.

With the **FCoE transport** the FC transport class is real (the same
`scsi_transport_fc` code, sysfs and device-loss logic as with a Fibre Channel
HBA), but it is not a fabric. What still differs, see
[FCoE transport](#fcoe-transport) for details:

- No FCF, no switch, no fabric login, no zoning, no name server, no RSCNs:
  VN2VN is point-to-point per NIC pair (`port_type` "NPort (fabric via
  point-to-point)", `port_id` derived from the MAC).
- The HBA is software (`fcoe.ko` on a virtio NIC): link and loss detection
  are those of Ethernet and the FIP VN2VN keep-alives (about 15-20 s for a
  target-side cut), not of an FC link (a real FC port reports loss of
  signal in milliseconds). An initiator-side cut is seen as carrier loss
  (`Linkdown`) at once.
- `dev_loss_tmo` is not the configured one but is raised by multipathd to
  `t + t/60 + 5` with `t = no_path_retry x polling_interval` (multipath-tools
  0.11.1 `sysfs_set_rport_tmo`).
- Only one rport per path (no other VN2VN nodes); `speed` is `unknown`.

## FCoE transport

`SAN_TRANSPORT=fcoe` replaces the two iSCSI sessions by two software FCoE
ports in **VN2VN** mode (point-to-point FCoE, no FCF/switch needed). The
node then has real `fc_host` / `fc_remote_ports` sysfs, `fast_io_fail_tmo`
and `dev_loss_tmo` act on the FC remote ports and path devices are removed
when `dev_loss_tmo` expires. dm-multipath, LVM and the PVE storage are the
same as with iSCSI (same LUN, same WWID, same VG `vg-san`).

```text
 san-target                                  pve-node
 sana0 (MTU 9000) --- virbr-psana --- sana0   fcoe port host6 <-> rport-6:0-0
 sanb0 (MTU 9000) --- virbr-psanb --- sanb0   fcoe port host7 <-> rport-7:0-0
 LIO tcm_fc: one target per port,            sda + sdb -> mpatha -> vg-san
 WWPN 20:00:<mac>, LUN0 = /dev/vdb,
 ACL = 20:00:<mac of the node NIC>
```

### How it is built

- `fcoe-utils` (1.0.34-6) and `fcoe.ko` (Debian 6.12 kernel on the target,
  PVE kernel 7.0.14-32-pve on the node; both ship `fcoe`, `libfcoe`, `libfc`,
  `tcm_fc` on the target) on both VMs. `/etc/fcoe/cfg-sana0` and `cfg-sanb0`
  have `FCOE_ENABLE="yes"`, `DCB_REQUIRED="no"`, `AUTO_VLAN="no"`,
  `MODE="vn2vn"`.
- **VN2VN**: no FCF and no VLAN discovery. Every FCoE port beacons with FIP
  VN2VN frames (ethertype 0x8914) on its Ethernet segment, the peers probe
  and claim an FC-ID, log in to each other (PLOGI/PRLI, ethertype 0x8906) and
  appear as `fc_remote_ports`. The two SAN networks are the two "fabrics"; they
  are separate L2 segments, so each port only sees the target port of its own
  network. The FC-ID is `0x00<last two MAC bytes>` (`0x000120`).
- The WWPN is `20:00:` + the NIC MAC, the WWNN `10:00:` + the MAC (verified on
  both VMs). So the initiator WWPNs for the target ACLs are known before the
  node exists (`initiator_wwpn` in `lib.sh`), and `guest/storage-setup-fcoe.sh`
  verifies them on the node.
- Target (`guest/target-fcoe.sh`): one `/tcm_fc` target per port (named
  `naa.<WWPN>`), LUN0 = the same `/backstores/block/lun0` the iSCSI target
  exports, one ACL per initiator WWPN (the mapped LUN is created with the
  ACL). The iSCSI target stays configured, both fabrics coexist.
- Node (`guest/storage-setup-fcoe.sh`): waits for two `Online` rports with
  the `FCP Target` role and two `sd` devices behind rports, then
  `guest/storage-common.sh` (shared with iSCSI: `multipath.conf` variant,
  multipath map, LVM, PVE storage).
- **MTU 9000**: a full FC frame is 2148 bytes, `fcoe.ko` refuses NICs below
  2158. The two SAN libvirt networks get `<mtu size='9000'/>` (the networks
  template has the variable `NET_MTU`, `10-networks.sh` applies `SAN_MTU` to
  existing networks, only while both VMs are shut off) and the SAN NICs of
  both VMs MTU 9000 (`guest/san-mtu.sh`: a netplan overlay
  `/etc/netplan/60-san-mtu.yaml` on the target, an `mtu` line in
  `/etc/network/interfaces` on the node). The IPs stay on the SAN NICs
  (harmless, useful for debugging).
- `fcoemon` is **not** used (see pitfalls): `lab-fcoe-vn2vn.service`
  (installed by `guest/fcoe-vn2vn.sh`) creates the ports from the cfg files
  at boot. On the node it is ordered `Before=pve-storage.target
  pve-guests.service`, so at shutdown the guests stop before the FCoE ports go
  away.

### Build and switch

A fresh FCoE-only instance (`SAN_TRANSPORT=fcoe` in the environment or in the
`LAB_CONF`; it implies `SAN_MTU=9000`):

```sh
export SAN_TRANSPORT=fcoe        # or put it into a copy of lab.conf (see lab.pvesan2.conf.example)
./00-prepare.sh && ./10-networks.sh && ./20-san-target.sh && ./30-pve-node.sh
./40-storage.sh && ./50-test-vm.sh && ./60-tools.sh
```

`20-san-target.sh` always configures the iSCSI target and, for `fcoe`, also
the FCoE ports and `tcm_fc` targets; `40-storage.sh` sets up either the
iSCSI sessions or the FCoE ports. An already built instance (VMs may be off)
is **switched**, reversibly:

```sh
./switch-transport.sh fcoe       # iSCSI -> FCoE
./switch-transport.sh iscsi      # FCoE -> iSCSI
```

The script (1) for `fcoe`, if the SAN networks do not have the MTU yet, shuts
the node and the target down (node first), redefines the networks and starts
the target and the node; (2) stops VM 100, deactivates the VG and removes the
multipath map on the node and logs out of the iSCSI sessions (the node records
stay, `node.startup manual`); (3) sets up the new transport (for `iscsi` it
first destroys the FCoE ports on both VMs and resets the NIC MTU to 1500, the
libvirt networks keep their MTU 9000, it is only a limit, so the iSCSI lab built on the default instance runs on networks with MTU 9000 and NICs with 1500); (4) runs `40-storage.sh`;
(5) activates the VG and starts VM 100 again if it ran. It took 9-25 s
without a network change (measured 2026-12-11; the node's shutdown with VM 100
running and FCoE took 21 s). After a full shutdown and start (target first)
the FCoE ports, the `tcm_fc` targets, the map and VM 100 come back by
themselves; the same for iSCSI after switching back.

**The LUN must never be visible through both transports at once**: multipath
would merge four paths of the same WWID into one map, and the scenarios and
captures would not be reproducible. That is why the node leaves the old
transport before the new one comes up, and why the scripts never log in to
both.

`run-scenario.sh` detects the transport on the node (fc_host present = FCoE)
and writes `fc-state.log` (fc_host `port_state`, rport `port_state`/`roles`,
sd device state, every second) and `fc-sysfs.txt` instead of the iSCSI logs.
`set-lun-vendor.sh` (scenario 7) is iSCSI only. `teardown.sh` and
`60-tools.sh` do not depend on the transport.

### FC timeouts (measured)

multipathd copies `fast_io_fail_tmo` and `dev_loss_tmo` from the variant to
the FC remote ports (`/sys/class/fc_remote_ports/rport-*/`); kernel defaults
without them: `fast_io_fail_tmo 5`, `dev_loss_tmo` as below.

| variant | in the variant | node ends up with `dev_loss_tmo` / `fast_io_fail_tmo` |
|---------|----------------|--------------------------------------------------------|
| `recommended`, `features`, `qwd` | none | 66 / 5 (`no_path_retry 12`, `t = 60`: 60 + 1 + 5) |
| `queue` | none | not measured; per the source infinity (`4294967295`) / 5 |
| `fail`, `unset` | none | not measured; per the source the kernel default / 5 |
| `fastio2`, `fastio2-fail` | `fast_io_fail_tmo 2` | not measured, same rule / 2 |
| `pr1` | `dev_loss_tmo 30`, `fast_io_fail_tmo 5`, `no_path_retry 15` | **81** / 5 |

multipathd raises `dev_loss_tmo` to at least `t + t/60 + 5` with
`t = no_path_retry x polling_interval` (75 s for `pr1`: 75 + 1 + 5 = 81;
`sysfs_set_rport_tmo` in multipath-tools 0.11.1, which the measured 66 and 81
confirm): the 30 s of the `pr1` variant never reach the rport. With
`no_path_retry queue` multipathd sets infinity (`4294967295`); if
`fast_io_fail_tmo` is not below the effective `dev_loss_tmo` it switches
`fast_io_fail_tmo` off, and with `fast_io_fail_tmo off` it limits a
`dev_loss_tmo` above 600 to 600 (scenarios 22 and 23). This is visible in the baseline of
every capture (`baseline/sys/class/fc_remote_ports/*/dev_loss_tmo`).

Measured on 2026-12-11 (all times from the cut, host clock):

| event | target-side cut | initiator-side cut |
|-------|-----------------|--------------------|
| rport `Online -> Blocked` | 16.7 s (single path), 14.2 s and 19.2 s (two paths) | `fc_host` `Linkdown` and rport `Blocked` after 0.2-1 s |
| path `failed/faulty` in multipath | 21.7 s (single path: rport blocked + `fast_io_fail_tmo` 5 s) | 6-7 s |
| map `dead` (all paths) | 24 s (cut of both paths) | 7 s |
| path device `transport-offline` | `fast_io_fail_tmo` after `Blocked` | 5 s after `Blocked` |
| after the link is back: rport `Online` | 1.7 s | `Offline -> Online` of the host at once |
| after the link is back: path `active ready` in multipath | 22 s (checker interval, `polling_interval 5` backs off to 20) | |

Target-side cut: the initiator keeps carrier, so the loss is only noticed by
the FIP VN2VN keep-alives of the peer (rport `Blocked` after about 15-20 s;
the VN2VN beacon interval is 8 s, so this looks like two missed beacons plus
jitter). That is slower than a real FC link, where the loss of signal is
reported at once, and similar to the 15 s of iSCSI with NOP-Out 5/5/5. An
initiator-side cut is seen immediately as carrier loss.

`dev_loss_tmo`: scenario 20 (variant `pr1`, both paths cut 180 s) shows the
removal: rports `Blocked -> Not Present` 82 s after they were blocked (+116 s
and +121 s after capture start, i.e. about 96 s and 101 s after the cut),
multipath `path sdb: gone` / `sda: gone`, `/sys/block/sd*` empty, the map
stays (`dead`), queueing ends and `vgs` returns. When the links come back, the
rports and the `sd` devices are discovered again by themselves (new rport,
new `sd` entries) and multipath adds them without help. Unlike iSCSI, path
devices are therefore removed after `dev_loss_tmo`.

### Pitfalls found (FCoE)

- `fcoemon` (`fcoe-utils.service`, Debian 1.0.34) reads `MODE="vn2vn"` but
  creates the controllers in Fabric mode; they stay `Offline` (no FCF). Also
  `fcoeadm -m vn2vn -c ethX` with `fcoemon` running ends `Offline`. Writing
  the NIC name to `/sys/module/libfcoe/parameters/create_vn2vn` (or setting
  `mode` to `VN2VN` while `enabled` is 0) gives `Online` ports at once.
  `fcoemon` (and `fcoemon.socket`) are therefore masked and the lab's
  `lab-fcoe-vn2vn.service` creates the ports from the same cfg files. This is
  a deviation from "enable the `fcoe` service". `fcoeadm` does not work
  without `fcoemon`; use the sysfs files.
- The Debian unit `fcoe-utils.service` passes `--syslog=$SYSLOG`, a variable
  `/etc/fcoe/config` does not define.
- `targetcli` only lists `/tcm_fc` once the FCoE ports exist; `modprobe tcm_fc`
  alone creates no `/sys/kernel/config/target/fc`.
- `lldpad` is pulled in by `fcoe-utils`; it is disabled (no DCB needed).
- `apt` on the node may hold the dpkg lock after a boot (unattended
  upgrades): the scripts use `-o DPkg::Lock::Timeout=300`.
- With the first version of the unit (no ordering against `pve-guests`), the
  FCoE ports were destroyed at shutdown while VM 100 still ran, and the node's
  shutdown hung in `pve-guests.service` on the queueing map for minutes.
  `Before=pve-storage.target pve-guests.service` fixes the order.
- `multipath -f` on a map that is already gone fails: `transport-quiesce.sh`
  checks `/dev/mapper/<map>` first.
- The networks are redefined with their old `<uuid>` (`net-define` of the same
  name without it fails).
- `virsh net-destroy` of a network with running guests is still not an
  option (README above), so MTU changes need both VMs off.

## Pitfalls found while building the lab

- `virt-install --boot uefi` is required: with BIOS the Debian cloud image
  reboot-loops in GRUB (both VMs). `grub-efi-amd64` is installed before the
  full-upgrade, which would otherwise pull `grub-pc` and fail.
- `/etc/network/interfaces` is overwritten by the `proxmox-ve` install and
  by cloud-init/netplan: it is written after installing `proxmox-ve`, with
  cloud-init network config disabled (`network: {config: disabled}`) and
  `netplan.io` purged, `systemd-networkd` and `systemd-resolved` disabled.
  Phase 3 of `guest/pve-install.sh` fails if the file was rewritten again.
- `/etc/resolv.conf` is a static file (`dns-nameservers` needs resolvconf).
- NIC names `mgmt0`, `sana0`, `sanb0` are pinned by MAC in
  `/etc/systemd/network/10-*.link`.
- The PVE hostname must resolve to the mgmt IP (`/etc/hosts`, not 127.0.1.1).
- LIO: remove the default `0.0.0.0:3260` portal, otherwise both SAN portals
  and the mgmt network would answer.
- PVE's `global_filter` hides `/dev/sd*`; without it LVM sees the PV on
  every path.
- Do not run `vgs`/`pvs`/`lvs` on the node while a path cut is in
  progress: they hang with all paths down.
- The host login shell may be zsh: it does not word-split `$VARS`. The scripts
  are bash and use arrays.
- Bridge names are limited to 15 characters.
- The Proxmox archive keyring is fetched over HTTPS; no checksum is verified
  (the Proxmox wiki lists none).
- `proxmox-ve` leaves `/etc/network/interfaces.new`; `pvenetcommit.service`
  moves it over `interfaces` at the next boot, which replaced the static
  vmbr0 config and left the node without network. `guest/pve-install.sh`
  removes `interfaces.new` after writing the file.
- The PVE `global_filter` only hides zd*, rbd* and nbd*, not sd*:
  `guest/storage-setup.sh` rewrites that line in place (a second line only
  gives "duplicate config value" warnings).
- `[][.]` is not a valid sed bracket expression (`[.` opens a collating
  symbol); the iscsid.conf editing uses awk now.
- `/dev/mapper/mpatha` appears a moment after `multipathd` reports the map:
  the script waits for it (`udevadm settle`).
- A failed `50-test-vm.sh` (for example missing storage) used to leave a
  half-built VM 100 that the rerun only "started"; it is now rebuilt unless
  its cloud-init drive (`ide2`, set last) exists.
- Foreground tool timeouts: `30-pve-node.sh` needs about 10 minutes, run it
  detached; killing it between phases is safe to rerun (a rerun repeats the
  phases when `/root/interfaces.good` is missing).
- If the node is unreachable after phase 2, use `virsh console <pve vm>`
  (login `root`, `PVE_ROOT_PASSWORD`) to look at `ip -br a` and
  `/etc/network/interfaces`.
- `pve-san-capture` used to panic on VMs without `tags` (`harvest.rs`, JSON
  map index); the lab VM 100 has no tag set now, check you use a build with
  that fix.

## Second instance

Two instances coexist when `PREFIX`, `VM_PREFIX`, the bridge names, the
subnets and `MAC_INSTANCE` differ. `lab.pvesan2.conf.example` is a complete
example (`pvesan2`, VMs `ps2-san-target` / `ps2-pve-node`, 192.168.151.0/24,
10.151.1.0/24, 10.151.2.0/24, MAC byte `16`):

```sh
export LAB_CONF=$PWD/lab.pvesan2.conf.example
./00-prepare.sh && ./10-networks.sh && ./20-san-target.sh   # ... and so on
```

`10-networks.sh` aborts if a foreign libvirt network already uses a
bridge or subnet. The lab dir (ssh key, known_hosts, seeds, captures) is per
instance: `/var/tmp/${PREFIX}-lab`.

### Timings of a fresh second instance (validation run)

Validated on 2026-12-07 by building `pvesan2` from nothing with the scripts
alone (no manual step), running scenario 1 and tearing it down again. The
host had the Debian image cached and a warm cargo target dir:

| step | time |
|------|------|
| `00-prepare.sh` | 1 s (image cached) |
| `10-networks.sh` | 1 s |
| `20-san-target.sh` | 52 s |
| `30-pve-node.sh` | 8.6 min (phase 1 about 3 min, phase 2 about 5 min, plus reboots) |
| `40-storage.sh` | 3 s |
| `50-test-vm.sh` | 31 s |
| `60-tools.sh` | 6 s (warm), a cold musl build takes minutes |
| `run-scenario.sh 1` | 113 s (leak check passed, stopped when settled) |
| `set-lun-vendor.sh` | 47 s per direction (earlier validation run) |
| `teardown.sh --yes --purge-labdir` | 3 s |

## Stopping and starting

Shut down the PVE node first and the target last; start them in the
reverse order. If the target goes down first, the node's shutdown waits
on the dead storage (`queue_if_no_path`) until queueing ends:

```sh
virsh -c qemu:///system shutdown pve-node     # wait until "shut off"
virsh -c qemu:///system shutdown san-target
virsh -c qemu:///system start san-target      # later: target first
virsh -c qemu:///system start pve-node        # VM 100 starts on boot (onboot 1)
```

## Teardown

```sh
./teardown.sh                 # dry run: lists what would be removed
./teardown.sh --yes           # removes the instance's domains, volumes, networks
./teardown.sh --yes --purge-labdir   # also the lab dir (captures!)
```

Only the names derived from the loaded configuration are touched, a domain is
only removed if it is attached to this instance's mgmt network, and the
script refuses to run with an empty `PREFIX`. Copy the captures first.

## Versions seen in the original lab

| component | version |
|-----------|---------|
| Proxmox VE | 9.3.1 (`proxmox-ve` 9.3.0), kernel 7.0.14-32-pve |
| qemu-server | 9.2.24 |
| multipath-tools | 0.11.1-2 |
| lvm2 | 2.03.31-2+pmx1 |
| open-iscsi | 2.1.11-1+deb13u2 |
| san-target | Debian 13, kernel 6.12.121+deb13, targetcli-fb 2.1.53 |
| fcoe-utils (both VMs, FCoE transport) | 1.0.34-6, lldpad 1.1.1 (unused) |
| host | libvirt 12.9.0, virt-install 5.1.0 |

## Files

| file | purpose |
|------|---------|
| `lab.conf`, `lab.pvesan2.conf.example` | all parameters (`SAN_TRANSPORT`, `SAN_MTU`), second-instance example |
| `lib.sh` | shared helpers (sourced) |
| `00-prepare.sh` ... `60-tools.sh` | build steps |
| `lssh`, `run-scenario.sh`, `set-lun-vendor.sh`, `teardown.sh` | operation |
| `switch-transport.sh` | switch a built lab between iSCSI and FCoE |
| `mpconf/*.conf` | multipath.conf variants |
| `cloud-init/`, `net/` | templates (`envsubst`) for seeds and libvirt networks |
| `guest/*.sh` | scripts piped into the VMs over ssh (several can be chained, `storage-setup*.sh` + `storage-common.sh`; `fcoe-vn2vn.sh`, `san-mtu.sh`, `target-fcoe.sh`, `transport-*.sh` for FCoE and switching) |
