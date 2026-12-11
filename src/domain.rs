//! Pure URL/domain normalization and friendly macOS/iOS app bundle labels. No I/O.

use url::Url;

/// Common two-label public suffixes where the registrable domain needs 3 labels.
const TWO_LABEL_TLDS: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "me.uk",
    "com.au", "net.au", "org.au", "edu.au", "gov.au",
    "co.jp", "ne.jp", "or.jp", "go.jp",
    "co.nz", "co.kr", "co.in", "co.za", "co.il",
    "com.br", "com.mx", "com.cn", "com.tw", "com.hk", "com.sg", "com.tr",
    "org.in", "net.in",
];

/// Notable subdomains that represent distinct services (kept intact rather than collapsed to apex).
const PRESERVED_HOSTS: &[&str] = &[
    "news.ycombinator.com",
    "mail.google.com",
    "docs.google.com",
    "calendar.google.com",
    "drive.google.com",
    "meet.google.com",
    "music.youtube.com",
];

/// Canonical aliases that collapse to one domain (e.g. `twitter.com` -> `x.com`).
fn canonical_alias(host: &str) -> &str {
    match host {
        "twitter.com" | "t.co" => "x.com",
        "youtu.be" => "youtube.com",
        "instagr.am" => "instagram.com",
        "redd.it" => "reddit.com",
        "old.reddit.com" => "reddit.com",
        "en.wikipedia.org" => "wikipedia.org",
        other => other,
    }
}

/// Normalize an arbitrary URL or domain string to a lowercase registrable domain.
///
/// Properties:
/// - Never panics on arbitrary or malformed UTF-8 inputs.
/// - Returns `None` for non-web schemes (`about:`, `chrome:`, `file:`, `javascript:`, `data:`),
///   empty strings, IP addresses without hostnames, or invalid hostnames.
/// - Strictly idempotent: if `normalize_domain(s) == Some(d)`, then `normalize_domain(&d) == Some(d)`.
pub fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower_head = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    let parsed = if lower_head.starts_with("http://") || lower_head.starts_with("https://") {
        Url::parse(trimmed).ok()?
    } else {
        // Reject non-web schemes (about:, chrome://, file:, javascript:, ftp://) while
        // still allowing bare `host:port/path` inputs like `example.com:8080/foo`.
        let before_slash = trimmed.split('/').next().unwrap_or(trimmed);
        if let Some((_head, after_colon)) = before_slash.split_once(':') {
            let is_port = !after_colon.is_empty() && after_colon.bytes().all(|b| b.is_ascii_digit());
            if !is_port {
                return None;
            }
        }
        Url::parse(&format!("https://{trimmed}")).ok()?
    };

    let raw_host = parsed.host_str()?;
    // Ignore bare IPv4 / IPv6 literals and localhost.
    if raw_host.starts_with('[') || raw_host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }

    let mut host = raw_host.trim_matches('.').to_ascii_lowercase();
    if !host.contains('.') {
        return None;
    }
    // Validate characters: only valid DNS hostname chars (alphanumeric, hyphen, dot).
    if !host
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return None;
    }
    // Reject empty or hyphen-bounded labels (e.g. "a..b", "-a.com", "a-.com").
    if host.split('.').any(|lbl| lbl.is_empty() || lbl.starts_with('-') || lbl.ends_with('-')) {
        return None;
    }

    // Strip common presentation/mobile prefixes repeatedly until fixed point.
    loop {
        if PRESERVED_HOSTS.contains(&host.as_str()) {
            break;
        }
        let stripped = host
            .strip_prefix("www.")
            .or_else(|| host.strip_prefix("m."))
            .or_else(|| host.strip_prefix("mobile."))
            .or_else(|| host.strip_prefix("amp."))
            .or_else(|| host.strip_prefix("old."));
        match stripped {
            Some(rest) if rest.contains('.') => host = rest.to_string(),
            _ => break,
        }
    }

    if PRESERVED_HOSTS.contains(&host.as_str()) {
        return Some(host);
    }

    // Collapse deeper subdomains to registrable domain.
    let labels: Vec<&str> = host.split('.').collect();
    let registrable = if labels.len() >= 3 {
        let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
        if TWO_LABEL_TLDS.contains(&last_two.as_str()) {
            format!("{}.{last_two}", labels[labels.len() - 3])
        } else {
            last_two
        }
    } else {
        host
    };

    let final_domain = canonical_alias(&registrable).to_string();
    Some(final_domain)
}

