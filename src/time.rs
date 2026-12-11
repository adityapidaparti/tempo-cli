//! Pure time-interval math: DST-safe civil day clipping, interval union,
//! intersection, away-gap detection, and day-bucket classification. No I/O.

use crate::types::{BucketHours, DayBucket};
use chrono::{DateTime, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use std::collections::BTreeMap;

/// Exact UTC instant of the start of a local civil day (`00:00:00` in `tz`).
///
/// Handles DST fall-back (picks the earlier of the two ambiguous midnights)
/// and DST spring-forward across midnight (e.g. Havana, Santiago, Beirut:
/// advances minute-by-minute to the first valid local instant of that day).
pub fn local_day_start_utc(day: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let midnight = NaiveDateTime::new(day, NaiveTime::MIN);
    match tz.from_local_datetime(&midnight) {
        LocalResult::Single(dt) => dt.with_timezone(&Utc),
        LocalResult::Ambiguous(earliest, _) => earliest.with_timezone(&Utc),
        LocalResult::None => {
            // Midnight itself was skipped by DST; step forward until a valid local instant appears.
            for mins in 1..=180 {
                let candidate = midnight + Duration::minutes(mins);
                match tz.from_local_datetime(&candidate) {
                    LocalResult::Single(dt) => return dt.with_timezone(&Utc),
                    LocalResult::Ambiguous(earliest, _) => return earliest.with_timezone(&Utc),
                    LocalResult::None => continue,
                }
            }
            // Fallback (unreachable for any IANA zone)
            DateTime::<Utc>::from_naive_utc_and_offset(midnight, Utc)
        }
    }
}

/// `[day_start, next_day_start)` in UTC for a civil day in `tz`.
pub fn day_bounds_utc(day: NaiveDate, tz: Tz) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = local_day_start_utc(day, tz);
    let end = local_day_start_utc(day + Duration::days(1), tz);
    (start, end)
}

