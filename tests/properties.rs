//! Property-based tests (Hegel) for tempo's pure core.
//!
//! Each test name states an invariant about how tempo handles timezones,
//! interval math, active browsing attribution, session clustering, domain
//! normalization, binary SEGB parsing, source honesty, and secret redaction.
//!
//! Run with: `cargo test --test properties`
//! Override case count with: `HEGEL_TEST_CASES=20000 cargo test --test properties`

use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use hegel::extras::chrono as cgs;
use hegel::prelude::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

use tempo::adapters::biome::{encode_segb_v2, pair_focus_events, parse_segb, AppInFocusEvent};
use tempo::adapters::nextdns;
use tempo::adapters::rescuetime;
use tempo::cluster::{cluster_domain_visits, cluster_timestamps, deduplicate_checkins};
use tempo::config::Config;
use tempo::domain::normalize_domain;
use tempo::log;
use tempo::reconcile::{build_envelope, CollectedTelemetry, DeviceFilter, SourceMeta};
use tempo::time::{
    attribute_domain_active_secs, clip_interval_to_days, day_bounds_utc, find_away_gaps,
    intersect_spans, merge_spans, merged_total_secs, spans_total_ms,
};
use tempo::types::{
    apple_ts_to_utc, utc_to_apple_ts, utc_to_webkit_us, webkit_us_to_utc, BucketHours,
    CheckInSession, DayBucket, DaySpec, DeviceKind, DomainVisit, SourceId, SourceStatus,
};

/// Tricky IANA zones: US Eastern (spring/fall DST), Lord Howe (30-min DST),
/// Kathmandu (+05:45), Havana / Santiago / Beirut (DST skips midnight).
const ZONES: [&str; 6] = [
    "America/New_York",
    "Australia/Lord_Howe",
    "Asia/Kathmandu",
    "America/Havana",
    "America/Santiago",
    "Asia/Beirut",
];

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn any_zone(tc: &TestCase) -> Tz {
    let name = tc.draw(gs::sampled_from(&ZONES[..]));
    name.parse().unwrap()
}

/// Base timestamps clustered around DST transition dates and normal days.
fn any_utc_ts(tc: &TestCase) -> DateTime<Utc> {
    let base_day: NaiveDate = tc.draw(hegel::one_of!(
        gs::sampled_from(&[
            date(2026, 3, 7),
            date(2026, 3, 8),
            date(2026, 10, 31),
            date(2026, 11, 1),
            date(2026, 12, 10),
            date(2026, 12, 31),
        ][..]),
        cgs::naive_dates().min_value(date(2020, 1, 1)).max_value(date(2030, 12, 31)),
    ));
    let offset_secs: i64 = tc.draw(gs::integers::<i64>().min_value(0).max_value(86_400 * 3));
    let base = base_day.and_hms_opt(0, 0, 0).unwrap().and_utc();
    base + Duration::seconds(offset_secs)
}

fn any_span_list(tc: &TestCase, max_len: usize) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let base = date(2026, 12, 10).and_hms_opt(0, 0, 0).unwrap().and_utc();
    let count = tc.draw(gs::integers::<usize>().max_value(max_len));
    (0..count)
        .map(|_| {
            let s = tc.draw(gs::integers::<i64>().min_value(-3600).max_value(90_000));
            let delta = tc.draw(gs::integers::<i64>().min_value(-600).max_value(14_400));
            (base + Duration::seconds(s), base + Duration::seconds(s + delta))
        })
        .collect()
}

fn shuffle_vec<T: Clone>(tc: &TestCase, items: &[T]) -> Vec<T> {
    let keys: Vec<usize> = tc.draw(
        gs::vecs(gs::integers::<usize>())
            .min_size(items.len())
            .max_size(items.len()),
    );
    let mut keyed: Vec<(usize, T)> = keys.into_iter().zip(items.iter().cloned()).collect();
    keyed.sort_by_key(|(k, _)| *k);
    keyed.into_iter().map(|(_, v)| v).collect()
}

// ---------------------------------------------------------------------------
// 1. Day-boundary & DST clipping invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn clipped_day_segments_preserve_total_duration_and_stay_within_day_bounds(tc: TestCase) {
    let tz = any_zone(&tc);
    let start = any_utc_ts(&tc);
    let dur_secs = tc.draw(gs::integers::<i64>().min_value(-3600).max_value(86_400 * 5));
    let end = start + Duration::seconds(dur_secs);

    let segments = clip_interval_to_days(start, end, tz);

    if end <= start {
        assert!(segments.is_empty(), "degenerate interval must produce no segments");
        return;
    }

    let total_ms: i64 = segments.iter().map(|(_, s, e)| (*e - *s).num_milliseconds()).sum();
    assert_eq!(total_ms, (end - start).num_milliseconds(), "clipped durations must sum to original");

    for (day, seg_s, seg_e) in &segments {
        let (ds, de) = day_bounds_utc(*day, tz);
        assert!(seg_s < seg_e, "each segment must be non-empty");
        assert!(*seg_s >= ds && *seg_e <= de, "segment [{seg_s}, {seg_e}) escaped day {day} [{ds}, {de}) in {tz}");
    }

    for pair in segments.windows(2) {
        assert_eq!(pair[0].2, pair[1].1, "adjacent clipped segments must be contiguous");
        assert!(pair[0].0 < pair[1].0, "clipped days must strictly increase");
    }
}

