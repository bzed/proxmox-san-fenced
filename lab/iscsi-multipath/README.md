# iSCSI dual-path lab

A reproducible libvirt lab that stands in for an FC SAN, to record
`pve-san-capture` test data for the VM-level fencing work (see
`docs/superpowers/specs/2026-10-22-vm-level-fencing-design.md`, section
"Required test data"): failure sequences with the recommended multipath
configuration, `no_path_retry queue`, `fail` and unset, `features
"1 queue_if_no_path"`, `queue_without_daemon`, including the kill of the
QEMU process, from a real Proxmox VE node with real dm-multipath.

Everything is scripted: `00-` to `60-` build the lab from nothing, a second
independent instance can run next to the first one (different `PREFIX`).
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
./40-storage.sh     # iSCSI sessions, multipath, VG, PVE storage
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
./run-scenario.sh <1-21>
```

The driver runs on the host: it brings all links up, installs the
multipath variant (`cp /root/mpconf/<variant>.conf /etc/multipath.conf` plus
`multipathd reconfigure`), waits for 2 active paths and a running VM 100,
starts `pve-san-capture` on the node (plus a 1 s iSCSI session state log), cuts
and restores paths at fixed times, waits for the capture to stop (SIGINT after
a timeout), brings the links up again and fetches the capture directory to
`<lab dir>/captures/<UTC stamp>-<scenario>/`, with `operator-actions.log`
(host timestamps of every cut), `iscsi-sessions.log` and
`iscsiadm-session-P3.txt` next to the pve-san-capture output. Check
`meta.json` (`leak_check`, `stop_reason`) before copying anything into
`test-data/`; captures are anonymised, never run with `--raw`.

After every scenario that kills the VM (3, 5, 16, 17): restore the paths (the driver
does), let the capture settle, and the next run restarts VM 100 (`qm start`).

Recorded sets go to `test-data/captures/`, one directory per session with a
`README.md` that lists the runs, their timelines and how they cover the
"Required test data" items. `test-data/captures/iscsi-lab-2026-12-07/` is
the first set, `iscsi-lab-2026-12-09/` holds scenarios 16-21.
The files the driver adds (`operator-actions.log`, `iscsi-sessions.log`,
`iscsiadm-session-P3.txt`, `capture-stdout.log`) are not anonymized; they only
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

Scenarios 11-13 compare shorter device timeouts. They set `fast_io_fail_tmo 2`
in the `devices` entry; multipathd applies it to iSCSI as the session
`recovery_tmo`, and ignores `dev_loss_tmo` on iSCSI. They also set the iSCSI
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

The script does what the runbook describes: `qm stop`, `vgchange -an`,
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

- No `fc_host` / `fc_remote_ports` in sysfs: the FC samples of
  `pve-san-capture` (`/sys/class/fc_remote_ports/rport-*/{dev_loss_tmo,
  fast_io_fail_tmo}`, required test data item 1) are empty. The iSCSI
  equivalents (`replacement_timeout`, noop timeouts, session state) are
  recorded by `iscsiadm -m session -P 3` and `iscsi-sessions.log`.
- Timeouts: multipathd applies `fast_io_fail_tmo` to iSCSI as the session
  `recovery_tmo` (iscsid's `replacement_timeout` sets the same value) and
  ignores `dev_loss_tmo` on iSCSI. Together with the NOP-Out timers this
  decides when a path counts as failed (about 15 s with 5/5/5). The path
  devices are never removed (they stay `transport-offline`), so the maps and
  their paths never vanish; only path states change.
- **`vgs` stays blocked longer than on the production SAN.** With queueing
  active, `vgs` blocks until queueing ends or a path returns. The
  production FC installation runs with a low `dev_loss_tmo` and a low
  `no_path_retry`: queueing ends after `no_path_retry × polling_interval`,
  queued I/O fails, and `dev_loss_tmo` removes the path devices. So on a
  default Proxmox VE installation `vgs` returns at some point. The lab
  reproduces the queueing part, but not the device removal.
- No PVE cluster and no HA: the HA journals and cluster data are empty or absent.
- Path devices are `sd*` behind iSCSI sessions; their order (sda/sdb) is not
  stable across boots.
- The link state of the LIO ports is not visible to the initiator. A cut on
  the target side is noticed through NOP-Out timeouts. A cut on the
  initiator side drops the carrier, but in `all-paths-initiator-side` the
  paths were still marked failed only after 15.4 s, as with a target-side cut.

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
| san-target | Debian 13, kernel 6.12, targetcli-fb 2.1.53 |
| host | libvirt 12.9.0, virt-install 5.1.0 |

## Files

| file | purpose |
|------|---------|
| `lab.conf`, `lab.pvesan2.conf.example` | all parameters, second-instance example |
| `lib.sh` | shared helpers (sourced) |
| `00-prepare.sh` ... `60-tools.sh` | build steps |
| `lssh`, `run-scenario.sh`, `set-lun-vendor.sh`, `teardown.sh` | operation |
| `mpconf/*.conf` | multipath.conf variants |
| `cloud-init/`, `net/` | templates (`envsubst`) for seeds and libvirt networks |
| `guest/*.sh` | scripts piped into the VMs over ssh |
