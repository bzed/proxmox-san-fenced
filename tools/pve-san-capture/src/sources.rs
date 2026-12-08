//! Definitions of everything the tool records.
//!
//! Nothing here reads the clock: callers pass elapsed times and timestamps.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli::Cli;
use crate::probe::ProbeSpec;

/// How the result of a source is written to disk.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Layout {
    /// `<name>.<ext>`, plus `<name>.stderr` for a command with stderr output.
    SingleFile,
    /// Every file below `<phase>/sys/`, mirroring its path relative to `--sys-root`.
    /// Entries that cannot be read (directory symlinks in `slaves/`) become empty files.
    SysTree,
    /// One text file with a `path value` line per file read.
    PathValues,
}

/// One thing to record.
#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) name: String,
    pub(crate) ext: &'static str,
    pub(crate) spec: ProbeSpec,
    pub(crate) layout: Layout,
}

fn command(name: &str, ext: &'static str, program: &str, args: &[&str]) -> Source {
    Source {
        name: name.to_string(),
        ext,
        spec: ProbeSpec::Command {
            program: program.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
        },
        layout: Layout::SingleFile,
    }
}

fn mpath(cli: &Cli, name: &str, ext: &'static str, query: &str) -> Source {
    command(
        name,
        ext,
        &cli.mpath_query_command,
        &["--socket", &cli.socket, "--command", query],
    )
}

fn pvesh(cli: &Cli, name: &str, api_path: &str) -> Source {
    command(
        name,
        "json",
        &cli.pvesh_command,
        &["get", api_path, "--output-format", "json"],
    )
}

fn read_files(name: &str, ext: &'static str, layout: Layout, files: Vec<PathBuf>) -> Source {
    Source {
        name: name.to_string(),
        ext,
        spec: ProbeSpec::ReadFiles(files),
        layout,
    }
}

/// Sorted paths of the entries of `dir` whose name starts with `prefix`.
fn list_dir(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    entries
}

/// Existing `<sys>/<group>/<prefix>*/<sub>/<file>` paths, e.g. the FC port states.
fn sys_files(sys: &Path, group: &str, prefix: &str, sub: &str, files: &[&str]) -> Vec<PathBuf> {
    list_dir(&sys.join(group), prefix)
        .into_iter()
        .flat_map(|dir| files.iter().map(move |file| dir.join(sub).join(file)))
        .filter(|path| path.exists())
        .collect()
}

fn fc_state_files(sys: &Path) -> Vec<PathBuf> {
    let mut files = sys_files(sys, "class/fc_host", "host", "", &["port_state"]);
    files.extend(sys_files(
        sys,
        "class/fc_remote_ports",
        "rport-",
        "",
        &["port_state"],
    ));
    files
}

/// `(vmid, pid)` from the `<vmid>.pid` files of the QEMU PID directory.
pub(crate) fn read_qemu_pids(pid_dir: &Path) -> Vec<(u64, i32)> {
    let mut pids: Vec<(u64, i32)> = list_dir(pid_dir, "")
        .into_iter()
        .filter_map(|path| {
            let vmid = path
                .file_name()?
                .to_str()?
                .strip_suffix(".pid")?
                .parse()
                .ok()?;
            let pid = std::fs::read_to_string(&path).ok()?.trim().parse().ok()?;
            Some((vmid, pid))
        })
        .collect();
    pids.sort_unstable();
    pids
}

const VGS_PVESTATD_ARGS: [&str; 8] = [
    "--separator",
    ":",
    "--noheadings",
    "--units",
    "b",
    "--unbuffered",
    "--nosuffix",
    "--options",
];

fn vgs_pvestatd(cli: &Cli) -> Source {
    let mut args = VGS_PVESTATD_ARGS.to_vec();
    args.push("vg_name,vg_size,vg_free,lv_count");
    command("vgs_pvestatd", "txt", &cli.vgs_command, &args)
}

fn vgs_json(cli: &Cli) -> Source {
    command(
        "vgs_json",
        "json",
        &cli.vgs_command,
        &["--reportformat", "json"],
    )
}

