//! Plain-text human-readable terminal views (matching `somno` and `crono` ergonomics).
//! Pure functions: no I/O, no moralizing, clear distinction between missing (`—`) and `0`.

use crate::collect::StatusReport;
use crate::pickups::DevicePickupSummary;
use crate::time::{find_away_gaps, merge_spans};
use crate::types::{
    fmt_secs, CheckInSession, DayBucket, DayReport, DeviceInfo, MultiDayEnvelope, PresenceWindow,
    SourceId, SourceStatus,
};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use std::collections::BTreeMap;
use std::fmt::Write;

fn fmt_hm(ts: DateTime<Utc>, tz: Tz) -> String {
    ts.with_timezone(&tz).format("%H:%M").to_string()
}

fn fmt_hm_end(ts: DateTime<Utc>, day: &str, tz: Tz) -> String {
    let local = ts.with_timezone(&tz);
    if local.date_naive().to_string() != day && local.format("%H:%M").to_string() == "00:00" {
        "24:00".to_string()
    } else {
        local.format("%H:%M").to_string()
    }
}

fn fmt_opt_secs(s: Option<u64>) -> String {
    s.map(fmt_secs).unwrap_or_else(|| "—".to_string())
}

/// One-screen summary for `tempo day`.
pub fn render_day(env: &MultiDayEnvelope, tz: Tz) -> String {
    let mut out = String::new();
    let Some(report) = env.days.first() else {
        return "no day requested\n".to_string();
    };
    let s = &report.summary;

    let date_label = NaiveDate::parse_from_str(&report.day, "%Y-%m-%d")
        .map(|d| d.format("%a %Y-%m-%d").to_string())
        .unwrap_or_else(|_| report.day.clone());

    writeln!(out, "Day · {date_label} ({})", env.timezone).ok();

    // Screen-on span & totals
    let span_str = match (s.first_mac_activity, s.last_mac_activity) {
        (Some(a), Some(b)) => format!("{} → {}", fmt_hm(a, tz), fmt_hm_end(b, &report.day, tz)),
        _ => "—".to_string(),
    };
    writeln!(
        out,
        "  mac screen on    {:<10}  span {}  switches {}",
        fmt_opt_secs(s.mac_screen_on_s),
        span_str,
        s.mac_app_switches.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
    )
    .ok();
    writeln!(
        out,
        "  iphone focus     {:<10}  pickups {}",
        fmt_opt_secs(s.iphone_focus_s),
        s.iphone_pickups.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
    )
    .ok();
    if let Some(rt_s) = s.rescuetime_total_s {
        writeln!(out, "  rescuetime       {:<10}  (reported separately, never summed with Brave)", fmt_secs(rt_s)).ok();
    }

    // Top apps
    if !s.top_apps.is_empty() {
        writeln!(out, "\nTop apps").ok();
        for a in s.top_apps.iter().take(10) {
            writeln!(
                out,
                "  {:<7} {:<24} {:>8}  ({} switches)",
                a.device.label(),
                truncate(&a.label, 24),
                fmt_secs(a.focus_s),
                a.switches
            )
            .ok();
        }
    }

    // Active web domains
    if !s.top_domains.is_empty() {
        writeln!(out, "\nWeb domains (focus-intersected active time / check-ins)").ok();
        for d in s.top_domains.iter().take(10) {
            let active = d
                .est_active_s
                .map(fmt_secs)
                .unwrap_or_else(|| "— (dns)".to_string());
            writeln!(
                out,
                "  {:<7} {:<26} {:>9}  {} check-in(s), {} hit(s)",
                d.device.label(),
                truncate(&d.domain, 26),
                active,
                d.checkins,
                d.hits
            )
            .ok();
        }
    }

    // RescueTime side-by-side top activities
    if !s.rescuetime_top.is_empty() {
        writeln!(out, "\nRescueTime top activities (Mac)").ok();
        for r in s.rescuetime_top.iter().take(8) {
            writeln!(
                out,
                "  {:<32} {:>8}  prod {:+}",
                truncate(&r.activity, 32),
                fmt_secs(r.seconds),
                r.productivity
            )
            .ok();
        }
    }

    // Distractions summary
    writeln!(out, "\nDistractions (watchlist)").ok();
    let d = &s.distractions;
    let sw = d
        .work_switches_per_hour
        .map(|r| format!("{r}/hr"))
        .unwrap_or_else(|| "—".into());
    writeln!(
        out,
        "  total check-ins: {}  (work: {}, work app-switch rate: {sw})",
        d.total_checkins, d.work_checkins
    )
    .ok();
    let bucket_line: Vec<String> = DayBucket::ALL
        .iter()
        .map(|b| {
            let st = d.by_bucket.get(b.key()).cloned().unwrap_or_default();
            format!("{} {}", b.key(), st.checkins)
        })
        .collect();
    writeln!(out, "  by bucket: {}", bucket_line.join(" · ")).ok();
    for t in d.by_target.iter().take(8) {
        let active = t.est_active_s.map(fmt_secs).unwrap_or_else(|| "—".into());
        writeln!(
            out,
            "  {:<7} {:<24} {:>3} check-in(s)  active {:>7}  (work {}, eve {})",
            t.device.label(),
            truncate(&t.target, 24),
            t.checkins,
            active,
            t.work_checkins,
            t.evening_checkins
        )
        .ok();
    }

    // Source status footer
    render_source_strip(&mut out, report);
    render_notes(&mut out, &env.notes);
    out
}

