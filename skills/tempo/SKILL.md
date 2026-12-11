---
name: tempo
description: Read unified Mac + iPhone screen time, app focus, web domain check-ins, RescueTime, and NextDNS data with the read-only `tempo` CLI. Use for "where did my time go", "how often did I check instagram.com", "did I leave work on time", distraction check-ins, work-hour focus, or daily/weekly time reviews.
---

# Unified time & attention data

`tempo` is a read-only CLI on PATH with no background daemon. Use `--json` when you will compute, compare, or combine with other tools, and show plain tables as they are for quick answers.

## First check

Run `tempo status` (or inspect `notes` and per-source `status` in any `--json` output) **before** claiming an app, site, or device had zero activity.

Each source reports one of four honest statuses:
- `record`: fresh data present for the queried day(s)
- `no_record`: source is healthy/fresh, nothing recorded for that day
- `stale`: tracker is lagging or stopped (e.g. RescueTime desktop app not running, Biome iPhone sync >18h old, or iCloud Safari sync off)
- `unavailable`: missing permissions (Full Disk Access) or not configured

Never treat `stale` or `unavailable` as zero usage — pass the `reason` / `notes` directly to the user.

## Core commands

```sh
tempo status                              # local-only freshness & permission audit (no network)
tempo devices                             # discovered local Mac + synced iPhone/iPad devices
tempo day [DAY] [--json]                  # one-screen summary (today, yesterday, -N, YYYY-MM-DD)
tempo week [END] [--json]                 # 7-day rollup ending on END (default: today)
tempo range <START> <END> [--json]        # multi-day rollup (up to 400 days)
tempo checkins <TARGET> [DAY|--week]      # every check-in burst for a domain/app (e.g. instagram.com)
tempo pickups [DAY|--week] [--sessions]   # device-segregated pickups, first-app-opened, and app-switching cadence
tempo distractions [DAY|--week] [--json]  # watchlist check-ins across morning/work/evening/late_night
tempo timeline [DAY] [--json]             # chronological Mac screen-on blocks, away/commute gaps, distraction bursts
tempo raw <SOURCE> [DAY]                  # raw parsed records from one source for debugging
```

Global flags:
- `--tz <IANA>` — override display timezone (defaults to `$TEMPO_TZ`, then system timezone)
- `--json` — structured JSON envelope (`{"timezone", "days", "notes"}`)
- `--only <SOURCE>` — restrict to one source (`knowledge-c`, `biome-local`, `biome-iphone`, `brave`, `safari`, `rescuetime`, `nextdns`)
- `--device <mac|iphone|all>` — filter by device

## Important data rules

1. **Check-ins vs. active minutes:** Never represent NextDNS bursts (`est_active_s: null`) or raw browser hit counts as exact active screen duration. Mac browser active time is already intersected with browser app focus (`sum(active_domain_s) <= browser_focus_s`), so background tabs are excluded.
2. **Never double-count RescueTime and Brave:** RescueTime and Brave-intersected web activity are reported side-by-side in `day --json`. Never add them together.
3. **iPhone web domains:** Apple's Biome `App.InFocus/remote` records `com.apple.mobilesafari` at the app level, not URLs. Domain-level iPhone check-ins come from iCloud Safari history (non-private tabs) and/or NextDNS logs (including Private Browsing). If both are unavailable/stale, state explicitly that iPhone web domains are not visible.
4. **Stay neutral — never moralize or shame:** State counts, durations, timestamps, and gaps against any user-defined goal neutrally and concisely. When a threshold is missed, state the fact and delta, then stop (or ask at most one brief factual question). Do not lecture, scold, or feed a shame loop.
5. **Cross-tool pairing:** When asked about a full day or week ("how was my evening?", "how was my week?"), pair `tempo day --json` / `tempo week --json` with `somno` (sleep) and `crono` (food) rather than judging screen time in isolation.

## Updating this skill

To update this file after upgrading tempo, run `tempo skill install` (or `tempo skill install --dir <DIR>`). It leaves a symlinked skill directory untouched and replaces files that differ.
