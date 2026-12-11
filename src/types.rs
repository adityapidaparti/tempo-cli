//! Pure canonical data model, day specifications, and formatting helpers. No I/O.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// Apple Core Data / Cocoa reference epoch: 2001-01-01T00:00:00Z in Unix seconds.
pub const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;

/// Chromium / WebKit epoch: 1601-01-01T00:00:00Z to 1970-01-01T00:00:00Z in seconds.
pub const WEBKIT_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

/// Convert an Apple Core Data timestamp (seconds since 2001-01-01 UTC) to `DateTime<Utc>`.
pub fn apple_ts_to_utc(secs: f64) -> Option<DateTime<Utc>> {
    if !secs.is_finite() {
        return None;
    }
    let unix = secs + APPLE_EPOCH_OFFSET_SECS;
    if !(0.0..=4_102_444_800.0).contains(&unix) {
        return None;
    }
    let whole = unix.floor() as i64;
    let nanos = ((unix - unix.floor()) * 1_000_000_000.0).round() as u32;
    let (whole, nanos) = if nanos >= 1_000_000_000 { (whole + 1, 0) } else { (whole, nanos) };
    DateTime::from_timestamp(whole, nanos)
}

/// Convert `DateTime<Utc>` to Apple Core Data seconds since 2001-01-01 UTC.
pub fn utc_to_apple_ts(dt: DateTime<Utc>) -> f64 {
    let secs = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1_000_000_000.0);
    secs - APPLE_EPOCH_OFFSET_SECS
}

/// Convert Chromium WebKit microseconds (since 1601-01-01 UTC) to `DateTime<Utc>`.
pub fn webkit_us_to_utc(micros: i64) -> Option<DateTime<Utc>> {
    if micros <= 0 {
        return None;
    }
    let unix_secs = micros.div_euclid(1_000_000).checked_sub(WEBKIT_EPOCH_OFFSET_SECS)?;
    let rem_us = micros.rem_euclid(1_000_000) as u32;
    if !(0..=4_102_444_800).contains(&unix_secs) {
        return None;
    }
    DateTime::from_timestamp(unix_secs, rem_us * 1_000)
}

/// Convert `DateTime<Utc>` to Chromium WebKit microseconds since 1601-01-01 UTC.
pub fn utc_to_webkit_us(dt: DateTime<Utc>) -> i64 {
    let secs = dt.timestamp() + WEBKIT_EPOCH_OFFSET_SECS;
    secs * 1_000_000 + (dt.timestamp_subsec_micros() as i64)
}

/// A civil day relative to "today" in the display timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaySpec {
    Today,
    Offset(i64),
    Date(NaiveDate),
}

impl DaySpec {
    /// Resolve against a reference "today" (injected for testability).
    pub fn resolve(&self, today: NaiveDate) -> NaiveDate {
        match self {
            DaySpec::Today => today,
            DaySpec::Offset(n) => today + Duration::days(*n),
            DaySpec::Date(d) => *d,
        }
    }
}

impl FromStr for DaySpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "today" | "" => return Ok(DaySpec::Today),
            "yesterday" => return Ok(DaySpec::Offset(-1)),
            _ => {}
        }
        if let Some(rest) = s.strip_prefix('-') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return match rest.parse::<i64>() {
                    Ok(n) if n <= 100_000 => Ok(DaySpec::Offset(-n)),
                    _ => Err(format!("'{s}' is too far back (at most -100000)")),
                };
            }
        }
        let shaped = s.len() == 10
            && s.bytes()
                .enumerate()
                .all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
        shaped
            .then(|| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok())
            .flatten()
            .map(DaySpec::Date)
            .ok_or_else(|| format!("unknown day '{s}' (expected today|yesterday|-N|YYYY-MM-DD)"))
    }
}

impl fmt::Display for DaySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DaySpec::Today | DaySpec::Offset(0) => f.write_str("today"),
            DaySpec::Offset(-1) => f.write_str("yesterday"),
            DaySpec::Offset(n) if *n < 0 => write!(f, "-{}", -n),
            DaySpec::Offset(n) => write!(f, "+{n}"),
            DaySpec::Date(d) => write!(f, "{}", d.format("%Y-%m-%d")),
        }
    }
}

