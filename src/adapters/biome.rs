//! Apple Biome `App.InFocus` SEGB v1/v2 binary & protobuf parser.
//!
//! Pure parser functions (`parse_segb`, `decode_app_in_focus`, `pair_focus_events`) perform zero I/O,
//! never panic or OOM on arbitrary/corrupt/truncated bytes, and recover valid records around corrupt frames
//! while returning diagnostic warning strings.

use crate::types::{apple_ts_to_utc, DeviceKind, FocusInterval, SourceId};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// Hard safety cap on record count per segment file so mutated headers can never trigger OOM.
const MAX_SEGB_RECORDS: usize = 500_000;

/// Maximum duration for an unpaired or anomalously long single focus event (4 hours).
const MAX_FOCUS_INTERVAL_SECS: i64 = 4 * 3600;

/// Default duration assigned to a lone `starting=true` event if no matching end arrives (60s).
const ORPHAN_START_DEFAULT_SECS: i64 = 60;

/// One decoded `BMAppInFocus` event from a Biome SEGB segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInFocusEvent {
    pub timestamp: DateTime<Utc>,
    pub starting: bool,
    pub bundle_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_reason: Option<String>,
}

/// Outcome of parsing one SEGB binary buffer.
#[derive(Debug, Clone, Default)]
pub struct SegbParseResult {
    pub events: Vec<AppInFocusEvent>,
    pub warnings: Vec<String>,
}

/// Parse an Apple Biome SEGB v2 or SEGB v1 segment buffer into `BMAppInFocus` events.
///
/// Never panics or OOMs on arbitrary/truncated/mutated byte slices.
pub fn parse_segb(data: &[u8]) -> SegbParseResult {
    let mut out = SegbParseResult::default();
    if data.len() < 32 {
        if !data.is_empty() {
            out.warnings.push(format!("SEGB file too short ({} bytes)", data.len()));
        }
        return out;
    }

    if &data[0..4] == b"SEGB" {
        parse_segb_v2(data, &mut out);
    } else if data.len() >= 56 && &data[52..56] == b"SEGB" {
        parse_segb_v1(data, &mut out);
    } else {
        out.warnings.push("unrecognized SEGB header magic".to_string());
    }
    out
}

/// SEGB v2 format (macOS 14+ / iOS 17+):
/// - 32-byte header: magic `SEGB` (4B), record count `u32` LE (4B), creation timestamp `f64` LE (8B), reserved (16B)
/// - Frames starting at offset 32, 4-byte aligned, each preceded by 8-byte `(crc32: u32, version: u32)`
/// - Metadata footer at EOF growing backwards: `count` entries of 16 bytes `(end_off: u32, state: u32, ts: f64)`
///   where `end_off` is relative to byte 32.
fn parse_segb_v2(data: &[u8], out: &mut SegbParseResult) {
    let n = data.len();
    let count = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if count == 0 {
        return;
    }

    let max_possible_entries = (n.saturating_sub(32)) / 16;
    let effective_count = count.min(max_possible_entries).min(MAX_SEGB_RECORDS);
    if count > max_possible_entries || count > MAX_SEGB_RECORDS {
        out.warnings.push(format!(
            "SEGB v2 header claims {count} records, clamped to {effective_count} for {n}-byte buffer"
        ));
    }

    let footer_start = n.saturating_sub(effective_count.saturating_mul(16));
    let mut prev_rel_end: usize = 0;
    let mut corrupt_frames: usize = 0;

    for i in 0..effective_count {
        let Some(meta_off) = n.checked_sub((i + 1) * 16) else {
            corrupt_frames += 1;
            break;
        };
        if meta_off < 32 || meta_off + 16 > n {
            corrupt_frames += 1;
            break;
        }
        let end_rel = u32::from_le_bytes([data[meta_off], data[meta_off + 1], data[meta_off + 2], data[meta_off + 3]]) as usize;
        let state = u32::from_le_bytes([data[meta_off + 4], data[meta_off + 5], data[meta_off + 6], data[meta_off + 7]]);
        let meta_ts = f64::from_le_bytes([
            data[meta_off + 8],
            data[meta_off + 9],
            data[meta_off + 10],
            data[meta_off + 11],
            data[meta_off + 12],
            data[meta_off + 13],
            data[meta_off + 14],
            data[meta_off + 15],
        ]);

        // State 1 = written/valid; 3 = deleted/tombstoned; 4 = segment-closed sentinel (end_rel=0); 5 = empty.
        if matches!(state, 3 | 4 | 5) {
            if end_rel >= prev_rel_end {
                prev_rel_end = (end_rel.saturating_add(3)) & !3;
            }
            continue;
        }
        if state != 1 {
            if end_rel >= prev_rel_end {
                prev_rel_end = (end_rel.saturating_add(3)) & !3;
            }
            corrupt_frames += 1;
            continue;
        }

        let start = 32usize.saturating_add(prev_rel_end);
        let end = 32usize.saturating_add(end_rel);
        // Advance `prev_rel_end` even if this frame is unreadable, so subsequent valid frames are recovered.
        if end_rel >= prev_rel_end {
            prev_rel_end = (end_rel.saturating_add(3)) & !3;
        } else {
            corrupt_frames += 1;
            continue;
        }
        if start >= end || end > footer_start || end - start < 8 {
            corrupt_frames += 1;
            continue;
        }

        let payload = &data[start + 8..end];
        let fallback_ts = apple_ts_to_utc(meta_ts);
        match decode_app_in_focus(payload, fallback_ts) {
            Some(ev) => out.events.push(ev),
            None => corrupt_frames += 1,
        }
    }

    if corrupt_frames > 0 {
        out.warnings.push(format!("skipped {corrupt_frames} corrupt or unreadable SEGB v2 frame(s)"));
    }
}

