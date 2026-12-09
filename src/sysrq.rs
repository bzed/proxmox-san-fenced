//! The SysRq character validation of the daemon's CLI.
//!
//! The escalation writes the configured characters to `/proc/sysrq-trigger`;
//! the kernel only runs the handlers that `kernel.sysrq` enables (and some
//! characters have no dedicated enable mask at all). The daemon validates the
//! configuration at startup and reports the mismatch as a status warning
//! instead of failing silently when the escalation fires.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program
//! If not, see <https://www.gnu.org/licenses/>.

/// Maps a SysRq character to the kernel `kernel.sysrq` bitmask that enables
/// its handler, following `drivers/tty/sysrq.c` of the Linux kernel.
///
/// Characters with a mask of `0` (`d`, `q`) have no enable mask in the kernel
/// and are only active when `kernel.sysrq` is set to `1` (enable all).
fn sysrq_char_to_bit(c: char) -> Option<i32> {
    match c {
        '0'..='9' => Some(2), // SYSRQ_ENABLE_LOG (loglevel control)
        'k' | 'r' => Some(4), // SYSRQ_ENABLE_KEYBOARD (SAK, unraw)
        'c' | 'l' | 'm' | 'p' | 't' | 'w' | 'z' => Some(8), // SYSRQ_ENABLE_DUMP
        'j' | 's' => Some(16), // SYSRQ_ENABLE_SYNC
        'u' => Some(32),      // SYSRQ_ENABLE_REMOUNT
        'e' | 'f' | 'i' => Some(64), // SYSRQ_ENABLE_SIGNAL
        'b' | 'o' => Some(128), // SYSRQ_ENABLE_BOOT (reboot, poweroff)
        'n' => Some(256),     // SYSRQ_ENABLE_RTNICE
        'd' | 'q' => Some(0), // no enable mask, requires sysrq=1
        _ => None,
    }
}