/// Multi-day rollup table for `tempo week` and `tempo range`.
pub fn render_multi_day(env: &MultiDayEnvelope, tz: Tz) -> String {
    let mut out = String::new();
    let first = env.days.first().map(|d| d.day.as_str()).unwrap_or("—");
    let last = env.days.last().map(|d| d.day.as_str()).unwrap_or("—");
    writeln!(out, "Summary · {first} → {last} ({})", env.timezone).ok();
    writeln!(
        out,
        "  {:<12} {:>9} {:>13} {:>9} {:>10} {:>10}",
        "day", "mac on", "mac span", "iphone", "rescuetime", "distract"
    )
    .ok();
    for d in &env.days {
        let s = &d.summary;
        let span = match (s.first_mac_activity, s.last_mac_activity) {
            (Some(a), Some(b)) => format!("{}–{}", fmt_hm(a, tz), fmt_hm_end(b, &d.day, tz)),
            _ => "—".into(),
        };
        let dist = format!("{} ({}w)", s.distractions.total_checkins, s.distractions.work_checkins);
        writeln!(
            out,
            "  {:<12} {:>9} {:>13} {:>9} {:>10} {:>10}",
            d.day,
            fmt_opt_secs(s.mac_screen_on_s),
            span,
            fmt_opt_secs(s.iphone_focus_s),
            fmt_opt_secs(s.rescuetime_total_s),
            dist
        )
        .ok();
    }
    render_notes(&mut out, &env.notes);
    out
}

/// Plain table for `tempo checkins <TARGET>`.
pub fn render_checkins(target: &str, sessions: &[CheckInSession], tz: Tz, notes: &[String]) -> String {
    let mut out = String::new();
    writeln!(out, "Check-ins · {target} ({})", tz.name()).ok();
    if sessions.is_empty() {
        writeln!(out, "  none recorded in available sources").ok();
        render_notes(&mut out, notes);
        return out;
    }

    let mut by_device: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_bucket: BTreeMap<&str, usize> = BTreeMap::new();
    for s in sessions {
        *by_device.entry(s.device.label()).or_default() += 1;
        *by_bucket.entry(s.bucket.key()).or_default() += 1;
    }
    let dev_summary: Vec<String> = by_device.into_iter().map(|(k, v)| format!("{k} {v}")).collect();
    let bkt_summary: Vec<String> = DayBucket::ALL
        .iter()
        .map(|b| format!("{} {}", b.key(), by_bucket.get(b.key()).copied().unwrap_or(0)))
        .collect();
    writeln!(out, "  total: {}  ({})", sessions.len(), dev_summary.join(" · ")).ok();
    writeln!(out, "  buckets: {}", bkt_summary.join(" · ")).ok();
    writeln!(out).ok();
    writeln!(
        out,
        "  {:<10} {:<11} {:<7} {:<10} {:<14} {:>5} {:>9}",
        "day", "time", "device", "bucket", "source", "hits", "active"
    )
    .ok();
    for s in sessions {
        let local_s = s.start.with_timezone(&tz);
        let local_e = s.end.with_timezone(&tz);
        let time_col = if local_s.format("%H:%M").to_string() == local_e.format("%H:%M").to_string() {
            local_s.format("%H:%M").to_string()
        } else {
            format!("{}–{}", local_s.format("%H:%M"), local_e.format("%H:%M"))
        };
        let active = match s.est_active_s {
            Some(secs) => fmt_secs(secs),
            None if s.source == SourceId::Nextdns => "— (dns)".to_string(),
            None => "—".to_string(),
        };
        writeln!(
            out,
            "  {:<10} {:<11} {:<7} {:<10} {:<14} {:>5} {:>9}",
            local_s.format("%Y-%m-%d"),
            time_col,
            s.device.label(),
            s.bucket.key(),
            s.source.key(),
            s.hit_count,
            active
        )
        .ok();
    }
    render_notes(&mut out, notes);
    out
}