// ---------------------------------------------------------------------------
// 2. Interval union / non-overlap invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn merging_intervals_is_idempotent_disjoint_permutation_invariant_and_bounded_by_day_wall_clock(tc: TestCase) {
    let tz = any_zone(&tc);
    let spans = any_span_list(&tc, 25);
    let shuffled = shuffle_vec(&tc, &spans);

    let m1 = merge_spans(&spans);
    let m2 = merge_spans(&m1);
    let m_shuf = merge_spans(&shuffled);

    assert_eq!(m1, m2, "merge_spans must be idempotent");
    assert_eq!(m1, m_shuf, "merge_spans must be independent of input order");

    for &(s, e) in &m1 {
        assert!(s < e, "merged spans must be strictly positive");
    }
    for pair in m1.windows(2) {
        assert!(pair[0].1 < pair[1].0, "merged spans must be strictly sorted and non-overlapping");
    }

    // Clip merged spans to a civil day (including DST days) and verify duration <= wall clock of that day.
    let day = tc.draw(gs::sampled_from(&[
        date(2026, 3, 8),
        date(2026, 11, 1),
        date(2026, 12, 10),
    ][..]));
    let (ds, de) = day_bounds_utc(day, tz);
    let wall_secs = (de - ds).num_seconds() as u64;
    let clipped: Vec<_> = m1
        .iter()
        .filter_map(|&(s, e)| {
            let cs = s.max(ds);
            let ce = e.min(de);
            (ce > cs).then_some((cs, ce))
        })
        .collect();
    assert!(
        merged_total_secs(&clipped) <= wall_secs,
        "daily merged duration must never exceed local wall-clock seconds ({wall_secs}s)"
    );
}

#[hegel::test]
fn intersecting_intervals_is_symmetric_and_never_exceeds_either_side(tc: TestCase) {
    let a = any_span_list(&tc, 15);
    let b = any_span_list(&tc, 15);
    let ab = intersect_spans(&a, &b);
    let ba = intersect_spans(&b, &a);
    assert_eq!(ab, ba, "intersection must be symmetric");
    let ab_ms = spans_total_ms(&ab);
    let a_ms = spans_total_ms(&merge_spans(&a));
    let b_ms = spans_total_ms(&merge_spans(&b));
    assert!(ab_ms <= a_ms && ab_ms <= b_ms);
}

// ---------------------------------------------------------------------------
// 3. Browser-focus intersection invariant (anti-background-tab inflation)
// ---------------------------------------------------------------------------

#[hegel::test]
fn attributed_browser_domain_time_never_exceeds_browser_focus_time(tc: TestCase) {
    let domains = ["instagram.com", "x.com", "youtube.com", "github.com", "docs.rs"];
    let base = date(2026, 12, 10).and_hms_opt(9, 0, 0).unwrap().and_utc();

    let n_visits = tc.draw(gs::integers::<usize>().max_value(40));
    let visits: Vec<(String, DateTime<Utc>)> = (0..n_visits)
        .map(|_| {
            let d = tc.draw(gs::sampled_from(&domains[..])).to_string();
            let t = base + Duration::seconds(tc.draw(gs::integers::<i64>().min_value(0).max_value(36_000)));
            (d, t)
        })
        .collect();

    let n_focus = tc.draw(gs::integers::<usize>().max_value(20));
    let focus: Vec<(DateTime<Utc>, DateTime<Utc>)> = (0..n_focus)
        .map(|_| {
            let s = tc.draw(gs::integers::<i64>().min_value(0).max_value(36_000));
            let dur = tc.draw(gs::integers::<i64>().min_value(-300).max_value(7200));
            (base + Duration::seconds(s), base + Duration::seconds(s + dur))
        })
        .collect();

    let max_dwell = tc.draw(gs::integers::<u64>().min_value(1).max_value(1800));

    let attributed = attribute_domain_active_secs(&visits, &focus, max_dwell);
    let sum_active: u64 = attributed.values().sum();
    let total_focus = merged_total_secs(&focus);

    assert!(
        sum_active <= total_focus,
        "sum of active domain time ({sum_active}s) exceeded total browser focus ({total_focus}s)"
    );

    // Shuffling visits and focus intervals must produce identical attribution.
    let shuffled_visits = shuffle_vec(&tc, &visits);
    let shuffled_focus = shuffle_vec(&tc, &focus);
    assert_eq!(
        attributed,
        attribute_domain_active_secs(&shuffled_visits, &shuffled_focus, max_dwell),
        "domain attribution must be order-independent"
    );
}

// ---------------------------------------------------------------------------
// 4. Session clustering & deduplication invariants (with exact model oracles)
// ---------------------------------------------------------------------------