/// SEGB v1 format (older macOS/iOS):
/// - 56-byte header (`SEGB` magic at bytes 52..56)
/// - Sequential frames starting at offset 56, 8-byte aligned:
///   32-byte frame header: `payload_len: u32`, `state: u32`, `creation_ts: f64`, `other_ts: f64`, `crc32: u32`, `version: u32`
///   followed by `payload_len` bytes of protobuf payload.
fn parse_segb_v1(data: &[u8], out: &mut SegbParseResult) {
    let n = data.len();
    let mut off = 56usize;
    let mut corrupt_frames = 0usize;
    let mut seen = 0usize;

    while off + 32 <= n && seen < MAX_SEGB_RECORDS {
        seen += 1;
        let payload_len = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        let state = u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]]);
        let ts = f64::from_le_bytes([
            data[off + 8],
            data[off + 9],
            data[off + 10],
            data[off + 11],
            data[off + 12],
            data[off + 13],
            data[off + 14],
            data[off + 15],
        ]);
        // Zeroed tail padding in pre-allocated 512 KiB segment files
        if payload_len == 0 && state == 0 {
            break;
        }
        let payload_start = off + 32;
        let Some(payload_end) = payload_start.checked_add(payload_len) else {
            corrupt_frames += 1;
            break;
        };
        if payload_end > n {
            corrupt_frames += 1;
            break;
        }
        if state == 1 {
            let fallback_ts = apple_ts_to_utc(ts);
            match decode_app_in_focus(&data[payload_start..payload_end], fallback_ts) {
                Some(ev) => out.events.push(ev),
                None => corrupt_frames += 1,
            }
        }
        let aligned = (payload_end.saturating_add(7)) & !7;
        if aligned <= off {
            break;
        }
        off = aligned;
    }

    if corrupt_frames > 0 {
        out.warnings.push(format!("skipped {corrupt_frames} corrupt or truncated SEGB v1 frame(s)"));
    }
}

