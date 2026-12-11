//! Native Rust RescueTime Analytic Data API adapter (replaces legacy Node `rt`).
//!
//! Uses `Authorization: Bearer <key>` (never passes the API key in query params) and
//! scrubs secrets from errors and logs. Includes desktop process & staleness detection.

use crate::log;
use crate::types::RescueTimeTotal;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::time::Duration;

const API_URL: &str = "https://www.rescuetime.com/anapi/data";

/// One parsed interval row from RescueTime `/anapi/data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RescueTimeRow {
    pub day: NaiveDate,
    pub timestamp: Option<DateTime<Utc>>,
    pub activity: String,
    pub category: Option<String>,
    pub productivity: i8,
    pub seconds: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RescueTimeData {
    pub by_day: BTreeMap<NaiveDate, Vec<RescueTimeTotal>>,
    pub rows: Vec<RescueTimeRow>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub raw_payload: Option<Value>,
}

/// Pure parser for RescueTime `/anapi/data` JSON envelope (`row_headers` + `rows`).
pub fn parse_analytic_rows(payload: &Value, tz: Tz) -> Result<Vec<RescueTimeRow>> {
    let obj = payload
        .as_object()
        .ok_or_else(|| anyhow!("RescueTime returned a non-object JSON response"))?;
    if let Some(err) = obj.get("error") {
        let msg = err.as_str().map(str::to_string).unwrap_or_else(|| err.to_string());
        bail!("RescueTime API error: {msg}");
    }
    let headers: Vec<&str> = obj
        .get("row_headers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("RescueTime response missing row_headers"))?
        .iter()
        .map(|v| v.as_str().ok_or_else(|| anyhow!("non-string row header")))
        .collect::<Result<Vec<_>>>()?;

    let rows = obj
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("RescueTime response missing rows"))?;

    let date_idx = find_header(&headers, &["Date"])?;
    let secs_idx = find_header(&headers, &["Time Spent (seconds)"])?;
    let act_idx = find_header(&headers, &["Activity", "Document", "Category", "Overview"])?;
    let cat_idx = find_header_opt(&headers, &["Category"]);
    let prod_idx = find_header_opt(&headers, &["Productivity"]);

    let mut out = Vec::with_capacity(rows.len());
    for (idx, row_val) in rows.iter().enumerate() {
        let cells = row_val
            .as_array()
            .ok_or_else(|| anyhow!("RescueTime row {} is not an array", idx + 1))?;
        if cells.len() != headers.len() {
            bail!(
                "RescueTime row {} has {} cells but {} headers",
                idx + 1,
                cells.len(),
                headers.len()
            );
        }

        let date_str = cells[date_idx]
            .as_str()
            .ok_or_else(|| anyhow!("RescueTime row {} invalid Date", idx + 1))?;
        let (day, timestamp) = parse_rt_datetime(date_str, tz)
            .ok_or_else(|| anyhow!("RescueTime row {} unparseable Date '{date_str}'", idx + 1))?;

        let seconds = as_u64(&cells[secs_idx])
            .ok_or_else(|| anyhow!("RescueTime row {} invalid Time Spent", idx + 1))?;

        let activity = cells[act_idx]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("RescueTime row {} invalid Activity", idx + 1))?
            .to_string();

        let category = cat_idx
            .and_then(|i| cells[i].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let productivity = prod_idx
            .and_then(|i| as_i8(&cells[i]))
            .unwrap_or(0)
            .clamp(-2, 2);

        out.push(RescueTimeRow {
            day,
            timestamp,
            activity,
            category,
            productivity,
            seconds,
        });
    }
    Ok(out)
}

/// Group parsed interval rows into sorted per-day totals per activity.
pub fn aggregate_by_day(rows: &[RescueTimeRow]) -> BTreeMap<NaiveDate, Vec<RescueTimeTotal>> {
    let mut grouped: BTreeMap<(NaiveDate, String), (Option<String>, i8, u64)> = BTreeMap::new();
    for r in rows {
        let entry = grouped
            .entry((r.day, r.activity.clone()))
            .or_insert_with(|| (r.category.clone(), r.productivity, 0));
        entry.2 = entry.2.saturating_add(r.seconds);
    }
    let mut by_day: BTreeMap<NaiveDate, Vec<RescueTimeTotal>> = BTreeMap::new();
    for ((day, activity), (category, productivity, seconds)) in grouped {
        if seconds == 0 {
            continue;
        }
        by_day.entry(day).or_default().push(RescueTimeTotal {
            activity,
            category,
            productivity,
            seconds,
        });
    }
    for list in by_day.values_mut() {
        list.sort_unstable_by(|a, b| b.seconds.cmp(&a.seconds).then_with(|| a.activity.cmp(&b.activity)));
    }
    by_day
}