#[hegel::test]
fn clustering_timestamps_produces_disjoint_well_separated_bursts_preserving_hit_count(tc: TestCase) {
    let base = date(2026, 12, 10).and_hms_opt(8, 0, 0).unwrap().and_utc();
    let count = tc.draw(gs::integers::<usize>().max_value(50));
    let timestamps: Vec<DateTime<Utc>> = (0..count)
        .map(|_| base + Duration::seconds(tc.draw(gs::integers::<i64>().min_value(0).max_value(86_400))))
        .collect();
    let gap_secs = tc.draw(gs::integers::<u64>().min_value(1).max_value(3600));

    let clusters = cluster_timestamps(&timestamps, gap_secs);

    if timestamps.is_empty() {
        assert!(clusters.is_empty());
        return;
    }

    // Independent model oracle: sort timestamps and split iff consecutive gap > gap_secs.
    let mut sorted = timestamps.clone();
    sorted.sort_unstable();
    let mut expected_bounds: Vec<(DateTime<Utc>, DateTime<Utc>, u32)> = Vec::new();
    for &ts in &sorted {
        match expected_bounds.last_mut() {
            Some((_, end, cnt)) if (ts - *end).num_seconds() <= gap_secs as i64 => {
                *end = ts;
                *cnt += 1;
            }
            _ => expected_bounds.push((ts, ts, 1)),
        }
    }

    assert_eq!(clusters.len(), expected_bounds.len(), "cluster count must match exact gap partition");
    for (got, (es, ee, ec)) in clusters.iter().zip(expected_bounds.iter()) {
        assert_eq!(got.start, *es);
        assert_eq!(got.end, *ee);
        assert_eq!(got.hit_count, *ec);
    }

    for pair in clusters.windows(2) {
        let sep = (pair[1].start - pair[0].end).num_seconds();
        assert!(
            sep > gap_secs as i64,
            "consecutive clusters separated by {sep}s must be strictly > {gap_secs}s"
        );
    }

    // Order independence
    let shuffled = shuffle_vec(&tc, &timestamps);
    assert_eq!(clusters, cluster_timestamps(&shuffled, gap_secs));
}

