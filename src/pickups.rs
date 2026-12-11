//! Pure pickup-session and app-switching analysis, strictly segregated by device. No I/O.
//!
//! Models phone pickups (idle gap >= `pickup_gap_secs`, default 120s) and per-app
//! switching cadence (`switches`, `focus_s`, `avg_visit_s`, work vs. evening split)
//! so Mac and iPhone attention patterns can be assessed cleanly without conflating devices.

use crate::domain::app_label;
use crate::time::{classify_bucket, merged_total_secs};
use crate::types::{BucketHours, DayBucket, DeviceKind, FocusInterval};
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Default idle gap between consecutive focus intervals to start a new pickup session (2 min).
pub const DEFAULT_PICKUP_GAP_SECS: u64 = 120;

/// One pickup / usage session on a single device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickupSession {
    pub device: DeviceKind,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub duration_s: u64,
    pub first_app_id: String,
    pub first_app_label: String,
    pub apps_used: Vec<String>,
    pub switches: u32,
    pub bucket: DayBucket,
}

/// Per-app switching & dwell summary on a single device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSwitchStats {
    pub device: DeviceKind,
    pub app_id: String,
    pub label: String,
    pub focus_s: u64,
    pub switches: u32,
    pub avg_visit_s: u64,
    pub first_on_pickup: u32,
    pub work_switches: u32,
    pub evening_switches: u32,
}

/// Complete segregated pickup & app-switching report for one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePickupSummary {
    pub device: DeviceKind,
    pub total_pickups: u32,
    pub total_switches: u32,
    pub total_focus_s: u64,
    pub switches_per_hour: Option<u32>,
    pub by_bucket: BTreeMap<String, BucketPickupStats>,
    pub top_first_apps: Vec<FirstAppCount>,
    pub app_switches: Vec<AppSwitchStats>,
    pub sessions: Vec<PickupSession>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketPickupStats {
    pub pickups: u32,
    pub switches: u32,
    pub focus_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstAppCount {
    pub app_id: String,
    pub label: String,
    pub pickups: u32,
    pub work_pickups: u32,
    pub evening_pickups: u32,
}

/// Group focus intervals into pickup sessions for a single device (ignoring intervals from other devices).
///
/// Invariants (for `gap_secs > 0`):
/// - Strictly filtered to `device`.
/// - Every valid interval (`end > start`) contributes to exactly one session:
///   `sum(session.switches) == valid_intervals_for_device.len()`.
/// - Sessions are sorted by `start` and consecutive sessions are separated by `> gap_secs`.
/// - Order-independent with respect to input slice ordering.
pub fn build_pickup_sessions(
    intervals: &[FocusInterval],
    device: &DeviceKind,
    gap_secs: u64,
    tz: Tz,
    buckets: BucketHours,
) -> Vec<PickupSession> {
    let mut valid: Vec<&FocusInterval> = intervals
        .iter()
        .filter(|f| &f.device == device && f.end > f.start)
        .collect();
    if valid.is_empty() {
        return Vec::new();
    }

    valid.sort_unstable_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.app_id.cmp(&b.app_id))
    });

    let gap = Duration::seconds(gap_secs.max(1).min(86_400) as i64);

    struct Acc {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        first_app_id: String,
        apps_seen: Vec<String>,
        spans: Vec<(DateTime<Utc>, DateTime<Utc>)>,
        switches: u32,
    }

    let mut groups: Vec<Acc> = Vec::new();
    for f in valid {
        match groups.last_mut() {
            Some(cur) if f.start - cur.end <= gap => {
                if f.end > cur.end {
                    cur.end = f.end;
                }
                cur.switches = cur.switches.saturating_add(1);
                cur.spans.push((f.start, f.end));
                let lbl = app_label(&f.app_id);
                if !cur.apps_seen.contains(&lbl) {
                    cur.apps_seen.push(lbl);
                }
            }
            _ => {
                let lbl = app_label(&f.app_id);
                groups.push(Acc {
                    start: f.start,
                    end: f.end,
                    first_app_id: f.app_id.clone(),
                    apps_seen: vec![lbl],
                    spans: vec![(f.start, f.end)],
                    switches: 1,
                });
            }
        }
    }

    groups
        .into_iter()
        .map(|g| {
            let duration_s = merged_total_secs(&g.spans);
            let bucket = classify_bucket(g.start, tz, buckets);
            PickupSession {
                device: device.clone(),
                start: g.start,
                end: g.end,
                duration_s,
                first_app_label: app_label(&g.first_app_id),
                first_app_id: g.first_app_id,
                apps_used: g.apps_seen,
                switches: g.switches,
                bucket,
            }
        })
        .collect()
}

