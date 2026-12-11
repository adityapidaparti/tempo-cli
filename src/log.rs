//! Append-only local diagnostic log (`tempo log`). Best-effort: never fails a command.
//!
//! Default location: `tempo.log` in the config directory (0600), rotated to `tempo.log.1`
//! past 1 MiB. `TEMPO_LOG=off` disables logging; `TEMPO_LOG=<path>` writes elsewhere.
//! Secrets and API keys are always redacted.

use reqwest::Url;
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

const MAX_BYTES: u64 = 1024 * 1024;
const REDACTED_PARAMS: &[&str] = &[
    "key",
    "api_key",
    "apikey",
    "token",
    "access_token",
    "authorization",
    "secret",
    "password",
];

pub fn is_secret_name(name: &str) -> bool {
    REDACTED_PARAMS.iter().any(|p| p.eq_ignore_ascii_case(name))
}

/// Replace any secret literal (len >= 4) and any `secret_name=value` pair with `redacted`.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    let mut secrets: Vec<&str> = secrets.iter().copied().filter(|s| s.chars().count() >= 4).collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for s in secrets {
        out = out.replace(s, "redacted");
    }
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(i) = rest.find('=') {
        let name_start = rest[..i]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |p| p + 1);
        let name = &rest[name_start..i];
        result.push_str(&rest[..=i]);
        rest = &rest[i + 1..];
        if is_secret_name(name) {
            let lead = rest.len() - rest.trim_start_matches([' ', '"', '\'']).len();
            result.push_str(&rest[..lead]);
            rest = &rest[lead..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';' | '}' | ')'))
                .unwrap_or(rest.len());
            if end > 0 {
                result.push_str("redacted");
            }
            rest = &rest[end..];
        }
    }
    result.push_str(rest);
    result
}

pub fn redact_url(url: &Url) -> String {
    let mut clean = url.clone();
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let secret = is_secret_name(&k);
            (k.into_owned(), if secret { "redacted".to_string() } else { v.into_owned() })
        })
        .collect();
    clean.set_query(None);
    if !pairs.is_empty() {
        clean.query_pairs_mut().extend_pairs(pairs);
    }
    if clean.fragment().is_some() {
        clean.set_fragment(Some("redacted"));
    }
    clean.set_username("").ok();
    clean.set_password(None).ok();
    clean.to_string()
}

pub fn path() -> Option<PathBuf> {
    match std::env::var_os("TEMPO_LOG") {
        Some(v) if v.eq_ignore_ascii_case("off") => None,
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => crate::config::config_dir().ok().map(|d| d.join("tempo.log")),
    }
}

pub fn event(event: &str, detail: impl Display) {
    let Some(path) = path() else { return };
    let detail: String = detail
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let _ = append(
        &path,
        &format!(
            "{} pid={} {event} {detail}\n",
            chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
            std::process::id()
        ),
    );
}

fn append(path: &PathBuf, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() && !dir.exists() {
            fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            }
        }
    }
    if fs::metadata(path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let mut rotated = path.clone().into_os_string();
        rotated.push(".1");
        let _ = fs::rename(path, rotated);
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    file.write_all(line.as_bytes())
}

pub fn tail(n: usize) -> std::io::Result<Vec<String>> {
    let Some(path) = path() else { return Ok(vec![]) };
    let read = |p: &std::path::Path| match fs::read_to_string(p) {
        Ok(t) => Ok(t.lines().map(str::to_string).collect::<Vec<_>>()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e),
    };
    let mut lines = read(&path)?;
    if lines.len() < n {
        let mut rotated = path.clone().into_os_string();
        rotated.push(".1");
        let mut older = read(std::path::Path::new(&rotated))?;
        older.append(&mut lines);
        lines = older;
    }
    Ok(lines[lines.len().saturating_sub(n)..].to_vec())
}