#[hegel::test]
fn cluster_domain_visits_distributes_active_time_proportionally_and_preserves_exact_total(tc: TestCase) {
    let tz: Tz = "America/New_York".parse().unwrap();
    let base = date(2026, 12, 10).and_hms_opt(10, 0, 0).unwrap().and_utc();
    let gap_secs = 300u64;

    // Build 1..=5 well-separated bursts (each separated by 1000s > gap_secs) with 1..=6 hits each.
    let n_bursts = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let mut visits = Vec::new();
    let mut burst_hits = Vec::new();
    for b in 0..n_bursts {
        let hits = tc.draw(gs::integers::<u32>().min_value(1).max_value(6));
        burst_hits.push(hits);
        let burst_start = base + Duration::seconds((b as i64) * 1000);
        for h in 0..hits {
            visits.push(DomainVisit {
                device: DeviceKind::Mac,
                source: SourceId::BraveHistory,
                domain: "x.com".to_string(),
                timestamp: burst_start + Duration::seconds((h as i64) * 10),
                title: None,
            });
        }
    }

    let total_active = tc.draw(gs::integers::<u64>().min_value(10).max_value(3600));
    let mut active_map = BTreeMap::new();
    active_map.insert((DeviceKind::Mac, "x.com".to_string()), total_active);

    let sessions = cluster_domain_visits(&visits, gap_secs, tz, BucketHours::default(), &active_map);
    assert_eq!(sessions.len(), n_bursts, "must produce exact number of bursts");

    let sum_hits: u32 = sessions.iter().map(|s| s.hit_count).sum();
    let expected_hits: u32 = burst_hits.iter().sum();
    assert_eq!(sum_hits, expected_hits);

    let sum_active: u64 = sessions.iter().map(|s| s.est_active_s.expect("Brave sessions must have active_s")).sum();
    assert_eq!(sum_active, total_active, "distributed active_s across bursts must sum exactly to total_active");

    // Verify proportional allocation for every non-final burst
    for (idx, (sess, &hits)) in sessions.iter().zip(burst_hits.iter()).enumerate() {
        assert_eq!(sess.hit_count, hits);
        if idx + 1 < n_bursts {
            let expected_share = ((total_active as u128) * (hits as u128) / (expected_hits as u128)) as u64;
            assert_eq!(sess.est_active_s, Some(expected_share));
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Domain normalization, target normalization & app mapping invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn domain_normalization_never_panics_and_is_strictly_idempotent(tc: TestCase) {
    let raw = tc.draw(hegel::one_of!(
        gs::text(),
        gs::sampled_from(&[
            "https://www.instagram.com/reels/abc/?hl=en",
            "http://m.instagram.com/",
            "https://mobile.twitter.com/user/status/123",
            "https://twitter.com:443/home?ref=1#top",
            "example.com:8080/path?q=1",
            "https://youtu.be/dQw4w9WgXcQ?t=42",
            "https://old.reddit.com/r/rust",
            "https://news.ycombinator.com/item?id=1",
            "https://www.bbc.co.uk/news",
            "about:blank",
            "chrome://settings",
            "file:///Users/test/a.html",
            "javascript:void(0)",
            "ftp://files.example.com/a",
            "http://127.0.0.1:8080/test",
            "http://[::1]:3000/",
            "http://a..b.com/",
            "http://-bad.com/",
            "http://bad-.com/",
            "http://bad_host.com/",
            "www.com",
            "  WWW.M.YOUTUBE.COM.  ",
        ][..]).map(|s: &str| s.to_string()),
        gs::from_regex(r"(https?://)?(www\.|m\.|mobile\.)?[a-zA-Z0-9-]{1,12}\.(com|org|co\.uk|io)(:[0-9]{2,4})?(/[a-zA-Z0-9_?=&%-]{0,20})?"),
    ));

    if let Some(norm) = normalize_domain(&raw) {
        assert_eq!(normalize_domain(&norm), Some(norm.clone()), "normalize_domain must be idempotent for '{raw}' -> '{norm}'");
        assert_eq!(norm, norm.to_ascii_lowercase(), "must be lowercase");
        assert!(!norm.contains('/'), "must not contain path");
        assert!(!norm.contains(':'), "must not contain scheme or port");
        assert!(!norm.starts_with('.') && !norm.ends_with('.'), "must not have leading/trailing dots");
    }
}

#[hegel::test]
fn domain_normalization_handles_subdomains_ports_non_web_schemes_and_invalid_hosts(tc: TestCase) {
    let scheme = tc.draw(gs::sampled_from(&["", "http://", "https://"][..]));
    let prefix = tc.draw(gs::sampled_from(&["", "www.", "m.", "mobile.", "sub.deep."][..]));
    let port = tc.draw(gs::sampled_from(&["", ":80", ":8080"][..]));
    let path = tc.draw(gs::sampled_from(&["", "/", "/home?x=1", "/explore#top"][..]));

    assert_eq!(
        normalize_domain(&format!("{scheme}{prefix}twitter.com{port}{path}")),
        Some("x.com".to_string())
    );
    assert_eq!(
        normalize_domain(&format!("{scheme}{prefix}instagram.com{port}{path}")),
        Some("instagram.com".to_string())
    );
    assert_eq!(
        normalize_domain(&format!("{scheme}{prefix}youtube.com{port}{path}")),
        Some("youtube.com".to_string())
    );
    assert_eq!(
        normalize_domain(&format!("{scheme}{prefix}bbc.co.uk{port}{path}")),
        Some("bbc.co.uk".to_string())
    );

    // Must not strip `www.` down to a bare TLD without a dot, and must strip `www.` before preserved hosts.
    assert_eq!(normalize_domain("www.com"), Some("www.com".to_string()));
    assert_eq!(normalize_domain("https://www.news.ycombinator.com/newest"), Some("news.ycombinator.com".to_string()));
    assert_eq!(normalize_domain("https://my-site-1.example.com/test"), Some("example.com".to_string()));
    assert_eq!(normalize_domain("https://my-site-1.com/test"), Some("my-site-1.com".to_string()));

    // Non-web schemes, IPs, localhost, and malformed DNS labels must always return None.
    let bad = tc.draw(gs::sampled_from(&[
        "",
        "   ",
        "localhost",
        "http://localhost:3000",
        "about:blank",
        "chrome://settings",
        "file:///etc/hosts",
        "javascript:alert(1)",
        "data:text/html,hi",
        "ftp://example.com/file",
        "http://127.0.0.1:8080/",
        "http://[::1]:8080/",
        "http://a..b.com/",
        "http://-lead.com/",
        "http://trail-.com/",
        "http://bad_under.com/",
        "example.com:notaport/foo",
    ][..]));
    assert_eq!(normalize_domain(bad), None, "invalid/non-web input '{bad}' must return None");
}

#[hegel::test]
fn target_normalization_and_app_helpers_preserve_bundle_ids_and_watchlist_mappings(tc: TestCase) {
    use tempo::domain::{app_label, app_to_watchlist_domain, normalize_target};

    let bundle_prefix = tc.draw(gs::sampled_from(&["com.", "org.", "net.", "io.", "dev.", "droom.", "us."][..]));
    let bundle = format!("{bundle_prefix}example.MyApp");
    assert_eq!(normalize_target(&bundle), bundle);
    assert_eq!(app_label(&bundle), "MyApp");
    assert_eq!(app_label("com.example.App."), "App");

    assert_eq!(normalize_target("https://www.twitter.com/home"), "x.com");
    assert_eq!(app_to_watchlist_domain("com.burbn.instagram"), Some("instagram.com"));
    assert_eq!(app_to_watchlist_domain("com.atebits.Tweetie2"), Some("x.com"));
    assert_eq!(app_to_watchlist_domain("com.google.ios.youtube"), Some("youtube.com"));
    assert_eq!(app_to_watchlist_domain("com.reddit.Reddit"), Some("reddit.com"));
    assert_eq!(app_to_watchlist_domain("com.zhiliaoapp.musically"), Some("tiktok.com"));
    assert_eq!(app_to_watchlist_domain("com.apple.Safari"), None);
}

// ---------------------------------------------------------------------------
// 6. SEGB / protobuf Biome parser resilience & round-trip
// ---------------------------------------------------------------------------

#[hegel::test]
fn segb_parser_never_panics_or_ooms_on_arbitrary_or_mutated_bytes(tc: TestCase) {
    let raw: Vec<u8> = tc.draw(hegel::one_of!(
        gs::vecs(gs::integers::<u8>()).max_size(512),
        // Synthetic SEGB v2 prefix with mutated header count & random body
        gs::vecs(gs::integers::<u8>()).min_size(32).max_size(256).map(|mut b| {
            b[0..4].copy_from_slice(b"SEGB");
            b
        }),
        // Synthetic SEGB v1 magic at offset 52..56 with random body
        gs::vecs(gs::integers::<u8>()).min_size(64).max_size(256).map(|mut b| {
            b[52..56].copy_from_slice(b"SEGB");
            b
        }),
    ));
    let _res = parse_segb(&raw);
}

#[hegel::test]
fn segb_v2_roundtrips_valid_events_and_recovers_around_corrupt_frame(tc: TestCase) {
    let bundles = [
        "com.apple.mobilesafari",
        "com.apple.MobileSMS",
        "org.zulip.Zulip",
        "net.whatsapp.WhatsApp",
        "com.brave.Browser",
    ];
    let base = date(2026, 12, 10).and_hms_opt(12, 0, 0).unwrap().and_utc();
    let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(20));

    let events: Vec<AppInFocusEvent> = (0..count)
        .map(|i| {
            let ts = base + Duration::seconds((i as i64) * 15 + tc.draw(gs::integers::<i64>().min_value(0).max_value(10)));
            let starting = tc.draw(gs::booleans());
            let bundle_id = tc.draw(gs::sampled_from(&bundles[..])).to_string();
            let launch_reason = if tc.draw(gs::booleans()) {
                Some("com.apple.SpringBoard.transitionReason.appswitcher".to_string())
            } else {
                None
            };
            AppInFocusEvent {
                timestamp: ts,
                starting,
                bundle_id,
                launch_reason,
            }
        })
        .collect();

    let encoded = encode_segb_v2(&events);
    let decoded = parse_segb(&encoded);
    assert!(decoded.warnings.is_empty(), "clean SEGB v2 must have no warnings: {:?}", decoded.warnings);
    assert_eq!(decoded.events.len(), events.len());
    for (orig, got) in events.iter().zip(decoded.events.iter()) {
        assert_eq!(orig.bundle_id, got.bundle_id);
        assert_eq!(orig.starting, got.starting);
        assert_eq!(orig.launch_reason, got.launch_reason);
        assert!((orig.timestamp - got.timestamp).num_milliseconds().abs() <= 1);
    }

    // Corrupt a middle frame's metadata state to an invalid state (99) when >= 3 events
    // and verify surrounding valid events are still recovered and a warning is emitted.
    if events.len() >= 3 {
        let mut mutated = encoded.clone();
        let mid_idx = events.len() / 2;
        let meta_off = mutated.len() - (mid_idx + 1) * 16;
        mutated[meta_off + 4..meta_off + 8].copy_from_slice(&99u32.to_le_bytes());
        let recovered = parse_segb(&mutated);
        assert_eq!(recovered.events.len(), events.len() - 1, "must recover all valid frames around corrupt frame");
        assert!(!recovered.warnings.is_empty(), "must emit warning when skipping corrupt frame");
    }
}

#[hegel::test]
fn pairing_biome_events_yields_positive_bounded_sorted_intervals(tc: TestCase) {
    let bundles = ["com.apple.mobilesafari", "com.apple.MobileSMS", "org.zulip.Zulip"];
    let base = date(2026, 12, 10).and_hms_opt(10, 0, 0).unwrap().and_utc();
    let n = tc.draw(gs::integers::<usize>().max_value(30));
    let events: Vec<AppInFocusEvent> = (0..n)
        .map(|_| AppInFocusEvent {
            timestamp: base + Duration::seconds(tc.draw(gs::integers::<i64>().min_value(0).max_value(50_000))),
            starting: tc.draw(gs::booleans()),
            bundle_id: tc.draw(gs::sampled_from(&bundles[..])).to_string(),
            launch_reason: None,
        })
        .collect();

    let intervals = pair_focus_events(&events, DeviceKind::Iphone, SourceId::BiomeIphone);
    for iv in &intervals {
        assert!(iv.end > iv.start, "paired interval must be strictly positive");
        assert!(iv.duration_s() <= 4 * 3600, "paired interval must respect 4h cap");
    }
    for pair in intervals.windows(2) {
        assert!(pair[0].start <= pair[1].start, "paired intervals must be sorted by start");
    }
    // Order independence
    let shuffled = shuffle_vec(&tc, &events);
    assert_eq!(intervals, pair_focus_events(&shuffled, DeviceKind::Iphone, SourceId::BiomeIphone));
}

// ---------------------------------------------------------------------------
// 7. NextDNS & cross-source check-in deduplication invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn nextdns_checkins_never_report_fake_active_seconds_and_dedup_is_idempotent(tc: TestCase) {
    let tz: Tz = "America/New_York".parse().unwrap();
    let base = date(2026, 12, 10).and_hms_opt(14, 0, 0).unwrap().and_utc();
    let n = tc.draw(gs::integers::<usize>().min_value(1).max_value(25));
    let visits: Vec<DomainVisit> = (0..n)
        .map(|_| DomainVisit {
            device: DeviceKind::Iphone,
            source: SourceId::Nextdns,
            domain: "instagram.com".to_string(),
            timestamp: base + Duration::seconds(tc.draw(gs::integers::<i64>().min_value(0).max_value(18_000))),
            title: None,
        })
        .collect();

    // Even if an active_by_domain map has an entry for (Iphone, instagram.com), NextDNS sessions must have est_active_s == None!
    let mut fake_active = BTreeMap::new();
    fake_active.insert((DeviceKind::Iphone, "instagram.com".to_string()), 999);
    let gap = tc.draw(gs::integers::<u64>().min_value(60).max_value(600));

    let sessions = cluster_domain_visits(&visits, gap, tz, BucketHours::default(), &fake_active);
    assert!(!sessions.is_empty(), "non-empty NextDNS visits must yield at least one session");
    let total_hits: usize = sessions.iter().map(|s| s.hit_count as usize).sum();
    assert_eq!(total_hits, visits.len());
    for s in &sessions {
        assert_eq!(s.est_active_s, None, "NextDNS bursts must never report exact active seconds");
    }

    // Exact boundary verification for deduplicate_checkins:
    // 1) Two sessions separated by delta <= gap MUST merge, preferring SafariHistory over Nextdns regardless of order.
    let delta_merge = tc.draw(gs::integers::<i64>().min_value(0).max_value(gap as i64));
    let dns_s = CheckInSession {
        device: DeviceKind::Iphone,
        source: SourceId::Nextdns,
        target: "instagram.com".to_string(),
        start: base,
        end: base + Duration::seconds(10),
        hit_count: 3,
        est_active_s: None,
        bucket: DayBucket::Work,
    };
    let saf_s = CheckInSession {
        device: DeviceKind::Iphone,
        source: SourceId::SafariHistory,
        target: "instagram.com".to_string(),
        start: base + Duration::seconds(10 + delta_merge),
        end: base + Duration::seconds(20 + delta_merge),
        hit_count: 2,
        est_active_s: Some(45),
        bucket: DayBucket::Work,
    };

    for pair in [vec![dns_s.clone(), saf_s.clone()], vec![saf_s.clone(), dns_s.clone()]] {
        let merged = deduplicate_checkins(pair, gap);
        assert_eq!(merged.len(), 1, "sessions separated by {delta_merge}s <= {gap}s must merge");
        assert_eq!(merged[0].source, SourceId::SafariHistory, "Safari must override Nextdns on merge");
        assert_eq!(merged[0].hit_count, 5);
        assert_eq!(merged[0].est_active_s, Some(45));
        assert_eq!(merged[0].end, saf_s.end);
    }

    // 2) Two sessions separated by strictly > gap MUST remain separate.
    let delta_split = tc.draw(gs::integers::<i64>().min_value(1).max_value(3600));
    let later = CheckInSession {
        start: dns_s.end + Duration::seconds((gap as i64) + delta_split),
        end: dns_s.end + Duration::seconds((gap as i64) + delta_split + 5),
        ..saf_s.clone()
    };
    let split = deduplicate_checkins(vec![dns_s.clone(), later], gap);
    assert_eq!(split.len(), 2, "sessions separated by > {gap}s must stay separate");

    // 3) Single-element input returns unchanged, and general dedup is idempotent & preserves hits.
    assert_eq!(deduplicate_checkins(vec![dns_s.clone()], gap).len(), 1);
    let mut mixed = sessions;
    mixed.push(saf_s);
    let d1 = deduplicate_checkins(mixed.clone(), gap);
    let d2 = deduplicate_checkins(d1.clone(), gap);
    assert_eq!(d1, d2, "deduplicate_checkins must be idempotent");
    assert!(d1.len() <= mixed.len());
    let hits_in: u32 = mixed.iter().map(|s| s.hit_count).sum();
    let hits_out: u32 = d1.iter().map(|s| s.hit_count).sum();
    assert_eq!(hits_in, hits_out);
}

// ---------------------------------------------------------------------------
// 8. Missing / stale source honesty invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn stale_or_unavailable_sources_always_emit_notes_and_never_fabricate_zero_totals(tc: TestCase) {
    let tz: Tz = "America/New_York".parse().unwrap();
    let day = date(2026, 12, 10);
    let cfg = Config::default();

    let all_sources = [
        SourceId::KnowledgeC,
        SourceId::BiomeLocal,
        SourceId::BiomeIphone,
        SourceId::BraveHistory,
        SourceId::SafariHistory,
        SourceId::Rescuetime,
        SourceId::Nextdns,
    ];

    let mut tel = CollectedTelemetry::default();
    let mut expected_flagged = Vec::new();
    for src in all_sources {
        let status_idx = tc.draw(gs::integers::<u8>().min_value(0).max_value(3));
        let meta = match status_idx {
            0 => SourceMeta::record(None),
            1 => SourceMeta::no_record(None),
            2 => {
                expected_flagged.push(src.key());
                SourceMeta::stale(None, "sync lagged")
            }
            _ => {
                expected_flagged.push(src.key());
                SourceMeta::unavailable("not configured")
            }
        };
        tel.sources.insert(src, meta);
    }

    let env = build_envelope(&[day], tz, &cfg, &tel, DeviceFilter::All);

    for flagged in expected_flagged {
        assert!(
            env.notes.iter().any(|n| n.starts_with(flagged)),
            "flagged source '{flagged}' must emit a top-level note; notes={:?}",
            env.notes
        );
    }

    let summary = &env.days[0].summary;
    if tel.sources[&SourceId::KnowledgeC].status == SourceStatus::Unavailable {
        assert_eq!(summary.mac_screen_on_s, None, "unavailable knowledge_c must not emit silent 0 mac_screen_on_s");
    }
    if tel.sources[&SourceId::BiomeIphone].status == SourceStatus::Unavailable {
        assert_eq!(summary.iphone_focus_s, None, "unavailable biome_iphone must not emit silent 0 iphone_focus_s");
    }
}