/// Clip an interval `[start, end)` across local civil days in `tz`.
///
/// Invariants:
/// - Returns empty if `end <= start`.
/// - Every returned `(day, seg_start, seg_end)` satisfies `day_start <= seg_start < seg_end <= day_end`.
/// - The sum of `(seg_end - seg_start)` across all returned segments equals `end - start`.
pub fn clip_interval_to_days(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    tz: Tz,
) -> Vec<(NaiveDate, DateTime<Utc>, DateTime<Utc>)> {
    if end <= start {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = start;
    // Determine initial civil day from cursor in `tz`.
    let mut day = cursor.with_timezone(&tz).date_naive();
    // Guard against cursor falling just before `local_day_start_utc(day)` due to fall-back edge cases.
    while local_day_start_utc(day, tz) > cursor {
        day -= Duration::days(1);
    }
    while cursor < end {
        let next_day = day + Duration::days(1);
        let next_start = local_day_start_utc(next_day, tz);
        if next_start <= cursor {
            day = next_day;
            continue;
        }
        let seg_end = end.min(next_start);
        if seg_end > cursor {
            out.push((day, cursor, seg_end));
        }
        cursor = seg_end;
        day = next_day;
    }
    out
}

/// Clip `[start, end)` to a single local civil day `[day_start, day_end)`.
pub fn clip_to_day(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    day: NaiveDate,
    tz: Tz,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if end <= start {
        return None;
    }
    let (ds, de) = day_bounds_utc(day, tz);
    let s = start.max(ds);
    let e = end.min(de);
    (e > s).then_some((s, e))
}

/// Merge arbitrary intervals into sorted, strictly disjoint, non-empty intervals.
///
/// Degenerate intervals (`end <= start`) are discarded.
pub fn merge_spans(spans: &[(DateTime<Utc>, DateTime<Utc>)]) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut valid: Vec<(DateTime<Utc>, DateTime<Utc>)> =
        spans.iter().copied().filter(|(s, e)| e > s).collect();
    if valid.is_empty() {
        return Vec::new();
    }
    valid.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::with_capacity(valid.len());
    for (s, e) in valid {
        match merged.last_mut() {
            Some((_, last_e)) if s <= *last_e => {
                if e > *last_e {
                    *last_e = e;
                }
            }
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// Exact duration in whole milliseconds of a list of spans (caller should merge first if overlaps exist).
pub fn spans_total_ms(spans: &[(DateTime<Utc>, DateTime<Utc>)]) -> u64 {
    spans
        .iter()
        .map(|(s, e)| (*e - *s).num_milliseconds().max(0) as u64)
        .sum()
}

/// Total duration in whole seconds of merged (non-overlapping) spans.
/// Uses exact integer division after summing milliseconds so sub-second segments cannot round above wall-clock.
pub fn merged_total_secs(spans: &[(DateTime<Utc>, DateTime<Utc>)]) -> u64 {
    let merged = merge_spans(spans);
    spans_total_ms(&merged) / 1000
}

/// Compute the intersection of two interval sets (each normalized via `merge_spans`).
pub fn intersect_spans(
    a: &[(DateTime<Utc>, DateTime<Utc>)],
    b: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let a = merge_spans(a);
    let b = merge_spans(b);
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let s = a[i].0.max(b[j].0);
        let e = a[i].1.min(b[j].1);
        if e > s {
            out.push((s, e));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Partition browser active focus time across domains using chronologically sorted visits.
///
/// Each visit `(domain, ts)` claims at most `[ts, min(next_visit_ts, ts + max_dwell_s))`,
/// ensuring all claimed domain intervals are **mutually disjoint** before intersecting with
/// `browser_focus`. This provably guarantees:
///
///   `sum_over_domains(active_ms) <= total_ms(merge_spans(browser_focus))`
///
/// and therefore `sum_over_domains(active_s) <= merged_total_secs(browser_focus)`,
/// preventing background-tab inflation under all possible visit patterns.
pub fn attribute_domain_active_secs(
    visits: &[(String, DateTime<Utc>)],
    browser_focus: &[(DateTime<Utc>, DateTime<Utc>)],
    max_dwell_secs: u64,
) -> BTreeMap<String, u64> {
    if visits.is_empty() || browser_focus.is_empty() || max_dwell_secs == 0 {
        return BTreeMap::new();
    }
    let focus = merge_spans(browser_focus);
    if focus.is_empty() {
        return BTreeMap::new();
    }

    let mut sorted: Vec<(&str, DateTime<Utc>)> = visits.iter().map(|(d, t)| (d.as_str(), *t)).collect();
    sorted.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));

    let max_dwell = Duration::seconds(max_dwell_secs.min(86_400) as i64);
    let mut per_domain_spans: BTreeMap<&str, Vec<(DateTime<Utc>, DateTime<Utc>)>> = BTreeMap::new();

    for idx in 0..sorted.len() {
        let (domain, start) = sorted[idx];
        let cap_end = start + max_dwell;
        let end = if idx + 1 < sorted.len() {
            sorted[idx + 1].1.min(cap_end)
        } else {
            cap_end
        };
        if end > start {
            per_domain_spans.entry(domain).or_default().push((start, end));
        }
    }

    let mut per_domain_secs = BTreeMap::new();
    for (domain, spans) in per_domain_spans {
        let inter = intersect_spans(&spans, &focus);
        let secs = spans_total_ms(&inter) / 1000;
        if secs > 0 {
            per_domain_secs.insert(domain.to_string(), secs);
        }
    }
    per_domain_secs
}

/// Find screen-off / away gaps of at least `min_gap_secs` between consecutive merged presence windows.
pub fn find_away_gaps(
    presence: &[(DateTime<Utc>, DateTime<Utc>)],
    min_gap_secs: u64,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let merged = merge_spans(presence);
    let mut gaps = Vec::new();
    for pair in merged.windows(2) {
        let gap_start = pair[0].1;
        let gap_end = pair[1].0;
        let gap_s = (gap_end - gap_start).num_seconds();
        if gap_s >= min_gap_secs as i64 {
            gaps.push((gap_start, gap_end));
        }
    }
    gaps
}

/// Classify a UTC instant into a `DayBucket` in `tz`.
pub fn classify_bucket(ts: DateTime<Utc>, tz: Tz, hours: BucketHours) -> DayBucket {
    let local_hour = ts.with_timezone(&tz).hour();
    hours.classify(local_hour)
}