/// `start..=end`; empty when `end < start`.
pub fn days_inclusive(start: NaiveDate, end: NaiveDate) -> Vec<NaiveDate> {
    start.iter_days().take_while(|d| *d <= end).collect()
}

/// Format seconds as `6h 52m`, `39m`, or `<1m` (0s -> `0m`). Negative or non-finite input is `None`.
pub fn fmt_duration(secs: f64) -> Option<String> {
    if !(0.0..=1e9).contains(&secs) {
        return None;
    }
    if secs > 0.0 && secs < 30.0 {
        return Some("<1m".to_string());
    }
    let mins = (secs / 60.0).round() as i64;
    Some(if mins >= 60 {
        format!("{}h {:02}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    })
}

/// Format an integer second duration cleanly.
pub fn fmt_secs(secs: u64) -> String {
    fmt_duration(secs as f64).unwrap_or_else(|| "—".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Mac,
    Iphone,
    Ipad,
    Unknown(String),
}

impl DeviceKind {
    pub fn label(&self) -> &str {
        match self {
            DeviceKind::Mac => "mac",
            DeviceKind::Iphone => "iphone",
            DeviceKind::Ipad => "ipad",
            DeviceKind::Unknown(s) => s.as_str(),
        }
    }

    pub fn from_model(model: &str) -> Self {
        let lower = model.to_ascii_lowercase();
        if lower.contains("iphone") {
            DeviceKind::Iphone
        } else if lower.contains("ipad") {
            DeviceKind::Ipad
        } else if lower.contains("mac") {
            DeviceKind::Mac
        } else if lower.is_empty() {
            DeviceKind::Unknown("unknown".to_string())
        } else {
            DeviceKind::Unknown(model.to_string())
        }
    }
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceId {
    KnowledgeC,
    BiomeLocal,
    BiomeIphone,
    BraveHistory,
    SafariHistory,
    Rescuetime,
    Nextdns,
}

impl SourceId {
    pub fn key(&self) -> &'static str {
        match self {
            SourceId::KnowledgeC => "knowledge_c",
            SourceId::BiomeLocal => "biome_local",
            SourceId::BiomeIphone => "biome_iphone",
            SourceId::BraveHistory => "brave_history",
            SourceId::SafariHistory => "safari_history",
            SourceId::Rescuetime => "rescuetime",
            SourceId::Nextdns => "nextdns",
        }
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayBucket {
    LateNight,
    Morning,
    Work,
    Evening,
}

impl DayBucket {
    pub const ALL: [DayBucket; 4] = [
        DayBucket::Morning,
        DayBucket::Work,
        DayBucket::Evening,
        DayBucket::LateNight,
    ];

    pub fn key(&self) -> &'static str {
        match self {
            DayBucket::LateNight => "late_night",
            DayBucket::Morning => "morning",
            DayBucket::Work => "work",
            DayBucket::Evening => "evening",
        }
    }
}

impl fmt::Display for DayBucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// Configurable day bucket boundaries (local hour of day, 0..=24).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketHours {
    pub morning_start: u32,
    pub work_start: u32,
    pub evening_start: u32,
}

impl Default for BucketHours {
    fn default() -> Self {
        Self {
            morning_start: 5,
            work_start: 10,
            evening_start: 18,
        }
    }
}

impl BucketHours {
    pub fn classify(&self, hour: u32) -> DayBucket {
        let m = self.morning_start.min(24);
        let w = self.work_start.clamp(m, 24);
        let e = self.evening_start.clamp(w, 24);
        if hour < m {
            DayBucket::LateNight
        } else if hour < w {
            DayBucket::Morning
        } else if hour < e {
            DayBucket::Work
        } else {
            DayBucket::Evening
        }
    }
}

/// A focused app (and optionally domain) interval on a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusInterval {
    pub device: DeviceKind,
    pub source: SourceId,
    pub app_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl FocusInterval {
    pub fn duration_s(&self) -> u64 {
        (self.end - self.start).num_seconds().max(0) as u64
    }
}

/// A clustered check-in burst for a domain or app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckInSession {
    pub device: DeviceKind,
    pub source: SourceId,
    pub target: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub hit_count: u32,
    /// `None` for DNS-only bursts where active screen duration is not measured.
    pub est_active_s: Option<u64>,
    pub bucket: DayBucket,
}

/// A screen-on presence interval on a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceWindow {
    pub device: DeviceKind,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl PresenceWindow {
    pub fn duration_s(&self) -> u64 {
        (self.end - self.start).num_seconds().max(0) as u64
    }
}

/// A single raw browser visit or DNS query before session clustering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainVisit {
    pub device: DeviceKind,
    pub source: SourceId,
    pub domain: String,
    pub timestamp: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Honest per-source availability status (never silently conflates missing/stale with zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Record,
    NoRecord,
    Stale,
    Unavailable,
}

impl fmt::Display for SourceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            SourceStatus::Record => "record",
            SourceStatus::NoRecord => "no_record",
            SourceStatus::Stale => "stale",
            SourceStatus::Unavailable => "unavailable",
        };
        f.write_str(s)
    }
}