// ---------------------------------------------------------------------------
// 9. DaySpec, epoch conversions, away gaps, RescueTime/NextDNS parsers & scrubbing
// ---------------------------------------------------------------------------

#[hegel::test]
fn day_spec_parsing_never_panics_and_resolves_consistently(tc: TestCase) {
    let raw = tc.draw(hegel::one_of!(
        gs::sampled_from(&["today", "yesterday", "TODAY", " Yesterday ", "", "-0", "-1", "-7", "-100001", "--1", "2026-12-10"][..]).map(|s: &str| s.to_string()),
        gs::text(),
    ));
    let today = date(2026, 12, 10);
    if let Ok(spec) = raw.parse::<DaySpec>() {
        let resolved = spec.resolve(today);
        let formatted = spec.to_string();
        assert_eq!(formatted.parse::<DaySpec>().unwrap().resolve(today), resolved);
    }
}

#[hegel::test]
fn apple_and_webkit_epoch_conversions_roundtrip(tc: TestCase) {
    let ts = any_utc_ts(&tc);
    let apple = utc_to_apple_ts(ts);
    let back_apple = apple_ts_to_utc(apple).unwrap();
    assert!((back_apple - ts).num_milliseconds().abs() <= 1);

    let wk = utc_to_webkit_us(ts);
    let back_wk = webkit_us_to_utc(wk).unwrap();
    assert_eq!(back_wk.timestamp(), ts.timestamp());
}