/// Everything recorded at the start of a run and again at its end.
pub(crate) fn baseline_sources(cli: &Cli, vmids: &[u64]) -> Vec<Source> {
    let sys = &cli.sys_root;
    let node = &cli.node_name;
    let mut sources = vec![
        mpath(cli, "show_config_local", "txt", "show config local"),
        mpath(cli, "show_maps_json", "json", "show maps json"),
        mpath(cli, "show_topology", "txt", "show topology"),
        mpath(cli, "show_status", "txt", "show status"),
        read_files(
            "multipath_conf",
            "conf",
            Layout::SingleFile,
            vec![PathBuf::from("/etc/multipath.conf")],
        ),
    ];
    for path in list_dir(Path::new("/etc/multipath/conf.d"), "") {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let name = format!("multipath_conf_d_{file}");
        sources.push(read_files(&name, "conf", Layout::SingleFile, vec![path]));
    }

    let mut tree = sys_files(
        sys,
        "class/fc_host",
        "host",
        "",
        &["port_state", "port_name", "node_name", "speed"],
    );
    tree.extend(sys_files(
        sys,
        "class/fc_remote_ports",
        "rport-",
        "",
        &[
            "port_state",
            "dev_loss_tmo",
            "fast_io_fail_tmo",
            "port_name",
            "node_name",
            "roles",
        ],
    ));
    tree.extend(sys_files(
        sys,
        "block",
        "sd",
        "device",
        &["state", "timeout", "vendor", "model", "rev"],
    ));
    tree.extend(sys_files(sys, "block", "dm-", "dm", &["name", "uuid"]));
    for dm in list_dir(&sys.join("block"), "dm-") {
        tree.extend(list_dir(&dm.join("slaves"), ""));
    }
    sources.push(read_files("sys", "txt", Layout::SysTree, tree));

    sources.push(pvesh(cli, "pvesh_nodes", "/nodes"));
    sources.push(pvesh(cli, "pvesh_qemu", &format!("/nodes/{node}/qemu")));
    sources.push(pvesh(cli, "pvesh_storage", "/storage"));
    sources.push(read_files(
        "storage_cfg",
        "conf",
        Layout::SingleFile,
        vec![PathBuf::from("/etc/pve/storage.cfg")],
    ));
    for vmid in vmids {
        sources.push(pvesh(
            cli,
            &format!("pvesh_config_{vmid}"),
            &format!("/nodes/{node}/qemu/{vmid}/config"),
        ));
    }
    sources.push(command(
        "pve_san_query",
        "json",
        &cli.pve_san_query_command,
        &["--node", node],
    ));

    for (vmid, pid) in read_qemu_pids(&cli.qemu_pid_dir) {
        let pid_file = cli.qemu_pid_dir.join(format!("{vmid}.pid"));
        sources.push(read_files(
            &format!("qemu_{vmid}_pid"),
            "txt",
            Layout::SingleFile,
            vec![pid_file],
        ));
        for file in ["cmdline", "stat", "status"] {
            let path = cli.proc_root.join(pid.to_string()).join(file);
            sources.push(read_files(
                &format!("qemu_{vmid}_{file}"),
                "txt",
                Layout::SingleFile,
                vec![path],
            ));
        }
    }

    sources.push(vgs_pvestatd(cli));
    sources.push(vgs_json(cli));
    sources.push(command(
        "lvs_json",
        "json",
        &cli.lvs_command,
        &["--reportformat", "json", "-o", "lv_name,vg_name,devices"],
    ));
    sources.push(command("uname", "txt", "uname", &["-r"]));
    sources.push(command(
        "versions",
        "txt",
        "dpkg-query",
        &[
            "-W",
            "-f",
            "${Package} ${Version}\n",
            "multipath-tools",
            "lvm2",
            "pve-manager",
            "qemu-server",
        ],
    ));
    sources
}

/// Sampled every `--interval`: maps, FC port states and the QEMU processes.
pub(crate) fn fast_sources(cli: &Cli, pids: &[i32]) -> Vec<Source> {
    let mut sources = vec![
        mpath(cli, "show_maps_json", "json", "show maps json"),
        read_files(
            "fc_port_state",
            "txt",
            Layout::PathValues,
            fc_state_files(&cli.sys_root),
        ),
    ];
    for pid in pids {
        let stat = cli.proc_root.join(pid.to_string()).join("stat");
        sources.push(read_files(
            &format!("proc_stat_{pid}"),
            "txt",
            Layout::SingleFile,
            vec![stat],
        ));
    }
    sources
}