/// Minimal, zero-panic protobuf decoder for Apple's `BMAppInFocus` message:
/// - field 1 (wire 2): `launchReason` (string)
/// - field 3 (wire 0): `starting` (bool varint)
/// - field 4 (wire 1): `absoluteTimestamp` (f64 Apple epoch)
/// - field 6 (wire 2): `bundleID` (string)
pub fn decode_app_in_focus(buf: &[u8], fallback_ts: Option<DateTime<Utc>>) -> Option<AppInFocusEvent> {
    let mut pos = 0usize;
    let mut launch_reason: Option<String> = None;
    let mut starting: Option<bool> = None;
    let mut ts: Option<DateTime<Utc>> = None;
    let mut bundle_id: Option<String> = None;

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field_num = tag >> 3;
        let wire_type = (tag & 0x07) as u8;

        match wire_type {
            0 => {
                // Varint
                let val = read_varint(buf, &mut pos)?;
                if field_num == 3 {
                    starting = Some(val != 0);
                }
            }
            1 => {
                // 64-bit fixed
                if pos.checked_add(8)? > buf.len() {
                    return None;
                }
                if field_num == 4 {
                    let f = f64::from_le_bytes(buf[pos..pos + 8].try_into().ok()?);
                    ts = apple_ts_to_utc(f);
                }
                pos += 8;
            }
            2 => {
                // Length-delimited
                let len = read_varint(buf, &mut pos)? as usize;
                let end = pos.checked_add(len)?;
                if end > buf.len() {
                    return None;
                }
                let slice = &buf[pos..end];
                if field_num == 1 {
                    if let Ok(s) = std::str::from_utf8(slice) {
                        if !s.is_empty() {
                            launch_reason = Some(s.to_string());
                        }
                    }
                } else if field_num == 6 {
                    if let Ok(s) = std::str::from_utf8(slice) {
                        if !s.is_empty() {
                            bundle_id = Some(s.to_string());
                        }
                    }
                }
                pos = end;
            }
            5 => {
                // 32-bit fixed
                if pos.checked_add(4)? > buf.len() {
                    return None;
                }
                pos += 4;
            }
            _ => return None,
        }
    }

    let bundle_id = bundle_id?;
    let timestamp = ts.or(fallback_ts)?;
    Some(AppInFocusEvent {
        timestamp,
        starting: starting.unwrap_or(false),
        bundle_id,
        launch_reason,
    })
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let byte = buf[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

/// Build a synthetic SEGB v2 buffer from events (used in tests and round-trip verification).
pub fn encode_segb_v2(events: &[AppInFocusEvent]) -> Vec<u8> {
    let mut buf = Vec::new();
    // 32-byte header
    buf.extend_from_slice(b"SEGB");
    buf.extend_from_slice(&(events.len() as u32).to_le_bytes());
    let creation_ts = events.first().map(|e| crate::types::utc_to_apple_ts(e.timestamp)).unwrap_or(0.0);
    buf.extend_from_slice(&creation_ts.to_le_bytes());
    buf.extend_from_slice(&[0u8; 16]);

    let mut meta: Vec<(u32, u32, f64)> = Vec::with_capacity(events.len());
    for ev in events {
        // 4-byte align relative to offset 32
        while !(buf.len() - 32).is_multiple_of(4) {
            buf.push(0);
        }
        let payload = encode_app_in_focus(ev);
        // 8-byte frame header (crc placeholder + version 10)
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(&payload);
        let rel_end = (buf.len() - 32) as u32;
        meta.push((rel_end, 1, crate::types::utc_to_apple_ts(ev.timestamp)));
    }

    // Pad to 4-byte boundary before footer
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }

    // Footer grows backwards from EOF, so entry 0 is at the very end!
    for (end_rel, state, ts) in meta.into_iter().rev() {
        buf.extend_from_slice(&end_rel.to_le_bytes());
        buf.extend_from_slice(&state.to_le_bytes());
        buf.extend_from_slice(&ts.to_le_bytes());
    }
    buf
}

