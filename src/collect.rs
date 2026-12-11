//! Telemetry orchestration, local health audit (`tempo status`), and device discovery (`tempo devices`).

use crate::adapters::{biome, browser, knowledge_c, nextdns, rescuetime};
use crate::config::Config;
use crate::domain::normalize_domain;
use crate::reconcile::{CollectedTelemetry, SourceMeta};
use crate::time::day_bounds_utc;
use crate::types::{DeviceInfo, DeviceKind, SourceId, SourceStatus};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Source selector matching `--only <SOURCE>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlySource {
    KnowledgeC,
    BiomeLocal,
    BiomeIphone,
    Brave,
    Safari,
    Rescuetime,
    Nextdns,
}

impl OnlySource {
    pub fn includes(&self, src: SourceId) -> bool {
        match self {
            OnlySource::KnowledgeC => src == SourceId::KnowledgeC,
            OnlySource::BiomeLocal => src == SourceId::BiomeLocal,
            OnlySource::BiomeIphone => src == SourceId::BiomeIphone,
            OnlySource::Brave => src == SourceId::BraveHistory,
            OnlySource::Safari => src == SourceId::SafariHistory,
            OnlySource::Rescuetime => src == SourceId::Rescuetime,
            OnlySource::Nextdns => src == SourceId::Nextdns,
        }
    }
}

fn want(only: Option<OnlySource>, src: SourceId) -> bool {
    only.map_or(true, |o| o.includes(src))
}

/// Collect telemetry from all requested sources covering `days` in `tz`.
pub fn collect(
    days: &[NaiveDate],
    tz: Tz,
    cfg: &Config,
    only: Option<OnlySource>,
    today: NaiveDate,
) -> CollectedTelemetry {
    let mut tel = CollectedTelemetry::default();
    if days.is_empty() {
        return tel;
    }
    let first_day = *days.iter().min().unwrap();
    let last_day = *days.iter().max().unwrap();
    let (window_start, _) = day_bounds_utc(first_day, tz);
    let (_, window_end) = day_bounds_utc(last_day, tz);
    let includes_today = days.contains(&today);
    let now = Utc::now();

    let mut peer_models: BTreeMap<String, String> = BTreeMap::new();
    let mut mac_last_active: Option<DateTime<Utc>> = None;

    // 1. macOS knowledgeC.db (also needed for browser focus attribution when reading Brave/Safari)
    let need_kc = want(only, SourceId::KnowledgeC)
        || want(only, SourceId::BraveHistory)
        || want(only, SourceId::SafariHistory)
        || want(only, SourceId::BiomeIphone)
        || want(only, SourceId::Rescuetime);
    if need_kc {
        match knowledge_c::default_path() {
            Some(path) if path.exists() => match knowledge_c::read_knowledge_c(&path, window_start, window_end) {
                Ok(kc) => {
                    peer_models = kc.peer_models;
                    mac_last_active = kc.last_seen_at;
                    if want(only, SourceId::KnowledgeC) {
                        let meta = if includes_today && kc.last_seen_at.is_some_and(|t| (now - t).num_hours() > 12) {
                            let lag_h = (now - kc.last_seen_at.unwrap()).num_hours();
                            SourceMeta::stale(kc.last_seen_at, format!("last event {lag_h}h ago"))
                        } else {
                            SourceMeta::record(kc.last_seen_at)
                        };
                        tel.sources.insert(SourceId::KnowledgeC, meta);
                    }
                    tel.mac_presence = kc.presence;
                    tel.kc_focus = kc.app_focus;
                }
                Err(e) => {
                    if want(only, SourceId::KnowledgeC) {
                        tel.sources
                            .insert(SourceId::KnowledgeC, SourceMeta::unavailable(format!("{e:#}")));
                    }
                }
            },
            Some(p) => {
                if want(only, SourceId::KnowledgeC) {
                    tel.sources.insert(
                        SourceId::KnowledgeC,
                        SourceMeta::unavailable(format!("not found at {}", p.display())),
                    );
                }
            }
            None => {
                if want(only, SourceId::KnowledgeC) {
                    tel.sources.insert(
                        SourceId::KnowledgeC,
                        SourceMeta::unavailable("home directory unavailable"),
                    );
                }
            }
        }
    }

    // 2. Biome local (Mac fallback) & Biome remote (iPhone/iPad synced)
    let biome_root = biome::default_root();
    if want(only, SourceId::BiomeLocal) {
        match biome_root.as_ref().map(|r| r.join("local")) {
            Some(dir) if dir.is_dir() => {
                let data = biome::read_segment_dir(
                    &dir,
                    "local",
                    DeviceKind::Mac,
                    SourceId::BiomeLocal,
                    Some(window_start),
                    Some(window_end),
                );
                for w in data.warnings {
                    tel.notes.push(format!("biome_local: {w}"));
                }
                let meta = match data.last_seen_at {
                    None => SourceMeta::no_record(None),
                    Some(ts) if includes_today && (now - ts).num_hours() > 18 => {
                        SourceMeta::stale(Some(ts), format!("last local segment event {}h ago", (now - ts).num_hours()))
                    }
                    Some(ts) => SourceMeta::record(Some(ts)),
                };
                tel.sources.insert(SourceId::BiomeLocal, meta);
                tel.biome_local_focus = data.intervals;
            }
            _ => {
                tel.sources.insert(
                    SourceId::BiomeLocal,
                    SourceMeta::unavailable("Biome App.InFocus/local directory not found or unreadable (Full Disk Access)"),
                );
            }
        }
    }

    if want(only, SourceId::BiomeIphone) || want(only, SourceId::Nextdns) {
        match biome_root.as_ref() {
            Some(root) if root.join("remote").is_dir() => {
                let streams = biome::read_remote_streams(
                    root,
                    &cfg.device_aliases,
                    &peer_models,
                    Some(window_start),
                    Some(window_end),
                );
                let mut latest: Option<DateTime<Utc>> = None;
                for s in streams {
                    for w in s.warnings {
                        tel.notes.push(format!("biome_iphone ({}): {w}", s.device_id));
                    }
                    if let Some(ts) = s.last_seen_at {
                        if latest.is_none_or(|cur| ts > cur) {
                            latest = Some(ts);
                        }
                    }
                    tel.biome_iphone_focus.extend(s.intervals);
                }
                if want(only, SourceId::BiomeIphone) {
                    let meta = match latest {
                        None => SourceMeta::unavailable("no synced remote Biome streams found"),
                        Some(ts) if includes_today && (now - ts).num_hours() > 18 => {
                            SourceMeta::stale(Some(ts), format!("last iPhone sync {}h ago", (now - ts).num_hours()))
                        }
                        Some(ts) => SourceMeta::record(Some(ts)),
                    };
                    tel.sources.insert(SourceId::BiomeIphone, meta);
                }
            }
            _ => {
                if want(only, SourceId::BiomeIphone) {
                    tel.sources.insert(
                        SourceId::BiomeIphone,
                        SourceMeta::unavailable("Biome App.InFocus/remote not found or unreadable (Full Disk Access)"),
                    );
                }
            }
        }
    }

    // 3. Brave History
    if want(only, SourceId::BraveHistory) {
        match browser::default_brave_path() {
            Some(path) if path.exists() => match browser::read_brave_history(&path, window_start, window_end) {
                Ok(data) => {
                    let meta = match data.last_seen_at {
                        None => SourceMeta::no_record(None),
                        Some(ts) => SourceMeta::record(Some(ts)),
                    };
                    tel.sources.insert(SourceId::BraveHistory, meta);
                    tel.brave_visits = data.visits;
                }
                Err(e) => {
                    tel.sources
                        .insert(SourceId::BraveHistory, SourceMeta::unavailable(format!("{e:#}")));
                }
            },
            _ => {
                tel.sources.insert(
                    SourceId::BraveHistory,
                    SourceMeta::unavailable("Brave History database not found"),
                );
            }
        }
    }

    // 4. Safari History
    if want(only, SourceId::SafariHistory) {
        match browser::default_safari_path() {
            Some(path) if path.exists() => match browser::read_safari_history(&path, window_start, window_end) {
                Ok(data) => {
                    let meta = match data.last_seen_at {
                        None => SourceMeta::no_record(None),
                        Some(ts) if (now - ts).num_days() > 14 => SourceMeta::stale(
                            Some(ts),
                            format!(
                                "latest Safari visit was {} (iCloud Safari sync may be off or Private Browsing used)",
                                ts.with_timezone(&tz).date_naive()
                            ),
                        ),
                        Some(ts) => SourceMeta::record(Some(ts)),
                    };
                    tel.sources.insert(SourceId::SafariHistory, meta);
                    tel.safari_visits = data.visits;
                }
                Err(e) => {
                    tel.sources
                        .insert(SourceId::SafariHistory, SourceMeta::unavailable(format!("{e:#}")));
                }
            },
            _ => {
                tel.sources.insert(
                    SourceId::SafariHistory,
                    SourceMeta::unavailable("Safari History.db not found"),
                );
            }
        }
    }

    // 5. RescueTime API (optional)
    if want(only, SourceId::Rescuetime) {
        match cfg.resolve_rescuetime_key() {
            None => {
                tel.sources.insert(
                    SourceId::Rescuetime,
                    SourceMeta::unavailable("not configured (set RESCUETIME_API_KEY or ~/.config/rescuetime/api_key)"),
                );
            }
            Some(key) => {
                let running = rescuetime::is_desktop_app_running();
                let res = if days.len() == 1 { "minute" } else { "hour" };
                match rescuetime::fetch_rescuetime(&key, first_day, last_day, tz, res) {
                    Ok(rt) => {
                        let stale_reason = rescuetime::staleness_reason(running, rt.last_seen_at, mac_last_active, includes_today);
                        let meta = match stale_reason {
                            Some(r) => SourceMeta::stale(rt.last_seen_at, r),
                            None if rt.by_day.is_empty() => SourceMeta::no_record(rt.last_seen_at),
                            None => SourceMeta::record(rt.last_seen_at),
                        };
                        tel.sources.insert(SourceId::Rescuetime, meta);
                        tel.rescuetime_by_day = rt.by_day;
                    }
                    Err(e) => {
                        tel.sources
                            .insert(SourceId::Rescuetime, SourceMeta::unavailable(format!("{e:#}")));
                    }
                }
            }
        }
    }

    // 6. NextDNS Logs API (optional, for iPhone web domains including Private Browsing)
    if want(only, SourceId::Nextdns) {
        match cfg.resolve_nextdns() {
            None => {
                tel.sources.insert(
                    SourceId::Nextdns,
                    SourceMeta::unavailable("not configured (set [nextdns] in config.toml or NEXTDNS_API_KEY + NEXTDNS_PROFILE_ID)"),
                );
            }
            Some((api_key, profile_id)) => {
                let watched: BTreeSet<String> = cfg
                    .watchlist
                    .iter()
                    .filter_map(|w| normalize_domain(w))
                    .collect();
                match nextdns::fetch_nextdns(
                    &api_key,
                    &profile_id,
                    cfg.nextdns.device_name.as_deref(),
                    &watched,
                    window_start,
                    window_end,
                ) {
                    Ok(nd) => {
                        let meta = match nd.last_seen_at {
                            None => SourceMeta::no_record(None),
                            Some(ts) => SourceMeta::record(Some(ts)),
                        };
                        tel.sources.insert(SourceId::Nextdns, meta);
                        tel.nextdns_visits = nd.visits;
                    }
                    Err(e) => {
                        tel.sources
                            .insert(SourceId::Nextdns, SourceMeta::unavailable(format!("{e:#}")));
                    }
                }
            }
        }
    }

    tel
}

/// Local-only health check report for `tempo status` (makes zero network requests).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub config_path: String,
    pub timezone: String,
    pub log_path: String,
    pub sources: BTreeMap<String, SourceHealth>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceHealth {
    pub status: SourceStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    pub detail: String,
}

pub fn check_status(tz: Tz, cfg: &Config) -> StatusReport {
    let mut sources = BTreeMap::new();
    let mut notes = Vec::new();
    let now = Utc::now();

    // knowledgeC.db
    let kc_health = match knowledge_c::default_path() {
        Some(p) if p.exists() => match knowledge_c::probe_knowledge_c(&p) {
            Ok(Some(ts)) => {
                let lag_h = (now - ts).num_hours();
                if lag_h > 12 {
                    notes.push(format!("knowledge_c: stale (last event {lag_h}h ago)"));
                    SourceHealth {
                        status: SourceStatus::Stale,
                        last_seen_at: Some(ts),
                        detail: format!("readable, last event {lag_h}h ago"),
                    }
                } else {
                    SourceHealth {
                        status: SourceStatus::Record,
                        last_seen_at: Some(ts),
                        detail: format!("readable ({})", p.display()),
                    }
                }
            }
            Ok(None) => SourceHealth {
                status: SourceStatus::NoRecord,
                last_seen_at: None,
                detail: "readable, no app/display events".into(),
            },
            Err(e) => {
                notes.push(format!("knowledge_c: unavailable ({e:#})"));
                SourceHealth {
                    status: SourceStatus::Unavailable,
                    last_seen_at: None,
                    detail: format!("unreadable — grant Full Disk Access to terminal ({e:#})"),
                }
            }
        },
        _ => {
            notes.push("knowledge_c: unavailable (database not found)".into());
            SourceHealth {
                status: SourceStatus::Unavailable,
                last_seen_at: None,
                detail: "not found".into(),
            }
        }
    };
    sources.insert("knowledge_c".into(), kc_health);

    // Biome local + remote
    let biome_root = biome::default_root();
    let bl_health = match biome_root.as_ref().map(|r| r.join("local")) {
        Some(dir) if dir.is_dir() => {
            let d = biome::read_segment_dir(&dir, "local", DeviceKind::Mac, SourceId::BiomeLocal, None, None);
            match d.last_seen_at {
                Some(ts) => {
                    let lag_h = (now - ts).num_hours();
                    if lag_h > 24 {
                        SourceHealth {
                            status: SourceStatus::Stale,
                            last_seen_at: Some(ts),
                            detail: format!("last local Biome event {lag_h}h ago"),
                        }
                    } else {
                        SourceHealth {
                            status: SourceStatus::Record,
                            last_seen_at: Some(ts),
                            detail: format!("{} events across local segments", d.events.len()),
                        }
                    }
                }
                None => SourceHealth {
                    status: SourceStatus::NoRecord,
                    last_seen_at: None,
                    detail: "no local Biome events".into(),
                },
            }
        }
        _ => SourceHealth {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            detail: "directory missing or unreadable (needs Full Disk Access)".into(),
        },
    };
    sources.insert("biome_local".into(), bl_health);

    let bi_health = match biome_root.as_ref() {
        Some(root) if root.join("remote").is_dir() => {
            let streams = biome::read_remote_streams(root, &cfg.device_aliases, &BTreeMap::new(), None, None);
            let latest = streams.iter().filter_map(|s| s.last_seen_at).max();
            match latest {
                Some(ts) => {
                    let lag_h = (now - ts).num_hours();
                    if lag_h > 18 {
                        notes.push(format!("biome_iphone: stale (last sync {lag_h}h ago)"));
                        SourceHealth {
                            status: SourceStatus::Stale,
                            last_seen_at: Some(ts),
                            detail: format!("{} synced device(s), last sync {lag_h}h ago", streams.len()),
                        }
                    } else {
                        SourceHealth {
                            status: SourceStatus::Record,
                            last_seen_at: Some(ts),
                            detail: format!("{} synced device(s), last sync {lag_h}h ago", streams.len()),
                        }
                    }
                }
                None => {
                    notes.push("biome_iphone: unavailable (no synced remote devices)".into());
                    SourceHealth {
                        status: SourceStatus::Unavailable,
                        last_seen_at: None,
                        detail: "no synced remote devices found".into(),
                    }
                }
            }
        }
        _ => {
            notes.push("biome_iphone: unavailable (remote directory missing or unreadable)".into());
            SourceHealth {
                status: SourceStatus::Unavailable,
                last_seen_at: None,
                detail: "directory missing or unreadable (needs Full Disk Access)".into(),
            }
        }
    };
    sources.insert("biome_iphone".into(), bi_health);

    // Brave
    let brave_health = match browser::default_brave_path() {
        Some(p) if p.exists() => match browser::probe_brave(&p) {
            Ok(Some(ts)) => SourceHealth {
                status: SourceStatus::Record,
                last_seen_at: Some(ts),
                detail: "readable via immutable copy".into(),
            },
            Ok(None) => SourceHealth {
                status: SourceStatus::NoRecord,
                last_seen_at: None,
                detail: "readable, no visits".into(),
            },
            Err(e) => {
                notes.push(format!("brave_history: unavailable ({e:#})"));
                SourceHealth {
                    status: SourceStatus::Unavailable,
                    last_seen_at: None,
                    detail: format!("{e:#}"),
                }
            }
        },
        _ => SourceHealth {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            detail: "Brave History not found".into(),
        },
    };
    sources.insert("brave_history".into(), brave_health);

    // Safari
    let safari_health = match browser::default_safari_path() {
        Some(p) if p.exists() => match browser::probe_safari(&p) {
            Ok(Some(ts)) => {
                let lag_d = (now - ts).num_days();
                if lag_d > 14 {
                    notes.push(format!(
                        "safari_history: stale (latest visit {} — iCloud Safari sync may be off)",
                        ts.with_timezone(&tz).date_naive()
                    ));
                    SourceHealth {
                        status: SourceStatus::Stale,
                        last_seen_at: Some(ts),
                        detail: format!("latest visit {lag_d}d ago (iCloud sync off or Private Browsing)"),
                    }
                } else {
                    SourceHealth {
                        status: SourceStatus::Record,
                        last_seen_at: Some(ts),
                        detail: "readable".into(),
                    }
                }
            }
            Ok(None) => SourceHealth {
                status: SourceStatus::NoRecord,
                last_seen_at: None,
                detail: "readable, no visits".into(),
            },
            Err(e) => SourceHealth {
                status: SourceStatus::Unavailable,
                last_seen_at: None,
                detail: format!("{e:#}"),
            },
        },
        _ => SourceHealth {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            detail: "Safari History.db not found".into(),
        },
    };
    sources.insert("safari_history".into(), safari_health);

    // RescueTime (local check only: key + macOS pgrep)
    let rt_health = match cfg.resolve_rescuetime_key() {
        None => SourceHealth {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            detail: "not configured (set RESCUETIME_API_KEY or ~/.config/rescuetime/api_key)".into(),
        },
        Some(_) => match rescuetime::is_desktop_app_running() {
            Some(true) => SourceHealth {
                status: SourceStatus::Record,
                last_seen_at: None,
                detail: "API key found; RescueTime desktop app is running".into(),
            },
            Some(false) => {
                notes.push("rescuetime: stale (RescueTime desktop app is not running)".into());
                SourceHealth {
                    status: SourceStatus::Stale,
                    last_seen_at: None,
                    detail: "API key found, but RescueTime desktop app is NOT running".into(),
                }
            }
            None => SourceHealth {
                status: SourceStatus::Record,
                last_seen_at: None,
                detail: "API key configured (remote host; local desktop app check skipped)".into(),
            },
        },
    };
    sources.insert("rescuetime".into(), rt_health);

    // NextDNS (local config check only)
    let nd_health = match cfg.resolve_nextdns() {
        None => SourceHealth {
            status: SourceStatus::Unavailable,
            last_seen_at: None,
            detail: "not configured (optional — enables iPhone Private Browsing check-ins)".into(),
        },
        Some((_, profile_id)) => SourceHealth {
            status: SourceStatus::Record,
            last_seen_at: None,
            detail: format!(
                "configured (profile {profile_id}{})",
                cfg.nextdns
                    .device_name
                    .as_deref()
                    .map(|d| format!(", device '{d}'"))
                    .unwrap_or_default()
            ),
        },
    };
    sources.insert("nextdns".into(), nd_health);

    StatusReport {
        config_path: crate::config::config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "unknown".into()),
        timezone: tz.name().to_string(),
        log_path: crate::log::path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "off".into()),
        sources,
        notes,
    }
}

/// Discover local Mac + synced knowledgeC peers + Biome remote devices (`tempo devices`).
pub fn discover_devices(cfg: &Config) -> Vec<DeviceInfo> {
    let mut by_id: BTreeMap<String, DeviceInfo> = BTreeMap::new();
    let mut peer_models: BTreeMap<String, String> = BTreeMap::new();

    // Local Mac
    by_id.insert(
        "local-mac".to_string(),
        DeviceInfo {
            id: "local-mac".to_string(),
            kind: DeviceKind::Mac,
            model: Some("This Mac".to_string()),
            alias: None,
            sources: vec!["knowledge_c".into(), "biome_local".into()],
            last_seen_at: None,
        },
    );

    if let Some(kc_path) = knowledge_c::default_path().filter(|p| p.exists()) {
        let now = Utc::now();
        if let Ok(kc) = knowledge_c::read_knowledge_c(&kc_path, now - chrono::Duration::days(1), now) {
            if let Some(mac) = by_id.get_mut("local-mac") {
                mac.last_seen_at = kc.last_seen_at;
            }
            peer_models = kc.peer_models;
            for mut p in kc.peers {
                if let Some(a) = cfg.device_aliases.get(&p.id) {
                    p.alias = Some(a.clone());
                }
                by_id.insert(p.id.clone(), p);
            }
        }
    }

    if let Some(root) = biome::default_root().filter(|r| r.join("remote").is_dir()) {
        let streams = biome::read_remote_streams(&root, &cfg.device_aliases, &peer_models, None, None);
        for s in streams {
            let entry = by_id.entry(s.device_id.clone()).or_insert_with(|| DeviceInfo {
                id: s.device_id.clone(),
                kind: s.device_kind.clone(),
                model: peer_models.get(&s.device_id).cloned(),
                alias: cfg.device_aliases.get(&s.device_id).cloned(),
                sources: Vec::new(),
                last_seen_at: s.last_seen_at,
            });
            if !entry.sources.iter().any(|x| x == "biome_iphone") {
                entry.sources.push("biome_iphone".to_string());
            }
            if let Some(ts) = s.last_seen_at {
                if entry.last_seen_at.is_none_or(|cur| ts > cur) {
                    entry.last_seen_at = Some(ts);
                }
            }
        }
    }

    let mut list: Vec<DeviceInfo> = by_id.into_values().collect();
    list.sort_unstable_by(|a, b| b.last_seen_at.cmp(&a.last_seen_at).then_with(|| a.id.cmp(&b.id)));
    list
}
