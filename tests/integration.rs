//! Integration tests: synthetic SQLite fixtures (knowledgeC, Brave, Safari),
//! config init/load round-trip, skill installation, and end-to-end rendering.

use chrono::{Duration, NaiveDate, TimeZone};
use chrono_tz::Tz;
use rusqlite::Connection;
use tempfile::TempDir;

use tempo::adapters::{biome, browser, knowledge_c};
use tempo::config::{self, Config};
use tempo::reconcile::{build_envelope, extract_target_checkins, CollectedTelemetry, DeviceFilter, SourceMeta};
use tempo::skill;
use tempo::types::{utc_to_apple_ts, utc_to_webkit_us, DeviceKind, SourceId};
use tempo::views;

#[test]
fn sqlite_adapters_read_synthetic_knowledgec_brave_and_safari_without_writing_sidecars() {
    let dir = TempDir::new().unwrap();
    let tz: Tz = "America/New_York".parse().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let t0 = tz.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap().to_utc();
    let t1 = t0 + Duration::minutes(10); // Brave focused 11:00 -> 11:10
    let t2 = t0 + Duration::minutes(20); // VS Code focused 11:10 -> 11:20

    // 1. Build synthetic knowledgeC.db
    let kc_path = dir.path().join("knowledgeC.db");
    {
        let conn = Connection::open(&kc_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZSOURCE (Z_PK INTEGER PRIMARY KEY, ZDEVICEID VARCHAR);
             CREATE TABLE ZSYNCPEER (Z_PK INTEGER PRIMARY KEY, ZDEVICEID VARCHAR, ZMODEL VARCHAR, ZLASTSEENDATE TIMESTAMP);
             CREATE TABLE ZOBJECT (Z_PK INTEGER PRIMARY KEY, ZSTREAMNAME VARCHAR, ZVALUESTRING VARCHAR, ZSTARTDATE TIMESTAMP, ZENDDATE TIMESTAMP, ZVALUEINTEGER INTEGER, ZINTEGERVALUE INTEGER, ZSOURCE INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZOBJECT (ZSTREAMNAME, ZVALUESTRING, ZSTARTDATE, ZENDDATE, ZSOURCE) VALUES ('/app/usage', 'com.brave.Browser', ?1, ?2, NULL)",
            [utc_to_apple_ts(t0), utc_to_apple_ts(t1)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZOBJECT (ZSTREAMNAME, ZVALUESTRING, ZSTARTDATE, ZENDDATE, ZSOURCE) VALUES ('/app/usage', 'com.microsoft.VSCode', ?1, ?2, NULL)",
            [utc_to_apple_ts(t1), utc_to_apple_ts(t2)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZOBJECT (ZSTREAMNAME, ZSTARTDATE, ZENDDATE, ZVALUEINTEGER) VALUES ('/display/isBacklit', ?1, ?2, 1)",
            [utc_to_apple_ts(t0), utc_to_apple_ts(t2)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZSYNCPEER (ZDEVICEID, ZMODEL, ZLASTSEENDATE) VALUES ('IPHONE-UUID-1', 'iPhone15,3', ?1)",
            [utc_to_apple_ts(t2)],
        )
        .unwrap();
    }

    // 2. Build synthetic Brave History with massive background-tab visit_duration (must be ignored!)
    let brave_path = dir.path().join("History");
    {
        let conn = Connection::open(&brave_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT, title TEXT);
             CREATE TABLE visits (id INTEGER PRIMARY KEY, url INTEGER, visit_time INTEGER, visit_duration INTEGER);",
        )
        .unwrap();
        conn.execute("INSERT INTO urls VALUES (1, 'https://www.instagram.com/explore/', 'Instagram')", []).unwrap();
        conn.execute("INSERT INTO urls VALUES (2, 'https://twitter.com/home', 'Home / X')", []).unwrap();
        // Visit instagram at 11:01 with bogus 999999999999 us visit_duration (background tab!)
        conn.execute(
            "INSERT INTO visits VALUES (1, 1, ?1, 999999999999)",
            [utc_to_webkit_us(t0 + Duration::minutes(1))],
        )
        .unwrap();
        // Visit twitter at 11:04
        conn.execute(
            "INSERT INTO visits VALUES (2, 2, ?1, 999999999999)",
            [utc_to_webkit_us(t0 + Duration::minutes(4))],
        )
        .unwrap();
    }

    // 3. Build synthetic Safari History.db with an iCloud-synced iPhone visit (origin = 1)
    let safari_path = dir.path().join("SafariHistory.db");
    {
        let conn = Connection::open(&safari_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history_items (id INTEGER PRIMARY KEY, url TEXT);
             CREATE TABLE history_visits (id INTEGER PRIMARY KEY, history_item INTEGER, visit_time REAL, title TEXT, origin INTEGER);",
        )
        .unwrap();
        conn.execute("INSERT INTO history_items VALUES (1, 'https://m.instagram.com/reels/')", []).unwrap();
        conn.execute(
            "INSERT INTO history_visits VALUES (1, 1, ?1, 'Instagram', 1)",
            [utc_to_apple_ts(t0 + Duration::minutes(30))],
        )
        .unwrap();
    }

    // Read all three strictly read-only
    let ws = t0 - Duration::hours(1);
    let we = t2 + Duration::hours(2);
    let kc = knowledge_c::read_knowledge_c(&kc_path, ws, we).unwrap();
    let br = browser::read_brave_history(&brave_path, ws, we).unwrap();
    let sf = browser::read_safari_history(&safari_path, ws, we).unwrap();

    // Ensure no WAL/SHM sidecars were created next to any database
    assert!(!dir.path().join("knowledgeC.db-wal").exists());
    assert!(!dir.path().join("knowledgeC.db-shm").exists());
    assert!(!dir.path().join("History-wal").exists());

    assert_eq!(kc.app_focus.len(), 2);
    assert_eq!(kc.presence.len(), 1);
    assert_eq!(kc.peer_models.get("IPHONE-UUID-1").map(String::as_str), Some("iPhone15,3"));
    assert_eq!(br.visits.len(), 2);
    assert_eq!(sf.visits.len(), 1);
    assert_eq!(sf.visits[0].device, DeviceKind::Iphone);

    // Reconcile end-to-end and verify active domain time <= Brave focus (600s)
    let mut tel = CollectedTelemetry::default();
    tel.sources.insert(SourceId::KnowledgeC, SourceMeta::record(kc.last_seen_at));
    tel.sources.insert(SourceId::BraveHistory, SourceMeta::record(br.last_seen_at));
    tel.sources.insert(SourceId::SafariHistory, SourceMeta::record(sf.last_seen_at));
    tel.mac_presence = kc.presence;
    tel.kc_focus = kc.app_focus;
    tel.brave_visits = br.visits;
    tel.safari_visits = sf.visits;

    let cfg = Config::default();
    let env = build_envelope(&[day], tz, &cfg, &tel, DeviceFilter::All);
    let summary = &env.days[0].summary;
    assert_eq!(summary.mac_screen_on_s, Some(1200));

    let mac_domain_active: u64 = summary
        .top_domains
        .iter()
        .filter(|d| d.device == DeviceKind::Mac)
        .filter_map(|d| d.est_active_s)
        .sum();
    assert!(mac_domain_active <= 600, "Brave active time ({mac_domain_active}s) must never exceed Brave focus (600s)");
    assert!(mac_domain_active > 0);

    // Check-ins for instagram.com should show both Mac and iPhone!
    let ig = extract_target_checkins("instagram.com", &[day], tz, &cfg, &tel, DeviceFilter::All);
    assert_eq!(ig.len(), 2);
    assert!(ig.iter().any(|c| c.device == DeviceKind::Mac));
    assert!(ig.iter().any(|c| c.device == DeviceKind::Iphone));

    // Renderers produce clean non-empty output
    let day_txt = views::render_day(&env, tz);
    assert!(day_txt.contains("Brave"));
    assert!(day_txt.contains("instagram.com"));
    let checkins_txt = views::render_checkins("instagram.com", &ig, tz, &env.notes);
    assert!(checkins_txt.contains("mac"));
    assert!(checkins_txt.contains("iphone"));
}

#[test]
fn biome_directory_scanner_ignores_tombstone_and_reads_segments() {
    let dir = TempDir::new().unwrap();
    let t0 = NaiveDate::from_ymd_opt(2026, 12, 10)
        .unwrap()
        .and_hms_opt(15, 0, 0)
        .unwrap()
        .and_utc();
    let events = vec![
        biome::AppInFocusEvent {
            timestamp: t0,
            starting: true,
            bundle_id: "com.apple.mobilesafari".into(),
            launch_reason: Some("com.apple.SpringBoard.transitionReason.appswitcher".into()),
        },
        biome::AppInFocusEvent {
            timestamp: t0 + Duration::seconds(180),
            starting: false,
            bundle_id: "com.apple.mobilesafari".into(),
            launch_reason: None,
        },
    ];
    let bytes = biome::encode_segb_v2(&events);
    std::fs::write(dir.path().join("800000000000000"), &bytes).unwrap();
    std::fs::create_dir_all(dir.path().join("tombstone")).unwrap();
    std::fs::write(dir.path().join("tombstone").join("999999"), b"corrupt").unwrap();
    std::fs::write(dir.path().join("lock"), b"").unwrap();

    let data = biome::read_segment_dir(
        dir.path(),
        "TEST-IPHONE",
        DeviceKind::Unknown("TEST-IPHONE".into()),
        SourceId::BiomeIphone,
        None,
        None,
    );
    assert!(data.warnings.is_empty());
    assert_eq!(data.device_kind, DeviceKind::Iphone);
    assert_eq!(data.intervals.len(), 1);
    assert_eq!(data.intervals[0].duration_s(), 180);
}

#[test]
fn config_init_and_load_roundtrip_and_redaction() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    assert!(config::init_at(&path, false).unwrap());
    assert!(!config::init_at(&path, false).unwrap(), "second init without --force must not overwrite");

    let mut loaded = config::load_from(&path).unwrap();
    assert_eq!(loaded, Config::default());

    loaded.rescuetime.api_key = Some("super-secret-rt-key".into());
    loaded.nextdns.api_key = Some("super-secret-nd-key".into());
    let red = loaded.redacted();
    assert_eq!(red.rescuetime.api_key.as_deref(), Some("[REDACTED]"));
    assert_eq!(red.nextdns.api_key.as_deref(), Some("[REDACTED]"));
}

#[test]
fn skill_install_creates_updates_and_respects_symlinks() {
    let dir = TempDir::new().unwrap();
    let msg1 = skill::install(dir.path(), skill::NAME, skill::SKILL).unwrap();
    assert!(msg1.starts_with("installed "));
    let msg2 = skill::install(dir.path(), skill::NAME, skill::SKILL).unwrap();
    assert!(msg2.starts_with("already up to date"));

    // Symlink must be left untouched
    let link_dir = TempDir::new().unwrap();
    let target = link_dir.path().join("real");
    std::fs::create_dir_all(&target).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, link_dir.path().join("tempo")).unwrap();
        let msg3 = skill::install(link_dir.path(), skill::NAME, skill::SKILL).unwrap();
        assert!(msg3.contains("left it as it is"));
    }
}