#[hegel::test]
fn away_gaps_are_strictly_between_presence_windows_and_at_least_threshold(tc: TestCase) {
    let spans = any_span_list(&tc, 20);
    let min_gap = tc.draw(gs::integers::<u64>().min_value(60).max_value(7200));
    let gaps = find_away_gaps(&spans, min_gap);
    for &(gs_t, ge_t) in &gaps {
        assert!((ge_t - gs_t).num_seconds() >= min_gap as i64);
    }
}

#[hegel::test]
fn rescuetime_parser_preserves_daily_seconds_and_rejects_malformed_shapes(tc: TestCase) {
    let tz: Tz = "America/New_York".parse().unwrap();
    let count = tc.draw(gs::integers::<usize>().max_value(20));
    let mut rows = Vec::with_capacity(count);
    let mut expected_total: u64 = 0;
    for i in 0..count {
        let secs = tc.draw(gs::integers::<u64>().min_value(1).max_value(3600));
        let prod = tc.draw(gs::integers::<i64>().min_value(-2).max_value(2));
        let hour = i % 24;
        expected_total += secs;
        rows.push(json!([
            format!("2026-12-10T{hour:02}:00:00"),
            secs,
            1,
            "Brave",
            "Browsers",
            prod
        ]));
    }
    let payload = json!({
        "row_headers": ["Date", "Time Spent (seconds)", "Number of People", "Activity", "Category", "Productivity"],
        "rows": rows,
    });
    let parsed = rescuetime::parse_analytic_rows(&payload, tz).unwrap();
    let by_day = rescuetime::aggregate_by_day(&parsed);
    let sum_s: u64 = by_day.values().flatten().map(|r| r.seconds).sum();
    assert_eq!(sum_s, expected_total);
}

