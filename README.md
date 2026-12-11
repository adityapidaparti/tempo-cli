# tempo

Unified read-only time & attention CLI for macOS. Reads your local Mac Screen Time (`knowledgeC.db`), synced iPhone apps (Biome `App.InFocus`), Brave & Safari browser history, optional [RescueTime](https://www.rescuetime.com), and optional [NextDNS](https://nextdns.io) logs behind one clean command.

`tempo` only reads. It runs no background daemon and never writes WAL/SHM sidecars next to Apple or browser databases.

```console
$ tempo day
Day · Thu 2026-12-10 (America/New_York)
  mac screen on    6h 14m      span 09:12 → 21:30  switches 184
  iphone focus     1h 22m      pickups 31
  rescuetime       5h 48m      (reported separately, never summed with Brave)

Top apps
  mac     Brave                    2h 18m  (62 switches)
  mac     VS Code                  1h 45m  (38 switches)
  iphone  Mobile Safari              34m  (19 switches)
...
```

## Install

You need [Rust](https://rustup.rs) 1.89 or newer on macOS.

```sh
cargo install --locked --git https://github.com/adityapidaparti/tempo-cli
```

### With an AI agent (Grok bot, Claude Code, Codex, Antigravity)

Give your agent this repository's link and ask it to install `tempo`. It should:

1. Run `cargo install --locked --git https://github.com/adityapidaparti/tempo-cli`.
2. Run `tempo skill install`, which adds the `tempo` skill to `~/.claude/skills/tempo/SKILL.md` (read by Claude Code and Grok). For Grok's `~/.grok/skills` or Codex/Antigravity, pass `--dir ~/.grok/skills` or `--dir ~/.agents/skills`.
3. Run `tempo status` to check Full Disk Access and optional integrations.

## Setup

### 1. Full Disk Access (macOS)

Reading `knowledgeC.db`, Biome `App.InFocus`, and Safari `History.db` requires **Full Disk Access** for the terminal or agent host running `tempo`:

System Settings → Privacy & Security → Full Disk Access → enable your terminal / agent host.

Run `tempo status` to verify every local source is readable.

### 2. Optional: Config file

```sh
tempo config init          # writes ~/.config/tempo/config.toml (0600)
tempo config               # inspect effective config (secrets redacted)
```

Use `config.toml` to customize your distraction watchlist, check-in clustering gap (default 5 min), work hours (`morning`, `work`, `evening`, `late_night`), and device aliases.

### 3. Optional: RescueTime

`tempo` automatically detects your RescueTime API key in this order:

1. `$RESCUETIME_API_KEY`
2. `[rescuetime] api_key` in `~/.config/tempo/config.toml`
3. `~/.config/rescuetime/api_key` (existing `rt` key file, one line, `chmod 600`)

If the RescueTime desktop app stops running or lags active Mac screen time by >2 hours, `tempo` flags it as `stale` with a top-level note instead of pretending you had zero activity.

### 4. Optional: iPhone web domains (including Private Browsing)

Apple's synced Biome `App.InFocus/remote` records `com.apple.mobilesafari` at the app level, not URLs inside Safari. To capture iPhone domain check-ins (like `instagram.com` in Mobile Safari):

- **iCloud Safari Sync** — works automatically via `~/Library/Safari/History.db` when iCloud Safari sync is enabled (non-private tabs only).
- **NextDNS Logs API** (recommended; captures Private Browsing too) — add your NextDNS API key and profile ID to `[nextdns]` in `~/.config/tempo/config.toml` (or set `$NEXTDNS_API_KEY` and `$NEXTDNS_PROFILE_ID`). NextDNS bursts are explicitly reported as check-in counts & timestamps (`est_active_s: null`), never misrepresented as exact active screen minutes.

## Use

```sh
tempo status                              # local health check (FDA, DB freshness, Biome lag, RescueTime/NextDNS)
tempo devices                             # discovered local Mac + synced iPhone/iPad devices
tempo day                                 # today's one-screen summary
tempo day yesterday                       # a day is today, yesterday, -N, or YYYY-MM-DD
tempo week                                # 7-day rollup ending today
tempo range 2026-12-01 2026-12-10         # multi-day rollup (up to 400 days)
tempo checkins instagram.com --week       # every check-in burst by device & time-of-day bucket
tempo pickups --device iphone             # segregated phone pickups, first-app-opened, and app-switching cadence
tempo pickups --sessions                  # include chronological pickup sessions for iPhone & Mac
tempo distractions                        # watchlist check-ins + work-hour switch rate
tempo timeline                            # screen-on blocks, commute/away gaps, distraction bursts
tempo day --json                          # structured JSON envelope for scripts and agents
tempo raw knowledge_c today               # raw parsed records from a single source
tempo skill install                       # install SKILL.md for Claude Code / Grok
```

Global flags: `--tz <IANA>`, `--json`, `--only <SOURCE>`, `--device <mac|iphone|all>`. Run `tempo --help` for the full list.

## Design guarantees

- **Honest missing/stale reporting:** Every source reports `record | no_record | stale | unavailable` with `last_seen_at` and `reason`. Missing or dead trackers never turn into silent zeros and always emit a top-level `notes` entry.
- **No background-tab inflation:** Chromium's `visit_duration` includes idle background tabs and is never summed. Active web domain time is partitioned across visits and intersected with browser focus intervals from `knowledgeC.db`, provably guaranteeing `sum(active_domain_s) <= browser_focus_s`.
- **No double-counting:** RescueTime and Brave-intersected activity are reported side-by-side, never summed. Overlapping Safari iCloud and NextDNS check-ins are deduplicated within the configured gap window.
- **Read-only safety:** Local SQLite databases are opened immutable (`?mode=ro&immutable=1`) or via private temporary copies cleaned up on drop.

## Tests

Tested with [Hegel](https://hegel.dev) property-based tests (2,000 cases per property locally via `hegel.toml`, 5,000 in CI) plus synthetic SQLite & Biome integration tests:

```sh
cargo test
HEGEL_TEST_CASES=5000 cargo test --test properties
```
