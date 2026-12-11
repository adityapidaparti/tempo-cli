//! NextDNS Logs API adapter for iPhone web domain check-ins (including Private Browsing).
//!
//! Important modeling rule: DNS queries are bursty and include background refreshes/CDNs.
//! NextDNS entries are converted to `DomainVisit`s with `SourceId::Nextdns` so downstream
//! clustering always emits `est_active_s: None` (check-in counts & timestamps only, never
//! misrepresented as active screen duration).

use crate::domain::normalize_domain;
use crate::log;
use crate::types::{DeviceKind, DomainVisit, SourceId};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;

const MAX_PAGES: usize = 20;

#[derive(Debug, Clone, Default)]
pub struct NextDnsData {
    pub visits: Vec<DomainVisit>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub raw_entries: Vec<Value>,
}

/// Pure parser for one NextDNS `/profiles/{id}/logs` JSON response page.
///
/// Filters to domains matching `watched_domains` (if non-empty) and optional `device_name`.
/// Returns `(visits, next_cursor, latest_ts)`.
pub fn parse_logs_page(
    payload: &Value,
    watched_domains: &BTreeSet<String>,
    device_name: Option<&str>,
) -> Result<(Vec<DomainVisit>, Option<String>, Option<DateTime<Utc>>)> {
    let data = payload
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("NextDNS response missing 'data' array"))?;

    let mut visits = Vec::new();
    let mut latest: Option<DateTime<Utc>> = None;

    for entry in data {
        let Some(ts_str) = entry.get("timestamp").and_then(Value::as_str) else {
            continue;
        };
        let Ok(dt) = DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let ts = dt.with_timezone(&Utc);
        if latest.is_none_or(|cur| ts > cur) {
            latest = Some(ts);
        }

        if let Some(want_dev) = device_name.filter(|s| !s.is_empty()) {
            let entry_dev = entry
                .get("device")
                .and_then(|d| d.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !entry_dev.eq_ignore_ascii_case(want_dev) {
                continue;
            }
        }

        let raw_domain = entry
            .get("root")
            .and_then(Value::as_str)
            .or_else(|| entry.get("domain").and_then(Value::as_str));
        let Some(dom) = raw_domain.and_then(normalize_domain) else {
            continue;
        };

        if !watched_domains.is_empty() && !watched_domains.contains(&dom) {
            continue;
        }

        visits.push(DomainVisit {
            device: DeviceKind::Iphone,
            source: SourceId::Nextdns,
            domain: dom,
            timestamp: ts,
            title: None,
        });
    }

    let cursor = payload
        .get("meta")
        .and_then(|m| m.get("pagination"))
        .and_then(|p| p.get("cursor"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok((visits, cursor, latest))
}

/// Fetch paginated NextDNS logs for `[window_start, window_end)`.
pub fn fetch_nextdns(
    api_key: &str,
    profile_id: &str,
    device_name: Option<&str>,
    watched_domains: &BTreeSet<String>,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Result<NextDnsData> {
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("tempo/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")?;

    let mut out = NextDnsData::default();
    let mut cursor: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let mut url = reqwest::Url::parse(&format!(
            "https://api.nextdns.io/profiles/{profile_id}/logs"
        ))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("from", &window_start.to_rfc3339());
            pairs.append_pair("to", &window_end.to_rfc3339());
            pairs.append_pair("limit", "1000");
            if let Some(ref c) = cursor {
                pairs.append_pair("cursor", c);
            }
        }

        log::event("http.get", log::redact_url(&url));

        let resp = client
            .get(url)
            .header("X-Api-Key", api_key)
            .header("Accept", "application/json")
            .send()
            .map_err(|e| anyhow!("NextDNS request failed: {}", log::scrub(&e.to_string(), &[api_key])))?;

        let status = resp.status();
        let body = resp
            .text()
            .map_err(|e| anyhow!("reading NextDNS body: {}", log::scrub(&e.to_string(), &[api_key])))?;

        let payload: Value = serde_json::from_str(&body)
            .map_err(|_| anyhow!("NextDNS returned non-JSON response (HTTP {})", status.as_u16()))?;

        if !status.is_success() {
            bail!("NextDNS API error (HTTP {})", status.as_u16());
        }

        if let Some(arr) = payload.get("data").and_then(Value::as_array) {
            out.raw_entries.extend(arr.iter().cloned());
        }

        let (page_visits, next_cursor, latest) = parse_logs_page(&payload, watched_domains, device_name)?;
        out.visits.extend(page_visits);
        if let Some(ts) = latest {
            if out.last_seen_at.is_none_or(|cur| ts > cur) {
                out.last_seen_at = Some(ts);
            }
        }
        match next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }

    Ok(out)
}
