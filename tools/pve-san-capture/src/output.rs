//! The run directory: every byte written goes through the anonymizer.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;

use libsan_anonymize::Anonymizer;

/// `<output-dir>/<UTC timestamp>-<scenario>/`
pub(crate) struct RunDir {
    root: PathBuf,
}

impl RunDir {
    /// Create the directory; fails if it already exists.
    pub(crate) fn create(output_dir: &Path, scenario: &str, now: SystemTime) -> io::Result<RunDir> {
        let stamp = humantime::format_rfc3339_seconds(now)
            .to_string()
            .replace(['-', ':'], "");
        let root = output_dir.join(format!("{stamp}-{scenario}"));
        fs::create_dir_all(output_dir)?;
        fs::create_dir(&root)?;
        Ok(RunDir { root })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Anonymize `data` and write it to `rel` below the run directory.
    pub(crate) fn write(&self, anon: &mut Anonymizer, rel: &Path, data: &[u8]) -> io::Result<()> {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, anon.anonymize(data))
    }

    /// Append `record` as one anonymized JSON line to `file`.
    pub(crate) fn append_jsonl<T: Serialize>(
        &self,
        anon: &mut Anonymizer,
        file: &str,
        record: &T,
    ) -> io::Result<()> {
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join(file))?
            .write_all(&anon.anonymize(&line))
    }

    /// `samples/{source}/{seq:06}-{t_ms:09}.{ext}`
    pub(crate) fn sample_path(source: &str, seq: u64, t_ms: u64, ext: &str) -> PathBuf {
        PathBuf::from(format!("samples/{source}/{seq:06}-{t_ms:09}.{ext}"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use libsan_anonymize::{Anonymizer, ValueKind};

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn run_dir_name_and_collision() {
        let tmp = temp("rundir");
        let now = UNIX_EPOCH + Duration::from_secs(1_761_127_200);
        let run = RunDir::create(&tmp, "all-fc", now).unwrap();
        assert_eq!(run.root(), tmp.join("20251022T100000Z-all-fc"));
        assert!(RunDir::create(&tmp, "all-fc", now).is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn write_anonymizes() {
        let tmp = temp("write");
        let run = RunDir::create(&tmp, "s", UNIX_EPOCH).unwrap();
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Wwid, "368caaaaaaaaae2069fb9e3e1000001c4");
        run.write(
            &mut anon,
            Path::new("baseline/x.txt"),
            b"id 368caaaaaaaaae2069fb9e3e1000001c4\n",
        )
        .unwrap();
        run.append_jsonl(
            &mut anon,
            "events.jsonl",
            &"368caaaaaaaaae2069fb9e3e1000001c4",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(run.root().join("baseline/x.txt")).unwrap(),
            "id 360000000000000000000000000000001\n"
        );
        assert_eq!(
            std::fs::read_to_string(run.root().join("events.jsonl")).unwrap(),
            "\"360000000000000000000000000000001\"\n"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sample_path_format() {
        assert_eq!(
            RunDir::sample_path("show_maps_json", 7, 1234, "json"),
            PathBuf::from("samples/show_maps_json/000007-000001234.json")
        );
    }
}
