//! Device registry loading from aycallhome.
//!
//! Converts `aycallhome::Device` → `devices::Device` and loads registries
//! from one or more `--device-urls` URLs, merging results.

use indexmap::IndexMap;
use tracing::{info, warn};

use crate::devices;

/// Convert an `aycallhome::Device` into our local `devices::Device`.
///
/// Maps `last_seen()` (DateTime<Utc>) → Unix timestamp (i64).
pub fn convert_callhome_device(src: &aycallhome::Device) -> devices::Device {
    let ts = src.last_seen().map(|dt| dt.timestamp());
    devices::Device {
        serial: src.serial.clone(),
        hostname: src.hostname.clone(),
        last_ipv4: src.last_ipv4.clone(),
        last_ipv6: src.last_ipv6.clone(),
        last_seen_ts: ts,
    }
}

/// Convert an entire `IndexMap<String, aycallhome::Device>` to our local type.
pub fn convert_device_map(
    src: IndexMap<String, aycallhome::Device>,
) -> IndexMap<String, devices::Device> {
    src.iter()
        .map(|(serial, d)| (serial.clone(), convert_callhome_device(d)))
        .collect()
}

/// Load device registries from one or more URLs.
///
/// For each URL, calls `aycallhome::try_load_devices_ordered()`, converts
/// the results, and merges using `devices::merge_device_maps()`.
///
/// Error policy:
/// - If ALL URLs fail → return `Err` with combined error messages.
/// - If some URLs fail → log warnings, continue with partial results.
/// - If all succeed → return merged map.
pub async fn load_device_registry(
    urls: &[String],
) -> Result<IndexMap<String, devices::Device>, String> {
    let mut maps = Vec::new();
    let mut failures = Vec::new();

    for url in urls {
        match aycallhome::try_load_devices_ordered(url).await {
            Ok(callhome_map) => {
                info!("Loaded {} devices from {url}", callhome_map.len());
                maps.push(convert_device_map(callhome_map));
            }
            Err(e) => {
                warn!("Failed to load devices from {url}: {e}");
                failures.push(format!("{url}: {e}"));
            }
        }
    }

    if maps.is_empty() && !urls.is_empty() {
        return Err(format!(
            "All device URLs failed:\n  {}",
            failures.join("\n  ")
        ));
    }

    Ok(devices::merge_device_maps(maps))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — RED phase (TDD)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    // ── helpers ──────────────────────────────────────────────────────────────

    fn make_callhome_device(
        serial: &str,
        ipv4: Option<&str>,
        ipv6: Option<&str>,
        last_seen_ipv4: Option<chrono::DateTime<Utc>>,
        last_seen_ipv6: Option<chrono::DateTime<Utc>>,
    ) -> aycallhome::Device {
        aycallhome::Device {
            serial: serial.to_string(),
            version: Some("15.2(4)M7".to_string()),
            hostname: Some(format!("Router-{serial}")),
            model: Some("ISR4331".to_string()),
            token: None,
            last_ipv4: ipv4.map(str::to_string),
            last_ipv6: ipv6.map(str::to_string),
            last_seen_ipv4,
            last_seen_ipv6,
            first_seen: None,
        }
    }

    // ── convert_callhome_device ─────────────────────────────────────────────

    #[test]
    fn test_convert_device_basic_fields() {
        let ts = Utc.with_ymd_and_hms(2025, 6, 15, 12, 0, 0).unwrap();
        let src = make_callhome_device("FCW2345L0AB", Some("10.0.0.1"), Some("2001:db8::1"), Some(ts), None);
        let dst = convert_callhome_device(&src);

        assert_eq!(dst.serial, "FCW2345L0AB");
        assert_eq!(dst.hostname, Some("Router-FCW2345L0AB".to_string()));
        assert_eq!(dst.last_ipv4, Some("10.0.0.1".to_string()));
        assert_eq!(dst.last_ipv6, Some("2001:db8::1".to_string()));
    }

    #[test]
    fn test_convert_device_last_seen_timestamp_from_ipv4() {
        let ts = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let src = make_callhome_device("SN1", Some("1.2.3.4"), None, Some(ts), None);
        let dst = convert_callhome_device(&src);

        // last_seen_ts should be the unix timestamp of the most recent seen time
        assert_eq!(dst.last_seen_ts, Some(ts.timestamp()));
    }

    #[test]
    fn test_convert_device_last_seen_timestamp_from_ipv6() {
        let ts = Utc.with_ymd_and_hms(2025, 6, 1, 0, 0, 0).unwrap();
        let src = make_callhome_device("SN2", None, Some("::1"), None, Some(ts));
        let dst = convert_callhome_device(&src);

        assert_eq!(dst.last_seen_ts, Some(ts.timestamp()));
    }

    #[test]
    fn test_convert_device_last_seen_picks_newest() {
        let older = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let newer = Utc.with_ymd_and_hms(2025, 6, 15, 0, 0, 0).unwrap();
        let src = make_callhome_device("SN3", Some("1.2.3.4"), Some("::1"), Some(older), Some(newer));
        let dst = convert_callhome_device(&src);

        assert_eq!(dst.last_seen_ts, Some(newer.timestamp()));
    }

    #[test]
    fn test_convert_device_no_timestamps() {
        let src = make_callhome_device("SN4", Some("1.2.3.4"), None, None, None);
        let dst = convert_callhome_device(&src);

        assert_eq!(dst.last_seen_ts, None);
    }

    #[test]
    fn test_convert_device_no_ips() {
        let src = make_callhome_device("SN5", None, None, None, None);
        let dst = convert_callhome_device(&src);

        assert_eq!(dst.last_ipv4, None);
        assert_eq!(dst.last_ipv6, None);
    }

    // ── convert_device_map ──────────────────────────────────────────────────

    #[test]
    fn test_convert_device_map_preserves_order() {
        let ts = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let mut src: IndexMap<String, aycallhome::Device> = IndexMap::new();
        src.insert("ZZZ".to_string(), make_callhome_device("ZZZ", Some("1.1.1.1"), None, Some(ts), None));
        src.insert("AAA".to_string(), make_callhome_device("AAA", Some("2.2.2.2"), None, Some(ts), None));
        src.insert("MMM".to_string(), make_callhome_device("MMM", Some("3.3.3.3"), None, Some(ts), None));

        let dst = convert_device_map(src);

        let keys: Vec<&String> = dst.keys().collect();
        assert_eq!(keys, vec!["ZZZ", "AAA", "MMM"]);
    }

    #[test]
    fn test_convert_device_map_empty() {
        let src: IndexMap<String, aycallhome::Device> = IndexMap::new();
        let dst = convert_device_map(src);
        assert!(dst.is_empty());
    }

    #[test]
    fn test_convert_device_map_converts_all_entries() {
        let ts = Utc.with_ymd_and_hms(2025, 3, 1, 0, 0, 0).unwrap();
        let mut src: IndexMap<String, aycallhome::Device> = IndexMap::new();
        src.insert("SN1".to_string(), make_callhome_device("SN1", Some("1.1.1.1"), None, Some(ts), None));
        src.insert("SN2".to_string(), make_callhome_device("SN2", Some("2.2.2.2"), None, Some(ts), None));

        let dst = convert_device_map(src);

        assert_eq!(dst.len(), 2);
        assert_eq!(dst["SN1"].last_ipv4, Some("1.1.1.1".to_string()));
        assert_eq!(dst["SN2"].last_ipv4, Some("2.2.2.2".to_string()));
        // Both should have the same timestamp
        assert_eq!(dst["SN1"].last_seen_ts, Some(ts.timestamp()));
    }

    // ── load_device_registry ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_load_registry_empty_urls_returns_empty_map() {
        let result = load_device_registry(&[]).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_load_registry_all_urls_fail_returns_error() {
        // Use URLs that will definitely fail (no server running)
        let urls = vec![
            "http://127.0.0.1:19999/nonexistent".to_string(),
            "http://127.0.0.1:19998/nonexistent".to_string(),
        ];
        let result = load_device_registry(&urls).await;
        assert!(result.is_err(), "should error when ALL URLs fail");
    }
}