/// Plain table for `tempo distractions`.
pub fn render_distractions(env: &MultiDayEnvelope) -> String {
    let mut out = String::new();
    let first = env.days.first().map(|d| d.day.as_str()).unwrap_or("—");
    let last = env.days.last().map(|d| d.day.as_str()).unwrap_or("—");
    if first == last {
        writeln!(out, "Distractions · {first} ({})", env.timezone).ok();
    } else {
        writeln!(out, "Distractions · {first} → {last} ({})", env.timezone).ok();
    }

    let mut total_checkins = 0u32;
    let mut bucket_totals: BTreeMap<String, (u32, u64)> = DayBucket::ALL
        .iter()
        .map(|b| (b.key().to_string(), (0, 0)))
        .collect();
    let mut target_totals: BTreeMap<(String, String), (u32, u32, Option<u64>, u32, u32)> = BTreeMap::new();

    for day in &env.days {
        let d = &day.summary.distractions;
        total_checkins += d.total_checkins;
        for (k, v) in &d.by_bucket {
            let e = bucket_totals.entry(k.clone()).or_default();
            e.0 += v.checkins;
            e.1 += v.est_active_s;
        }
        for t in &d.by_target {
            let e = target_totals
                .entry((t.target.clone(), t.device.label().to_string()))
                .or_insert((0, 0, None, 0, 0));
            e.0 += t.checkins;
            e.1 += t.hits;
            if let Some(a) = t.est_active_s {
                e.2 = Some(e.2.unwrap_or(0) + a);
            }
            e.3 += t.work_checkins;
            e.4 += t.evening_checkins;
        }
    }

    writeln!(out, "  total check-ins: {total_checkins}").ok();
    writeln!(out, "\nBy bucket").ok();
    for b in DayBucket::ALL {
        let (cnt, act) = bucket_totals.get(b.key()).copied().unwrap_or((0, 0));
        writeln!(out, "  {:<12} {:>4} check-in(s)   est active {:>8}", b.key(), cnt, fmt_secs(act)).ok();
    }

    if !target_totals.is_empty() {
        writeln!(out, "\nBy target").ok();
        let mut rows: Vec<_> = target_totals.into_iter().collect();
        rows.sort_unstable_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| b.1 .2.cmp(&a.1 .2)));
        for ((target, device), (checkins, hits, active, work, eve)) in rows {
            writeln!(
                out,
                "  {:<7} {:<24} {:>4} check-in(s)  {:>5} hits  active {:>8}  (work {work}, eve {eve})",
                device,
                truncate(&target, 24),
                checkins,
                hits,
                fmt_opt_secs(active)
            )
            .ok();
        }
    }

    render_notes(&mut out, &env.notes);
    out
}