/// Per-source envelope included in day/week/status JSON outputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceReport {
    pub status: SourceStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl SourceReport {
    pub fn record(last_seen_at: Option<DateTime<Utc>>, data: serde_json::Value) -> Self {
        Self {
            status: SourceStatus::Record,
            last_seen_at,
            reason: None,
            data: Some(data),
        }
    }

    pub fn no_record(last_seen_at: Option<DateTime<Utc>>) -> Self {
        Self {
            status: SourceStatus::NoRecord,
            last_seen_at,
            reason: None,
            data: None,
        }
    }

    pub fn stale(
        last_seen_at: Option<DateTime<Utc>>,
        reason: impl Into<String>,
        data: Option<serde_json::Value>,
    ) -> Self {
        Self {
            status: SourceStatus::Stale,
            last_seen_at,
            reason: Some(reason.into()),
            data,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            reason: Some(reason.into()),
            data: None,
        }
    }
}

/// Top-level JSON envelope for `day`, `week`, and `range`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiDayEnvelope {
    pub timezone: String,
    pub days: Vec<DayReport>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DayReport {
    pub day: String,
    pub sources: BTreeMap<String, SourceReport>,
    pub summary: DaySummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaySummary {
    pub mac_screen_on_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_mac_activity: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_mac_activity: Option<DateTime<Utc>>,
    pub mac_app_switches: Option<u32>,
    pub iphone_focus_s: Option<u64>,
    pub iphone_pickups: Option<u32>,
    pub top_apps: Vec<AppTotal>,
    pub top_domains: Vec<DomainTotal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rescuetime_total_s: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub rescuetime_top: Vec<RescueTimeTotal>,
    pub distractions: DistractionSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppTotal {
    pub device: DeviceKind,
    pub app_id: String,
    pub label: String,
    pub focus_s: u64,
    pub switches: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainTotal {
    pub device: DeviceKind,
    pub domain: String,
    pub checkins: u32,
    pub hits: u32,
    pub est_active_s: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RescueTimeTotal {
    pub activity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub productivity: i8,
    pub seconds: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistractionSummary {
    pub total_checkins: u32,
    pub work_checkins: u32,
    pub work_switches_per_hour: Option<u32>,
    pub by_bucket: BTreeMap<String, BucketStats>,
    pub by_target: Vec<TargetDistractionStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketStats {
    pub checkins: u32,
    pub est_active_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDistractionStats {
    pub target: String,
    pub device: DeviceKind,
    pub checkins: u32,
    pub hits: u32,
    pub est_active_s: Option<u64>,
    pub work_checkins: u32,
    pub evening_checkins: u32,
}

/// Discovered device metadata (local Mac + synced peers + Biome remote folders).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub kind: DeviceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
}