/// Build the full segregated pickup + app-switching summary for one device.
pub fn summarize_device_pickups(
    intervals: &[FocusInterval],
    device: &DeviceKind,
    gap_secs: u64,
    tz: Tz,
    buckets: BucketHours,
) -> DevicePickupSummary {
    let valid: Vec<&FocusInterval> = intervals
        .iter()
        .filter(|f| &f.device == device && f.end > f.start)
        .collect();
    let sessions = build_pickup_sessions(intervals, device, gap_secs, tz, buckets);

    let mut by_bucket: BTreeMap<String, BucketPickupStats> = DayBucket::ALL
        .iter()
        .map(|b| (b.key().to_string(), BucketPickupStats::default()))
        .collect();

    let mut first_apps: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
    for s in &sessions {
        let b = by_bucket.entry(s.bucket.key().to_string()).or_default();
        b.pickups = b.pickups.saturating_add(1);
        b.switches = b.switches.saturating_add(s.switches);
        b.focus_s = b.focus_s.saturating_add(s.duration_s);

        let entry = first_apps.entry(s.first_app_id.clone()).or_default();
        entry.0 = entry.0.saturating_add(1);
        if s.bucket == DayBucket::Work {
            entry.1 = entry.1.saturating_add(1);
        } else if s.bucket == DayBucket::Evening {
            entry.2 = entry.2.saturating_add(1);
        }
    }

    let mut top_first_apps: Vec<FirstAppCount> = first_apps
        .iter()
        .map(|(app_id, &(pickups, work_pickups, evening_pickups))| FirstAppCount {
            app_id: app_id.clone(),
            label: app_label(app_id),
            pickups,
            work_pickups,
            evening_pickups,
        })
        .collect();
    top_first_apps.sort_unstable_by(|a, b| b.pickups.cmp(&a.pickups).then_with(|| a.label.cmp(&b.label)));

    // Per-app switching stats
    let mut by_app: BTreeMap<String, (Vec<(DateTime<Utc>, DateTime<Utc>)>, u32, u32, u32)> = BTreeMap::new();
    let mut all_spans = Vec::with_capacity(valid.len());
    for f in &valid {
        all_spans.push((f.start, f.end));
        let entry = by_app.entry(f.app_id.clone()).or_default();
        entry.0.push((f.start, f.end));
        entry.1 = entry.1.saturating_add(1);
        match classify_bucket(f.start, tz, buckets) {
            DayBucket::Work => entry.2 = entry.2.saturating_add(1),
            DayBucket::Evening => entry.3 = entry.3.saturating_add(1),
            _ => {}
        }
    }

    let mut app_switches: Vec<AppSwitchStats> = by_app
        .into_iter()
        .map(|(app_id, (spans, switches, work_switches, evening_switches))| {
            let focus_s = merged_total_secs(&spans);
            let avg_visit_s = focus_s / u64::from(switches);
            let first_on_pickup = first_apps.get(&app_id).map(|v| v.0).unwrap_or(0);
            AppSwitchStats {
                device: device.clone(),
                label: app_label(&app_id),
                app_id,
                focus_s,
                switches,
                avg_visit_s,
                first_on_pickup,
                work_switches,
                evening_switches,
            }
        })
        .collect();
    app_switches.sort_unstable_by(|a, b| b.switches.cmp(&a.switches).then_with(|| b.focus_s.cmp(&a.focus_s)));

    let total_focus_s = merged_total_secs(&all_spans);
    let total_switches = valid.len() as u32;
    let total_pickups = sessions.len() as u32;
    let switches_per_hour = if total_focus_s >= 300 {
        Some(((total_switches as f64) / (total_focus_s as f64 / 3600.0)).round() as u32)
    } else {
        None
    };

    DevicePickupSummary {
        device: device.clone(),
        total_pickups,
        total_switches,
        total_focus_s,
        switches_per_hour,
        by_bucket,
        top_first_apps,
        app_switches,
        sessions,
    }
}