/// Chronological screen-on blocks, away/commute gaps, and distraction bursts for `tempo timeline`.
pub fn render_timeline(
    day: NaiveDate,
    tz: Tz,
    presence: &[PresenceWindow],
    away_gap_secs: u64,
    distractions: &[CheckInSession],
    notes: &[String],
) -> String {
    let mut out = String::new();
    writeln!(out, "Timeline · {} ({})", day.format("%a %Y-%m-%d"), tz.name()).ok();

    let spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = presence.iter().map(|p| (p.start, p.end)).collect();
    let merged = merge_spans(&spans);
    let gaps = find_away_gaps(&merged, away_gap_secs);

    // Coalesce short screen-off blinks (< 10 min) into readable work sessions.
    let mut blocks: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for (s, e) in merged {
        match blocks.last_mut() {
            Some((_, last_e)) if (s - *last_e).num_seconds() < 600 => {
                *last_e = (*last_e).max(e);
            }
            _ => blocks.push((s, e)),
        }
    }

    #[derive(Clone)]
    enum Event {
        Block(DateTime<Utc>, DateTime<Utc>),
        Gap(DateTime<Utc>, DateTime<Utc>),
        Distraction(CheckInSession),
    }

    let mut items: Vec<(DateTime<Utc>, u8, Event)> = Vec::new();
    for (s, e) in blocks {
        items.push((s, 0, Event::Block(s, e)));
    }
    for (s, e) in &gaps {
        items.push((*s, 1, Event::Gap(*s, *e)));
    }
    for d in distractions {
        items.push((d.start, 2, Event::Distraction(d.clone())));
    }
    items.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    if items.is_empty() {
        writeln!(out, "  no screen-on blocks or distractions recorded").ok();
        render_notes(&mut out, notes);
        return out;
    }

    for (_, _, ev) in items {
        match ev {
            Event::Block(s, e) => {
                let dur = (e - s).num_seconds().max(0) as u64;
                writeln!(
                    out,
                    "  {} → {}  [mac on   {:>7}]",
                    fmt_hm(s, tz),
                    fmt_hm(e, tz),
                    fmt_secs(dur)
                )
                .ok();
            }
            Event::Gap(s, e) => {
                let dur = (e - s).num_seconds().max(0) as u64;
                let hour = s.with_timezone(&tz).format("%H").to_string().parse::<u32>().unwrap_or(0);
                let tag = if (16..=20).contains(&hour) {
                    "away/commute"
                } else {
                    "away gap"
                };
                writeln!(
                    out,
                    "  {} → {}  [{} {:>7}]",
                    fmt_hm(s, tz),
                    fmt_hm(e, tz),
                    tag,
                    fmt_secs(dur)
                )
                .ok();
            }
            Event::Distraction(c) => {
                let active = c.est_active_s.map(fmt_secs).unwrap_or_else(|| "dns".into());
                writeln!(
                    out,
                    "  {}          ! {} on {} ({}, {} hit(s), {})",
                    fmt_hm(c.start, tz),
                    c.target,
                    c.device.label(),
                    c.bucket.key(),
                    c.hit_count,
                    active
                )
                .ok();
            }
        }
    }

    render_notes(&mut out, notes);
    out
}

pub fn render_status(rep: &StatusReport, tz: Tz) -> String {
    let mut out = String::new();
    writeln!(out, "config:   {}", rep.config_path).ok();
    writeln!(out, "timezone: {}", rep.timezone).ok();
    writeln!(out, "log:      {}", rep.log_path).ok();
    writeln!(out, "\nSources").ok();
    for (name, h) in &rep.sources {
        let seen = h
            .last_seen_at
            .map(|ts| ts.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "—".into());
        writeln!(
            out,
            "  {:<15} {:<11} {:<16}  {}",
            name,
            h.status.to_string(),
            seen,
            h.detail
        )
        .ok();
    }
    render_notes(&mut out, &rep.notes);
    out
}

pub fn render_devices(devices: &[DeviceInfo], tz: Tz) -> String {
    let mut out = String::new();
    writeln!(out, "Devices ({})", tz.name()).ok();
    if devices.is_empty() {
        writeln!(out, "  none discovered").ok();
        return out;
    }
    writeln!(
        out,
        "  {:<38} {:<8} {:<16} {:<16} {}",
        "id", "kind", "model", "last seen", "sources"
    )
    .ok();
    for d in devices {
        let seen = d
            .last_seen_at
            .map(|ts| ts.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "—".into());
        let kind_label = if d.kind.label() == d.id {
            "unknown".to_string()
        } else {
            truncate(d.kind.label(), 8)
        };
        writeln!(
            out,
            "  {:<38} {:<8} {:<16} {:<16} {}",
            truncate(&d.id, 38),
            kind_label,
            truncate(d.alias.as_deref().or(d.model.as_deref()).unwrap_or("—"), 16),
            seen,
            d.sources.join(",")
        )
        .ok();
    }
    out
}

