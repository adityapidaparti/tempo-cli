//! Pure check-in burst clustering and cross-source deduplication. No I/O.

use crate::time::classify_bucket;
use crate::types::{BucketHours, CheckInSession, DeviceKind, DomainVisit, SourceId};
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use std::collections::BTreeMap;

/// A clustered burst of timestamps separated by strictly more than `gap_secs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimestampCluster {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub hit_count: u32,
}

/// Cluster arbitrary timestamps into sorted, disjoint bursts separated by strictly `> gap_secs`.
///
/// Invariants (for `gap_secs > 0`):
/// - Empty input -> empty output.
/// - Non-empty input -> `1 <= out.len() <= timestamps.len()`.
/// - `sum(c.hit_count) == timestamps.len()`.
/// - `c.start <= c.end` for all `c`.
/// - `out[i+1].start - out[i].end > Duration::seconds(gap_secs)` for all adjacent clusters.
pub fn cluster_timestamps(timestamps: &[DateTime<Utc>], gap_secs: u64) -> Vec<TimestampCluster> {
    if timestamps.is_empty() {
        return Vec::new();
    }
    let mut sorted = timestamps.to_vec();
    sorted.sort_unstable();
    let gap = Duration::seconds(gap_secs.clamp(1, 2_592_000) as i64);

    let mut clusters: Vec<TimestampCluster> = Vec::new();
    for ts in sorted {
        match clusters.last_mut() {
            Some(cur) if ts - cur.end <= gap => {
                cur.end = ts;
                cur.hit_count = cur.hit_count.saturating_add(1);
            }
            _ => clusters.push(TimestampCluster {
                start: ts,
                end: ts,
                hit_count: 1,
            }),
        }
    }
    clusters
}

/// Cluster raw domain visits into `CheckInSession` bursts grouped by `(device, source, domain)`.
///
/// `active_by_domain` optionally provides browser-focus-intersected active seconds per `(device, domain)`.
/// For DNS-only sources (`SourceId::Nextdns`), `est_active_s` is always `None`.
pub fn cluster_domain_visits(
    visits: &[DomainVisit],
    gap_secs: u64,
    tz: Tz,
    buckets: BucketHours,
    active_by_domain: &BTreeMap<(DeviceKind, String), u64>,
) -> Vec<CheckInSession> {
    let mut grouped: BTreeMap<(DeviceKind, SourceId, String), Vec<DateTime<Utc>>> = BTreeMap::new();
    for v in visits {
        grouped
            .entry((v.device.clone(), v.source, v.domain.clone()))
            .or_default()
            .push(v.timestamp);
    }

    let mut sessions = Vec::new();
    for ((device, source, domain), times) in grouped {
        let clusters = cluster_timestamps(&times, gap_secs);
        let total_hits: u64 = clusters.iter().map(|c| c.hit_count as u64).sum();
        let total_active = if source == SourceId::Nextdns {
            None
        } else {
            active_by_domain.get(&(device.clone(), domain.clone())).copied()
        };

        // Distribute domain active seconds proportionally across bursts (preserving exact sum == total_active).
        let mut remaining_active = total_active.unwrap_or(0);
        let n_clusters = clusters.len();
        for (idx, c) in clusters.into_iter().enumerate() {
            let est_active_s = total_active.map(|tot| {
                if idx + 1 == n_clusters {
                    remaining_active
                } else {
                    let share = ((tot as u128) * (c.hit_count as u128) / (total_hits as u128)) as u64;
                    let share = share.min(remaining_active);
                    remaining_active = remaining_active.saturating_sub(share);
                    share
                }
            });

            let bucket = classify_bucket(c.start, tz, buckets);
            sessions.push(CheckInSession {
                device: device.clone(),
                source,
                target: domain.clone(),
                start: c.start,
                end: c.end,
                hit_count: c.hit_count,
                est_active_s,
                bucket,
            });
        }
    }

    sessions.sort_unstable_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.device.cmp(&b.device))
            .then_with(|| a.target.cmp(&b.target))
    });
    sessions
}

/// Deduplicate overlapping check-ins for the same `(device, target)` across sources
/// (e.g. Safari iCloud synced visits + NextDNS DNS bursts within `gap_secs`).
///
/// Properties:
/// - Idempotent: calling twice yields the exact same result.
/// - Never inflates session count: `out.len() <= sessions.len()`.
/// - Prefers richer sources (non-NextDNS / having `est_active_s`) when merging two overlapping bursts.
pub fn deduplicate_checkins(mut sessions: Vec<CheckInSession>, gap_secs: u64) -> Vec<CheckInSession> {
    if sessions.len() <= 1 {
        return sessions;
    }
    let gap = Duration::seconds(gap_secs.clamp(1, 2_592_000) as i64);

    // Group by (device, target) to merge overlapping windows cleanly.
    let mut by_key: BTreeMap<(DeviceKind, String), Vec<CheckInSession>> = BTreeMap::new();
    for s in sessions.drain(..) {
        by_key.entry((s.device.clone(), s.target.clone())).or_default().push(s);
    }

    let mut out = Vec::new();
    for (_, mut list) in by_key {
        list.sort_unstable_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
        let mut merged: Vec<CheckInSession> = Vec::with_capacity(list.len());
        for s in list {
            match merged.last_mut() {
                Some(prev) if s.start <= prev.end + gap => {
                    prev.end = prev.end.max(s.end);
                    prev.hit_count = prev.hit_count.saturating_add(s.hit_count);
                    // Prefer non-DNS source and preserve measured active seconds if either has it.
                    if prev.source == SourceId::Nextdns {
                        prev.source = s.source;
                    }
                    prev.est_active_s = match (prev.est_active_s, s.est_active_s) {
                        (Some(a), Some(b)) => Some(a.saturating_add(b)),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                }
                _ => merged.push(s),
            }
        }
        out.extend(merged);
    }

    out.sort_unstable_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.device.cmp(&b.device))
            .then_with(|| a.target.cmp(&b.target))
    });
    out
}
