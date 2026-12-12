use crate::fencing::{MapConfig, MultipathMap, Transport};
use log::warn;
use regex::Regex;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub enum Token {
    /// An unquoted word (key or unquoted value)
    Word(String),
    /// A quoted value; in multipath.conf quotes always denote a value,
    /// never a key or section name
    QuotedWord(String),
    OpenBrace,
    CloseBrace,
}

pub fn tokenize(config: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = config.char_indices().peekable();
    let mut current_word = String::new();
    let mut in_quote = false;

    while let Some((_, c)) = chars.next() {
        if in_quote {
            if c == '"' {
                if chars.peek().map(|&(_, next_c)| next_c) == Some('"') {
                    chars.next();
                    current_word.push('"');
                } else {
                    in_quote = false;
                    tokens.push(Token::QuotedWord(current_word.clone()));
                    current_word.clear();
                }
            } else {
                current_word.push(c);
            }
        } else {
            match c {
                c if c.is_whitespace() => {
                    if !current_word.is_empty() {
                        tokens.push(Token::Word(current_word.clone()));
                        current_word.clear();
                    }
                }
                '#' => {
                    if !current_word.is_empty() {
                        tokens.push(Token::Word(current_word.clone()));
                        current_word.clear();
                    }
                    while let Some(&(_, next_c)) = chars.peek() {
                        if next_c == '\n' || next_c == '\r' {
                            break;
                        }
                        chars.next();
                    }
                }
                '{' => {
                    if !current_word.is_empty() {
                        tokens.push(Token::Word(current_word.clone()));
                        current_word.clear();
                    }
                    tokens.push(Token::OpenBrace);
                }
                '}' => {
                    if !current_word.is_empty() {
                        tokens.push(Token::Word(current_word.clone()));
                        current_word.clear();
                    }
                    tokens.push(Token::CloseBrace);
                }
                '"' => {
                    if !current_word.is_empty() {
                        tokens.push(Token::Word(current_word.clone()));
                        current_word.clear();
                    }
                    in_quote = true;
                }
                _ => {
                    current_word.push(c);
                }
            }
        }
    }

    if !current_word.is_empty() {
        tokens.push(Token::Word(current_word));
    }

    tokens
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    pub vendor: Option<String>,
    pub product: Option<String>,
    pub dev_loss_tmo: Option<String>,
    pub no_path_retry: Option<String>,
    pub fast_io_fail_tmo: Option<String>,
    pub polling_interval: Option<u64>,
    pub queue_without_daemon: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MultipathConfig {
    pub defaults: DeviceConfig,
    pub devices: Vec<DeviceConfig>,
    pub overrides: DeviceConfig,
}

pub fn parse_multipath_config(config_str: &str) -> MultipathConfig {
    let tokens = tokenize(config_str);
    let mut config = MultipathConfig::default();
    let mut iter = tokens.into_iter().peekable();

    while let Some(token) = iter.next() {
        match token {
            Token::Word(w) if w == "defaults" => {
                if let Some(Token::OpenBrace) = iter.next() {
                    config.defaults = parse_block(&mut iter);
                }
            }
            Token::Word(w) if w == "devices" => {
                if let Some(Token::OpenBrace) = iter.next() {
                    while let Some(t) = iter.next() {
                        match t {
                            Token::Word(w) if w == "device" => {
                                if let Some(Token::OpenBrace) = iter.next() {
                                    config.devices.push(parse_block(&mut iter));
                                }
                            }
                            Token::CloseBrace => break,
                            Token::Word(_) | Token::QuotedWord(_) | Token::OpenBrace => {}
                        }
                    }
                }
            }
            Token::Word(w) if w == "overrides" => {
                if let Some(Token::OpenBrace) = iter.next() {
                    config.overrides = parse_block(&mut iter);
                }
            }
            Token::Word(_) | Token::QuotedWord(_) => {
                if let Some(Token::OpenBrace) = iter.next() {
                    let mut depth = 1;
                    while depth > 0 {
                        match iter.next() {
                            Some(Token::OpenBrace) => depth += 1,
                            Some(Token::CloseBrace) => depth -= 1,
                            None => break,
                            Some(Token::Word(_) | Token::QuotedWord(_)) => {}
                        }
                    }
                }
            }
            Token::OpenBrace | Token::CloseBrace => {}
        }
    }
    config
}

fn is_known_key(s: &str) -> bool {
    matches!(
        s,
        "vendor"
            | "product"
            | "dev_loss_tmo"
            | "no_path_retry"
            | "defaults"
            | "devices"
            | "device"
            | "overrides"
            | "path_grouping_policy"
            | "path_selector"
            | "path_checker"
            | "features"
            | "prio"
            | "failback"
            | "rr_weight"
            | "rr_min_io"
            | "rr_min_io_rq"
            | "fast_io_fail_tmo"
            | "polling_interval"
            | "queue_without_daemon"
    )
}

fn parse_block(iter: &mut std::iter::Peekable<impl Iterator<Item = Token>>) -> DeviceConfig {
    let mut block = DeviceConfig::default();
    let mut depth = 1;
    while let Some(token) = iter.next() {
        match token {
            Token::OpenBrace => depth += 1,
            Token::CloseBrace => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Token::Word(key) if depth == 1 => {
                let has_val = if let Some(next_token) = iter.peek() {
                    match next_token {
                        // Quoted words are always values: a quoted string that
                        // happens to match a key name (e.g. product "features")
                        // must not be mistaken for the next key.
                        Token::QuotedWord(_) => true,
                        Token::Word(val) => {
                            if is_known_key(val) {
                                warn!(
                                    "Key '{}' has no value, next token is a known key '{}'",
                                    key, val
                                );
                                false
                            } else {
                                true
                            }
                        }
                        Token::OpenBrace | Token::CloseBrace => {
                            warn!("Key '{}' has no value, next token is brace", key);
                            false
                        }
                    }
                } else {
                    warn!("Key '{}' has no value at end of config", key);
                    false
                };

                if has_val {
                    if let Some(Token::Word(val) | Token::QuotedWord(val)) = iter.next() {
                        match key.as_str() {
                            "vendor" => block.vendor = Some(val),
                            "product" => block.product = Some(val),
                            "dev_loss_tmo" => block.dev_loss_tmo = Some(val),
                            "no_path_retry" => block.no_path_retry = Some(val),
                            "fast_io_fail_tmo" => block.fast_io_fail_tmo = Some(val),
                            "polling_interval" => block.polling_interval = val.parse::<u64>().ok(),
                            "queue_without_daemon" => {
                                block.queue_without_daemon = Some(matches!(
                                    val.to_ascii_lowercase().as_str(),
                                    "yes" | "true" | "1" | "on"
                                ))
                            }
                            _ => {}
                        }
                    }
                }
            }
            Token::Word(_) | Token::QuotedWord(_) => {}
        }
    }
    block
}

/// Compiled vendor or product pattern for a device entry.
///
/// `Absent` means no pattern was specified in the config (matches any vendor/product).
/// `Invalid` means the pattern failed to compile (matches nothing, same as the
/// previous inline behavior where invalid regexes were logged and treated as
/// non-matching). `Compiled` holds the ready-to-use regex.
enum CompiledPattern {
    Absent,
    Invalid,
    Compiled(Regex),
}

/// A device entry with pre-compiled vendor and product regex patterns.
///
/// Built from a parsed [`MultipathConfig`] to avoid recompiling the same
/// regexes on every poll cycle. See [`compile_devices`].
struct CompiledDevice {
    vendor: CompiledPattern,
    product: CompiledPattern,
    config: DeviceConfig,
}

/// Pre-compiles vendor and product regex patterns from all device entries
/// in a parsed [`MultipathConfig`]. Invalid regexes are logged and treated
/// as non-matching (same behavior as the previous inline compilation).
fn compile_devices(config: &MultipathConfig) -> Vec<CompiledDevice> {
    config
        .devices
        .iter()
        .map(|device| {
            let vendor = match &device.vendor {
                None => CompiledPattern::Absent,
                Some(v) => match Regex::new(v) {
                    Ok(re) => CompiledPattern::Compiled(re),
                    Err(e) => {
                        warn!("Invalid vendor regex '{}' in devices config: {}", v, e);
                        CompiledPattern::Invalid
                    }
                },
            };
            let product = match &device.product {
                None => CompiledPattern::Absent,
                Some(p) => match Regex::new(p) {
                    Ok(re) => CompiledPattern::Compiled(re),
                    Err(e) => {
                        warn!("Invalid product regex '{}' in devices config: {}", p, e);
                        CompiledPattern::Invalid
                    }
                },
            };
            CompiledDevice {
                vendor,
                product,
                config: device.clone(),
            }
        })
        .collect()
}

/// Returns the merged [`DeviceConfig`] for a given vendor/product by matching
/// against pre-compiled device regex patterns. Absent patterns match anything;
/// invalid patterns match nothing (same semantics as `get_merged_config`).
fn get_merged_config_compiled(
    defaults: &DeviceConfig,
    compiled_devices: &[CompiledDevice],
    overrides: &DeviceConfig,
    vendor: &str,
    product: &str,
) -> DeviceConfig {
    let mut merged = defaults.clone();

    for device in compiled_devices {
        let vendor_match = match &device.vendor {
            CompiledPattern::Absent => true,
            CompiledPattern::Invalid => false,
            CompiledPattern::Compiled(re) => re.is_match(vendor),
        };
        let product_match = match &device.product {
            CompiledPattern::Absent => true,
            CompiledPattern::Invalid => false,
            CompiledPattern::Compiled(re) => re.is_match(product),
        };

        if vendor_match && product_match {
            if device.config.dev_loss_tmo.is_some() {
                merged.dev_loss_tmo = device.config.dev_loss_tmo.clone();
            }
            if device.config.no_path_retry.is_some() {
                merged.no_path_retry = device.config.no_path_retry.clone();
            }
            if device.config.fast_io_fail_tmo.is_some() {
                merged.fast_io_fail_tmo = device.config.fast_io_fail_tmo.clone();
            }
            if device.config.polling_interval.is_some() {
                merged.polling_interval = device.config.polling_interval;
            }
            if device.config.queue_without_daemon.is_some() {
                merged.queue_without_daemon = device.config.queue_without_daemon;
            }
        }
    }

    if overrides.dev_loss_tmo.is_some() {
        merged.dev_loss_tmo = overrides.dev_loss_tmo.clone();
    }
    if overrides.no_path_retry.is_some() {
        merged.no_path_retry = overrides.no_path_retry.clone();
    }
    if overrides.fast_io_fail_tmo.is_some() {
        merged.fast_io_fail_tmo = overrides.fast_io_fail_tmo.clone();
    }
    if overrides.polling_interval.is_some() {
        merged.polling_interval = overrides.polling_interval;
    }
    if overrides.queue_without_daemon.is_some() {
        merged.queue_without_daemon = overrides.queue_without_daemon;
    }

    merged
}

/// The merged multipathd config of every map of a `show maps json` reply,
/// keyed by map name.
///
/// The config text is parsed once and merged per map (the device entries
/// whose vendor/product patterns match, the overrides last); the transport
/// comes from the sysfs device symlink of the map's first slave. Maps
/// without a sysfs entry (or without a readable slave symlink) are
/// [`Transport::Other`] — the trigger then cannot tell the transports apart.
pub fn map_configs(
    maps: &[MultipathMap],
    config_text: &str,
    sys_root: &Path,
) -> BTreeMap<String, MapConfig> {
    let parsed = parse_multipath_config(config_text);
    let compiled = compile_devices(&parsed);
    let mut configs: BTreeMap<String, MapConfig> = BTreeMap::new();
    for map in maps {
        let merged = get_merged_config_compiled(
            &parsed.defaults,
            &compiled,
            &parsed.overrides,
            map.vend.as_deref().unwrap_or(""),
            map.prod.as_deref().unwrap_or(""),
        );
        configs.insert(
            map.name.clone(),
            MapConfig {
                name: map.name.clone(),
                no_path_retry: merged.no_path_retry,
                polling_interval_s: merged.polling_interval,
                dev_loss_tmo: merged.dev_loss_tmo,
                fast_io_fail_tmo: merged.fast_io_fail_tmo,
                queue_without_daemon: merged.queue_without_daemon,
                transport: map_transport(map, sys_root),
                path_timeouts: Vec::new(),
            },
        );
    }
    configs
}

/// The transport of a map: the lexical target of its first slave's device
/// symlink. The symlink points at the transport's device path; `/session` in
/// the target means iSCSI, `/rport-` means FC, anything else (or a missing
/// symlink) is [`Transport::Other`]. The symlink is read as-is (intermediate
/// links are followed by the kernel, the target string is taken lexically).
fn map_transport(map: &MultipathMap, sys_root: &Path) -> Transport {
    let Some(sysfs) = map.sysfs.as_deref() else {
        return Transport::Other;
    };
    let slaves_dir = sys_root.join("block").join(sysfs).join("slaves");
    let Ok(entries) = std::fs::read_dir(slaves_dir) else {
        return Transport::Other;
    };
    for entry in entries.flatten() {
        // The slave entry is a symlink to the underlying block device; its
        // `device` symlink names the transport's device path.
        let Ok(target) = std::fs::read_link(entry.path().join("device")) else {
            continue;
        };
        let target = target.to_string_lossy().to_string();
        if target.contains("/session") {
            return Transport::Iscsi;
        }
        if target.contains("/rport-") {
            return Transport::Fc;
        }
        // The first readable symlink decides; an unmarked target is Other.
        return Transport::Other;
    }
    Transport::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quoted_value_matching_key_name() {
        // A quoted value that exactly matches a known key name must be parsed
        // as a value, not as the next key.
        let config_str = r#"
devices {
    device {
        vendor "NVMe"
        product "features"
        no_path_retry "device"
    }
}
"#;
        let config = parse_multipath_config(config_str);
        assert_eq!(config.devices.len(), 1);
        assert_eq!(config.devices[0].vendor.as_deref(), Some("NVMe"));
        assert_eq!(config.devices[0].product.as_deref(), Some("features"));
        assert_eq!(config.devices[0].no_path_retry.as_deref(), Some("device"));
    }

    #[test]
    fn test_exclamation_mark_is_not_a_comment() {
        // multipath.conf only uses '#' for comments; '!' may appear inside
        // values and must not truncate them.
        let tokens = tokenize("no_path_retry 12!\n");
        assert_eq!(
            tokens,
            vec![
                Token::Word("no_path_retry".to_string()),
                Token::Word("12!".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_multipath_config_defaults() {
        let config_str = r#"
defaults {
    polling_interval 5
    no_path_retry "queue"
    fast_io_fail_tmo 5
    dev_loss_tmo "infinity"
}
"#;
        let config = parse_multipath_config(config_str);
        assert_eq!(config.defaults.dev_loss_tmo.as_deref(), Some("infinity"));
        assert_eq!(config.defaults.no_path_retry.as_deref(), Some("queue"));
    }

    #[test]
    fn test_parse_multipath_config_bug1_and_bug3() {
        // Bug 1: nested block at depth 1, e.g. device with nested some_block.
        // If some_block causes premature exits, product won't be parsed.
        let config_str = r#"
devices {
    device {
        vendor "HUAWEI"
        some_block {
            foo bar
        }
        product "XSG1"
        dev_loss_tmo 30
    }
}
"#;
        let config = parse_multipath_config(config_str);
        assert_eq!(config.devices.len(), 1);
        assert_eq!(config.devices[0].vendor.as_deref(), Some("HUAWEI"));
        assert_eq!(config.devices[0].product.as_deref(), Some("XSG1"));
        assert_eq!(config.devices[0].dev_loss_tmo.as_deref(), Some("30"));

        // Bug 3: key with missing value followed by another key.
        let config_str_bug3 = r#"
defaults {
    vendor
    dev_loss_tmo "infinity"
    no_path_retry "queue"
}
"#;
        let config_bug3 = parse_multipath_config(config_str_bug3);
        assert_eq!(config_bug3.defaults.vendor, None);
        assert_eq!(
            config_bug3.defaults.dev_loss_tmo.as_deref(),
            Some("infinity")
        );
        assert_eq!(config_bug3.defaults.no_path_retry.as_deref(), Some("queue"));
    }

    #[test]
    fn test_regex_compilation_warning() {
        let config_str = r#"
devices {
    device {
        vendor "["
        product "XSG1"
        dev_loss_tmo 30
    }
}
"#;
        let parsed = parse_multipath_config(config_str);
        let compiled = compile_devices(&parsed);
        let merged = get_merged_config_compiled(
            &parsed.defaults,
            &compiled,
            &parsed.overrides,
            "HUAWEI",
            "XSG1",
        );
        // Should not crash, and should fallback (vendor match fails because Regex "[ " is invalid)
        assert_ne!(merged.dev_loss_tmo.as_deref(), Some("30"));
    }

    #[test]
    fn test_parse_multipath_config_overrides() {
        let config_str = r#"
defaults {
    no_path_retry "queue"
    dev_loss_tmo "120"
}
devices {
    device {
        vendor "HUAWEI"
        product "XSG1"
        dev_loss_tmo 30
    }
}
overrides {
    dev_loss_tmo "infinity"
}
"#;
        let config = parse_multipath_config(config_str);

        // Verify the entire defaults object
        let expected_defaults = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: Some("120".to_string()),
            no_path_retry: Some("queue".to_string()),
            polling_interval: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(config.defaults, expected_defaults);

        // Verify the parsed overrides
        let expected_overrides = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: Some("infinity".to_string()),
            no_path_retry: None,
            polling_interval: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(config.overrides, expected_overrides);

        // Verify the merging logic with overrides prioritizing over devices
        let compiled = compile_devices(&config);
        let merged = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "HUAWEI",
            "XSG1",
        );
        let expected_merged = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: Some("infinity".to_string()),
            no_path_retry: Some("queue".to_string()),
            polling_interval: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(merged, expected_merged);
    }

    #[test]
    fn test_parse_multipath_config_numeric_no_path_retry() {
        let config_str = r#"
defaults {
    no_path_retry 12
    dev_loss_tmo 120
}
"#;
        let config = parse_multipath_config(config_str);

        let expected_defaults = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: Some("120".to_string()),
            no_path_retry: Some("12".to_string()),
            polling_interval: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(config.defaults, expected_defaults);
    }

    #[test]
    fn test_parse_multipath_config_numeric_polling_interval() {
        let config_str = r#"
defaults {
    no_path_retry 12
    polling_interval 10
}
"#;
        let config = parse_multipath_config(config_str);

        let expected_defaults = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: None,
            no_path_retry: Some("12".to_string()),
            polling_interval: Some(10),
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(config.defaults, expected_defaults);
    }

    #[test]
    fn test_parse_multipath_config_queue_without_daemon() {
        let config_str = r#"
defaults {
    queue_without_daemon yes
}
overrides {
    queue_without_daemon no
}
"#;
        let config = parse_multipath_config(config_str);
        assert_eq!(config.defaults.queue_without_daemon, Some(true));

        let compiled = compile_devices(&config);
        let merged = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "ANY",
            "THING",
        );
        // The override wins over the defaults.
        assert_eq!(merged.queue_without_daemon, Some(false));
    }

    #[test]
    fn map_configs_merges_defaults_and_overrides() {
        let maps = [map("mpatha", None)];
        let text = r#"
defaults {
    no_path_retry 12
    polling_interval 5
    dev_loss_tmo 120
}
devices {
    device {
        vendor "HUAWEI"
        product "XSG1"
        no_path_retry 20
    }
}
overrides {
    no_path_retry queue
}
"#;
        let configs = map_configs(&maps, text, Path::new("/sys"));
        let config = configs.get("mpatha").unwrap();
        // No vendor/product on the map: the device entry does not match.
        assert_eq!(config.no_path_retry.as_deref(), Some("queue"));
        assert_eq!(config.polling_interval_s, Some(5));
        assert_eq!(config.dev_loss_tmo.as_deref(), Some("120"));
        assert_eq!(config.transport, Transport::Other);
    }

    #[test]
    fn map_configs_device_entry_matches_vendor() {
        let mut map = map("mpatha", None);
        map.vend = Some("HUAWEI".to_string());
        map.prod = Some("XSG1".to_string());
        let text = r#"
defaults {
    no_path_retry 12
}
devices {
    device {
        vendor "HUAWEI"
        product "XSG1"
        no_path_retry 20
    }
}
"#;
        let configs = map_configs(&[map], text, Path::new("/sys"));
        let config = configs.get("mpatha").unwrap();
        assert_eq!(config.no_path_retry.as_deref(), Some("20"));
    }

    #[test]
    fn map_transport_from_slave_symlink() {
        let root = std::env::temp_dir().join(format!(
            "pve-san-test-transport-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let slaves = root.join("block").join("dm-6").join("slaves");
        std::fs::create_dir_all(&slaves).unwrap();
        // The slave is the block device directory; its `device` symlink names
        // the transport's device path (as in the generated sysfs trees).
        let slave_dir = slaves.join("sda");
        std::fs::create_dir_all(&slave_dir).unwrap();
        std::os::unix::fs::symlink(
            "/sys/devices/platform/host2/session24/target2:0:0/2:0:0:0/block/sdz",
            slave_dir.join("device"),
        )
        .unwrap();

        let config = map("mpatha", Some("dm-6"));
        assert_eq!(map_transport(&config, &root), Transport::Iscsi);

        std::fs::remove_file(slave_dir.join("device")).unwrap();
        std::os::unix::fs::symlink(
            "/sys/devices/pci0000:00/0000:00:03.0/rport-1:2:3/target1:2:3/1:2:3:4/block/sdy",
            slave_dir.join("device"),
        )
        .unwrap();
        assert_eq!(map_transport(&config, &root), Transport::Fc);

        std::fs::remove_file(slave_dir.join("device")).unwrap();
        std::os::unix::fs::symlink("/sys/block/sda", slave_dir.join("device")).unwrap();
        assert_eq!(map_transport(&config, &root), Transport::Other);

        // No sysfs entry at all.
        let config = map("mpatha", None);
        assert_eq!(map_transport(&config, &root), Transport::Other);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn map(name: &str, sysfs: Option<&str>) -> MultipathMap {
        MultipathMap {
            name: name.to_string(),
            uuid: format!("3600000000000000000{name}"),
            path_groups: None,
            vend: None,
            prod: None,
            queueing: None,
            features: None,
            sysfs: sysfs.map(str::to_string),
        }
    }

    #[test]
    fn test_compile_devices_and_get_merged_config_compiled() {
        let config_str = r#"
defaults {
    no_path_retry "queue"
    dev_loss_tmo "120"
}
devices {
    device {
        vendor "HUAWEI"
        product "XSG1"
        dev_loss_tmo 30
    }
    device {
        vendor "DELL"
        product "ME4"
        no_path_retry 20
    }
}
overrides {
    dev_loss_tmo "infinity"
}
"#;
        let config = parse_multipath_config(config_str);
        let compiled = compile_devices(&config);
        assert_eq!(compiled.len(), 2);

        // First device: vendor and product regex compiled successfully
        assert!(matches!(compiled[0].vendor, CompiledPattern::Compiled(_)));
        assert!(matches!(compiled[0].product, CompiledPattern::Compiled(_)));

        // Second device: vendor and product regex compiled successfully
        assert!(matches!(compiled[1].vendor, CompiledPattern::Compiled(_)));
        assert!(matches!(compiled[1].product, CompiledPattern::Compiled(_)));

        // Matching device: HUAWEI/XSG1 should get dev_loss_tmo 30 from device,
        // overridden to "infinity" by overrides section
        let merged = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "HUAWEI",
            "XSG1",
        );
        let expected = DeviceConfig {
            vendor: None,
            product: None,
            dev_loss_tmo: Some("infinity".to_string()),
            no_path_retry: Some("queue".to_string()),
            polling_interval: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
        };
        assert_eq!(merged, expected);

        // Matching second device: DELL/ME4 gets no_path_retry 20 from device,
        // dev_loss_tmo "infinity" from overrides
        let merged_dell = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "DELL",
            "ME4",
        );
        assert_eq!(merged_dell.no_path_retry.as_deref(), Some("20"));
        assert_eq!(merged_dell.dev_loss_tmo.as_deref(), Some("infinity"));

        // Non-matching vendor/product: should get defaults + overrides only
        let merged_unknown = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "UNKNOWN",
            "UNKNOWN",
        );
        assert_eq!(merged_unknown.no_path_retry.as_deref(), Some("queue"));
        assert_eq!(merged_unknown.dev_loss_tmo.as_deref(), Some("infinity"));
    }

    #[test]
    fn test_compile_devices_invalid_regex() {
        let config_str = r#"
devices {
    device {
        vendor "["
        product "XSG1"
        dev_loss_tmo 30
    }
}
"#;
        let config = parse_multipath_config(config_str);
        let compiled = compile_devices(&config);
        assert_eq!(compiled.len(), 1);
        // Invalid regex should compile to Invalid (non-matching)
        assert!(matches!(compiled[0].vendor, CompiledPattern::Invalid));
        assert!(matches!(compiled[0].product, CompiledPattern::Compiled(_)));

        // Vendor with invalid regex should not match, so dev_loss_tmo from
        // device should NOT be applied
        let merged = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "HUAWEI",
            "XSG1",
        );
        assert_ne!(merged.dev_loss_tmo.as_deref(), Some("30"));
    }

    #[test]
    fn test_compile_devices_wildcard_patterns() {
        let config_str = r#"
devices {
    device {
        vendor ".*"
        product ".*"
        dev_loss_tmo 60
    }
}
"#;
        let config = parse_multipath_config(config_str);
        let compiled = compile_devices(&config);
        assert_eq!(compiled.len(), 1);
        // Wildcard patterns should compile successfully
        assert!(matches!(compiled[0].vendor, CompiledPattern::Compiled(_)));
        assert!(matches!(compiled[0].product, CompiledPattern::Compiled(_)));

        // Should match any vendor/product
        let merged = get_merged_config_compiled(
            &config.defaults,
            &compiled,
            &config.overrides,
            "ANYTHING",
            "ANYTHING",
        );
        assert_eq!(merged.dev_loss_tmo.as_deref(), Some("60"));
    }
}
