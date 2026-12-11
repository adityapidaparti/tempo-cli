//! Strictly read-only macOS `knowledgeC.db` adapter.
//!
//! Reads:
//! - `/app/usage` -> Mac `FocusInterval`s
//! - `/display/isBacklit` -> Mac `PresenceWindow`s (`ZVALUEINTEGER = 1`)
//! - `ZSYNCPEER` -> synced device UUID -> hardware model mapping

use crate::adapters::open_sqlite_readonly;
use crate::types::{apple_ts_to_utc, utc_to_apple_ts, DeviceInfo, DeviceKind, FocusInterval, PresenceWindow, SourceId};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn default_path() -> Option<PathBuf> {
    crate::config::home_dir().map(|h| {
        h.join("Library")
            .join("Application Support")
            .join("Knowledge")
            .join("knowledgeC.db")
    })
}

#[derive(Debug, Clone, Default)]
pub struct KnowledgeCData {
    pub app_focus: Vec<FocusInterval>,
    pub presence: Vec<PresenceWindow>,
    pub peers: Vec<DeviceInfo>,
    pub peer_models: BTreeMap<String, String>,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// Read `/app/usage`, `/display/isBacklit`, and `ZSYNCPEER` for `[window_start, window_end)`.
pub fn read_knowledge_c(
    path: &Path,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Result<KnowledgeCData> {
    let db = open_sqlite_readonly(path, false)?;
    let conn = &db.conn;

    // Pad query window by 24h so intervals crossing midnight are captured completely before clipping.
    let q_start = utc_to_apple_ts(window_start - Duration::hours(24));
    let q_end = utc_to_apple_ts(window_end + Duration::hours(24));

    let mut data = KnowledgeCData::default();

    // Latest overall timestamp in /app/usage or /display/isBacklit (for freshness checks).
    if let Ok(Some(max_ts)) = conn.query_row(
        "SELECT MAX(ZENDDATE) FROM ZOBJECT WHERE ZSTREAMNAME IN ('/app/usage', '/display/isBacklit')",
        [],
        |row| row.get::<_, Option<f64>>(0),
    ) {
        data.last_seen_at = apple_ts_to_utc(max_ts);
    }

    // 1. /app/usage (local Mac app focus intervals; ZSOURCE.ZDEVICEID IS NULL for local Mac rows).
    {
        let mut stmt = conn
            .prepare(
                "SELECT o.ZSTARTDATE, o.ZENDDATE, o.ZVALUESTRING, s.ZDEVICEID
                 FROM ZOBJECT o
                 LEFT JOIN ZSOURCE s ON o.ZSOURCE = s.Z_PK
                 WHERE o.ZSTREAMNAME = '/app/usage'
                   AND o.ZENDDATE >= ?1
                   AND o.ZSTARTDATE <= ?2
                   AND o.ZVALUESTRING IS NOT NULL
                 ORDER BY o.ZSTARTDATE ASC",
            )
            .context("querying knowledgeC /app/usage")?;
        let rows = stmt.query_map([q_start, q_end], |row| {
            Ok((
                row.get::<_, f64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for r in rows.flatten() {
            let (s_raw, e_raw, bundle_id, device_id) = r;
            // Only keep local Mac rows (device_id is NULL or empty) to avoid double counting synced devices.
            if device_id.as_deref().is_some_and(|d| !d.is_empty()) {
                continue;
            }
            if let (Some(start), Some(end)) = (apple_ts_to_utc(s_raw), apple_ts_to_utc(e_raw)) {
                if end > start {
                    data.app_focus.push(FocusInterval {
                        device: DeviceKind::Mac,
                        source: SourceId::KnowledgeC,
                        app_id: bundle_id,
                        domain: None,
                        start,
                        end,
                    });
                }
            }
        }
    }

    // 2. /display/isBacklit (ZVALUEINTEGER = 1 indicates display backlit / screen on).
    {
        let mut stmt = conn
            .prepare(
                "SELECT ZSTARTDATE, ZENDDATE
                 FROM ZOBJECT
                 WHERE ZSTREAMNAME = '/display/isBacklit'
                   AND (ZVALUEINTEGER = 1 OR ZINTEGERVALUE = 1)
                   AND ZENDDATE >= ?1
                   AND ZSTARTDATE <= ?2
                 ORDER BY ZSTARTDATE ASC",
            )
            .context("querying knowledgeC /display/isBacklit")?;
        let rows = stmt.query_map([q_start, q_end], |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?)))?;
        for r in rows.flatten() {
            if let (Some(start), Some(end)) = (apple_ts_to_utc(r.0), apple_ts_to_utc(r.1)) {
                if end > start {
                    data.presence.push(PresenceWindow {
                        device: DeviceKind::Mac,
                        start,
                        end,
                    });
                }
            }
        }
    }

    // 3. ZSYNCPEER (synced device UUID -> hardware model).
    if let Ok(mut stmt) = conn.prepare(
        "SELECT ZDEVICEID, ZMODEL, ZLASTSEENDATE FROM ZSYNCPEER WHERE ZDEVICEID IS NOT NULL",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<f64>>(2)?,
            ))
        }) {
            for r in rows.flatten() {
                let (id, model, last_seen_raw) = r;
                if let Some(ref m) = model {
                    data.peer_models.insert(id.clone(), m.clone());
                }
                let kind = model
                    .as_deref()
                    .map(DeviceKind::from_model)
                    .unwrap_or_else(|| DeviceKind::Unknown(id.clone()));
                data.peers.push(DeviceInfo {
                    id,
                    kind,
                    model,
                    alias: None,
                    sources: vec!["knowledge_c".to_string()],
                    last_seen_at: last_seen_raw.and_then(apple_ts_to_utc),
                });
            }
        }
    }

    Ok(data)
}

/// Fast health probe for `tempo status` (does not load full interval lists).
pub fn probe_knowledge_c(path: &Path) -> Result<Option<DateTime<Utc>>> {
    let db = open_sqlite_readonly(path, false)?;
    let max_ts: Option<f64> = db.conn.query_row(
        "SELECT MAX(ZENDDATE) FROM ZOBJECT WHERE ZSTREAMNAME IN ('/app/usage', '/display/isBacklit')",
        [],
        |row| row.get(0),
    )?;
    Ok(max_ts.and_then(apple_ts_to_utc))
}
