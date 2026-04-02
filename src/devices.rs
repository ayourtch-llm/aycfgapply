use indexmap::IndexMap;

/// A device record mirroring what aycallhome provides.
/// Later stages will convert from `aycallhome::Device` to this type.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub serial: String,
    pub hostname: Option<String>,
    pub last_ipv4: Option<String>,
    pub last_ipv6: Option<String>,
    /// Unix timestamp (seconds since epoch) of last seen — used for merge tie-breaking.
    pub last_seen_ts: Option<i64>,
}

impl Device {
    /// Return the last-seen timestamp for merge comparisons.
    pub fn last_seen(&self) -> Option<i64> {
        self.last_seen_ts
    }
}

/// Merge multiple device registries into one.
///
/// Strategy:
/// - For each serial, the device with the newest `last_seen()` timestamp wins.
/// - Tie-break (equal or both-None): the entry from the **last** map in the vec wins.
/// - The **entire** Device record from the winning source is used (no field-level merge).
pub fn merge_device_maps(maps: Vec<IndexMap<String, Device>>) -> IndexMap<String, Device> {
    let mut result: IndexMap<String, Device> = IndexMap::new();

    for map in maps {
        for (serial, device) in map {
            match result.get(&serial) {
                None => {
                    result.insert(serial, device);
                }
                Some(existing) => {
                    // Replace if incoming is strictly newer, or timestamps are equal/both-None
                    // (last-map-wins for ties).
                    let replace = match (existing.last_seen(), device.last_seen()) {
                        (Some(ex_ts), Some(new_ts)) => new_ts >= ex_ts,
                        (None, Some(_)) => true,  // incoming has a timestamp, wins
                        (Some(_), None) => false, // existing has a timestamp, keeps
                        (None, None) => true,     // tie-break: incoming (last map) wins
                    };
                    if replace {
                        result.insert(serial, device);
                    }
                }
            }
        }
    }

    result
}

/// Select the IP address for a device, respecting the preference flag.
///
/// Default: prefer IPv6, fall back to IPv4.
/// If `prefer_ipv4`: prefer IPv4, fall back to IPv6.
/// Returns `None` if neither address is available.
pub fn select_device_ip(device: &Device, prefer_ipv4: bool) -> Option<String> {
    if prefer_ipv4 {
        device
            .last_ipv4
            .clone()
            .or_else(|| device.last_ipv6.clone())
    } else {
        device
            .last_ipv6
            .clone()
            .or_else(|| device.last_ipv4.clone())
    }
}

/// Given a list of filenames, extract serial numbers from files ending in `.cfg`.
/// Files without the `.cfg` suffix are silently ignored.
pub fn extract_serials_from_cfg_files(filenames: &[String]) -> Vec<String> {
    filenames
        .iter()
        .filter_map(|f| f.strip_suffix(".cfg").map(|s| s.to_string()))
        .collect()
}

/// Filter devices for processing.
///
/// For each serial in `serials`:
/// 1. Look up in `device_map` — skip with reason "not in registry" if absent.
/// 2. Apply `--only-devices` / `--skip-devices` filters — skip with reason "filtered" if excluded.
/// 3. Check reachability — skip with reason "no IP" if neither IPv4 nor IPv6 is set.
/// 4. Select IP address using `prefer_ipv4`.
///
/// Returns:
/// - `Vec<(serial, device, selected_ip)>` — reachable, non-filtered devices
/// - `Vec<(serial, reason)>` — skipped devices with skip reasons
pub fn filter_devices(
    serials: &[String],
    device_map: &IndexMap<String, Device>,
    only_devices: &Option<Vec<String>>,
    skip_devices: &Option<Vec<String>>,
    prefer_ipv4: bool,
) -> (Vec<(String, Device, String)>, Vec<(String, String)>) {
    let mut reachable = Vec::new();
    let mut skipped = Vec::new();

    for serial in serials {
        // 1. Registry lookup
        let device = match device_map.get(serial) {
            Some(d) => d,
            None => {
                skipped.push((serial.clone(), "not in registry".to_string()));
                continue;
            }
        };

        // 2. --only-devices / --skip-devices filters
        if let Some(only) = only_devices {
            if !only.contains(serial) {
                skipped.push((serial.clone(), "filtered".to_string()));
                continue;
            }
        }
        if let Some(skip) = skip_devices {
            if skip.contains(serial) {
                skipped.push((serial.clone(), "filtered".to_string()));
                continue;
            }
        }

        // 3. Reachability
        let ip = match select_device_ip(device, prefer_ipv4) {
            Some(ip) => ip,
            None => {
                skipped.push((serial.clone(), "no IP".to_string()));
                continue;
            }
        };

        reachable.push((serial.clone(), device.clone(), ip));
    }

    (reachable, skipped)
}

