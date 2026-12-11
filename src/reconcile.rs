//! Pure reconciliation & aggregation across heterogeneous telemetry sources.
//!
//! Enforces anti-double-counting and missing/stale honesty invariants:
//! - Mac apps: `knowledge_c` authoritative; `biome_local` fallback only if `knowledge_c` is unavailable.
//! - Mac active domains: Brave focus-intersected and RescueTime reported side-by-side, never summed.
//! - iPhone apps: `biome_iphone`.
//! - iPhone web domains: Safari synced + NextDNS bursts, deduplicated within the check-in gap.
//! - Any source marked `stale` or `unavailable` never contributes silent zeros to merged totals
//!   and always emits an explicit top-level note.

use crate::cluster::{cluster_domain_visits, cluster_timestamps, deduplicate_checkins};
use crate::config::Config;
use crate::domain::{app_label, app_to_watchlist_domain, normalize_target};
use crate::time::{attribute_domain_active_secs, classify_bucket, clip_to_day, merged_total_secs};
use crate::types::{
    AppTotal, BucketStats, CheckInSession, DayBucket, DayReport, DaySummary, DeviceKind,
    DistractionSummary, DomainTotal, DomainVisit, FocusInterval, MultiDayEnvelope, PresenceWindow,
    RescueTimeTotal, SourceId, SourceReport, SourceStatus, TargetDistractionStats,
};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Inputs collected from all local/remote sources for a date range.
#[derive(Debug, Clone, Default)]
pub struct CollectedTelemetry {
    pub sources: BTreeMap<SourceId, SourceMeta>,
    pub mac_presence: Vec<PresenceWindow>,
    pub kc_focus: Vec<FocusInterval>,
    pub biome_local_focus: Vec<FocusInterval>,
    pub biome_iphone_focus: Vec<FocusInterval>,
    pub brave_visits: Vec<DomainVisit>,
    pub safari_visits: Vec<DomainVisit>,
    pub nextdns_visits: Vec<DomainVisit>,
    /// Per-day RescueTime totals (never summed with Brave).
    pub rescuetime_by_day: BTreeMap<NaiveDate, Vec<RescueTimeTotal>>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SourceMeta {
    pub status: SourceStatus,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
}

impl SourceMeta {
    pub fn record(last_seen_at: Option<DateTime<Utc>>) -> Self {
        Self { status: SourceStatus::Record, last_seen_at, reason: None }
    }
    pub fn no_record(last_seen_at: Option<DateTime<Utc>>) -> Self {
        Self { status: SourceStatus::NoRecord, last_seen_at, reason: None }
    }
    pub fn stale(last_seen_at: Option<DateTime<Utc>>, reason: impl Into<String>) -> Self {
        Self { status: SourceStatus::Stale, last_seen_at, reason: Some(reason.into()) }
    }
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self { status: SourceStatus::Unavailable, last_seen_at: None, reason: Some(reason.into()) }
    }
}

/// Filter selector for `--device`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceFilter {
    All,
    Mac,
    Iphone,
}

impl DeviceFilter {
    pub fn matches(&self, d: &DeviceKind) -> bool {
        match self {
            DeviceFilter::All => true,
            DeviceFilter::Mac => matches!(d, DeviceKind::Mac),
            DeviceFilter::Iphone => matches!(d, DeviceKind::Iphone | DeviceKind::Ipad),
        }
    }
}