fn encode_app_in_focus(ev: &AppInFocusEvent) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(ref reason) = ev.launch_reason {
        if !reason.is_empty() {
            out.push((1 << 3) | 2);
            push_varint(&mut out, reason.len() as u64);
            out.extend_from_slice(reason.as_bytes());
        }
    }
    // field 3: starting
    out.push((3 << 3) | 0);
    out.push(if ev.starting { 1 } else { 0 });
    // field 4: absoluteTimestamp (f64)
    out.push((4 << 3) | 1);
    out.extend_from_slice(&crate::types::utc_to_apple_ts(ev.timestamp).to_le_bytes());
    // field 6: bundleID
    out.push((6 << 3) | 2);
    push_varint(&mut out, ev.bundle_id.len() as u64);
    out.extend_from_slice(ev.bundle_id.as_bytes());
    out
}

fn push_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

/// Pair chronological `BMAppInFocus` start/end events into clean `FocusInterval`s.
///
/// Rules:
/// - Sorts events by `(timestamp, starting)` so an end at timestamp `t` closes before a new start at `t`.
/// - Matches `starting=true` with the next `starting=false` for the same bundle ID (or closes at the next
///   app's `starting=true` if an end event was dropped).
/// - Caps any single interval at `MAX_FOCUS_INTERVAL_SECS` (4h) so sleep/sync gaps never create phantom days.
/// - Drops degenerate (`end <= start`) intervals.
pub fn pair_focus_events(
    events: &[AppInFocusEvent],
    device: DeviceKind,
    source: SourceId,
) -> Vec<FocusInterval> {
    if events.is_empty() {
        return Vec::new();
    }
    let mut sorted = events.to_vec();
    sorted.sort_unstable_by(|a, b| {
        a.timestamp
            .cmp(&b.timestamp)
            .then_with(|| a.starting.cmp(&b.starting)) // false (end) before true (start) at equal timestamp
            .then_with(|| a.bundle_id.cmp(&b.bundle_id))
    });

    let max_dur = Duration::seconds(MAX_FOCUS_INTERVAL_SECS);
    let mut active: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut intervals = Vec::new();

    for ev in &sorted {
        if ev.starting {
            // If another app was still open without an explicit end event, close it here (capped).
            let other_keys: Vec<String> = active
                .keys()
                .filter(|k| *k != &ev.bundle_id)
                .cloned()
                .collect();
            for other in other_keys {
                if let Some(start) = active.remove(&other) {
                    let end = ev.timestamp.min(start + max_dur);
                    if end > start {
                        intervals.push(FocusInterval {
                            device: device.clone(),
                            source,
                            app_id: other,
                            domain: None,
                            start,
                            end,
                        });
                    }
                }
            }
            active.entry(ev.bundle_id.clone()).or_insert(ev.timestamp);
        } else if let Some(start) = active.remove(&ev.bundle_id) {
            let end = ev.timestamp.min(start + max_dur);
            if end > start {
                intervals.push(FocusInterval {
                    device: device.clone(),
                    source,
                    app_id: ev.bundle_id.clone(),
                    domain: None,
                    start,
                    end,
                });
            }
        }
    }

    // Close any trailing active start with a conservative default duration if we have no end event yet.
    let last_ts = sorted.last().map(|e| e.timestamp);
    for (bundle_id, start) in active {
        let cap = start + Duration::seconds(ORPHAN_START_DEFAULT_SECS);
        let end = last_ts.map(|lt| lt.max(cap).min(start + max_dur)).unwrap_or(cap);
        if end > start {
            intervals.push(FocusInterval {
                device: device.clone(),
                source,
                app_id: bundle_id,
                domain: None,
                start,
                end,
            });
        }
    }

    intervals.sort_unstable_by(|a, b| a.start.cmp(&b.start).then_with(|| a.app_id.cmp(&b.app_id)));
    intervals
}

/// Default macOS Biome `App.InFocus` root directory.
pub fn default_root() -> Option<PathBuf> {
    crate::config::home_dir().map(|h| {
        h.join("Library")
            .join("Biome")
            .join("streams")
            .join("restricted")
            .join("App.InFocus")
    })
}

/// Parsed output for one Biome directory (`local/` or one `remote/<uuid>/` device).
#[derive(Debug, Clone)]
pub struct BiomeStreamData {
    pub device_id: String,
    pub device_kind: DeviceKind,
    pub events: Vec<AppInFocusEvent>,
    pub intervals: Vec<FocusInterval>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub warnings: Vec<String>,
}