/// Given the full universe of target cfg files and the diff result files,
/// return `(change_set_serials, all_target_serials)`.
///
/// - `change_set_serials`: serials from `diff_files` (devices that need changes)
/// - `all_target_serials`: serials from all `target_cfg_files` (for --check-all-devices)
pub fn derive_change_set(
    target_cfg_files: &[String],
    diff_files: &[String],
) -> (Vec<String>, Vec<String>) {
    let all_targets = extract_serials_from_cfg_files(target_cfg_files);
    let change_set = extract_serials_from_cfg_files(diff_files);
    (change_set, all_targets)
}

/// Build the retrieval and application sets from the change set and all targets.
///
/// - **Retrieval set**: `change_set` normally; `all_targets` if `check_all_devices` is true.
/// - **Application set**: always `change_set` only.
///
/// Returns `(retrieval_set, application_set)`.
pub fn build_retrieval_and_application_sets(
    change_set: &[String],
    all_targets: &[String],
    check_all_devices: bool,
) -> (Vec<String>, Vec<String>) {
    let retrieval = if check_all_devices {
        all_targets.to_vec()
    } else {
        change_set.to_vec()
    };
    let application = change_set.to_vec();
    (retrieval, application)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — written RED before implementation, then made GREEN
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    // ── helpers ──────────────────────────────────────────────────────────────

    fn make_device(
        serial: &str,
        ipv4: Option<&str>,
        ipv6: Option<&str>,
        last_seen_ts: Option<i64>,
    ) -> Device {
        Device {
            serial: serial.to_string(),
            hostname: None,
            last_ipv4: ipv4.map(str::to_string),
            last_ipv6: ipv6.map(str::to_string),
            last_seen_ts,
        }
    }

    fn single_map(pairs: &[(&str, Device)]) -> IndexMap<String, Device> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    // ── Device::last_seen ─────────────────────────────────────────────────

    #[test]
    fn test_last_seen_some() {
        let d = make_device("SN1", None, None, Some(1000));
        assert_eq!(d.last_seen(), Some(1000));
    }

    #[test]
    fn test_last_seen_none() {
        let d = make_device("SN1", None, None, None);
        assert_eq!(d.last_seen(), None);
    }

    // ── merge_device_maps ─────────────────────────────────────────────────

    #[test]
    fn test_merge_empty_vec() {
        let result = merge_device_maps(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_merge_single_map() {
        let d = make_device("FCW1", Some("1.2.3.4"), None, Some(100));
        let map = single_map(&[("FCW1", d.clone())]);
        let result = merge_device_maps(vec![map]);
        assert_eq!(result.get("FCW1").unwrap(), &d);
    }

    #[test]
    fn test_merge_non_overlapping_maps() {
        let d1 = make_device("FCW1", Some("1.1.1.1"), None, Some(100));
        let d2 = make_device("FCW2", Some("2.2.2.2"), None, Some(200));
        let map1 = single_map(&[("FCW1", d1.clone())]);
        let map2 = single_map(&[("FCW2", d2.clone())]);
        let result = merge_device_maps(vec![map1, map2]);
        assert_eq!(result.len(), 2);
        assert_eq!(result.get("FCW1").unwrap(), &d1);
        assert_eq!(result.get("FCW2").unwrap(), &d2);
    }

    #[test]
    fn test_merge_newer_wins() {
        let old = make_device("FCW1", Some("1.1.1.1"), None, Some(100));
        let new = make_device("FCW1", Some("9.9.9.9"), None, Some(200));
        let map1 = single_map(&[("FCW1", old)]);
        let map2 = single_map(&[("FCW1", new.clone())]);
        let result = merge_device_maps(vec![map1, map2]);
        // newer timestamp wins
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("9.9.9.9"));
    }

    #[test]
    fn test_merge_older_does_not_replace_newer() {
        let new = make_device("FCW1", Some("9.9.9.9"), None, Some(200));
        let old = make_device("FCW1", Some("1.1.1.1"), None, Some(100));
        let map1 = single_map(&[("FCW1", new.clone())]);
        let map2 = single_map(&[("FCW1", old)]);
        let result = merge_device_maps(vec![map1, map2]);
        // older second map should NOT replace newer first map
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("9.9.9.9"));
    }

    #[test]
    fn test_merge_tie_break_last_map_wins() {
        // Same timestamp → last map wins
        let d1 = make_device("FCW1", Some("1.1.1.1"), None, Some(100));
        let d2 = make_device("FCW1", Some("2.2.2.2"), None, Some(100));
        let map1 = single_map(&[("FCW1", d1)]);
        let map2 = single_map(&[("FCW1", d2)]);
        let result = merge_device_maps(vec![map1, map2]);
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("2.2.2.2"));
    }

    #[test]
    fn test_merge_both_none_timestamps_last_map_wins() {
        let d1 = make_device("FCW1", Some("1.1.1.1"), None, None);
        let d2 = make_device("FCW1", Some("2.2.2.2"), None, None);
        let map1 = single_map(&[("FCW1", d1)]);
        let map2 = single_map(&[("FCW1", d2)]);
        let result = merge_device_maps(vec![map1, map2]);
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("2.2.2.2"));
    }

    #[test]
    fn test_merge_incoming_none_ts_does_not_replace_existing_ts() {
        // existing has a timestamp, incoming has None → existing wins
        let d_with_ts = make_device("FCW1", Some("1.1.1.1"), None, Some(50));
        let d_no_ts = make_device("FCW1", Some("2.2.2.2"), None, None);
        let map1 = single_map(&[("FCW1", d_with_ts)]);
        let map2 = single_map(&[("FCW1", d_no_ts)]);
        let result = merge_device_maps(vec![map1, map2]);
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("1.1.1.1"));
    }

    #[test]
    fn test_merge_incoming_ts_replaces_no_ts() {
        // existing has None, incoming has a timestamp → incoming wins
        let d_no_ts = make_device("FCW1", Some("1.1.1.1"), None, None);
        let d_with_ts = make_device("FCW1", Some("2.2.2.2"), None, Some(50));
        let map1 = single_map(&[("FCW1", d_no_ts)]);
        let map2 = single_map(&[("FCW1", d_with_ts)]);
        let result = merge_device_maps(vec![map1, map2]);
        assert_eq!(result.get("FCW1").unwrap().last_ipv4.as_deref(), Some("2.2.2.2"));
    }

    #[test]
    fn test_merge_entire_record_replaced_not_field_merge() {
        // The winning Device record is used wholesale; no field-level merging.
        let d1 = make_device("FCW1", Some("1.1.1.1"), Some("::1"), Some(100));
        let d2 = make_device("FCW1", Some("2.2.2.2"), None, Some(200));
        let map1 = single_map(&[("FCW1", d1)]);
        let map2 = single_map(&[("FCW1", d2)]);
        let result = merge_device_maps(vec![map1, map2]);
        let dev = result.get("FCW1").unwrap();
        // d2 wins (newer) — its IPv6 is None, even though d1 had one
        assert_eq!(dev.last_ipv4.as_deref(), Some("2.2.2.2"));
        assert!(dev.last_ipv6.is_none());
    }

    // ── select_device_ip ──────────────────────────────────────────────────

    #[test]
    fn test_select_ip_default_prefers_ipv6() {
        let d = make_device("S", Some("1.2.3.4"), Some("::1"), None);
        assert_eq!(select_device_ip(&d, false), Some("::1".to_string()));
    }

    #[test]
    fn test_select_ip_default_falls_back_to_ipv4() {
        let d = make_device("S", Some("1.2.3.4"), None, None);
        assert_eq!(select_device_ip(&d, false), Some("1.2.3.4".to_string()));
    }

    #[test]
    fn test_select_ip_prefer_ipv4() {
        let d = make_device("S", Some("1.2.3.4"), Some("::1"), None);
        assert_eq!(select_device_ip(&d, true), Some("1.2.3.4".to_string()));
    }

    #[test]
    fn test_select_ip_prefer_ipv4_falls_back_to_ipv6() {
        let d = make_device("S", None, Some("::1"), None);
        assert_eq!(select_device_ip(&d, true), Some("::1".to_string()));
    }

    #[test]
    fn test_select_ip_neither_returns_none() {
        let d = make_device("S", None, None, None);
        assert_eq!(select_device_ip(&d, false), None);
        assert_eq!(select_device_ip(&d, true), None);
    }

    #[test]
    fn test_select_ip_only_ipv6_default() {
        let d = make_device("S", None, Some("2001:db8::1"), None);
        assert_eq!(select_device_ip(&d, false), Some("2001:db8::1".to_string()));
    }

    // ── extract_serials_from_cfg_files ────────────────────────────────────

    #[test]
    fn test_extract_serials_normal() {
        let files = vec!["FCW123.cfg".to_string(), "FOC456.cfg".to_string()];
        let serials = extract_serials_from_cfg_files(&files);
        assert_eq!(serials, vec!["FCW123", "FOC456"]);
    }

    #[test]
    fn test_extract_serials_ignores_non_cfg() {
        let files = vec![
            "FCW123.cfg".to_string(),
            "README.md".to_string(),
            "notes.txt".to_string(),
        ];
        let serials = extract_serials_from_cfg_files(&files);
        assert_eq!(serials, vec!["FCW123"]);
    }

    #[test]
    fn test_extract_serials_empty_input() {
        let serials = extract_serials_from_cfg_files(&[]);
        assert!(serials.is_empty());
    }

    #[test]
    fn test_extract_serials_all_non_cfg() {
        let files = vec!["a.txt".to_string(), "b.json".to_string()];
        let serials = extract_serials_from_cfg_files(&files);
        assert!(serials.is_empty());
    }

    #[test]
    fn test_extract_serials_preserves_order() {
        let files = vec!["ZZZ.cfg".to_string(), "AAA.cfg".to_string(), "MMM.cfg".to_string()];
        let serials = extract_serials_from_cfg_files(&files);
        assert_eq!(serials, vec!["ZZZ", "AAA", "MMM"]);
    }

    // ── filter_devices ────────────────────────────────────────────────────

    fn make_map_with_devices(pairs: &[(&str, Option<&str>, Option<&str>)]) -> IndexMap<String, Device> {
        pairs
            .iter()
            .map(|(serial, ipv4, ipv6)| {
                (serial.to_string(), make_device(serial, *ipv4, *ipv6, None))
            })
            .collect()
    }

    #[test]
    fn test_filter_basic_reachable() {
        let serials = vec!["FCW1".to_string()];
        let map = make_map_with_devices(&[("FCW1", Some("1.2.3.4"), None)]);
        let (reachable, skipped) = filter_devices(&serials, &map, &None, &None, false);
        assert_eq!(reachable.len(), 1);
        assert_eq!(reachable[0].0, "FCW1");
        assert_eq!(reachable[0].2, "1.2.3.4");
        assert!(skipped.is_empty());
    }

    #[test]
    fn test_filter_not_in_registry() {
        let serials = vec!["FCW_UNKNOWN".to_string()];
        let map: IndexMap<String, Device> = IndexMap::new();
        let (reachable, skipped) = filter_devices(&serials, &map, &None, &None, false);
        assert!(reachable.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "FCW_UNKNOWN");
        assert_eq!(skipped[0].1, "not in registry");
    }

    #[test]
    fn test_filter_no_ip_skipped() {
        let serials = vec!["FCW1".to_string()];
        let map = make_map_with_devices(&[("FCW1", None, None)]);
        let (reachable, skipped) = filter_devices(&serials, &map, &None, &None, false);
        assert!(reachable.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].1, "no IP");
    }

    #[test]
    fn test_filter_only_devices_includes_matching() {
        let serials = vec!["FCW1".to_string(), "FCW2".to_string()];
        let map = make_map_with_devices(&[
            ("FCW1", Some("1.1.1.1"), None),
            ("FCW2", Some("2.2.2.2"), None),
        ]);
        let only = Some(vec!["FCW1".to_string()]);
        let (reachable, skipped) = filter_devices(&serials, &map, &only, &None, false);
        assert_eq!(reachable.len(), 1);
        assert_eq!(reachable[0].0, "FCW1");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "FCW2");
        assert_eq!(skipped[0].1, "filtered");
    }

    #[test]
    fn test_filter_skip_devices_excludes_matching() {
        let serials = vec!["FCW1".to_string(), "FCW2".to_string()];
        let map = make_map_with_devices(&[
            ("FCW1", Some("1.1.1.1"), None),
            ("FCW2", Some("2.2.2.2"), None),
        ]);
        let skip = Some(vec!["FCW2".to_string()]);
        let (reachable, skipped) = filter_devices(&serials, &map, &None, &skip, false);
        assert_eq!(reachable.len(), 1);
        assert_eq!(reachable[0].0, "FCW1");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "FCW2");
        assert_eq!(skipped[0].1, "filtered");
    }

    #[test]
    fn test_filter_prefer_ipv4_selects_ipv4() {
        let serials = vec!["FCW1".to_string()];
        let map = make_map_with_devices(&[("FCW1", Some("1.2.3.4"), Some("::1"))]);
        let (reachable, _) = filter_devices(&serials, &map, &None, &None, true);
        assert_eq!(reachable[0].2, "1.2.3.4");
    }

    #[test]
    fn test_filter_prefer_ipv6_selects_ipv6() {
        let serials = vec!["FCW1".to_string()];
        let map = make_map_with_devices(&[("FCW1", Some("1.2.3.4"), Some("::1"))]);
        let (reachable, _) = filter_devices(&serials, &map, &None, &None, false);
        assert_eq!(reachable[0].2, "::1");
    }

    #[test]
    fn test_filter_empty_serials() {
        let map = make_map_with_devices(&[("FCW1", Some("1.2.3.4"), None)]);
        let (reachable, skipped) = filter_devices(&[], &map, &None, &None, false);
        assert!(reachable.is_empty());
        assert!(skipped.is_empty());
    }

    #[test]
    fn test_filter_mixed_outcomes() {
        let serials = vec![
            "REG".to_string(),    // reachable
            "NOREG".to_string(),  // not in registry
            "NOIP".to_string(),   // no IP
        ];
        let map = make_map_with_devices(&[
            ("REG", Some("1.1.1.1"), None),
            ("NOIP", None, None),
        ]);
        let (reachable, skipped) = filter_devices(&serials, &map, &None, &None, false);
        assert_eq!(reachable.len(), 1);
        assert_eq!(reachable[0].0, "REG");
        assert_eq!(skipped.len(), 2);
        let skip_serials: Vec<&str> = skipped.iter().map(|(s, _)| s.as_str()).collect();
        assert!(skip_serials.contains(&"NOREG"));
        assert!(skip_serials.contains(&"NOIP"));
    }

    // ── derive_change_set ─────────────────────────────────────────────────

    #[test]
    fn test_derive_change_set_normal() {
        let target = vec!["FCW1.cfg".to_string(), "FCW2.cfg".to_string(), "FCW3.cfg".to_string()];
        let diff = vec!["FCW1.cfg".to_string(), "FCW3.cfg".to_string()];
        let (change_set, all_targets) = derive_change_set(&target, &diff);
        assert_eq!(change_set, vec!["FCW1", "FCW3"]);
        assert_eq!(all_targets, vec!["FCW1", "FCW2", "FCW3"]);
    }

    #[test]
    fn test_derive_change_set_empty_diff() {
        let target = vec!["FCW1.cfg".to_string()];
        let diff: Vec<String> = vec![];
        let (change_set, all_targets) = derive_change_set(&target, &diff);
        assert!(change_set.is_empty());
        assert_eq!(all_targets, vec!["FCW1"]);
    }

    #[test]
    fn test_derive_change_set_all_changed() {
        let target = vec!["A.cfg".to_string(), "B.cfg".to_string()];
        let diff = vec!["A.cfg".to_string(), "B.cfg".to_string()];
        let (change_set, all_targets) = derive_change_set(&target, &diff);
        assert_eq!(change_set, all_targets);
    }

    #[test]
    fn test_derive_change_set_ignores_non_cfg_in_diff() {
        let target = vec!["FCW1.cfg".to_string()];
        let diff = vec!["FCW1.cfg".to_string(), "Makefile".to_string()];
        let (change_set, _) = derive_change_set(&target, &diff);
        assert_eq!(change_set, vec!["FCW1"]);
    }

    // ── build_retrieval_and_application_sets ──────────────────────────────

    #[test]
    fn test_build_sets_default_uses_change_set() {
        let change_set = vec!["FCW1".to_string()];
        let all_targets = vec!["FCW1".to_string(), "FCW2".to_string()];
        let (retrieval, application) =
            build_retrieval_and_application_sets(&change_set, &all_targets, false);
        assert_eq!(retrieval, change_set);
        assert_eq!(application, change_set);
    }

    #[test]
    fn test_build_sets_check_all_devices_uses_all_targets_for_retrieval() {
        let change_set = vec!["FCW1".to_string()];
        let all_targets = vec!["FCW1".to_string(), "FCW2".to_string()];
        let (retrieval, application) =
            build_retrieval_and_application_sets(&change_set, &all_targets, true);
        assert_eq!(retrieval, all_targets);
        assert_eq!(application, change_set); // application always uses change set
    }

    #[test]
    fn test_build_sets_empty_change_set() {
        let change_set: Vec<String> = vec![];
        let all_targets = vec!["FCW1".to_string()];
        let (retrieval, application) =
            build_retrieval_and_application_sets(&change_set, &all_targets, false);
        assert!(retrieval.is_empty());
        assert!(application.is_empty());
    }

    #[test]
    fn test_build_sets_check_all_with_empty_change_set() {
        let change_set: Vec<String> = vec![];
        let all_targets = vec!["FCW1".to_string(), "FCW2".to_string()];
        let (retrieval, application) =
            build_retrieval_and_application_sets(&change_set, &all_targets, true);
        assert_eq!(retrieval, all_targets);
        assert!(application.is_empty());
    }
}