/// Device-segregated pickups & app-switching report for `tempo pickups`.
pub fn render_pickups(
    start_day: NaiveDate,
    end_day: NaiveDate,
    tz: Tz,
    summaries: &[DevicePickupSummary],
    show_sessions: bool,
    notes: &[String],
) -> String {
    let mut out = String::new();
    if start_day == end_day {
        writeln!(out, "Pickups & App Switching · {} ({})", start_day.format("%a %Y-%m-%d"), tz.name()).ok();
    } else {
        writeln!(out, "Pickups & App Switching · {start_day} → {end_day} ({})", tz.name()).ok();
    }

    if summaries.is_empty() {
        writeln!(out, "  no app focus data recorded").ok();
        render_notes(&mut out, notes);
        return out;
    }

    for dev in summaries {
        let sw_rate = dev
            .switches_per_hour
            .map(|r| format!("{r}/hr"))
            .unwrap_or_else(|| "—".into());
        writeln!(
            out,
            "\n[{}]  pickups/sessions: {}  ·  app switches: {} ({})  ·  focus: {}",
            dev.device.label(),
            dev.total_pickups,
            dev.total_switches,
            sw_rate,
            fmt_secs(dev.total_focus_s)
        )
        .ok();

        let bkt: Vec<String> = DayBucket::ALL
            .iter()
            .map(|b| {
                let st = dev.by_bucket.get(b.key()).cloned().unwrap_or_default();
                format!("{} {}p/{}sw", b.key(), st.pickups, st.switches)
            })
            .collect();
        writeln!(out, "  by bucket: {}", bkt.join(" · ")).ok();

        if !dev.top_first_apps.is_empty() {
            writeln!(out, "\n  First app opened on pickup").ok();
            for a in dev.top_first_apps.iter().take(8) {
                writeln!(
                    out,
                    "    {:<24} {:>4} pickup(s)  (work {}, eve {})",
                    truncate(&a.label, 24),
                    a.pickups,
                    a.work_pickups,
                    a.evening_pickups
                )
                .ok();
            }
        }

        if !dev.app_switches.is_empty() {
            writeln!(out, "\n  App switching & dwell").ok();
            writeln!(
                out,
                "    {:<24} {:>8} {:>8} {:>8}  {}",
                "app", "switches", "focus", "avg/sw", "work / eve"
            )
            .ok();
            for a in dev.app_switches.iter().take(12) {
                writeln!(
                    out,
                    "    {:<24} {:>8} {:>8} {:>8}  {}w / {}e",
                    truncate(&a.label, 24),
                    a.switches,
                    fmt_secs(a.focus_s),
                    fmt_secs_precise(a.avg_visit_s),
                    a.work_switches,
                    a.evening_switches
                )
                .ok();
            }
        }

        if show_sessions && !dev.sessions.is_empty() {
            writeln!(out, "\n  Sessions (chronological)").ok();
            for s in &dev.sessions {
                let ls = s.start.with_timezone(&tz);
                let le = s.end.with_timezone(&tz);
                let apps = if s.apps_used.len() <= 3 {
                    s.apps_used.join(" → ")
                } else {
                    format!("{} → … (+{})", s.apps_used[..2].join(" → "), s.apps_used.len() - 2)
                };
                writeln!(
                    out,
                    "    {} {}–{}  {:<10} {:>6}  {:>2}sw  {}",
                    ls.format("%Y-%m-%d"),
                    ls.format("%H:%M"),
                    le.format("%H:%M"),
                    s.bucket.key(),
                    fmt_secs(s.duration_s),
                    s.switches,
                    apps
                )
                .ok();
            }
        }
    }

    render_notes(&mut out, notes);
    out
}

fn fmt_secs_precise(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        fmt_secs(secs)
    }
}

fn render_source_strip(out: &mut String, report: &DayReport) {
    let parts: Vec<String> = report
        .sources
        .iter()
        .map(|(k, v)| {
            let mark = match v.status {
                SourceStatus::Record => "ok",
                SourceStatus::NoRecord => "empty",
                SourceStatus::Stale => "stale",
                SourceStatus::Unavailable => "off",
            };
            format!("{k}={mark}")
        })
        .collect();
    if !parts.is_empty() {
        writeln!(out, "\nSources: {}", parts.join(" · ")).ok();
    }
}

fn render_notes(out: &mut String, notes: &[String]) {
    if !notes.is_empty() {
        writeln!(out).ok();
        for n in notes {
            writeln!(out, "note: {n}").ok();
        }
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}