/// Validates the comma-separated SysRq configuration.
///
/// Every character must be a known SysRq handler; when the kernel's SysRq is
/// not fully enabled, each affected character is reported as a status warning
/// (the daemon keeps running: the escalation may still be wanted, the status
/// file shows the broken configuration). With `PVE_SAN_FENCE_DRY_RUN` set the
/// kernel state is not checked at all.
pub fn validate_sysrq(sysrq_chars: &str) -> Result<(), String> {
    let chars: Vec<char> = sysrq_chars
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .flat_map(str::chars)
        .collect();

    if chars.is_empty() {
        return Err("sysrq-char configuration cannot be empty".to_string());
    }

    for &c in &chars {
        if sysrq_char_to_bit(c).is_none() {
            return Err(format!(
                "Invalid SysRq character '{c}' specified in configuration"
            ));
        }
    }

    if std::env::var("PVE_SAN_FENCE_DRY_RUN").is_ok() {
        return Ok(());
    }

    let sysrq_path = "/proc/sys/kernel/sysrq";
    match std::fs::read_to_string(sysrq_path) {
        Ok(content) => {
            let val_str = content.trim();
            match val_str.parse::<i32>() {
                Ok(val) => {
                    if val == 0 {
                        let msg = format!("SysRq is disabled (value is 0) in {sysrq_path}. Fencing operations will fail!");
                        log::warn!("CRITICAL: {msg}");
                        crate::status::get_status_tracker().set_issue(
                            "sysrq",
                            crate::status::StatusLevel::Warning,
                            msg,
                        );
                    } else if val != 1 {
                        for c in chars {
                            if let Some(bit) = sysrq_char_to_bit(c) {
                                if bit == 0 {
                                    let msg = format!("Configured SysRq char '{c}' has no dedicated enable mask in the kernel and only works with {sysrq_path} set to 1 (current value: {val_str})!");
                                    log::warn!("CRITICAL: {msg}");
                                    crate::status::get_status_tracker().set_issue(
                                        &format!("sysrq_{c}"),
                                        crate::status::StatusLevel::Warning,
                                        msg,
                                    );
                                } else if (val & bit) == 0 {
                                    let msg = format!("Configured SysRq char '{c}' is disabled by {sysrq_path} bitmask ({val_str})!");
                                    log::warn!("CRITICAL: {msg}");
                                    crate::status::get_status_tracker().set_issue(
                                        &format!("sysrq_{c}"),
                                        crate::status::StatusLevel::Warning,
                                        msg,
                                    );
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    let msg = format!("Could not parse {sysrq_path} value: {val_str}");
                    log::warn!("{msg}");
                    crate::status::get_status_tracker().set_issue(
                        "sysrq_parse",
                        crate::status::StatusLevel::Warning,
                        msg,
                    );
                }
            }
        }
        Err(e) => {
            let msg = format!("Failed to read {sysrq_path}: {e}. Unable to verify SysRq state.");
            log::warn!("{msg}");
            crate::status::get_status_tracker().set_issue(
                "sysrq_read",
                crate::status::StatusLevel::Warning,
                msg,
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sysrq_char_to_bit() {
        // Bit masks per drivers/tty/sysrq.c of the Linux kernel
        assert_eq!(sysrq_char_to_bit('s'), Some(16));
        assert_eq!(sysrq_char_to_bit('j'), Some(16));
        assert_eq!(sysrq_char_to_bit('b'), Some(128));
        assert_eq!(sysrq_char_to_bit('o'), Some(128));
        assert_eq!(sysrq_char_to_bit('c'), Some(8));
        assert_eq!(sysrq_char_to_bit('u'), Some(32));
        assert_eq!(sysrq_char_to_bit('r'), Some(4));
        assert_eq!(sysrq_char_to_bit('k'), Some(4));
        assert_eq!(sysrq_char_to_bit('e'), Some(64));
        assert_eq!(sysrq_char_to_bit('i'), Some(64));
        assert_eq!(sysrq_char_to_bit('f'), Some(64));
        assert_eq!(sysrq_char_to_bit('t'), Some(8));
        assert_eq!(sysrq_char_to_bit('p'), Some(8));
        assert_eq!(sysrq_char_to_bit('m'), Some(8));
        assert_eq!(sysrq_char_to_bit('w'), Some(8));
        assert_eq!(sysrq_char_to_bit('l'), Some(8));
        assert_eq!(sysrq_char_to_bit('z'), Some(8));
        assert_eq!(sysrq_char_to_bit('n'), Some(256));
        assert_eq!(sysrq_char_to_bit('0'), Some(2));
        assert_eq!(sysrq_char_to_bit('9'), Some(2));
        // No dedicated enable mask in the kernel, only works with sysrq=1
        assert_eq!(sysrq_char_to_bit('d'), Some(0));
        assert_eq!(sysrq_char_to_bit('q'), Some(0));
        assert_eq!(sysrq_char_to_bit('x'), None);
    }

    #[test]
    fn test_validate_sysrq_characters() {
        // Valid scenarios
        assert!(validate_sysrq("s,b").is_ok());
        assert!(validate_sysrq("c").is_ok());
        assert!(validate_sysrq("s,b,u").is_ok());

        // Invalid scenarios
        assert!(validate_sysrq("x").is_err());
        assert!(validate_sysrq("s,b,x").is_err());
        assert!(validate_sysrq("s,b,@").is_err());
        assert!(validate_sysrq("").is_err());
        assert!(validate_sysrq(",,").is_err());

        // With PVE_SAN_FENCE_DRY_RUN set
        struct LocalEnvGuard(Option<String>);
        impl Drop for LocalEnvGuard {
            fn drop(&mut self) {
                if let Some(val) = &self.0 {
                    std::env::set_var("PVE_SAN_FENCE_DRY_RUN", val);
                } else {
                    std::env::remove_var("PVE_SAN_FENCE_DRY_RUN");
                }
            }
        }
        let _guard = LocalEnvGuard(std::env::var("PVE_SAN_FENCE_DRY_RUN").ok());
        std::env::set_var("PVE_SAN_FENCE_DRY_RUN", "1");

        // Invalid scenarios should still fail under dry-run
        assert!(validate_sysrq("x").is_err());
        assert!(validate_sysrq("s,b,x").is_err());
        assert!(validate_sysrq("s,b,@").is_err());
    }
}
