//! Status reporting module for pve-san-fenced daemon.
//!
//! Provides a thread-safe `StatusTracker` to track daemon warnings, errors,
//! and critical fencing decisions, formatting them in a Nagios-compatible format.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// Nagios-compatible status levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusLevel {
    /// Service is operating normally
    Ok,
    /// Warning condition detected
    Warning,
    /// Critical failure or fencing decision reached
    Critical,
}

impl fmt::Display for StatusLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StatusLevel::Ok => write!(f, "OK"),
            StatusLevel::Warning => write!(f, "WARNING"),
            StatusLevel::Critical => write!(f, "CRITICAL"),
        }
    }
}

/// Thread-safe tracker to manage and report daemon status
pub struct StatusTracker {
    status_file: RwLock<Option<String>>,
    active_issues: RwLock<HashMap<String, (StatusLevel, String)>>,
    poll_interval_secs: RwLock<Option<u64>>,
    last_write_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for StatusTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl StatusTracker {
    /// Create a new `StatusTracker` with no status file configured.
    pub fn new() -> Self {
        Self {
            status_file: RwLock::new(None),
            active_issues: RwLock::new(HashMap::new()),
            poll_interval_secs: RwLock::new(None),
            last_write_thread: Mutex::new(None),
        }
    }

    /// Set the destination path for the status file.
    pub fn set_status_file(&self, path: Option<String>) {
        let mut guard = self.status_file.write().unwrap();
        *guard = path;
    }

    /// Retrieve the currently configured status file path.
    pub fn status_file(&self) -> Option<String> {
        self.status_file.read().unwrap().clone()
    }

    /// Store the daemon's poll interval in seconds.
    ///
    /// It is embedded into every status file write so that querying processes
    /// (e.g. `pve-san-fenced --status`) can derive the outdated-file threshold
    /// from the daemon's configuration instead of their own arguments.
    pub fn set_poll_interval(&self, poll_interval_secs: u64) {
        *self.poll_interval_secs.write().unwrap() = Some(poll_interval_secs);
    }

    /// Returns the stored poll interval in seconds, if set.
    pub fn poll_interval(&self) -> Option<u64> {
        *self.poll_interval_secs.read().unwrap()
    }

    /// Extracts the poll interval (in seconds) from a status file content line
    /// previously written by [`Self::write_status_file`].
    pub fn parse_poll_interval(content: &str) -> Option<u64> {
        let start = content.find("(poll_interval=")? + "(poll_interval=".len();
        let rest = &content[start..];
        let end = rest.find('s')?;
        rest[..end].parse::<u64>().ok()
    }

    /// Record an active issue with a specific severity level.
    pub fn set_issue(&self, key: &str, level: StatusLevel, message: String) {
        {
            let mut guard = self.active_issues.write().unwrap();
            guard.insert(key.to_string(), (level, message));
        }
        self.write_status_file();
    }

    /// Clear a previously recorded issue.
    pub fn clear_issue(&self, key: &str) {
        let changed = {
            let mut guard = self.active_issues.write().unwrap();
            guard.remove(key).is_some()
        };
        if changed {
            self.write_status_file();
        }
    }

    /// Clear all active issues matching a given prefix.
    pub fn clear_issues_with_prefix(&self, prefix: &str) {
        let changed = {
            let mut guard = self.active_issues.write().unwrap();
            let before = guard.len();
            guard.retain(|key, _| !key.starts_with(prefix));
            guard.len() != before
        };
        if changed {
            self.write_status_file();
        }
    }

    /// Touch the status file, forcing a rewrite to update its modification time.
    pub fn touch(&self) {
        self.write_status_file();
    }

    /// Wait for any pending status file writes to complete.
    pub fn flush(&self) {
        let mut guard = self.last_write_thread.lock().unwrap();
        if let Some(handle) = guard.take() {
            let _ = handle.join();
        }
    }

    /// Write the aggregated status line to the status file.
    fn write_status_file(&self) {
        let file_path_guard = self.status_file.read().unwrap();
        let file_path = match &*file_path_guard {
            Some(path) => path.clone(),
            None => return,
        };

        let issues = self.active_issues.read().unwrap();
        let (level, message) = if issues.is_empty() {
            (StatusLevel::Ok, "Daemon is running normally".to_string())
        } else {
            let max_level = issues
                .values()
                .map(|(lvl, _)| *lvl)
                .max()
                .unwrap_or(StatusLevel::Ok);

            let mut msgs: Vec<&str> = issues
                .values()
                .filter(|(lvl, _)| *lvl == max_level)
                .map(|(_, msg)| msg.as_str())
                .collect();
            msgs.sort();

            let msgs_owned: Vec<String> = msgs.into_iter().map(|s| s.to_string()).collect();
            (max_level, msgs_owned.join("; "))
        };
        let poll_interval = self.poll_interval();

        let mut guard = self.last_write_thread.lock().unwrap();
        // Join the previous write thread before starting a new one to ensure
        // writes are serialized and the final file content reflects the latest
        // status update.
        if let Some(prev_handle) = guard.take() {
            let _ = prev_handle.join();
        }

        let handle = std::thread::spawn(move || {
            let mut content = format!("{level} - {message}");
            if let Some(interval) = poll_interval {
                content.push_str(&format!(" (poll_interval={interval}s)"));
            }
            content.push('\n');

            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            let temp_file = format!("{}.tmp.{}.{}", file_path, std::process::id(), id);
            if let Err(e) = fs::write(&temp_file, content) {
                log::error!("Failed to write temporary status file '{temp_file}': {e}");
                return;
            }
            if let Err(e) = fs::rename(&temp_file, &file_path) {
                log::error!(
                    "Failed to rename temporary status file '{temp_file}' to '{file_path}': {e}"
                );
                let _ = fs::remove_file(&temp_file);
            }
        });

        *guard = Some(handle);
    }
}

static TRACKER: OnceLock<Arc<StatusTracker>> = OnceLock::new();

/// Retrieve the global instance of the `StatusTracker`.
pub fn get_status_tracker() -> &'static Arc<StatusTracker> {
    TRACKER.get_or_init(|| Arc::new(StatusTracker::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn test_status_tracker_basic() {
        let tracker = StatusTracker::new();

        // Before status file is configured, operations should not panic or fail
        tracker.set_issue(
            "issue1",
            StatusLevel::Warning,
            "Warning message".to_string(),
        );
        tracker.clear_issue("issue1");

        // Now configure a temp file
        let pid = std::process::id();
        let temp_dir = env::temp_dir().join(format!("status-test-{pid}"));
        fs::create_dir_all(&temp_dir).unwrap();
        let status_file_path = temp_dir.join("pve-san-fenced.status");

        let wait_for_content = |path: &std::path::Path, expected: &str| {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if let Ok(content) = fs::read_to_string(path) {
                    if content == expected {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let actual = fs::read_to_string(path).unwrap_or_default();
            assert_eq!(actual, expected);
        };

        tracker.set_status_file(Some(status_file_path.to_str().unwrap().to_string()));
        tracker.touch();

        // Initial state should be OK
        wait_for_content(&status_file_path, "OK - Daemon is running normally\n");

        // Set a warning issue
        tracker.set_issue(
            "test_warn",
            StatusLevel::Warning,
            "First warning".to_string(),
        );
        wait_for_content(&status_file_path, "WARNING - First warning\n");

        // Set another warning issue
        tracker.set_issue(
            "another_warn",
            StatusLevel::Warning,
            "Second warning".to_string(),
        );
        // Since we sort the messages, it should be "First warning; Second warning"
        wait_for_content(
            &status_file_path,
            "WARNING - First warning; Second warning\n",
        );

        // Set a critical issue
        tracker.set_issue(
            "critical_fail",
            StatusLevel::Critical,
            "Critical error occurred".to_string(),
        );
        wait_for_content(&status_file_path, "CRITICAL - Critical error occurred\n");

        // Clear critical issue, should go back to WARNING
        tracker.clear_issue("critical_fail");
        wait_for_content(
            &status_file_path,
            "WARNING - First warning; Second warning\n",
        );

        // Clear prefix warnings
        tracker.clear_issues_with_prefix("test_");
        wait_for_content(&status_file_path, "WARNING - Second warning\n");

        // Clear remaining
        tracker.clear_issue("another_warn");
        wait_for_content(&status_file_path, "OK - Daemon is running normally\n");

        // Clean up
        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_status_file_contains_poll_interval() {
        let temp_dir_path =
            env::temp_dir().join(format!("status-test-interval-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir_path);
        fs::create_dir_all(&temp_dir_path).unwrap();
        let status_file_path = temp_dir_path.join("pve-san-fenced.status");

        let tracker = StatusTracker::new();
        tracker.set_status_file(Some(status_file_path.to_str().unwrap().to_string()));
        tracker.set_poll_interval(60);
        tracker.touch();

        let start = std::time::Instant::now();
        let mut content = String::new();
        while start.elapsed() < Duration::from_secs(2) {
            content = fs::read_to_string(&status_file_path).unwrap_or_default();
            if content.contains("poll_interval=60s") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            content,
            "OK - Daemon is running normally (poll_interval=60s)
"
        );
        assert_eq!(StatusTracker::parse_poll_interval(&content), Some(60));

        fs::remove_dir_all(&temp_dir_path).ok();
    }

    #[test]
    fn test_parse_poll_interval() {
        assert_eq!(
            StatusTracker::parse_poll_interval(
                "OK - Daemon is running normally (poll_interval=5s)
"
            ),
            Some(5)
        );
        assert_eq!(
            StatusTracker::parse_poll_interval(
                "WARNING - x (poll_interval=60s)
"
            ),
            Some(60)
        );
        assert_eq!(
            StatusTracker::parse_poll_interval(
                "OK - no interval here
"
            ),
            None
        );
        assert_eq!(StatusTracker::parse_poll_interval(""), None);
    }
}