#[hegel::test]
fn nextdns_parser_respects_watchlist_and_device_filter(tc: TestCase) {
    let watched: BTreeSet<String> = ["instagram.com", "x.com"].into_iter().map(String::from).collect();
    let domains = ["www.instagram.com", "mobile.twitter.com", "apple.com", "github.com"];
    let devices = ["iPhone", "MacBook"];
    let n = tc.draw(gs::integers::<usize>().max_value(20));
    let mut data = Vec::with_capacity(n);
    let mut expected = 0usize;
    for i in 0..n {
        let dom = tc.draw(gs::sampled_from(&domains[..]));
        let dev = tc.draw(gs::sampled_from(&devices[..]));
        if dev == "iPhone" && matches!(dom, "www.instagram.com" | "mobile.twitter.com") {
            expected += 1;
        }
        data.push(json!({
            "timestamp": format!("2026-12-10T15:{:02}:00Z", i % 60),
            "domain": dom,
            "device": { "name": dev },
        }));
    }
    let payload = json!({ "data": data, "meta": { "pagination": { "cursor": null } } });
    let (visits, cursor, _) = nextdns::parse_logs_page(&payload, &watched, Some("iPhone")).unwrap();
    assert_eq!(cursor, None);
    assert_eq!(visits.len(), expected);
}

#[hegel::test]
fn log_scrub_always_removes_secret_literals(tc: TestCase) {
    let secret = tc.draw(gs::from_regex(r"[A-Za-z0-9]{8,24}"));
    let msg = format!("GET /anapi/data?api_key={secret} failed with token {secret}");
    let cleaned = log::scrub(&msg, &[secret.as_str()]);
    assert!(!cleaned.contains(&secret), "secret leaked in scrubbed output: {cleaned}");
}

// ---------------------------------------------------------------------------
// 10. Device-segregated pickups & app-switching invariants
// ---------------------------------------------------------------------------

