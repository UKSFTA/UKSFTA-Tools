//! The dry-run duration estimate.
//!
//! The probe measures the link. This module keeps the two terms an estimate
//! needs, the bytes rate and the cost of one file, per destination and
//! remote root, and turns the plan's pending work into a duration.
//!
//! The bytes rate is the rate of the upload path the tool would use: the
//! whole-file sender, with the system batch as the fallback. The per-file
//! cost is derived from the same probe: it moves the same bytes through the
//! whole-file sender and through one open session, and the difference is
//! what a file pays beyond its bytes (handshake, open, close and rename).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::native::probe::{Probe, PROBE_BYTES};
use super::plan::Plan;
use crate::atomic::write_atomic;
use crate::error::UksftaError;
use crate::investigate::format_elapsed;
use crate::util::human_size;

/// Shape of the store file. A bump discards the file instead of converting
/// it.
pub(crate) const STORE_SCHEMA: u32 = 1;
/// Shape of the estimate. A bump discards the stored rates, because an old
/// rate with a new estimate rule would describe a duration that no longer
/// exists.
pub(crate) const ESTIMATE_VERSION: u32 = 1;
/// A measurement older than this is reported as stale.
pub(crate) const STALE_AFTER_SECS: u64 = 30 * 24 * 60 * 60;

/// Every measured rate, keyed by destination and remote root.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RateStore {
    pub schema: u32,
    pub version: u32,
    pub rates: Vec<StoredRate>,
}

impl Default for RateStore {
    fn default() -> Self {
        Self {
            schema: STORE_SCHEMA,
            version: ESTIMATE_VERSION,
            rates: Vec::new(),
        }
    }
}

/// One measurement of one link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredRate {
    pub destination: String,
    pub root: String,
    /// Seconds since the Unix epoch.
    pub measured_at: u64,
    /// The bytes rate the estimate uses.
    pub bytes_per_second: f64,
    /// What one file costs beyond its bytes.
    pub per_file_seconds: f64,
    /// The upload path the rate belongs to, for the reader.
    pub rate_source: String,
    /// Every rate the probe measured, so a later run can compare. Absent
    /// from a record an upload made, which measures one rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeRecord>,
}

/// The probe rates, as measured, in millions of bytes per second.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProbeRecord {
    pub system_mbps: f64,
    pub system_jobs: u8,
    pub native_one_mbps: f64,
    pub native_two_mbps: f64,
    pub native_whole_mbps: f64,
    pub read_mbps: f64,
}

impl From<&Probe> for ProbeRecord {
    fn from(probe: &Probe) -> Self {
        Self {
            system_mbps: probe.system_mbps,
            system_jobs: probe.system_jobs,
            native_one_mbps: probe.native_one_mbps,
            native_two_mbps: probe.native_two_mbps,
            native_whole_mbps: probe.native_whole_mbps,
            read_mbps: probe.read_mbps,
        }
    }
}

/// Where the rates live, relative to the pack.
pub(crate) fn store_path() -> PathBuf {
    Path::new(".uksfta").join("link-rates.json")
}

/// Read the store. A missing, unreadable or older-schema file is empty, so
/// a changed shape discards the rates rather than converting them.
pub(crate) fn load(path: &Path) -> RateStore {
    let Ok(text) = fs::read_to_string(path) else {
        return RateStore::default();
    };
    match serde_json::from_str::<RateStore>(&text) {
        Ok(store) if store.schema == STORE_SCHEMA && store.version == ESTIMATE_VERSION => store,
        _ => RateStore::default(),
    }
}

/// Write the store, newest measurement first only within its key.
///
/// # Errors
/// Returns `Parse` when the store cannot be serialised and `Io` when the
/// file cannot be written.
pub(crate) fn save(path: &Path, store: &RateStore) -> Result<(), UksftaError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(store)
        .map_err(|error| UksftaError::Parse(format!("rate store: {error}")))?;
    write_atomic(path, &json)
}

/// Seconds since the Unix epoch, saturating at zero.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// The store entry for one link.
pub(crate) fn find<'a>(
    store: &'a RateStore,
    destination: &str,
    root: &str,
) -> Option<&'a StoredRate> {
    store
        .rates
        .iter()
        .find(|rate| rate.destination == destination && rate.root == root)
}

