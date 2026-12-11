//! Strictly read-only local browser history adapters: Brave (Chromium) and Safari.
//!
//! Critical invariant: Chromium `visit_duration` includes open background tabs and is NEVER
//! summed as active time. We extract only normalized `(domain, visit_time)` events and
//! intersect with browser focus intervals in `reconcile.rs`.

use crate::adapters::open_sqlite_readonly;
use crate::domain::normalize_domain;
use crate::types::{
    apple_ts_to_utc, utc_to_apple_ts, utc_to_webkit_us, webkit_us_to_utc, DeviceKind, DomainVisit,
    SourceId,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use std::path::{Path, PathBuf};

pub fn default_brave_path() -> Option<PathBuf> {
    crate::config::home_dir().map(|h| {
        h.join("Library")
            .join("Application Support")
            .join("BraveSoftware")
            .join("Brave-Browser")
            .join("Default")
            .join("History")
    })
}

pub fn default_safari_path() -> Option<PathBuf> {
    crate::config::home_dir().map(|h| h.join("Library").join("Safari").join("History.db"))
}

#[derive(Debug, Clone, Default)]
pub struct BrowserData {
    pub visits: Vec<DomainVisit>,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// Read Brave (Chromium) `History` via a private temp copy so live Brave never locks us out.
pub fn read_brave_history(
    path: &Path,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Result<BrowserData> {
    let db = open_sqlite_readonly(path, true)?;
    let conn = &db.conn;
    let mut data = BrowserData::default();

    if let Ok(Some(max_us)) = conn.query_row("SELECT MAX(visit_time) FROM visits", [], |r| r.get::<_, Option<i64>>(0)) {
        data.last_seen_at = webkit_us_to_utc(max_us);
    }

    let q_start = utc_to_webkit_us(window_start - Duration::hours(1));
    let q_end = utc_to_webkit_us(window_end + Duration::hours(1));

    let mut stmt = conn
        .prepare(
            "SELECT u.url, u.title, v.visit_time
             FROM visits v
             JOIN urls u ON v.url = u.id
             WHERE v.visit_time >= ?1 AND v.visit_time <= ?2
             ORDER BY v.visit_time ASC",
        )
        .context("querying Brave History visits")?;

    let rows = stmt.query_map([q_start, q_end], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;

    for r in rows.flatten() {
        let (url, title, raw_us) = r;
        if let (Some(domain), Some(ts)) = (normalize_domain(&url), webkit_us_to_utc(raw_us)) {
            data.visits.push(DomainVisit {
                device: DeviceKind::Mac,
                source: SourceId::BraveHistory,
                domain,
                timestamp: ts,
                title: title.filter(|t| !t.is_empty()),
            });
        }
    }

    Ok(data)
}

/// Read Safari `History.db` (`origin == 0` -> Mac local, `origin != 0` -> iCloud synced iPhone).
pub fn read_safari_history(
    path: &Path,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Result<BrowserData> {
    let db = open_sqlite_readonly(path, false)?;
    let conn = &db.conn;
    let mut data = BrowserData::default();

    if let Ok(Some(max_ts)) = conn.query_row("SELECT MAX(visit_time) FROM history_visits", [], |r| r.get::<_, Option<f64>>(0)) {
        data.last_seen_at = apple_ts_to_utc(max_ts);
    }

    let q_start = utc_to_apple_ts(window_start - Duration::hours(1));
    let q_end = utc_to_apple_ts(window_end + Duration::hours(1));

    let mut stmt = conn
        .prepare(
            "SELECT i.url, v.title, v.visit_time, v.origin
             FROM history_visits v
             JOIN history_items i ON v.history_item = i.id
             WHERE v.visit_time >= ?1 AND v.visit_time <= ?2
             ORDER BY v.visit_time ASC",
        )
        .context("querying Safari History.db")?;

    let rows = stmt.query_map([q_start, q_end], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, f64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;

    for r in rows.flatten() {
        let (url, title, raw_ts, origin) = r;
        if let (Some(domain), Some(ts)) = (normalize_domain(&url), apple_ts_to_utc(raw_ts)) {
            let device = if origin == 0 { DeviceKind::Mac } else { DeviceKind::Iphone };
            data.visits.push(DomainVisit {
                device,
                source: SourceId::SafariHistory,
                domain,
                timestamp: ts,
                title: title.filter(|t| !t.is_empty()),
            });
        }
    }

    Ok(data)
}

pub fn probe_brave(path: &Path) -> Result<Option<DateTime<Utc>>> {
    let db = open_sqlite_readonly(path, true)?;
    let max_us: Option<i64> = db.conn.query_row("SELECT MAX(visit_time) FROM visits", [], |r| r.get(0))?;
    Ok(max_us.and_then(webkit_us_to_utc))
}

pub fn probe_safari(path: &Path) -> Result<Option<DateTime<Utc>>> {
    let db = open_sqlite_readonly(path, false)?;
    let max_ts: Option<f64> = db.conn.query_row("SELECT MAX(visit_time) FROM history_visits", [], |r| r.get(0))?;
    Ok(max_ts.and_then(apple_ts_to_utc))
}