/// Normalize a target query from CLI (either a domain/URL or an app bundle ID / name).
pub fn normalize_target(raw: &str) -> String {
    let trimmed = raw.trim();
    // If it looks like a reverse-DNS bundle ID (3+ segments starting with com./org./net./io./app./dev.), keep case-insensitive bundle ID.
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("com.")
        || lower.starts_with("org.")
        || lower.starts_with("net.")
        || lower.starts_with("io.")
        || lower.starts_with("dev.")
        || lower.starts_with("droom.")
        || lower.starts_with("us.")
    {
        return trimmed.to_string();
    }
    normalize_domain(trimmed).unwrap_or(lower)
}

/// Friendly display name for common macOS & iOS bundle IDs.
pub fn app_label(bundle_id: &str) -> String {
    match bundle_id {
        "com.brave.Browser" => "Brave".into(),
        "com.apple.Safari" => "Safari".into(),
        "com.apple.mobilesafari" => "Mobile Safari".into(),
        "com.google.Chrome" => "Chrome".into(),
        "company.thebrowser.Browser" => "Arc".into(),
        "com.apple.MobileSMS" => "Messages".into(),
        "net.whatsapp.WhatsApp" => "WhatsApp".into(),
        "com.anthropic.claudefordesktop" => "Claude".into(),
        "com.google.antigravity" => "Antigravity".into(),
        "com.google.gemini" => "Gemini".into(),
        "com.openai.chat" => "ChatGPT".into(),
        "org.zulip.Zulip" => "Zulip".into(),
        "com.tinyspeck.slackmacgap" | "com.tinyspeck.chatlyio" => "Slack".into(),
        "com.hnc.Discord" | "com.hammerandchisel.discord" => "Discord".into(),
        "com.superhuman.Superhuman" | "com.superhuman.mail" => "Superhuman".into(),
        "com.apple.mail" | "com.apple.mobilemail" => "Mail".into(),
        "com.spotify.client" => "Spotify".into(),
        "com.microsoft.VSCode" => "VS Code".into(),
        "com.todesktop.230313mzl4w4u92" => "Cursor".into(),
        "com.mitchellh.ghostty" => "Ghostty".into(),
        "com.googlecode.iterm2" => "iTerm2".into(),
        "com.apple.Terminal" => "Terminal".into(),
        "com.apple.finder" => "Finder".into(),
        "com.apple.Notes" | "com.apple.mobilenotes" => "Notes".into(),
        "md.obsidian" => "Obsidian".into(),
        "com.burbn.instagram" => "Instagram".into(),
        "com.atebits.Tweetie2" => "X".into(),
        "com.google.ios.youtube" => "YouTube".into(),
        "com.reddit.Reddit" => "Reddit".into(),
        "com.zhiliaoapp.musically" => "TikTok".into(),
        "us.zoom.xos" => "Zoom".into(),
        "com.apple.FaceTime" => "FaceTime".into(),
        "com.apple.camera" => "Camera".into(),
        "com.apple.mobileslideshow" => "Photos".into(),
        "com.apple.Maps" => "Maps".into(),
        "com.google.Maps" => "Google Maps".into(),
        "com.apple.Preferences" | "com.apple.systempreferences" => "Settings".into(),
        "com.apple.ScreenTimeAgent" => "Screen Time".into(),
        "droom.sleepIfUCanFree" => "Alarmy".into(),
        other => {
            // Fall back to the last non-empty segment after '.'
            other
                .rsplit('.')
                .find(|seg| !seg.is_empty())
                .unwrap_or(other)
                .to_string()
        }
    }
}

/// Map known distraction mobile app bundle IDs to their canonical web domain for unified watchlist matching.
pub fn app_to_watchlist_domain(bundle_id: &str) -> Option<&'static str> {
    match bundle_id {
        "com.burbn.instagram" => Some("instagram.com"),
        "com.atebits.Tweetie2" => Some("x.com"),
        "com.google.ios.youtube" => Some("youtube.com"),
        "com.reddit.Reddit" => Some("reddit.com"),
        "com.zhiliaoapp.musically" => Some("tiktok.com"),
        _ => None,
    }
}