/// Record a probe measurement, replacing the entry for the same link. The
/// newest measurement wins, so a slow link stops being estimated at a rate
/// it no longer has.
pub(crate) fn record(
    store: &mut RateStore,
    destination: &str,
    root: &str,
    probe: &Probe,
    now: u64,
) -> Option<StoredRate> {
    let (bytes_per_second, per_file_seconds, rate_source) = measured(probe)?;
    let entry = StoredRate {
        destination: destination.to_string(),
        root: root.to_string(),
        measured_at: now,
        bytes_per_second,
        per_file_seconds,
        rate_source,
        probe: Some(ProbeRecord::from(probe)),
    };
    upsert(store, entry)
}

/// The fewest bytes an upload must move before its rate is worth keeping.
/// A shorter transfer measures the handshake, not the link.
pub(crate) const MIN_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;

/// One finished upload, as the store needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attempt<'a> {
    /// The bytes the attempt set out to send.
    pub bytes: u64,
    pub seconds: f64,
    pub files: usize,
    /// The fastest single file's own throughput, when the attempt measured
    /// one for each file. Zero when it did not.
    pub peak_bytes_per_second: f64,
    /// The path that carried the attempt.
    pub source: &'a str,
}

/// Record a finished upload attempt. A failed, partial or short attempt
/// records nothing: a half-finished transfer would flatter the estimate.
/// The record has the same shape and maths as a probe's, so a dry run
/// cannot tell the two apart except by the age and the source it prints.
pub(crate) fn record_attempt(
    store: &mut RateStore,
    destination: &str,
    root: &str,
    attempt: &Attempt<'_>,
    success: bool,
    now: u64,
) -> Option<StoredRate> {
    if !success || attempt.bytes < MIN_UPLOAD_BYTES || attempt.seconds <= 0.0 || attempt.files == 0
    {
        return None;
    }
    let entry = StoredRate {
        destination: destination.to_string(),
        root: root.to_string(),
        measured_at: now,
        bytes_per_second: attempt.bytes as f64 / attempt.seconds,
        per_file_seconds: per_file_from_attempt(attempt),
        rate_source: attempt.source.to_string(),
        probe: None,
    };
    upsert(store, entry)
}

/// The per-file term, measured the way the probe measures it: the attempt's
/// wall clock less its bytes at the attempt's fastest stream rate, shared
/// over its files. The system client reports the bytes and the clock but no
/// per-file rate, so its term is zero and the line says which path the rate
/// came from.
fn per_file_from_attempt(attempt: &Attempt<'_>) -> f64 {
    if attempt.peak_bytes_per_second <= 0.0 || attempt.files == 0 {
        return 0.0;
    }
    let payload_seconds = attempt.bytes as f64 / attempt.peak_bytes_per_second;
    ((attempt.seconds - payload_seconds) / attempt.files as f64).max(0.0)
}

/// Replace the entry for one link. A record is never added to another: the
/// newest measurement of a link wins.
fn upsert(store: &mut RateStore, entry: StoredRate) -> Option<StoredRate> {
    store
        .rates
        .retain(|rate| !(rate.destination == entry.destination && rate.root == entry.root));
    store.rates.push(entry.clone());
    store.rates.sort_by(|left, right| {
        (&left.destination, &left.root).cmp(&(&right.destination, &right.root))
    });
    Some(entry)
}

/// The rate and the per-file cost a probe implies, with the path the rate
/// belongs to. `None` when the probe measured no usable rate.
pub(crate) fn measured(probe: &Probe) -> Option<(f64, f64, String)> {
    // The whole-file sender carries the batch by default, so its rate is
    // the honest basis. The system batch covers a run that cannot use it.
    let (mbps, source) = if probe.native_whole_mbps > 0.0 {
        (probe.native_whole_mbps, "whole-file sender")
    } else if probe.system_mbps > 0.0 {
        (probe.system_mbps, "system batch")
    } else {
        return None;
    };
    let per_file = if probe.native_whole_mbps > 0.0 && probe.native_one_mbps > 0.0 {
        (seconds_for(PROBE_BYTES, probe.native_whole_mbps)
            - seconds_for(PROBE_BYTES, probe.native_one_mbps))
        .max(0.0)
    } else {
        0.0
    };
    Some((mbps * 1_000_000.0, per_file, source.to_string()))
}