/// Fetch RescueTime analytic interval data for `[start..=end]`.
pub fn fetch_rescuetime(
    api_key: &str,
    start: NaiveDate,
    end: NaiveDate,
    tz: Tz,
    resolution: &str,
) -> Result<RescueTimeData> {
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("tempo/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")?;

    let mut url = reqwest::Url::parse(API_URL)?;
    url.query_pairs_mut()
        .append_pair("perspective", "interval")
        .append_pair("resolution_time", resolution)
        .append_pair("restrict_kind", "activity")
        .append_pair("restrict_begin", &start.to_string())
        .append_pair("restrict_end", &end.to_string())
        .append_pair("format", "json");

    log::event("http.get", log::redact_url(&url));

    let resp = client
        .get(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .send()
        .map_err(|e| anyhow!("RescueTime request failed: {}", log::scrub(&e.to_string(), &[api_key])))?;

    let status = resp.status();
    let body = resp
        .text()
        .map_err(|e| anyhow!("reading RescueTime body: {}", log::scrub(&e.to_string(), &[api_key])))?;

    let payload: Value = serde_json::from_str(&body)
        .map_err(|_| anyhow!("RescueTime returned non-JSON response (HTTP {})", status.as_u16()))?;

    if !status.is_success() {
        let msg = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("request rejected");
        bail!(
            "RescueTime API error (HTTP {}): {}",
            status.as_u16(),
            log::scrub(msg, &[api_key])
        );
    }

    let rows = parse_analytic_rows(&payload, tz)?;
    let last_seen_at = rows.iter().filter_map(|r| r.timestamp).max();
    let by_day = aggregate_by_day(&rows);

    Ok(RescueTimeData {
        by_day,
        rows,
        last_seen_at,
        raw_payload: Some(payload),
    })
}

/// Check if the RescueTime macOS desktop collector process is currently running.
/// Returns `None` on non-macOS hosts (e.g. remote Linux boxes) where the Mac desktop app doesn't run.
pub fn is_desktop_app_running() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        Some(
            Command::new("pgrep")
                .args(["-i", "rescuetime"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Determine staleness reason if RescueTime looks dead or lagging behind active Mac usage.
pub fn staleness_reason(
    desktop_running: Option<bool>,
    rt_last_seen: Option<DateTime<Utc>>,
    mac_last_active: Option<DateTime<Utc>>,
    includes_today: bool,
) -> Option<String> {
    if !includes_today {
        return None;
    }
    if desktop_running == Some(false) {
        return Some("RescueTime desktop app is not running".to_string());
    }
    if let Some(mac_ts) = mac_last_active {
        match rt_last_seen {
            None => return Some("RescueTime returned no intervals while Mac was active".to_string()),
            Some(rt_ts) if (mac_ts - rt_ts).num_seconds() > 2 * 3600 => {
                let lag_h = (mac_ts - rt_ts).num_minutes() as f64 / 60.0;
                return Some(format!("RescueTime lags active Mac usage by {lag_h:.1}h"));
            }
            _ => {}
        }
    }
    None
}

fn header_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn find_header_opt(headers: &[&str], candidates: &[&str]) -> Option<usize> {
    let want: Vec<String> = candidates.iter().map(|c| header_key(c)).collect();
    headers.iter().position(|h| want.contains(&header_key(h)))
}

fn find_header(headers: &[&str], candidates: &[&str]) -> Result<usize> {
    find_header_opt(headers, candidates)
        .ok_or_else(|| anyhow!("RescueTime response missing required header '{}'", candidates[0]))
}

fn parse_rt_datetime(s: &str, tz: Tz) -> Option<(NaiveDate, Option<DateTime<Utc>>)> {
    let trimmed = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let utc = dt.with_timezone(&Utc);
        return Some((utc.with_timezone(&tz).date_naive(), Some(utc)));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
    {
        let utc = match tz.from_local_datetime(&ndt) {
            LocalResult::Single(dt) => Some(dt.with_timezone(&Utc)),
            LocalResult::Ambiguous(a, _) => Some(a.with_timezone(&Utc)),
            LocalResult::None => None,
        };
        return Some((ndt.date(), utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Some((d, None));
    }
    None
}

fn as_u64(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 && f <= (u64::MAX as f64) {
            return Some(f.round() as u64);
        }
    }
    if let Some(s) = v.as_str() {
        if let Ok(u) = s.trim().parse::<u64>() {
            return Some(u);
        }
    }
    None
}

fn as_i8(v: &Value) -> Option<i8> {
    if let Some(i) = v.as_i64() {
        return i8::try_from(i).ok();
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i8>().ok();
    }
    None
}