/// Build the unified multi-day envelope with honest source statuses, notes, and reconciled summaries.
pub fn build_envelope(
    days: &[NaiveDate],
    tz: Tz,
    cfg: &Config,
    telemetry: &CollectedTelemetry,
    device_filter: DeviceFilter,
) -> MultiDayEnvelope {
    let mut notes = telemetry.notes.clone();

    // Honesty rule: every stale or unavailable source MUST emit a top-level note.
    for (src, meta) in &telemetry.sources {
        match meta.status {
            SourceStatus::Unavailable => {
                let reason = meta.reason.as_deref().unwrap_or("unavailable");
                push_unique(&mut notes, format!("{}: unavailable ({reason})", src.key()));
            }
            SourceStatus::Stale => {
                let reason = meta.reason.as_deref().unwrap_or("stale data");
                push_unique(&mut notes, format!("{}: stale ({reason})", src.key()));
            }
            _ => {}
        }
    }

    let watchlist: BTreeSet<String> = cfg.watchlist.iter().map(|w| normalize_target(w)).collect();

    let day_reports: Vec<DayReport> = days
        .iter()
        .map(|&day| build_day_report(day, tz, cfg, telemetry, &watchlist, device_filter))
        .collect();

    MultiDayEnvelope {
        timezone: tz.name().to_string(),
        days: day_reports,
        notes,
    }
}