/// Seconds to move `bytes` at `mbps` millions of bytes per second.
fn seconds_for(bytes: u64, mbps: f64) -> f64 {
    bytes as f64 / (mbps * 1_000_000.0)
}

/// What a dry run is about to send.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Estimate {
    pub files: usize,
    pub bytes: u64,
    pub removals: usize,
    pub seconds: f64,
    /// The bytes rate the estimate used.
    pub bytes_per_second: f64,
    /// The per-file cost the estimate added.
    pub per_file_seconds: f64,
}

/// Estimate the pending upload from the plan and one measured rate.
pub(crate) fn estimate(plan: &Plan, rate: &StoredRate) -> Estimate {
    let pending = pending(plan);
    let seconds = if rate.bytes_per_second > 0.0 {
        pending.bytes as f64 / rate.bytes_per_second
            + pending.files as f64 * rate.per_file_seconds.max(0.0)
    } else {
        f64::INFINITY
    };
    Estimate {
        seconds,
        bytes_per_second: rate.bytes_per_second,
        per_file_seconds: rate.per_file_seconds,
        ..pending
    }
}

/// The pending work, before any rate is known.
pub(crate) fn pending(plan: &Plan) -> Estimate {
    Estimate {
        files: plan.uploads().count(),
        bytes: plan.upload_bytes(),
        removals: plan.removals().count(),
        seconds: f64::INFINITY,
        bytes_per_second: 0.0,
        per_file_seconds: 0.0,
    }
}

/// True when the measurement is old enough to warn about.
pub(crate) fn stale(measured_at: u64, now: u64) -> bool {
    now.saturating_sub(measured_at) > STALE_AFTER_SECS
}

/// The plan summary a dry run prints before the estimate.
pub(crate) fn change_line(estimate: &Estimate) -> String {
    if estimate.files == 0 && estimate.removals == 0 {
        return "change: nothing to upload, nothing to remove".to_string();
    }
    format!(
        "change: {} file(s), {} to upload; {} to remove",
        estimate.files,
        human_size(estimate.bytes),
        estimate.removals
    )
}

/// The estimate line, naming the rate it used and the link it belongs to.
pub(crate) fn estimate_line(
    estimate: &Estimate,
    rate: &StoredRate,
    destination: &str,
    root: &str,
    now: u64,
    just_probed: bool,
) -> String {
    let when = if just_probed {
        "probe just now".to_string()
    } else {
        format!("measured {}", age_text(rate.measured_at, now))
    };
    let stale = if !just_probed && stale(rate.measured_at, now) {
        ", stale; run 'uksfta server --dry-run --probe' to refresh"
    } else {
        ""
    };
    format!(
        "estimate: {} for {} file(s), {} at {:.2} MB/s ({}, {}{}) on {} root {}",
        format_elapsed(estimate.seconds.ceil().max(0.0) as u64),
        estimate.files,
        human_size(estimate.bytes),
        estimate.bytes_per_second / 1_000_000.0,
        rate.rate_source,
        when,
        stale,
        destination,
        root
    )
}

/// The line a dry run prints when no rate is stored for this link.
pub(crate) fn no_rate_line(destination: &str, root: &str) -> String {
    format!(
        "estimate: no rate is known for {destination} root {root}; run 'uksfta server --dry-run --probe' to measure the link"
    )
}

/// The line a dry run prints when no rate is known and its own probe just
/// failed. It must not advise the probe again: the advice is the rate a
/// real upload records.
pub(crate) fn no_rate_after_probe_line(destination: &str, root: &str) -> String {
    format!(
        "estimate: no rate is known for {destination} root {root}; the rate is recorded from a real upload, so the next dry run estimates once an upload succeeds"
    )
}