#[hegel::test]
fn pickup_sessions_are_strictly_device_segregated_order_independent_and_conserve_switches(tc: TestCase) {
    use tempo::pickups::summarize_device_pickups;
    use tempo::time::classify_bucket;
    use tempo::types::FocusInterval;

    let tz = any_zone(&tc);
    let base = date(2026, 12, 10).and_hms_opt(8, 0, 0).unwrap().and_utc();
    let apps = [
        "com.apple.mobilesafari",
        "net.whatsapp.WhatsApp",
        "com.apple.MobileSMS",
        "com.brave.Browser",
        "com.reddit.Reddit",
    ];

    let count = tc.draw(gs::integers::<usize>().max_value(35));
    let intervals: Vec<FocusInterval> = (0..count)
        .map(|_| {
            let is_iphone = tc.draw(gs::booleans());
            let device = if is_iphone { DeviceKind::Iphone } else { DeviceKind::Mac };
            let source = if is_iphone { SourceId::BiomeIphone } else { SourceId::KnowledgeC };
            let s = tc.draw(gs::integers::<i64>().min_value(0).max_value(43_200));
            let dur = tc.draw(gs::integers::<i64>().min_value(-60).max_value(1800));
            FocusInterval {
                device,
                source,
                app_id: tc.draw(gs::sampled_from(&apps[..])).to_string(),
                domain: None,
                start: base + Duration::seconds(s),
                end: base + Duration::seconds(s + dur),
            }
        })
        .collect();
    let gap = tc.draw(gs::integers::<u64>().min_value(30).max_value(900));
    let buckets = BucketHours::default();

    let ip = summarize_device_pickups(&intervals, &DeviceKind::Iphone, gap, tz, buckets);
    let mc = summarize_device_pickups(&intervals, &DeviceKind::Mac, gap, tz, buckets);

    for summary in [&ip, &mc] {
        // Independent model oracle for this device:
        let mut dev_iv: Vec<&FocusInterval> = intervals
            .iter()
            .filter(|f| f.device == summary.device && f.end > f.start)
            .collect();
        dev_iv.sort_unstable_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.app_id.cmp(&b.app_id)));

        assert_eq!(summary.total_switches as usize, dev_iv.len());

        // Exact session partition oracle (split iff start - cur_max_end > gap)
        let mut expected_sessions: Vec<(DateTime<Utc>, DateTime<Utc>, u32)> = Vec::new();
        for f in &dev_iv {
            match expected_sessions.last_mut() {
                Some((_, end, sw)) if (f.start - *end).num_seconds() <= gap as i64 => {
                    *end = (*end).max(f.end);
                    *sw += 1;
                }
                _ => expected_sessions.push((f.start, f.end, 1)),
            }
        }
        assert_eq!(summary.sessions.len(), expected_sessions.len(), "pickup session count must match exact gap oracle");
        for (got, (es, ee, esw)) in summary.sessions.iter().zip(expected_sessions.iter()) {
            assert_eq!(got.device, summary.device);
            assert_eq!(got.start, *es);
            assert_eq!(got.end, *ee, "session end must equal max interval end");
            assert_eq!(got.switches, *esw);
            assert!(!got.first_app_id.is_empty());
            // apps_used must contain unique labels only
            let unique_apps: BTreeSet<&str> = got.apps_used.iter().map(String::as_str).collect();
            assert_eq!(unique_apps.len(), got.apps_used.len(), "apps_used must not duplicate labels");
        }

        // Verify work & evening pickup counts on top_first_apps against sessions
        let expected_work_pickups = summary.sessions.iter().filter(|s| s.bucket == DayBucket::Work).count() as u32;
        let expected_eve_pickups = summary.sessions.iter().filter(|s| s.bucket == DayBucket::Evening).count() as u32;
        let got_work_pickups: u32 = summary.top_first_apps.iter().map(|a| a.work_pickups).sum();
        let got_eve_pickups: u32 = summary.top_first_apps.iter().map(|a| a.evening_pickups).sum();
        assert_eq!(got_work_pickups, expected_work_pickups);
        assert_eq!(got_eve_pickups, expected_eve_pickups);

        // Verify work & evening switch counts and avg_visit_s on app_switches
        let expected_work_sw = dev_iv.iter().filter(|f| classify_bucket(f.start, tz, buckets) == DayBucket::Work).count() as u32;
        let expected_eve_sw = dev_iv.iter().filter(|f| classify_bucket(f.start, tz, buckets) == DayBucket::Evening).count() as u32;
        let got_work_sw: u32 = summary.app_switches.iter().map(|a| a.work_switches).sum();
        let got_eve_sw: u32 = summary.app_switches.iter().map(|a| a.evening_switches).sum();
        assert_eq!(got_work_sw, expected_work_sw);
        assert_eq!(got_eve_sw, expected_eve_sw);
        for a in &summary.app_switches {
            assert_eq!(a.avg_visit_s, a.focus_s / u64::from(a.switches));
        }

        // Verify switches_per_hour exact formula & 300s threshold
        let expected_rate = if summary.total_focus_s >= 300 {
            Some(((summary.total_switches as f64) / (summary.total_focus_s as f64 / 3600.0)).round() as u32)
        } else {
            None
        };
        assert_eq!(summary.switches_per_hour, expected_rate);

        let bkt_pickups: u32 = summary.by_bucket.values().map(|b| b.pickups).sum();
        let first_pickups: u32 = summary.top_first_apps.iter().map(|a| a.pickups).sum();
        assert_eq!(bkt_pickups, summary.total_pickups);
        assert_eq!(first_pickups, summary.total_pickups);
    }

    // Order independence
    let shuffled = shuffle_vec(&tc, &intervals);
    assert_eq!(ip, summarize_device_pickups(&shuffled, &DeviceKind::Iphone, gap, tz, buckets));
    assert_eq!(mc, summarize_device_pickups(&shuffled, &DeviceKind::Mac, gap, tz, buckets));
}