/// Read all SEGB segment files inside `dir` (ignoring `tombstone/` and hidden/lock files),
/// filtering to events intersecting `[window_start - 6h, window_end + 6h]` for speed while still tracking `last_seen_at`.
pub fn read_segment_dir(
    dir: &Path,
    device_id: &str,
    device_kind: DeviceKind,
    source: SourceId,
    window_start: Option<DateTime<Utc>>,
    window_end: Option<DateTime<Utc>>,
) -> BiomeStreamData {
    let mut seg_files: Vec<PathBuf> = Vec::new();
    let mut warnings = Vec::new();

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Skip tombstone/ subdir, lock files, hidden files, and non-numeric segment names.
            if name_str == "tombstone" || name_str.starts_with('.') || !path.is_file() {
                continue;
            }
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            seg_files.push(path);
        }
    }
    seg_files.sort();

    let mut all_events = Vec::new();
    let mut last_seen_at: Option<DateTime<Utc>> = None;

    for path in seg_files {
        match fs::read(&path) {
            Ok(bytes) => {
                let parsed = parse_segb(&bytes);
                for w in parsed.warnings {
                    warnings.push(format!("{}: {w}", path.file_name().unwrap_or_default().to_string_lossy()));
                }
                for ev in parsed.events {
                    if last_seen_at.is_none_or(|cur| ev.timestamp > cur) {
                        last_seen_at = Some(ev.timestamp);
                    }
                    let in_window = match (window_start, window_end) {
                        (Some(ws), Some(we)) => {
                            let pad = Duration::hours(6);
                            ev.timestamp >= ws - pad && ev.timestamp <= we + pad
                        }
                        _ => true,
                    };
                    if in_window {
                        all_events.push(ev);
                    }
                }
            }
            Err(e) => warnings.push(format!("could not read {}: {e}", path.display())),
        }
    }

    // Refine device kind for remote streams using bundle ID heuristics if still Unknown.
    let resolved_kind = match device_kind {
        DeviceKind::Unknown(_) => infer_device_kind_from_events(&all_events),
        other => other,
    };

    let intervals = pair_focus_events(&all_events, resolved_kind.clone(), source);
    BiomeStreamData {
        device_id: device_id.to_string(),
        device_kind: resolved_kind,
        events: all_events,
        intervals,
        last_seen_at,
        warnings,
    }
}

fn infer_device_kind_from_events(events: &[AppInFocusEvent]) -> DeviceKind {
    for ev in events {
        if ev.bundle_id == "com.apple.mobilesafari"
            || ev.bundle_id.contains("SpringBoard")
            || ev.launch_reason.as_deref().is_some_and(|r| r.contains("SpringBoard") || r.starts_with("SB"))
        {
            return DeviceKind::Iphone;
        }
    }
    DeviceKind::Iphone
}

/// Scan `App.InFocus/remote/` and return one `BiomeStreamData` per synced remote device UUID.
pub fn read_remote_streams(
    root: &Path,
    aliases: &BTreeMap<String, String>,
    peer_models: &BTreeMap<String, String>,
    window_start: Option<DateTime<Utc>>,
    window_end: Option<DateTime<Utc>>,
) -> Vec<BiomeStreamData> {
    let remote_dir = root.join("remote");
    let Ok(entries) = fs::read_dir(&remote_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if name != "tombstone" && !name.starts_with('.') {
                    return Some((name, p));
                }
            }
            None
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    dirs.into_iter()
        .map(|(uuid, dir)| {
            let initial_kind = aliases
                .get(&uuid)
                .map(|a| DeviceKind::from_model(a))
                .or_else(|| peer_models.get(&uuid).map(|m| DeviceKind::from_model(m)))
                .unwrap_or_else(|| DeviceKind::Unknown(uuid.clone()));
            read_segment_dir(&dir, &uuid, initial_kind, SourceId::BiomeIphone, window_start, window_end)
        })
        .filter(|s| s.last_seen_at.is_some() || !s.events.is_empty())
        .collect()
}