/// A coarse age, in the largest whole unit that fits.
pub(crate) fn age_text(measured_at: u64, now: u64) -> String {
    let age = now.saturating_sub(measured_at);
    let (count, unit) = if age < 60 {
        (age, "second")
    } else if age < 3600 {
        (age / 60, "minute")
    } else if age < 86_400 {
        (age / 3600, "hour")
    } else {
        (age / 86_400, "day")
    };
    if count == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{count} {unit}s ago")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::plan::Action;

    fn plan(uploads: &[(u64, &str)], removals: &[&str]) -> Plan {
        let mut actions = Vec::new();
        for (size, remote) in uploads {
            actions.push(Action::Upload {
                name: remote.rsplit('/').next().unwrap_or(remote).to_string(),
                local: PathBuf::from(remote),
                remote: (*remote).to_string(),
                size: *size,
            });
        }
        for remote in removals {
            actions.push(Action::Remove {
                remote: (*remote).to_string(),
            });
        }
        Plan {
            id: "3662499431".to_string(),
            local_dir: PathBuf::from(".hemttout/release"),
            remote_dir: "/srv/mod/@3662499431".to_string(),
            remote_exists: true,
            local_pbos: 0,
            local_signatures: 0,
            local_keys: 0,
            remote_pbos: 0,
            remote_keys: 0,
            findings: Vec::new(),
            actions,
            warnings: Vec::new(),
            unsigned: 0,
            require_signatures: false,
        }
    }

    fn stored(bytes_per_second: f64, per_file_seconds: f64) -> StoredRate {
        StoredRate {
            destination: "file@host".to_string(),
            root: "/srv/mod".to_string(),
            measured_at: 1_000_000,
            bytes_per_second,
            per_file_seconds,
            rate_source: "whole-file sender".to_string(),
            probe: Some(ProbeRecord {
                system_mbps: 1.0,
                system_jobs: 1,
                native_one_mbps: 1.7,
                native_two_mbps: 3.0,
                native_whole_mbps: 1.7,
                read_mbps: 10.0,
            }),
        }
    }

    #[test]
    fn the_estimate_adds_the_bytes_time_and_the_per_file_cost() {
        // 15 GB at 1.7 MB/s is 8823 s; 500 files at 0.5 s each is 250 s.
        let plan = plan(&[(15_000_000_000, "/r/big.pbo")], &[]);
        let rate = stored(1_700_000.0, 0.5);
        let estimate = estimate(&plan, &rate);

        assert_eq!(estimate.files, 1);
        assert_eq!(estimate.bytes, 15_000_000_000);
        assert!((estimate.seconds - (15_000_000_000.0 / 1_700_000.0 + 0.5)).abs() < 0.001);
    }

    #[test]
    fn the_estimate_counts_only_pending_uploads_and_their_bytes() {
        let plan = plan(
            &[(1_000, "/r/a.pbo"), (2_000, "/r/b.pbo")],
            &["/r/gone.pbo", "/r/also.pbo"],
        );
        let rate = stored(1_000_000.0, 1.0);
        let estimate = estimate(&plan, &rate);

        assert_eq!(estimate.files, 2);
        assert_eq!(estimate.bytes, 3_000);
        assert_eq!(estimate.removals, 2);
        assert!((estimate.seconds - (3_000.0 / 1_000_000.0 + 2.0)).abs() < 0.001);
        assert!(change_line(&estimate).contains("2 file(s), 3.0 KB to upload; 2 to remove"));
    }

    #[test]
    fn an_empty_plan_says_so_and_has_nothing_to_estimate() {
        let plan = plan(&[], &[]);
        let rate = stored(1_700_000.0, 0.5);
        let estimate = estimate(&plan, &rate);

        assert_eq!(
            change_line(&estimate),
            "change: nothing to upload, nothing to remove"
        );
        assert_eq!(estimate.files, 0);
        assert_eq!(estimate.bytes, 0);
    }

    #[test]
    fn the_duration_formats_as_minutes_then_hours() {
        let short = plan(&[(600_000_000, "/r/a.pbo")], &[]);
        let rate = stored(1_700_000.0, 0.0);
        let short_estimate = estimate(&short, &rate);
        let line = estimate_line(
            &short_estimate,
            &rate,
            "file@host",
            "/srv/mod",
            1_000_000,
            true,
        );

        // 600 MB at 1.7 MB/s is 352.9 s, which rounds to 05:53.
        assert!(line.starts_with("estimate: 05:53 "), "{line}");
        assert!(line.contains("probe just now"), "{line}");

        let long = plan(&[(15_000_000_000, "/r/a.pbo")], &[]);
        let long_estimate = estimate(&long, &rate);
        let line = estimate_line(
            &long_estimate,
            &rate,
            "file@host",
            "/srv/mod",
            1_000_000,
            true,
        );
        assert!(line.starts_with("estimate: 2:27:04 "), "{line}");
    }

    #[test]
    fn the_estimate_line_names_the_rate_the_link_and_its_age() {
        let plan = plan(&[(1_700_000, "/r/a.pbo")], &[]);
        let rate = stored(1_700_000.0, 0.0);
        let estimate = estimate(&plan, &rate);
        let now = 1_000_000 + 120;
        let line = estimate_line(&estimate, &rate, "file@host", "/srv/mod", now, false);

        assert!(line.contains("1.70 MB/s"), "{line}");
        assert!(line.contains("whole-file sender"), "{line}");
        assert!(line.contains("measured 2 minutes ago"), "{line}");
        assert!(line.contains("on file@host root /srv/mod"), "{line}");
        assert!(!line.contains("stale"), "{line}");
    }

    #[test]
    fn an_old_measurement_is_used_only_with_a_warning() {
        let plan = plan(&[(1_700_000, "/r/a.pbo")], &[]);
        let rate = stored(1_700_000.0, 0.0);
        let estimate = estimate(&plan, &rate);
        let now = 1_000_000 + STALE_AFTER_SECS + 86_400;
        let line = estimate_line(&estimate, &rate, "file@host", "/srv/mod", now, false);

        assert!(line.contains("31 days ago"), "{line}");
        assert!(
            line.contains("stale; run 'uksfta server --dry-run --probe' to refresh"),
            "{line}"
        );
        assert!(stale(rate.measured_at, now));
        assert!(!stale(rate.measured_at, 1_000_000 + 60));
    }

    #[test]
    fn an_unknown_link_prints_no_rate_and_the_command_that_measures_it() {
        let line = no_rate_line("file@host", "/srv/mod");
        assert!(line.contains("no rate is known for file@host root /srv/mod"));
        assert!(line.contains("--dry-run --probe"));
    }

    #[test]
    fn a_failed_probe_advises_a_real_upload_and_not_the_probe_again() {
        let line = no_rate_after_probe_line("file@host", "/srv/mod");
        assert!(line.contains("no rate is known for file@host root /srv/mod"));
        assert!(line.contains("the rate is recorded from a real upload"));
        assert!(!line.contains("--probe"), "{line}");
    }

    #[test]
    fn a_probe_yields_the_whole_file_rate_and_its_per_file_cost() {
        let probe = Probe {
            system_mbps: 1.2,
            system_jobs: 2,
            native_one_mbps: 2.0,
            native_two_mbps: 3.0,
            native_whole_mbps: 1.6,
            read_mbps: 20.0,
        };
        let (bytes_per_second, per_file, source) = measured(&probe).unwrap();

        assert!((bytes_per_second - 1_600_000.0).abs() < 0.001);
        assert_eq!(source, "whole-file sender");
        // 4 MiB at 1.6 MB/s is 2.621 s; at 2.0 MB/s it is 2.097 s.
        assert!((per_file - (4_194_304.0 / 1_600_000.0 - 4_194_304.0 / 2_000_000.0)).abs() < 0.001);
    }

    #[test]
    fn a_probe_without_a_native_rate_falls_back_to_the_system_rate() {
        let probe = Probe {
            system_mbps: 1.2,
            system_jobs: 2,
            native_one_mbps: 0.0,
            native_two_mbps: 0.0,
            native_whole_mbps: 0.0,
            read_mbps: 0.0,
        };
        let (bytes_per_second, per_file, source) = measured(&probe).unwrap();

        assert!((bytes_per_second - 1_200_000.0).abs() < 0.001);
        assert_eq!(per_file, 0.0);
        assert_eq!(source, "system batch");
    }

    #[test]
    fn a_probe_with_no_rate_is_not_recorded() {
        let probe = Probe {
            system_mbps: 0.0,
            system_jobs: 1,
            native_one_mbps: 0.0,
            native_two_mbps: 0.0,
            native_whole_mbps: 0.0,
            read_mbps: 0.0,
        };
        assert!(measured(&probe).is_none());

        let mut store = RateStore::default();
        assert!(record(&mut store, "file@host", "/srv/mod", &probe, 10).is_none());
        assert!(store.rates.is_empty());
    }

    #[test]
    fn the_store_round_trips_and_replaces_one_link() {
        let dir = std::env::temp_dir().join("uksfta-rate-store");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("link-rates.json");
        let probe = Probe {
            system_mbps: 1.2,
            system_jobs: 2,
            native_one_mbps: 2.0,
            native_two_mbps: 3.0,
            native_whole_mbps: 1.7,
            read_mbps: 20.0,
        };

        let mut store = RateStore::default();
        record(&mut store, "file@host", "/srv/mod", &probe, 1_000);
        record(&mut store, "other@host", "/srv/mod", &probe, 1_100);
        record(&mut store, "file@host", "/srv/mod", &probe, 1_200);
        save(&path, &store).unwrap();

        let loaded = load(&path);
        assert_eq!(loaded, store);
        assert_eq!(loaded.rates.len(), 2);
        assert_eq!(
            find(&loaded, "file@host", "/srv/mod").unwrap().measured_at,
            1_200
        );
        assert_eq!(
            find(&loaded, "other@host", "/srv/mod").unwrap().measured_at,
            1_100
        );
        assert!(find(&loaded, "file@host", "/other").is_none());
        assert_eq!(loaded.schema, STORE_SCHEMA);
        assert_eq!(loaded.version, ESTIMATE_VERSION);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_store_of_another_schema_is_discarded() {
        let dir = std::env::temp_dir().join("uksfta-rate-store-old");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("link-rates.json");
        std::fs::write(&path, r#"{"schema":0,"version":0,"rates":[]}"#).unwrap();

        let loaded = load(&path);
        assert!(loaded.rates.is_empty());
        assert_eq!(loaded.schema, STORE_SCHEMA);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_store_is_empty_and_a_new_one_is_written() {
        let dir = std::env::temp_dir().join("uksfta-rate-store-new");
        let path = dir.join("link-rates.json");
        assert!(load(&path).rates.is_empty());

        save(&path, &RateStore::default()).unwrap();
        assert!(path.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn age_text_uses_the_largest_whole_unit() {
        assert_eq!(age_text(100, 100), "0 seconds ago");
        assert_eq!(age_text(100, 101), "1 second ago");
        assert_eq!(age_text(100, 100 + 120), "2 minutes ago");
        assert_eq!(age_text(100, 100 + 3600), "1 hour ago");
        assert_eq!(age_text(100, 100 + 3 * 86_400), "3 days ago");
        assert_eq!(age_text(200, 100), "0 seconds ago");
    }

    fn attempt(bytes: u64, seconds: f64, files: usize, peak: f64) -> Attempt<'static> {
        Attempt {
            bytes,
            seconds,
            files,
            peak_bytes_per_second: peak,
            source: "whole-file sender",
        }
    }

    #[test]
    fn a_successful_upload_becomes_the_rate_the_next_estimate_uses() {
        // 1.9 GB in 1118 s is about 1.70 MB/s, the real link.
        let bytes = 1_900_000_000;
        let seconds = 1118.0;
        let mut store = RateStore::default();
        let recorded = record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(bytes, seconds, 53, 0.0),
            true,
            5_000,
        )
        .expect("a finished upload records its rate");

        assert!((recorded.bytes_per_second - bytes as f64 / seconds).abs() < 0.001);
        assert_eq!(recorded.measured_at, 5_000);
        assert_eq!(recorded.rate_source, "whole-file sender");
        assert!(recorded.probe.is_none());

        // The dry run that follows reads the same record and estimates the
        // same plan from it.
        let plan = plan(&[(bytes, "/r/big.pbo")], &[]);
        let estimate = estimate(&plan, &recorded);
        assert!((estimate.seconds - seconds).abs() < 0.001);
        let line = estimate_line(&estimate, &recorded, "file@host", "/srv/mod", 5_060, false);
        assert!(line.contains("1.70 MB/s"), "{line}");
        assert!(line.contains("measured 1 minute ago"), "{line}");
    }

    #[test]
    fn a_failed_attempt_records_nothing() {
        let mut store = RateStore::default();
        assert!(record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(100_000_000, 60.0, 4, 0.0),
            false,
            5_000,
        )
        .is_none());
        assert!(store.rates.is_empty());
    }

    #[test]
    fn an_attempt_below_the_floor_records_nothing() {
        let mut store = RateStore::default();
        assert!(record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(MIN_UPLOAD_BYTES - 1, 60.0, 4, 0.0),
            true,
            5_000,
        )
        .is_none());
        assert!(store.rates.is_empty());

        assert!(record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(MIN_UPLOAD_BYTES, 60.0, 4, 0.0),
            true,
            5_000,
        )
        .is_some());
    }

    #[test]
    fn an_attempt_with_no_elapsed_time_or_no_files_records_nothing() {
        let mut store = RateStore::default();
        assert!(record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(100_000_000, 0.0, 4, 0.0),
            true,
            5_000,
        )
        .is_none());
        assert!(record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(100_000_000, 60.0, 0, 0.0),
            true,
            5_000,
        )
        .is_none());
    }

    #[test]
    fn the_recorded_terms_match_the_attempt_arithmetic() {
        // Ten files, 20 MB, 20 s. The fastest file moves 2 MB/s, so the
        // payload time is 10 s and the remaining 10 s is one second a file.
        let mut store = RateStore::default();
        let recorded = record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(20_000_000, 20.0, 10, 2_000_000.0),
            true,
            5_000,
        )
        .expect("the attempt clears the floor");

        assert!((recorded.bytes_per_second - 1_000_000.0).abs() < 0.001);
        assert!((recorded.per_file_seconds - 1.0).abs() < 0.001);

        let plan = plan(&[(20_000_000, "/r/a.pbo")], &[]);
        let estimate = estimate(&plan, &recorded);
        assert!((estimate.seconds - (20.0 + 1.0)).abs() < 0.001);
    }

    #[test]
    fn a_single_file_attempt_has_no_per_file_term() {
        let mut store = RateStore::default();
        let recorded = record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(20_000_000, 10.0, 1, 2_000_000.0),
            true,
            5_000,
        )
        .unwrap();

        // Its only stream rate is its own rate, so the residual is nothing.
        assert_eq!(recorded.per_file_seconds, 0.0);
    }

    #[test]
    fn the_system_batch_records_bytes_and_clock_without_a_per_file_term() {
        // The system client reports the batch's bytes and wall clock, not a
        // rate for each file, so the term is zero and the source says the
        // path the figure came from.
        let mut store = RateStore::default();
        let mut system = attempt(15_000_000, 30.0, 6, 0.0);
        system.source = "system batch";
        let recorded =
            record_attempt(&mut store, "file@host", "/srv/mod", &system, true, 1).unwrap();

        assert!((recorded.bytes_per_second - 500_000.0).abs() < 0.001);
        assert_eq!(recorded.per_file_seconds, 0.0);
        assert_eq!(recorded.rate_source, "system batch");
    }

    #[test]
    fn an_upload_record_survives_a_round_trip_and_replaces_the_probe_rate() {
        let dir = std::env::temp_dir().join("uksfta-rate-upload-round-trip");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("link-rates.json");
        let probe = Probe {
            system_mbps: 1.2,
            system_jobs: 2,
            native_one_mbps: 2.0,
            native_two_mbps: 3.0,
            native_whole_mbps: 1.7,
            read_mbps: 20.0,
        };

        let mut store = RateStore::default();
        record(&mut store, "file@host", "/srv/mod", &probe, 1_000);
        record_attempt(
            &mut store,
            "file@host",
            "/srv/mod",
            &attempt(20_000_000, 20.0, 10, 2_000_000.0),
            true,
            2_000,
        );
        save(&path, &store).unwrap();

        let loaded = load(&path);
        assert_eq!(loaded.rates.len(), 1);
        let rate = find(&loaded, "file@host", "/srv/mod").unwrap();
        assert_eq!(rate.measured_at, 2_000);
        assert!(rate.probe.is_none());
        assert!((rate.bytes_per_second - 1_000_000.0).abs() < 0.001);

        std::fs::remove_dir_all(&dir).ok();
    }
}