/// Reconcile a single day cleanly.
pub fn build_day_report(
    day: NaiveDate,
    tz: Tz,
    cfg: &Config,
    telemetry: &CollectedTelemetry,
    watchlist: &BTreeSet<String>,
    device_filter: DeviceFilter,
) -> DayReport {
    let mut source_reports: BTreeMap<String, SourceReport> = BTreeMap::new();

    // 1. Mac presence windows from knowledgeC
    let kc_meta = telemetry.sources.get(&SourceId::KnowledgeC);
    let kc_available = kc_meta.is_some_and(|m| matches!(m.status, SourceStatus::Record | SourceStatus::NoRecord | SourceStatus::Stale));

    let mac_presence_day: Vec<(DateTime<Utc>, DateTime<Utc>)> = if kc_available && device_filter.matches(&DeviceKind::Mac) {
        telemetry
            .mac_presence
            .iter()
            .filter_map(|p| clip_to_day(p.start, p.end, day, tz))
            .collect()
    } else {
        Vec::new()
    };

    // 2. Authoritative Mac app focus: knowledgeC if available, else biome_local fallback.
    let kc_focus_day = clip_focus_to_day(&telemetry.kc_focus, day, tz, device_filter);
    let biome_local_day = clip_focus_to_day(&telemetry.biome_local_focus, day, tz, device_filter);
    let use_biome_local_for_mac = !kc_available;

    let mac_focus_day: Vec<FocusInterval> = if use_biome_local_for_mac {
        biome_local_day.clone()
    } else {
        kc_focus_day.clone()
    };

    // 3. iPhone focus from biome_iphone.
    let iphone_focus_day = clip_focus_to_day(&telemetry.biome_iphone_focus, day, tz, device_filter);

    // 4. Browser focus windows for active domain attribution.
    let brave_focus: Vec<(DateTime<Utc>, DateTime<Utc>)> = mac_focus_day
        .iter()
        .filter(|f| f.app_id == "com.brave.Browser")
        .map(|f| (f.start, f.end))
        .collect();
    let safari_mac_focus: Vec<(DateTime<Utc>, DateTime<Utc>)> = mac_focus_day
        .iter()
        .filter(|f| f.app_id == "com.apple.Safari")
        .map(|f| (f.start, f.end))
        .collect();
    let safari_iphone_focus: Vec<(DateTime<Utc>, DateTime<Utc>)> = iphone_focus_day
        .iter()
        .filter(|f| f.app_id == "com.apple.mobilesafari")
        .map(|f| (f.start, f.end))
        .collect();

    // 5. Filter browser + DNS visits to `day` and `device_filter`.
    let brave_day = filter_visits_to_day(&telemetry.brave_visits, day, tz, device_filter);
    let safari_day = filter_visits_to_day(&telemetry.safari_visits, day, tz, device_filter);
    let mut nextdns_day = filter_visits_to_day(&telemetry.nextdns_visits, day, tz, device_filter);

    // Optional NextDNS cross-referencing against iPhone Mobile Safari focus windows when Biome is present.
    if cfg.nextdns.cross_ref_safari && !safari_iphone_focus.is_empty() && !nextdns_day.is_empty() {
        let pad = chrono::Duration::seconds(60);
        nextdns_day.retain(|v| {
            safari_iphone_focus
                .iter()
                .any(|&(s, e)| v.timestamp >= s - pad && v.timestamp <= e + pad)
        });
    }

    // 6. Compute active domain seconds provably bounded by browser focus!
    let mut active_by_domain: BTreeMap<(DeviceKind, String), u64> = BTreeMap::new();
    if !brave_day.is_empty() && !brave_focus.is_empty() {
        let pairs: Vec<(String, DateTime<Utc>)> = brave_day.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
        for (dom, secs) in attribute_domain_active_secs(&pairs, &brave_focus, cfg.checkin_gap_secs) {
            *active_by_domain.entry((DeviceKind::Mac, dom)).or_default() += secs;
        }
    }
    let safari_mac: Vec<&DomainVisit> = safari_day.iter().filter(|v| v.device == DeviceKind::Mac).collect();
    if !safari_mac.is_empty() && !safari_mac_focus.is_empty() {
        let pairs: Vec<(String, DateTime<Utc>)> = safari_mac.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
        for (dom, secs) in attribute_domain_active_secs(&pairs, &safari_mac_focus, cfg.checkin_gap_secs) {
            *active_by_domain.entry((DeviceKind::Mac, dom)).or_default() += secs;
        }
    }
    let safari_iphone: Vec<&DomainVisit> = safari_day.iter().filter(|v| v.device == DeviceKind::Iphone).collect();
    if !safari_iphone.is_empty() && !safari_iphone_focus.is_empty() {
        let pairs: Vec<(String, DateTime<Utc>)> = safari_iphone.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
        for (dom, secs) in attribute_domain_active_secs(&pairs, &safari_iphone_focus, cfg.checkin_gap_secs) {
            *active_by_domain.entry((DeviceKind::Iphone, dom)).or_default() += secs;
        }
    }

    // 7. Cluster domain visits into check-in sessions and deduplicate cross-source overlaps.
    let mut all_visits = Vec::with_capacity(brave_day.len() + safari_day.len() + nextdns_day.len());
    all_visits.extend(brave_day.iter().cloned());
    all_visits.extend(safari_day.iter().cloned());
    all_visits.extend(nextdns_day.iter().cloned());

    let domain_sessions = deduplicate_checkins(
        cluster_domain_visits(&all_visits, cfg.checkin_gap_secs, tz, cfg.buckets, &active_by_domain),
        cfg.checkin_gap_secs,
    );

    // 8. Also synthesize check-in sessions for native distraction apps (e.g. Instagram/X/YouTube/Reddit iOS apps)
    // so iPhone native app check-ins appear in distractions & checkins seamlessly!
    let mut all_distraction_sessions = domain_sessions.clone();
    let app_distraction_sessions = app_watchlist_sessions(&mac_focus_day, &iphone_focus_day, watchlist, cfg, tz);
    all_distraction_sessions.extend(app_distraction_sessions);
    all_distraction_sessions = deduplicate_checkins(all_distraction_sessions, cfg.checkin_gap_secs);

    // 9. Aggregate per-device app totals.
    let mut combined_focus = Vec::with_capacity(mac_focus_day.len() + iphone_focus_day.len());
    combined_focus.extend(mac_focus_day.iter().cloned());
    combined_focus.extend(iphone_focus_day.iter().cloned());
    let top_apps = aggregate_apps(&combined_focus);

    // 10. Aggregate domain totals.
    let top_domains = aggregate_domains(&domain_sessions);

    // 11. Aggregate distractions across watchlist.
    let distractions = aggregate_distractions(&all_distraction_sessions, &mac_focus_day, watchlist, tz, cfg.buckets);

    // 12. RescueTime side-by-side summary (Mac-only; never summed with Brave!).
    let rt_rows = if device_filter.matches(&DeviceKind::Mac) {
        telemetry.rescuetime_by_day.get(&day).cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let rescuetime_total_s = if rt_rows.is_empty() {
        None
    } else {
        Some(rt_rows.iter().map(|r| r.seconds).sum())
    };

    // 13. Populate honest per-source reports.
    for (src, meta) in &telemetry.sources {
        let rep = match meta.status {
            SourceStatus::Unavailable => SourceReport::unavailable(meta.reason.clone().unwrap_or_else(|| "unavailable".into())),
            SourceStatus::Stale => {
                let data = source_day_payload(*src, &mac_presence_day, &kc_focus_day, &biome_local_day, &iphone_focus_day, &brave_day, &safari_day, &nextdns_day, &rt_rows);
                SourceReport::stale(meta.last_seen_at, meta.reason.clone().unwrap_or_else(|| "stale".into()), data)
            }
            SourceStatus::Record | SourceStatus::NoRecord => {
                match source_day_payload(*src, &mac_presence_day, &kc_focus_day, &biome_local_day, &iphone_focus_day, &brave_day, &safari_day, &nextdns_day, &rt_rows) {
                    Some(data) => SourceReport::record(meta.last_seen_at, data),
                    None => SourceReport::no_record(meta.last_seen_at),
                }
            }
        };
        source_reports.insert(src.key().to_string(), rep);
    }

    // 14. Summary screen-on & activity bounds (None when source unavailable or filtered out — never silent zero!).
    let want_mac = device_filter.matches(&DeviceKind::Mac);
    let mac_screen_on_s = if !want_mac || !kc_available {
        None
    } else if !mac_presence_day.is_empty() {
        Some(merged_total_secs(&mac_presence_day))
    } else if !kc_focus_day.is_empty() {
        // Fallback to merged app focus if display/isBacklit had no rows that day.
        let spans: Vec<_> = kc_focus_day.iter().map(|f| (f.start, f.end)).collect();
        Some(merged_total_secs(&spans))
    } else {
        Some(0)
    };

    let first_mac_activity = mac_presence_day
        .iter()
        .map(|(s, _)| *s)
        .chain(mac_focus_day.iter().map(|f| f.start))
        .min();
    let last_mac_activity = mac_presence_day
        .iter()
        .map(|(_, e)| *e)
        .chain(mac_focus_day.iter().map(|f| f.end))
        .max();

    let mac_app_switches = if want_mac && (kc_available || !biome_local_day.is_empty()) {
        Some(mac_focus_day.len() as u32)
    } else {
        None
    };

    let want_iphone = device_filter.matches(&DeviceKind::Iphone);
    let biome_iphone_ok = telemetry
        .sources
        .get(&SourceId::BiomeIphone)
        .is_some_and(|m| matches!(m.status, SourceStatus::Record | SourceStatus::NoRecord | SourceStatus::Stale));
    let iphone_focus_s = if want_iphone && biome_iphone_ok {
        let spans: Vec<_> = iphone_focus_day.iter().map(|f| (f.start, f.end)).collect();
        Some(merged_total_secs(&spans))
    } else {
        None
    };
    let iphone_pickups = if want_iphone && biome_iphone_ok {
        let starts: Vec<_> = iphone_focus_day.iter().map(|f| f.start).collect();
        Some(cluster_timestamps(&starts, 120).len() as u32)
    } else {
        None
    };

    DayReport {
        day: day.to_string(),
        sources: source_reports,
        summary: DaySummary {
            mac_screen_on_s,
            first_mac_activity,
            last_mac_activity,
            mac_app_switches,
            iphone_focus_s,
            iphone_pickups,
            top_apps,
            top_domains,
            rescuetime_total_s,
            rescuetime_top: rt_rows.into_iter().take(15).collect(),
            distractions,
        },
    }
}

/// Extract check-in sessions for a specific target (domain or bundle ID) across days.
pub fn extract_target_checkins(
    target: &str,
    days: &[NaiveDate],
    tz: Tz,
    cfg: &Config,
    telemetry: &CollectedTelemetry,
    device_filter: DeviceFilter,
) -> Vec<CheckInSession> {
    let norm = normalize_target(target);
    let mut out = Vec::new();
    for &day in days {
        let kc_available = telemetry
            .sources
            .get(&SourceId::KnowledgeC)
            .is_some_and(|m| !matches!(m.status, SourceStatus::Unavailable));
        let mac_focus = if kc_available {
            clip_focus_to_day(&telemetry.kc_focus, day, tz, device_filter)
        } else {
            clip_focus_to_day(&telemetry.biome_local_focus, day, tz, device_filter)
        };
        let iphone_focus = clip_focus_to_day(&telemetry.biome_iphone_focus, day, tz, device_filter);

        let brave_focus: Vec<_> = mac_focus.iter().filter(|f| f.app_id == "com.brave.Browser").map(|f| (f.start, f.end)).collect();
        let safari_mac_focus: Vec<_> = mac_focus.iter().filter(|f| f.app_id == "com.apple.Safari").map(|f| (f.start, f.end)).collect();
        let safari_iphone_focus: Vec<_> = iphone_focus.iter().filter(|f| f.app_id == "com.apple.mobilesafari").map(|f| (f.start, f.end)).collect();

        let brave_day = filter_visits_to_day(&telemetry.brave_visits, day, tz, device_filter);
        let safari_day = filter_visits_to_day(&telemetry.safari_visits, day, tz, device_filter);
        let mut nextdns_day = filter_visits_to_day(&telemetry.nextdns_visits, day, tz, device_filter);
        if cfg.nextdns.cross_ref_safari && !safari_iphone_focus.is_empty() {
            let pad = chrono::Duration::seconds(60);
            nextdns_day.retain(|v| safari_iphone_focus.iter().any(|&(s, e)| v.timestamp >= s - pad && v.timestamp <= e + pad));
        }

        let mut active_by_domain: BTreeMap<(DeviceKind, String), u64> = BTreeMap::new();
        if !brave_day.is_empty() && !brave_focus.is_empty() {
            let pairs: Vec<_> = brave_day.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
            for (d, s) in attribute_domain_active_secs(&pairs, &brave_focus, cfg.checkin_gap_secs) {
                *active_by_domain.entry((DeviceKind::Mac, d)).or_default() += s;
            }
        }
        let safari_mac: Vec<_> = safari_day.iter().filter(|v| v.device == DeviceKind::Mac).collect();
        if !safari_mac.is_empty() && !safari_mac_focus.is_empty() {
            let pairs: Vec<_> = safari_mac.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
            for (d, s) in attribute_domain_active_secs(&pairs, &safari_mac_focus, cfg.checkin_gap_secs) {
                *active_by_domain.entry((DeviceKind::Mac, d)).or_default() += s;
            }
        }
        let safari_ip: Vec<_> = safari_day.iter().filter(|v| v.device == DeviceKind::Iphone).collect();
        if !safari_ip.is_empty() && !safari_iphone_focus.is_empty() {
            let pairs: Vec<_> = safari_ip.iter().map(|v| (v.domain.clone(), v.timestamp)).collect();
            for (d, s) in attribute_domain_active_secs(&pairs, &safari_iphone_focus, cfg.checkin_gap_secs) {
                *active_by_domain.entry((DeviceKind::Iphone, d)).or_default() += s;
            }
        }

        let matching_visits: Vec<DomainVisit> = brave_day
            .into_iter()
            .chain(safari_day)
            .chain(nextdns_day)
            .filter(|v| v.domain == norm)
            .collect();

        let mut day_sessions = cluster_domain_visits(&matching_visits, cfg.checkin_gap_secs, tz, cfg.buckets, &active_by_domain);

        // Also match native app intervals whose bundle_id, label, or mapped domain matches `norm`.
        let mut target_set = BTreeSet::new();
        target_set.insert(norm.clone());
        let app_sessions = app_watchlist_sessions(&mac_focus, &iphone_focus, &target_set, cfg, tz);
        day_sessions.extend(app_sessions);

        out.extend(deduplicate_checkins(day_sessions, cfg.checkin_gap_secs));
    }
    out.sort_unstable_by(|a, b| a.start.cmp(&b.start));
    out
}

fn app_watchlist_sessions(
    mac_focus: &[FocusInterval],
    iphone_focus: &[FocusInterval],
    watchlist: &BTreeSet<String>,
    cfg: &Config,
    tz: Tz,
) -> Vec<CheckInSession> {
    let mut grouped: BTreeMap<(DeviceKind, SourceId, String), Vec<(DateTime<Utc>, DateTime<Utc>)>> = BTreeMap::new();
    for f in mac_focus.iter().chain(iphone_focus.iter()) {
        let mapped = app_to_watchlist_domain(&f.app_id);
        let matched_target = if let Some(dom) = mapped.filter(|d| watchlist.contains(*d)) {
            Some(dom.to_string())
        } else if watchlist.contains(&f.app_id)
            || watchlist.contains(&f.app_id.to_ascii_lowercase())
            || watchlist.contains(&app_label(&f.app_id).to_ascii_lowercase())
        {
            Some(f.app_id.clone())
        } else {
            None
        };
        if let Some(target) = matched_target {
            grouped
                .entry((f.device.clone(), f.source, target))
                .or_default()
                .push((f.start, f.end));
        }
    }

    let mut out = Vec::new();
    let gap = chrono::Duration::seconds(cfg.checkin_gap_secs.max(1) as i64);
    for ((device, source, target), mut spans) in grouped {
        spans.sort_unstable_by_key(|&(s, e)| (s, e));
        let mut bursts: Vec<(DateTime<Utc>, DateTime<Utc>, u32, Vec<(DateTime<Utc>, DateTime<Utc>)>)> = Vec::new();
        for (s, e) in spans {
            match bursts.last_mut() {
                Some(b) if s <= b.1 + gap => {
                    b.1 = b.1.max(e);
                    b.2 = b.2.saturating_add(1);
                    b.3.push((s, e));
                }
                _ => bursts.push((s, e, 1, vec![(s, e)])),
            }
        }
        for (start, end, hits, segs) in bursts {
            out.push(CheckInSession {
                device: device.clone(),
                source,
                target: target.clone(),
                start,
                end,
                hit_count: hits,
                est_active_s: Some(merged_total_secs(&segs)),
                bucket: classify_bucket(start, tz, cfg.buckets),
            });
        }
    }
    out
}

fn source_day_payload(
    src: SourceId,
    mac_presence: &[(DateTime<Utc>, DateTime<Utc>)],
    kc_focus: &[FocusInterval],
    biome_local: &[FocusInterval],
    biome_iphone: &[FocusInterval],
    brave: &[DomainVisit],
    safari: &[DomainVisit],
    nextdns: &[DomainVisit],
    rt_rows: &[RescueTimeTotal],
) -> Option<serde_json::Value> {
    match src {
        SourceId::KnowledgeC => {
            if mac_presence.is_empty() && kc_focus.is_empty() {
                None
            } else {
                Some(json!({
                    "screen_on_s": merged_total_secs(mac_presence),
                    "app_intervals": kc_focus.len(),
                    "presence_windows": mac_presence.len(),
                }))
            }
        }
        SourceId::BiomeLocal => {
            if biome_local.is_empty() {
                None
            } else {
                let spans: Vec<_> = biome_local.iter().map(|f| (f.start, f.end)).collect();
                Some(json!({
                    "focus_s": merged_total_secs(&spans),
                    "app_intervals": biome_local.len(),
                }))
            }
        }
        SourceId::BiomeIphone => {
            if biome_iphone.is_empty() {
                None
            } else {
                let spans: Vec<_> = biome_iphone.iter().map(|f| (f.start, f.end)).collect();
                Some(json!({
                    "focus_s": merged_total_secs(&spans),
                    "app_intervals": biome_iphone.len(),
                }))
            }
        }
        SourceId::BraveHistory => {
            if brave.is_empty() {
                None
            } else {
                let domains: BTreeSet<&str> = brave.iter().map(|v| v.domain.as_str()).collect();
                Some(json!({
                    "visits": brave.len(),
                    "unique_domains": domains.len(),
                }))
            }
        }
        SourceId::SafariHistory => {
            if safari.is_empty() {
                None
            } else {
                let domains: BTreeSet<&str> = safari.iter().map(|v| v.domain.as_str()).collect();
                Some(json!({
                    "visits": safari.len(),
                    "unique_domains": domains.len(),
                }))
            }
        }
        SourceId::Rescuetime => {
            if rt_rows.is_empty() {
                None
            } else {
                let total_s: u64 = rt_rows.iter().map(|r| r.seconds).sum();
                Some(json!({
                    "total_s": total_s,
                    "activities": rt_rows.len(),
                }))
            }
        }
        SourceId::Nextdns => {
            if nextdns.is_empty() {
                None
            } else {
                let domains: BTreeSet<&str> = nextdns.iter().map(|v| v.domain.as_str()).collect();
                Some(json!({
                    "queries": nextdns.len(),
                    "unique_domains": domains.len(),
                    "kind": "checkins_only",
                }))
            }
        }
    }
}

pub fn clip_focus_to_day(
    intervals: &[FocusInterval],
    day: NaiveDate,
    tz: Tz,
    device_filter: DeviceFilter,
) -> Vec<FocusInterval> {
    intervals
        .iter()
        .filter(|f| device_filter.matches(&f.device))
        .filter_map(|f| {
            let (s, e) = clip_to_day(f.start, f.end, day, tz)?;
            Some(FocusInterval {
                device: f.device.clone(),
                source: f.source,
                app_id: f.app_id.clone(),
                domain: f.domain.clone(),
                start: s,
                end: e,
            })
        })
        .collect()
}

fn filter_visits_to_day(
    visits: &[DomainVisit],
    day: NaiveDate,
    tz: Tz,
    device_filter: DeviceFilter,
) -> Vec<DomainVisit> {
    let (ds, de) = crate::time::day_bounds_utc(day, tz);
    visits
        .iter()
        .filter(|v| device_filter.matches(&v.device) && v.timestamp >= ds && v.timestamp < de)
        .cloned()
        .collect()
}

fn aggregate_apps(focus: &[FocusInterval]) -> Vec<AppTotal> {
    let mut by_app: BTreeMap<(DeviceKind, String), (Vec<(DateTime<Utc>, DateTime<Utc>)>, u32)> = BTreeMap::new();
    for f in focus {
        let entry = by_app.entry((f.device.clone(), f.app_id.clone())).or_default();
        entry.0.push((f.start, f.end));
        entry.1 = entry.1.saturating_add(1);
    }
    let mut totals: Vec<AppTotal> = by_app
        .into_iter()
        .map(|((device, app_id), (spans, switches))| AppTotal {
            device,
            label: app_label(&app_id),
            app_id,
            focus_s: merged_total_secs(&spans),
            switches,
        })
        .filter(|a| a.focus_s > 0 || a.switches > 0)
        .collect();
    totals.sort_unstable_by(|a, b| b.focus_s.cmp(&a.focus_s).then_with(|| b.switches.cmp(&a.switches)));
    totals
}

fn aggregate_domains(sessions: &[CheckInSession]) -> Vec<DomainTotal> {
    let mut by_dom: BTreeMap<(DeviceKind, String), (u32, u32, Option<u64>)> = BTreeMap::new();
    for s in sessions {
        let entry = by_dom.entry((s.device.clone(), s.target.clone())).or_insert((0, 0, None));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.saturating_add(s.hit_count);
        if let Some(a) = s.est_active_s {
            entry.2 = Some(entry.2.unwrap_or(0).saturating_add(a));
        }
    }
    let mut out: Vec<DomainTotal> = by_dom
        .into_iter()
        .map(|((device, domain), (checkins, hits, est_active_s))| DomainTotal {
            device,
            domain,
            checkins,
            hits,
            est_active_s,
        })
        .collect();
    out.sort_unstable_by(|a, b| {
        b.est_active_s
            .unwrap_or(0)
            .cmp(&a.est_active_s.unwrap_or(0))
            .then_with(|| b.checkins.cmp(&a.checkins))
            .then_with(|| b.hits.cmp(&a.hits))
    });
    out
}

fn aggregate_distractions(
    sessions: &[CheckInSession],
    mac_focus: &[FocusInterval],
    watchlist: &BTreeSet<String>,
    tz: Tz,
    buckets: crate::types::BucketHours,
) -> DistractionSummary {
    let mut by_bucket: BTreeMap<String, BucketStats> = DayBucket::ALL
        .iter()
        .map(|b| (b.key().to_string(), BucketStats::default()))
        .collect();
    let mut by_target: BTreeMap<(String, DeviceKind), TargetDistractionStats> = BTreeMap::new();
    let mut total_checkins: u32 = 0;
    let mut work_checkins: u32 = 0;

    for s in sessions {
        if !watchlist.contains(&s.target) && !watchlist.contains(&s.target.to_ascii_lowercase()) {
            continue;
        }
        total_checkins = total_checkins.saturating_add(1);
        if s.bucket == DayBucket::Work {
            work_checkins = work_checkins.saturating_add(1);
        }
        let bstat = by_bucket.entry(s.bucket.key().to_string()).or_default();
        bstat.checkins = bstat.checkins.saturating_add(1);
        if let Some(a) = s.est_active_s {
            bstat.est_active_s = bstat.est_active_s.saturating_add(a);
        }

        let tstat = by_target
            .entry((s.target.clone(), s.device.clone()))
            .or_insert_with(|| TargetDistractionStats {
                target: s.target.clone(),
                device: s.device.clone(),
                checkins: 0,
                hits: 0,
                est_active_s: None,
                work_checkins: 0,
                evening_checkins: 0,
            });
        tstat.checkins = tstat.checkins.saturating_add(1);
        tstat.hits = tstat.hits.saturating_add(s.hit_count);
        if let Some(a) = s.est_active_s {
            tstat.est_active_s = Some(tstat.est_active_s.unwrap_or(0).saturating_add(a));
        }
        if s.bucket == DayBucket::Work {
            tstat.work_checkins = tstat.work_checkins.saturating_add(1);
        } else if s.bucket == DayBucket::Evening {
            tstat.evening_checkins = tstat.evening_checkins.saturating_add(1);
        }
    }

    // Work-hour app switch rate (switches per active work hour on Mac).
    let work_focus: Vec<&FocusInterval> = mac_focus
        .iter()
        .filter(|f| classify_bucket(f.start, tz, buckets) == DayBucket::Work)
        .collect();
    let work_switches_per_hour = if work_focus.is_empty() {
        None
    } else {
        let spans: Vec<_> = work_focus.iter().map(|f| (f.start, f.end)).collect();
        let active_s = merged_total_secs(&spans);
        if active_s >= 300 {
            Some(((work_focus.len() as f64) / (active_s as f64 / 3600.0)).round() as u32)
        } else {
            None
        }
    };

    let mut targets: Vec<TargetDistractionStats> = by_target.into_values().collect();
    targets.sort_unstable_by(|a, b| b.checkins.cmp(&a.checkins).then_with(|| b.est_active_s.cmp(&a.est_active_s)));

    DistractionSummary {
        total_checkins,
        work_checkins,
        work_switches_per_hour,
        by_bucket,
        by_target: targets,
    }
}

fn push_unique(notes: &mut Vec<String>, note: String) {
    if !notes.contains(&note) {
        notes.push(note);
    }
}
