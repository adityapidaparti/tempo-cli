use anyhow::{anyhow, bail, Context, Result};
use chrono::{Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::PathBuf;

use tempo::adapters::{biome, browser, knowledge_c, nextdns, rescuetime};
use tempo::collect::{self, OnlySource};
use tempo::config;
use tempo::domain::normalize_domain;
use tempo::log;
use tempo::pickups::{self, DEFAULT_PICKUP_GAP_SECS};
use tempo::reconcile::{self, DeviceFilter};
use tempo::time::{clip_to_day, day_bounds_utc, find_away_gaps, merge_spans};
use tempo::types::{days_inclusive, DaySpec, DeviceKind, PresenceWindow, SourceId, SourceStatus};
use tempo::views;

#[derive(Parser)]
#[command(
    name = "tempo",
    about = "Unified read-only CLI for Mac + iPhone screen time, browser check-ins, RescueTime, and NextDNS",
    version
)]
struct Cli {
    /// IANA timezone for "today" and displayed times [default: $TEMPO_TZ, else the system zone]
    #[arg(long, global = true)]
    tz: Option<String>,
    /// Emit structured JSON envelope
    #[arg(long, global = true)]
    json: bool,
    /// Restrict to one source
    #[arg(long, global = true, value_enum)]
    only: Option<OnlyArg>,
    /// Filter by device [default: all]
    #[arg(long, global = true, value_enum, default_value_t = DeviceArg::All)]
    device: DeviceArg,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum OnlyArg {
    #[value(name = "knowledge_c", alias = "knowledge-c")]
    KnowledgeC,
    #[value(name = "biome_local", alias = "biome-local")]
    BiomeLocal,
    #[value(name = "biome_iphone", alias = "biome-iphone")]
    BiomeIphone,
    Brave,
    Safari,
    Rescuetime,
    Nextdns,
}

impl From<OnlyArg> for OnlySource {
    fn from(a: OnlyArg) -> Self {
        match a {
            OnlyArg::KnowledgeC => OnlySource::KnowledgeC,
            OnlyArg::BiomeLocal => OnlySource::BiomeLocal,
            OnlyArg::BiomeIphone => OnlySource::BiomeIphone,
            OnlyArg::Brave => OnlySource::Brave,
            OnlyArg::Safari => OnlySource::Safari,
            OnlyArg::Rescuetime => OnlySource::Rescuetime,
            OnlyArg::Nextdns => OnlySource::Nextdns,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum DeviceArg {
    All,
    Mac,
    Iphone,
}

impl From<DeviceArg> for DeviceFilter {
    fn from(d: DeviceArg) -> Self {
        match d {
            DeviceArg::All => DeviceFilter::All,
            DeviceArg::Mac => DeviceFilter::Mac,
            DeviceArg::Iphone => DeviceFilter::Iphone,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Local health check: Full Disk Access, DB freshness, Biome sync lag, RescueTime & NextDNS config
    Status,
    /// List discovered local Mac + synced iPhone/iPad devices and aliases
    Devices,
    /// One-screen day summary (today, yesterday, -N, YYYY-MM-DD)
    Day {
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
    },
    /// 7-day rollup ending on END (default: today)
    Week {
        #[arg(default_value = "today", allow_hyphen_values = true)]
        end: DaySpec,
    },
    /// Multi-day rollup from START to END inclusive (up to 400 days)
    Range {
        #[arg(allow_hyphen_values = true)]
        start: DaySpec,
        #[arg(default_value = "today", allow_hyphen_values = true)]
        end: DaySpec,
    },
    /// Every check-in burst for a domain or app (e.g. instagram.com), by device & day bucket
    Checkins {
        /// Domain (e.g. instagram.com, x.com) or app bundle ID / name
        target: String,
        /// Day (default: today), or end day when --week is passed
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
        /// Show the 7-day window ending on DAY
        #[arg(long)]
        week: bool,
    },
    /// Summary across configured distraction watchlist + work-hour switch rate
    Distractions {
        /// Day (default: today), or end day when --week is passed
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
        /// Show the 7-day window ending on DAY
        #[arg(long)]
        week: bool,
    },
    /// Device-segregated pickups, first-app-opened, and app-switching cadence (Mac vs. iPhone)
    Pickups {
        /// Day (default: today), or end day when --week is passed
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
        /// Show the 7-day window ending on DAY
        #[arg(long)]
        week: bool,
        /// Idle gap in seconds separating distinct pickups [default: 120]
        #[arg(long, default_value_t = DEFAULT_PICKUP_GAP_SECS)]
        gap: u64,
        /// Also list every chronological pickup/usage session
        #[arg(long)]
        sessions: bool,
    },
    /// Chronological merged timeline of Mac screen-on blocks, away/commute gaps, and distraction bursts
    Timeline {
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
    },
    /// Show effective configuration, or initialize ~/.config/tempo/config.toml
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// Dump raw parsed records from a single source for debugging
    Raw {
        #[arg(value_enum)]
        source: RawSource,
        #[arg(default_value = "today", allow_hyphen_values = true)]
        day: DaySpec,
    },
    /// Recent diagnostic log lines (secrets redacted)
    Log {
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
    /// Print the embedded agent SKILL.md, or install it with `skill install`
    Skill {
        #[command(subcommand)]
        action: Option<SkillCmd>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write a commented default config.toml (refuses to overwrite unless --force)
    Init {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RawSource {
    #[value(name = "knowledge_c", alias = "knowledge-c")]
    KnowledgeC,
    #[value(name = "biome_local", alias = "biome-local")]
    BiomeLocal,
    #[value(name = "biome_iphone", alias = "biome-iphone")]
    BiomeIphone,
    Brave,
    Safari,
    Rescuetime,
    Nextdns,
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Write SKILL.md to DIR/tempo/SKILL.md [default DIR: ~/.claude/skills]
    Install {
        /// Skills directory of another agent (e.g. ~/.agents/skills)
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let logged = !matches!(
        args.first().map(String::as_str),
        Some("log" | "help" | "--help" | "-h" | "--version" | "-V")
    );
    if logged {
        log::event(
            "start",
            format_args!("tempo {} (v{})", args.join(" "), env!("CARGO_PKG_VERSION")),
        );
    }
    let result = run();
    if logged {
        match &result {
            Ok(()) => log::event("end", "ok"),
            Err(e) => log::event("end", format_args!("error: {e:#}")),
        }
    }
    result
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let tz = resolve_tz(cli.tz.as_deref())?;
    let today = Utc::now().with_timezone(&tz).date_naive();
    let cfg = config::load()?;
    let only = cli.only.map(OnlySource::from);
    let device_filter = DeviceFilter::from(cli.device);

    match cli.command {
        Command::Status => {
            let rep = collect::check_status(tz, &cfg);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                print!("{}", views::render_status(&rep, tz));
            }
        }
        Command::Devices => {
            let devices = collect::discover_devices(&cfg);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&json!({"timezone": tz.name(), "devices": devices}))?);
            } else {
                print!("{}", views::render_devices(&devices, tz));
            }
        }
        Command::Day { day } => {
            let d = day.resolve(today);
            let tel = collect::collect(&[d], tz, &cfg, only, today);
            let env = reconcile::build_envelope(&[d], tz, &cfg, &tel, device_filter);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&env)?);
            } else {
                print!("{}", views::render_day(&env, tz));
            }
        }
        Command::Week { end } => {
            let end_d = end.resolve(today);
            let days = days_inclusive(end_d - Duration::days(6), end_d);
            let tel = collect::collect(&days, tz, &cfg, only, today);
            let env = reconcile::build_envelope(&days, tz, &cfg, &tel, device_filter);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&env)?);
            } else {
                print!("{}", views::render_multi_day(&env, tz));
            }
        }
        Command::Range { start, end } => {
            let (s, e) = (start.resolve(today), end.resolve(today));
            if e < s {
                bail!("END ({e}) is before START ({s})");
            }
            if (e - s).num_days() >= 400 {
                bail!("range is limited to 400 days; split it up");
            }
            let days = days_inclusive(s, e);
            let tel = collect::collect(&days, tz, &cfg, only, today);
            let env = reconcile::build_envelope(&days, tz, &cfg, &tel, device_filter);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&env)?);
            } else {
                print!("{}", views::render_multi_day(&env, tz));
            }
        }
        Command::Checkins { target, day, week } => {
            let end_d = day.resolve(today);
            let days = if week {
                days_inclusive(end_d - Duration::days(6), end_d)
            } else {
                vec![end_d]
            };
            let tel = collect::collect(&days, tz, &cfg, only, today);
            let env = reconcile::build_envelope(&days, tz, &cfg, &tel, device_filter);
            let sessions = reconcile::extract_target_checkins(&target, &days, tz, &cfg, &tel, device_filter);
            if cli.json {
                let out = json!({
                    "timezone": tz.name(),
                    "target": tempo::domain::normalize_target(&target),
                    "start": days.first().map(ToString::to_string),
                    "end": days.last().map(ToString::to_string),
                    "count": sessions.len(),
                    "sessions": sessions,
                    "notes": env.notes,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", views::render_checkins(&target, &sessions, tz, &env.notes));
            }
        }
        Command::Distractions { day, week } => {
            let end_d = day.resolve(today);
            let days = if week {
                days_inclusive(end_d - Duration::days(6), end_d)
            } else {
                vec![end_d]
            };
            let tel = collect::collect(&days, tz, &cfg, only, today);
            let env = reconcile::build_envelope(&days, tz, &cfg, &tel, device_filter);
            if cli.json {
                let out = json!({
                    "timezone": env.timezone,
                    "days": env.days.iter().map(|d| json!({
                        "day": d.day,
                        "distractions": d.summary.distractions,
                        "sources": d.sources,
                    })).collect::<Vec<_>>(),
                    "notes": env.notes,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", views::render_distractions(&env));
            }
        }
        Command::Pickups { day, week, gap, sessions } => {
            let end_d = day.resolve(today);
            let days = if week {
                days_inclusive(end_d - Duration::days(6), end_d)
            } else {
                vec![end_d]
            };
            let tel = collect::collect(&days, tz, &cfg, only, today);
            let env = reconcile::build_envelope(&days, tz, &cfg, &tel, device_filter);

            let kc_available = tel
                .sources
                .get(&SourceId::KnowledgeC)
                .is_some_and(|m| !matches!(m.status, SourceStatus::Unavailable));

            let mut mac_focus = Vec::new();
            let mut iphone_focus = Vec::new();
            for &d in &days {
                if device_filter.matches(&DeviceKind::Mac) {
                    let src = if kc_available { &tel.kc_focus } else { &tel.biome_local_focus };
                    mac_focus.extend(reconcile::clip_focus_to_day(src, d, tz, DeviceFilter::Mac));
                }
                if device_filter.matches(&DeviceKind::Iphone) {
                    iphone_focus.extend(reconcile::clip_focus_to_day(&tel.biome_iphone_focus, d, tz, DeviceFilter::Iphone));
                }
            }

            let mut summaries = Vec::new();
            if device_filter.matches(&DeviceKind::Iphone) && !iphone_focus.is_empty() {
                summaries.push(pickups::summarize_device_pickups(&iphone_focus, &DeviceKind::Iphone, gap, tz, cfg.buckets));
            }
            if device_filter.matches(&DeviceKind::Mac) && !mac_focus.is_empty() {
                summaries.push(pickups::summarize_device_pickups(&mac_focus, &DeviceKind::Mac, gap, tz, cfg.buckets));
            }

            if cli.json {
                let out = json!({
                    "timezone": tz.name(),
                    "start": days.first().map(ToString::to_string),
                    "end": days.last().map(ToString::to_string),
                    "gap_secs": gap,
                    "devices": summaries,
                    "notes": env.notes,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!(
                    "{}",
                    views::render_pickups(*days.first().unwrap(), *days.last().unwrap(), tz, &summaries, sessions, &env.notes)
                );
            }
        }
        Command::Timeline { day } => {
            let d = day.resolve(today);
            let tel = collect::collect(&[d], tz, &cfg, only, today);
            let env = reconcile::build_envelope(&[d], tz, &cfg, &tel, device_filter);
            let presence: Vec<PresenceWindow> = tel
                .mac_presence
                .iter()
                .filter_map(|p| {
                    let (s, e) = clip_to_day(p.start, p.end, d, tz)?;
                    Some(PresenceWindow {
                        device: p.device.clone(),
                        start: s,
                        end: e,
                    })
                })
                .collect();

            // Gather watchlist distraction bursts for the day.
            let mut distraction_sessions = Vec::new();
            for target in &cfg.watchlist {
                distraction_sessions.extend(reconcile::extract_target_checkins(
                    target,
                    &[d],
                    tz,
                    &cfg,
                    &tel,
                    device_filter,
                ));
            }
            distraction_sessions.sort_unstable_by(|a, b| a.start.cmp(&b.start));

            if cli.json {
                let spans: Vec<_> = presence.iter().map(|p| (p.start, p.end)).collect();
                let merged = merge_spans(&spans);
                let gaps = find_away_gaps(&merged, cfg.away_gap_secs);
                let out = json!({
                    "timezone": tz.name(),
                    "day": d.to_string(),
                    "screen_on_blocks": merged.iter().map(|(s, e)| json!({
                        "start": s,
                        "end": e,
                        "duration_s": (*e - *s).num_seconds().max(0),
                    })).collect::<Vec<_>>(),
                    "away_gaps": gaps.iter().map(|(s, e)| json!({
                        "start": s,
                        "end": e,
                        "duration_s": (*e - *s).num_seconds().max(0),
                    })).collect::<Vec<_>>(),
                    "distractions": distraction_sessions,
                    "notes": env.notes,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!(
                    "{}",
                    views::render_timeline(d, tz, &presence, cfg.away_gap_secs, &distraction_sessions, &env.notes)
                );
            }
        }
        Command::Config { action } => match action {
            None => {
                let path = config::config_path()?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "path": path.display().to_string(),
                            "exists": path.exists(),
                            "config": cfg.redacted(),
                        }))?
                    );
                } else {
                    println!("# path: {} (exists: {})", path.display(), path.exists());
                    println!("{}", toml::to_string_pretty(&cfg.redacted())?);
                }
            }
            Some(ConfigCmd::Init { force }) => {
                let path = config::config_path()?;
                if config::init_at(&path, force)? {
                    println!("wrote default config to {} (0600)", path.display());
                } else {
                    println!("config already exists at {} (pass --force to overwrite)", path.display());
                }
            }
        },
        Command::Raw { source, day } => {
            let d = day.resolve(today);
            raw_cmd(source, d, tz, &cfg)?;
        }
        Command::Log { lines } => match log::path() {
            None => println!("logging is off (TEMPO_LOG=off)"),
            Some(path) => {
                eprintln!("{}", path.display());
                for line in log::tail(lines)? {
                    println!("{line}");
                }
            }
        },
        Command::Skill { action } => match action {
            None => print!("{}", tempo::skill::SKILL),
            Some(SkillCmd::Install { dir }) => {
                let dir = match dir {
                    Some(d) => d,
                    None => tempo::skill::default_dir()?,
                };
                println!("{}", tempo::skill::install(&dir, tempo::skill::NAME, tempo::skill::SKILL)?);
            }
        },
    }
    Ok(())
}

fn raw_cmd(source: RawSource, day: NaiveDate, tz: Tz, cfg: &config::Config) -> Result<()> {
    let (ws, we) = day_bounds_utc(day, tz);
    let val = match source {
        RawSource::KnowledgeC => {
            let p = knowledge_c::default_path().context("home dir unavailable")?;
            let data = knowledge_c::read_knowledge_c(&p, ws, we)?;
            json!({
                "source": "knowledge_c",
                "day": day.to_string(),
                "last_seen_at": data.last_seen_at,
                "presence": data.presence,
                "app_focus": data.app_focus,
            })
        }
        RawSource::BiomeLocal => {
            let dir = biome::default_root().context("home dir unavailable")?.join("local");
            let data = biome::read_segment_dir(&dir, "local", DeviceKind::Mac, SourceId::BiomeLocal, Some(ws), Some(we));
            json!({
                "source": "biome_local",
                "day": day.to_string(),
                "last_seen_at": data.last_seen_at,
                "warnings": data.warnings,
                "events": data.events,
                "intervals": data.intervals,
            })
        }
        RawSource::BiomeIphone => {
            let root = biome::default_root().context("home dir unavailable")?;
            let streams = biome::read_remote_streams(&root, &cfg.device_aliases, &Default::default(), Some(ws), Some(we));
            json!({
                "source": "biome_iphone",
                "day": day.to_string(),
                "streams": streams.into_iter().map(|s| json!({
                    "device_id": s.device_id,
                    "device_kind": s.device_kind,
                    "last_seen_at": s.last_seen_at,
                    "warnings": s.warnings,
                    "events_count": s.events.len(),
                    "intervals": s.intervals,
                })).collect::<Vec<_>>(),
            })
        }
        RawSource::Brave => {
            let p = browser::default_brave_path().context("home dir unavailable")?;
            let data = browser::read_brave_history(&p, ws, we)?;
            json!({
                "source": "brave_history",
                "day": day.to_string(),
                "last_seen_at": data.last_seen_at,
                "visits": data.visits,
            })
        }
        RawSource::Safari => {
            let p = browser::default_safari_path().context("home dir unavailable")?;
            let data = browser::read_safari_history(&p, ws, we)?;
            json!({
                "source": "safari_history",
                "day": day.to_string(),
                "last_seen_at": data.last_seen_at,
                "visits": data.visits,
            })
        }
        RawSource::Rescuetime => {
            let key = cfg
                .resolve_rescuetime_key()
                .ok_or_else(|| anyhow!("RescueTime API key not configured"))?;
            let data = rescuetime::fetch_rescuetime(&key, day, day, tz, "minute")?;
            data.raw_payload.unwrap_or_else(|| json!({}))
        }
        RawSource::Nextdns => {
            let (api_key, profile_id) = cfg
                .resolve_nextdns()
                .ok_or_else(|| anyhow!("NextDNS not configured (set NEXTDNS_API_KEY + NEXTDNS_PROFILE_ID or [nextdns] in config.toml)"))?;
            let watched: BTreeSet<String> = cfg.watchlist.iter().filter_map(|w| normalize_domain(w)).collect();
            let data = nextdns::fetch_nextdns(&api_key, &profile_id, cfg.nextdns.device_name.as_deref(), &watched, ws, we)?;
            json!({
                "source": "nextdns",
                "day": day.to_string(),
                "last_seen_at": data.last_seen_at,
                "visits": data.visits,
                "raw_entries_count": data.raw_entries.len(),
            })
        }
    };
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn resolve_tz(flag: Option<&str>) -> Result<Tz> {
    let name = match flag {
        Some(n) => n.to_string(),
        None => match std::env::var("TEMPO_TZ") {
            Ok(n) if !n.is_empty() => n,
            _ => iana_time_zone::get_timezone().context("cannot detect system timezone; pass --tz ZONE")?,
        },
    };
    name.parse::<Tz>()
        .map_err(|_| anyhow!("unknown IANA timezone '{name}'"))
}
