//! Configuration management (`~/.config/tempo/config.toml`, override with `TEMPO_CONFIG_DIR`).

use crate::types::BucketHours;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_WATCHLIST: &[&str] = &[
    "instagram.com",
    "x.com",
    "youtube.com",
    "reddit.com",
    "tiktok.com",
    "news.ycombinator.com",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Domains or bundle IDs tracked as distractions.
    pub watchlist: Vec<String>,
    /// Maximum gap in seconds between consecutive visits to merge into one check-in burst.
    pub checkin_gap_secs: u64,
    /// Minimum screen-off gap in seconds highlighted on `tempo timeline`.
    pub away_gap_secs: u64,
    /// Local hour boundaries for `late_night`, `morning`, `work`, `evening`.
    pub buckets: BucketHours,
    /// Optional friendly aliases for device UUIDs (e.g. Biome remote folder UUID -> "iphone").
    pub device_aliases: BTreeMap<String, String>,
    /// Optional RescueTime configuration.
    pub rescuetime: RescueTimeConfig,
    /// Optional NextDNS configuration (for iPhone web domains including Private Browsing).
    pub nextdns: NextDnsConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RescueTimeConfig {
    pub api_key: Option<String>,
    /// Optional path to a one-line API key file (defaults to `~/.config/rescuetime/api_key`).
    pub key_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NextDnsConfig {
    pub api_key: Option<String>,
    pub profile_id: Option<String>,
    /// Optional device name filter as shown in NextDNS logs.
    pub device_name: Option<String>,
    /// If true, cross-reference NextDNS queries against iPhone Mobile Safari focus windows when Biome is fresh.
    pub cross_ref_safari: bool,
}

impl Default for NextDnsConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            profile_id: None,
            device_name: None,
            cross_ref_safari: true,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            watchlist: DEFAULT_WATCHLIST.iter().map(|s| (*s).to_string()).collect(),
            checkin_gap_secs: 300,
            away_gap_secs: 1800,
            buckets: BucketHours::default(),
            device_aliases: BTreeMap::new(),
            rescuetime: RescueTimeConfig::default(),
            nextdns: NextDnsConfig::default(),
        }
    }
}

impl Config {
    /// Resolve RescueTime API key: `RESCUETIME_API_KEY` env -> config `api_key` -> key_file (or `~/.config/rescuetime/api_key`).
    pub fn resolve_rescuetime_key(&self) -> Option<String> {
        if let Ok(v) = std::env::var("RESCUETIME_API_KEY") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(k) = self.rescuetime.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(k.to_string());
        }
        let key_path = if let Some(custom) = self.rescuetime.key_file.as_deref().filter(|s| !s.is_empty()) {
            expand_tilde(custom)
        } else if let Ok(env_path) = std::env::var("RESCUETIME_API_KEY_FILE") {
            PathBuf::from(env_path)
        } else {
            home_dir()?.join(".config").join("rescuetime").join("api_key")
        };
        fs::read_to_string(key_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\n'))
    }

    /// Resolve NextDNS credentials (`(api_key, profile_id)`): env vars override config.toml.
    pub fn resolve_nextdns(&self) -> Option<(String, String)> {
        let api_key = std::env::var("NEXTDNS_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| self.nextdns.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))?;
        let profile_id = std::env::var("NEXTDNS_PROFILE_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| self.nextdns.profile_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))?;
        Some((api_key, profile_id))
    }

    /// Return a copy with secret values redacted for safe display.
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        if copy.rescuetime.api_key.as_deref().is_some_and(|s| !s.is_empty()) {
            copy.rescuetime.api_key = Some("[REDACTED]".to_string());
        }
        if copy.nextdns.api_key.as_deref().is_some_and(|s| !s.is_empty()) {
            copy.nextdns.api_key = Some("[REDACTED]".to_string());
        }
        copy
    }
}

pub fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf())
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// Config directory: `$TEMPO_CONFIG_DIR` if set, otherwise `~/.config/tempo`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("TEMPO_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = home_dir().context("could not find home directory; set TEMPO_CONFIG_DIR")?;
    Ok(home.join(".config").join("tempo"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

/// Load `config.toml` if it exists, otherwise return defaults.
pub fn load() -> Result<Config> {
    load_from(&config_path()?)
}

pub fn load_from(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("invalid config in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Render a well-commented default `config.toml`.
pub fn default_template() -> String {
    r#"# tempo configuration (~/.config/tempo/config.toml)
# tempo is strictly read-only and never runs a background daemon.

# Domains or bundle IDs tracked by `tempo distractions` and `tempo timeline`.
watchlist = [
  "instagram.com",
  "x.com",
  "youtube.com",
  "reddit.com",
  "tiktok.com",
  "news.ycombinator.com",
]

# Visits separated by at most this many seconds merge into one check-in burst.
checkin_gap_secs = 300

# Screen-off gaps of at least this many seconds are highlighted on `tempo timeline`.
away_gap_secs = 1800

[buckets]
# Local hour boundaries:
#   late_night: 00:00 - morning_start
#   morning:    morning_start - work_start
#   work:       work_start - evening_start
#   evening:    evening_start - 24:00
morning_start = 5
work_start = 10
evening_start = 18

[device_aliases]
# Optional: map a Biome remote UUID to a friendly label ("iphone", "ipad", etc.)
# "00000000-0000-0000-0000-000000000000" = "iphone"

[rescuetime]
# Optional: tempo also checks $RESCUETIME_API_KEY and ~/.config/rescuetime/api_key automatically.
# api_key = ""
# key_file = "~/.config/rescuetime/api_key"

[nextdns]
# Optional: enables iPhone web domain check-ins (including Private Browsing).
# Can also be set via $NEXTDNS_API_KEY and $NEXTDNS_PROFILE_ID.
# api_key = ""
# profile_id = ""
# device_name = "iPhone"
cross_ref_safari = true
"#
    .to_string()
}

/// Write default config template to `path` with 0600 permissions (refusing to overwrite unless `force`).
pub fn init_at(path: &Path, force: bool) -> Result<bool> {
    if path.exists() && !force {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).with_context(|| format!("writing {}", path.display()))?;
    file.write_all(default_template().as_bytes())?;
    file.sync_all()?;
    Ok(true)
}