/// Sampled every `--slow-interval`: LVM, pvesh, SCSI states and the PID directory.
pub(crate) fn slow_sources(cli: &Cli) -> Vec<Source> {
    let sys = &cli.sys_root;
    let pid_files = list_dir(&cli.qemu_pid_dir, "")
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "pid"))
        .collect();
    vec![
        vgs_pvestatd(cli),
        vgs_json(cli),
        pvesh(cli, "pvesh_qemu", &format!("/nodes/{}/qemu", cli.node_name)),
        read_files(
            "sd_state",
            "txt",
            Layout::PathValues,
            sys_files(sys, "block", "sd", "device", &["state"]),
        ),
        read_files(
            "dm_list",
            "txt",
            Layout::PathValues,
            sys_files(sys, "block", "dm-", "dm", &["name"]),
        ),
        read_files("qemu_pid_dir", "txt", Layout::PathValues, pid_files),
    ]
}

/// `journalctl` output for the whole run, one source per unit.
pub(crate) fn journal_sources(cli: &Cli, since: SystemTime, until: SystemTime) -> Vec<Source> {
    let stamp = |time: SystemTime| {
        humantime::format_rfc3339_seconds(time)
            .to_string()
            .replace('T', " ")
            .replace('Z', " UTC")
    };
    let (since, until) = (stamp(since), stamp(until));
    let selections: [(&str, &[&str]); 7] = [
        ("kernel", &["-k"]),
        ("multipathd", &["-u", "multipathd"]),
        ("pvestatd", &["-u", "pvestatd"]),
        ("pve-ha-lrm", &["-u", "pve-ha-lrm"]),
        ("pve-ha-crm", &["-u", "pve-ha-crm"]),
        ("pvedaemon", &["-u", "pvedaemon"]),
        ("qemu-slice", &["_SYSTEMD_SLICE=qemu.slice"]),
    ];
    selections
        .into_iter()
        .map(|(name, selection)| {
            let mut args = vec![
                "-o",
                "short-iso-precise",
                "--no-pager",
                "--since",
                &since,
                "--until",
                &until,
            ];
            args.extend_from_slice(selection);
            command(name, "log", &cli.journalctl_command, &args)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;

    use super::*;
    use crate::cli::Cli;
    use crate::probe::ProbeSpec;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("psrc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn baseline_sources_cover_spec() {
        let sys = temp("sys");
        std::fs::create_dir_all(sys.join("class/fc_host/host1")).unwrap();
        std::fs::write(sys.join("class/fc_host/host1/port_state"), "Online\n").unwrap();
        std::fs::create_dir_all(sys.join("class/fc_remote_ports/rport-1:0-0")).unwrap();
        std::fs::write(
            sys.join("class/fc_remote_ports/rport-1:0-0/dev_loss_tmo"),
            "30\n",
        )
        .unwrap();
        let cli = Cli::try_parse_from([
            "pve-san-capture",
            "--scenario",
            "s",
            "--sys-root",
            sys.to_str().unwrap(),
            "--socket",
            "@/test/sock",
        ])
        .unwrap();

        let sources = baseline_sources(&cli, &[104]);

        let tree = sources
            .iter()
            .find(|s| matches!(s.layout, Layout::SysTree))
            .unwrap();
        let ProbeSpec::ReadFiles(files) = &tree.spec else {
            panic!("sys tree must read files");
        };
        assert_eq!(
            files,
            &vec![
                sys.join("class/fc_host/host1/port_state"),
                sys.join("class/fc_remote_ports/rport-1:0-0/dev_loss_tmo"),
            ]
        );
        let maps = sources.iter().find(|s| s.name == "show_maps_json").unwrap();
        let ProbeSpec::Command { program, args } = &maps.spec else {
            panic!("maps must be a command");
        };
        assert_eq!(program, "mpath-query");
        assert_eq!(
            args,
            &["--socket", "@/test/sock", "--command", "show maps json"]
        );
        assert!(sources.iter().any(|s| s.name == "pvesh_config_104"));
        std::fs::remove_dir_all(&sys).unwrap();
    }

    #[test]
    fn qemu_pids_are_read() {
        let dir = temp("pids");
        std::fs::write(dir.join("104.pid"), "1234\n").unwrap();
        std::fs::write(dir.join("foo.txt"), "x").unwrap();
        assert_eq!(read_qemu_pids(&dir), vec![(104, 1234)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
