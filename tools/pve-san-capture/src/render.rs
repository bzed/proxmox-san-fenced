//! Turns the raw output of a probe into the files that are written for it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::probe::ProbeOutput;
use crate::sources::{Layout, Source};

/// Files to write for `output`, with paths relative to the phase directory.
///
/// Sampling uses only the first file's content, see `capture`.
pub(crate) fn render(
    source: &Source,
    output: &ProbeOutput,
    sys_root: &Path,
) -> Vec<(PathBuf, Vec<u8>)> {
    let main = PathBuf::from(format!("{}.{}", source.name, source.ext));
    match (output, source.layout) {
        (ProbeOutput::Command { stdout, stderr, .. }, _) => {
            let mut files = vec![(main, stdout.clone())];
            if !stderr.is_empty() {
                files.push((
                    PathBuf::from(format!("{}.stderr", source.name)),
                    stderr.clone(),
                ));
            }
            files
        }
        (ProbeOutput::Files(files), Layout::SingleFile) => files
            .iter()
            .find_map(|(_, content)| content.as_ref().ok())
            .map(|content| vec![(main, content.clone())])
            .unwrap_or_default(),
        (ProbeOutput::Files(files), Layout::SysTree) => files
            .iter()
            .filter_map(|(path, content)| {
                let rel = path.strip_prefix(sys_root).unwrap_or(path);
                let rel = Path::new("sys").join(rel.to_string_lossy().trim_start_matches('/'));
                match content {
                    Ok(content) => Some((rel, content.clone())),
                    // `slaves/` entries are symlinks to directories: only the name matters.
                    Err(_) if path.components().any(|c| c.as_os_str() == "slaves") => {
                        Some((rel, Vec::new()))
                    }
                    Err(_) => None,
                }
            })
            .collect(),
        (ProbeOutput::Files(files), Layout::PathValues) => {
            let mut text = String::new();
            for (path, content) in files {
                let value = match content {
                    Ok(content) => String::from_utf8_lossy(content).trim().to_string(),
                    Err(e) => format!("ERROR {e}"),
                };
                let _ = writeln!(text, "{} {value}", path.display());
            }
            vec![(main, text.into_bytes())]
        }
    }
}
