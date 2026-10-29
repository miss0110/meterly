//! Refresh engine + polling scheduler (T8).
//!
//! Every cycle (default 3 min) each source scans in ISOLATION: one source's
//! Error/panic never blocks the other (AC4). Claude re-parses fully and its
//! buckets are REPLACED; Codex scans incrementally via uuid cursors and its
//! buckets are ADDITIVE (rebuild-on-flag is the only recovery path).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDate, Utc};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::aggregate::{self, DailyBucket};
use crate::cache::{self, CacheV1};
use crate::model::{RateLimitStatus, SourceHealth, SourceId};
use crate::sources::{self, SourceCursors, UsageSource};

pub const REFRESH_INTERVAL_SECS: u64 = 180;

/// Minimum gap between `claude -p "/usage"` shell-outs. The call spawns a
/// process (~seconds), so it is throttled independently of the scan cycle.
pub const CLAUDE_USAGE_MIN_INTERVAL_SECS: i64 = 120;

/// Minimum gap between `codex app-server` reads (real Codex plan usage). Same
/// rationale as the Claude one — it spawns a process, so throttle it.
pub const CODEX_USAGE_MIN_INTERVAL_SECS: i64 = 120;

/// Seconds between tray-title rotations (전체 ↔ 이 기기) when 2+ devices sync.
pub const TRAY_ROTATE_SECS: u64 = 5;

/// Latest tray-title states + rotation position (managed Tauri state). The menu
/// bar is narrow, so instead of showing everything at once we cycle through a
/// list of labeled totals (이 기기/전체 × 토큰/비용) every [`TRAY_ROTATE_SECS`].
#[derive(Default, Clone)]
pub struct TrayInfo {
    /// Labeled titles to rotate through; empty = icon mode (no title).
    pub states: Vec<String>,
    pub idx: usize,
}
pub struct TrayRotation(pub Mutex<TrayInfo>);

pub struct AppState(pub Mutex<Engine>);

pub struct Engine {
    cache_path: PathBuf,
    pub cache: CacheV1,
    runtimes: Vec<Runtime>,
    /// Limit-notification dedup, keyed by gauge (e.g. "claude_code:주간"):
    /// (reset id, highest threshold already notified). Re-arms when the
    /// window's reset id changes. In-memory — a restart may re-notify once.
    alert_state: HashMap<String, (String, u8)>,
    /// Plan-window pace history + queued reset / run-out notifications.
    pace: crate::pace::PaceTracker,
    /// Logged-in account per source (read once from local auth files).
    claude_account: Option<String>,
    codex_account: Option<String>,
}

struct Runtime {
    id: SourceId,
    display_name: &'static str,
    source: Box<dyn UsageSource>,
}

// ---- IPC payload shapes (plan: Contract surface) ----

#[derive(Debug, Clone, Serialize)]
pub struct TokenBreakdown {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceSummary {
    pub id: SourceId,
    pub display_name: String,
    pub health: SourceHealth,
    pub today_tokens: TokenBreakdown,
    pub today_cost_usd: Option<f64>,
    /// USD saved today by cache reads vs full input rate (known models).
    pub today_cache_saved_usd: Option<f64>,
    pub rate_limit: RateLimitStatus,
    /// Daily totals for the last 7 days (oldest → today) — popover/card
    /// sparklines.
    pub last7_totals: Vec<u64>,
    /// Logged-in account this source measures (e.g. "email · Team"), if known.
    pub account: Option<String>,
    /// Whether the source appears signed in — drives the re-login prompt.
    pub auth: crate::model::AuthState,
    /// Per plan window: speed, where it lands at reset, when it runs out.
    pub pace: Vec<crate::pace::WindowPace>,
    /// Where the gauge numbers come from: "usage" (Claude's own `/usage`),
    /// "estimate" (meterly's log-based guess) or "live" (`codex app-server`).
    pub limits_origin: Option<&'static str>,
    /// When that reading was taken (None for the estimate, computed now).
    pub limits_as_of: Option<chrono::DateTime<Utc>>,
    /// Warm prompt caches of this machine's main Claude sessions (Claude
    /// only; OpenAI caches carry no write charge to lose).
    pub cache_timers: Vec<aggregate::CacheTimer>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub generated_at: chrono::DateTime<Utc>,
    pub sources: Vec<SourceSummary>,
}

// ---- Multi-device aggregation payloads ----

#[derive(Debug, Clone, Serialize)]
pub struct DeviceSourceUsage {
    pub id: SourceId,
    pub display_name: String,
    pub today_tokens: TokenBreakdown,
    pub today_cost_usd: Option<f64>,
    /// USD saved today by cache reads vs full input rate (known models) — so
    /// the 전체/host views can show the same "캐시로 …절약" line as 이 기기.
    pub today_cache_saved_usd: Option<f64>,
    /// Daily totals, oldest → today (7 entries) for the card sparkline.
    pub last7_totals: Vec<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceSummary {
    pub device_id: String,
    pub hostname: String,
    pub updated_at: chrono::DateTime<Utc>,
    /// True for the machine this app instance runs on.
    pub is_current: bool,
    pub sources: Vec<DeviceSourceUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevicesData {
    /// False when no sync folder is configured (only the current device shown).
    pub sync_enabled: bool,
    pub devices: Vec<DeviceSummary>,
}

/// Number of days in the given calendar month.
fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

/// Everything the popover card needs for one source of one device, computed
/// from that device's daily buckets (local in-memory or a synced file): today's
/// tokens/cost/cache-savings plus the 7-day daily totals (oldest→today) for the
/// sparkline. Computing all of it here — not just today's tokens — lets the
/// 전체/host views render identically to 이 기기 instead of dropping the
/// sparkline and cache-savings line.
fn device_source_usage(
    buckets: &[&DailyBucket],
    source: SourceId,
    id: SourceId,
    display_name: &str,
    today: chrono::NaiveDate,
) -> DeviceSourceUsage {
    let mut tk = TokenBreakdown {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_creation: 0,
        total: 0,
    };
    let mut cost: Option<f64> = None;
    let mut saved: Option<f64> = None;
    for b in buckets.iter().filter(|b| b.source == source && b.date == today) {
        tk.input += b.input;
        tk.output += b.output;
        tk.cache_read += b.cache_read;
        tk.cache_creation += b.cache_creation;
        if let Some(c) = b.cost_usd() {
            *cost.get_or_insert(0.0) += c;
        }
        if let Some(sv) = b
            .model
            .as_deref()
            .and_then(|m| crate::pricing::cache_savings_usd(m, b.cache_read))
        {
            *saved.get_or_insert(0.0) += sv;
        }
    }
    tk.total = tk.input + tk.output + tk.cache_read + tk.cache_creation;
    let last7_totals: Vec<u64> = (0..7)
        .rev()
        .map(|days_ago| {
            let d = today - chrono::Duration::days(days_ago);
            buckets
                .iter()
                .filter(|b| b.source == source && b.date == d)
                .map(|b| b.total())
                .sum()
        })
        .collect();
    DeviceSourceUsage {
        id,
        display_name: display_name.to_string(),
        today_tokens: tk,
        today_cost_usd: cost,
        today_cache_saved_usd: saved,
        last7_totals,
    }
}

/// Sum one device's daily buckets from `start` onward into a range total.
fn device_range_usage(
    daily: &[DailyBucket],
    hostname: &str,
    is_current: bool,
    updated_at: chrono::DateTime<Utc>,
    start: chrono::NaiveDate,
) -> DeviceRangeUsage {
    let mut tk = TokenBreakdown {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_creation: 0,
        total: 0,
    };
    let mut cost: Option<f64> = None;
    for b in daily.iter().filter(|b| b.date >= start) {
        tk.input += b.input;
        tk.output += b.output;
        tk.cache_read += b.cache_read;
        tk.cache_creation += b.cache_creation;
        if let Some(c) = b.cost_usd() {
            *cost.get_or_insert(0.0) += c;
        }
    }
    tk.total = tk.input + tk.output + tk.cache_read + tk.cache_creation;
    DeviceRangeUsage {
        hostname: hostname.to_string(),
        updated_at,
        is_current,
        tokens: tk,
        cost_usd: cost,
    }
}

/// Machine name — used BOTH as the device identity/file key and the display
/// label. Keying by hostname (not a random id) means relaunching or
/// reinstalling on the same machine reuses its file instead of orphaning the
/// old one and double-counting.
pub fn hostname() -> String {
    #[cfg(target_os = "windows")]
    let h = std::env::var("COMPUTERNAME").ok();
    #[cfg(not(target_os = "windows"))]
    let h = std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok());
    h.map(|s| s.trim().trim_end_matches(".local").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardRow {
    pub period: String,
    pub source: SourceId,
    pub model: Option<String>,
    pub tokens: TokenBreakdown,
    pub cost_usd: Option<f64>,
}

/// Per-host token/cost total over the selected dashboard range (combined view).
#[derive(Debug, Clone, Serialize)]
pub struct DeviceRangeUsage {
    pub hostname: String,
    pub updated_at: chrono::DateTime<Utc>,
    pub is_current: bool,
    pub tokens: TokenBreakdown,
    pub cost_usd: Option<f64>,
}

/// Per-project token/cost total over the selected dashboard range. The
/// per-source token split drives the stacked (Claude/Codex) bar.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectUsage {
    pub project: String,
    pub tokens: TokenBreakdown,
    pub cost_usd: Option<f64>,
    pub claude_tokens: u64,
    pub codex_tokens: u64,
}

/// This calendar month's usage so far plus a linear month-end projection.
/// Independent of the dashboard range (always the current month); scoped like
/// the rest of the dashboard (local / all / host).
#[derive(Debug, Clone, Serialize)]
pub struct MonthUsage {
    pub tokens: u64,
    pub cost_usd: Option<f64>,
    /// Linear extrapolation to month end: tokens / days_elapsed * days_in_month.
    pub projected_tokens: u64,
    pub projected_cost_usd: Option<f64>,
    pub days_elapsed: u32,
    pub days_in_month: u32,
    /// Configured monthly token budget, if any.
    pub budget_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardData {
    pub range: String,
    pub rows: Vec<DashboardRow>,
    pub timezone_note: String,
    /// Per-host totals for the range — only populated in the combined ("all")
    /// scope; empty for the local view.
    pub devices: Vec<DeviceRangeUsage>,
    /// Per-project totals for the range (across sources), highest first.
    pub projects: Vec<ProjectUsage>,
    /// This month's usage + projection (independent of `range`).
    pub month: MonthUsage,
    /// This week vs last week by weekday (independent of `range`, scope-aware).
    pub weeks: aggregate::WeekCompare,
}

impl Engine {
    pub fn new() -> Self {
        let cache_path = cache::cache_path();
        let cache = cache::load(&cache_path).unwrap_or_default();
        let runtimes = sources::registry()
            .into_iter()
            .filter_map(|entry| {
                let make = entry.make_source?;
                Some(Runtime {
                    id: entry.id,
                    display_name: entry.display_name,
                    source: make(entry.root_path),
                })
            })
            .collect();
        Self {
            cache_path,
            cache,
            runtimes,
            alert_state: HashMap::new(),
            pace: crate::pace::PaceTracker::default(),
            claude_account: crate::accounts::claude_account(),
            codex_account: crate::accounts::codex_account(),
        }
    }

    /// One refresh cycle: scan every source (isolated), fold aggregates,
    /// persist the cache, return the fresh summary.
    pub fn refresh(&mut self) -> Summary {
        let today = Local::now().date_naive();
        let window_start = aggregate::backfill_start(today);
        self.cache.version = cache::CACHE_VERSION;
        self.cache.backfill_start = Some(window_start);

        // One-time quota-history backfill: Codex logs a rate_limits snapshot
        // on every response, so past windows can be drawn right away.
        if !self.cache.quota_backfilled {
            let since = Utc::now() - chrono::Duration::days(crate::quota::HISTORY_DAYS);
            for rt in &self.runtimes {
                for (at, rl) in rt.source.rate_history_since(since) {
                    let wins = crate::pace::windows(rt.id.as_str(), &rl, at);
                    crate::quota::record(&mut self.cache.quota_history, &wins, at);
                }
            }
            self.cache.quota_backfilled = true;
        }

        // Re-read the logged-in account each cycle: the user can switch accounts
        // while the app runs, and the card label / rate-limit gauge track the
        // current login (read once at startup would go stale).
        self.claude_account = crate::accounts::claude_account();
        self.codex_account = crate::accounts::codex_account();

        for rt in &mut self.runtimes {
            // Isolation (AC4): a panicking source must not kill the cycle.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match rt.id {
                SourceId::ClaudeCode => {
                    let outcome = rt.source.scan(&SourceCursors::default());
                    if !matches!(rt.source.health(), SourceHealth::Error { .. }) {
                        // Full re-parse: REPLACE claude aggregates — except
                        // old days whose logs Claude Code has since deleted.
                        let previous = std::mem::take(&mut self.cache.daily_claude);
                        aggregate::ingest(
                            &mut self.cache.daily_claude,
                            &outcome.events,
                            window_start,
                        );
                        aggregate::carry_pruned_days(
                            previous,
                            &mut self.cache.daily_claude,
                            today,
                            |b| b.date,
                            |b| b.total(),
                        );
                        let previous = std::mem::take(&mut self.cache.hourly_claude);
                        aggregate::ingest_hourly(
                            &mut self.cache.hourly_claude,
                            &outcome.events,
                            window_start,
                        );
                        aggregate::carry_pruned_days(
                            previous,
                            &mut self.cache.hourly_claude,
                            today,
                            |b| b.date,
                            |b| b.total,
                        );
                        self.cache.attribution_claude.clear();
                        aggregate::ingest_attribution(
                            &mut self.cache.attribution_claude,
                            &outcome.events,
                            aggregate::attribution_window_start(today),
                        );
                        self.cache.sessions_claude.clear();
                        aggregate::ingest_sessions(
                            &mut self.cache.sessions_claude,
                            &outcome.events,
                            aggregate::session_window_start(today),
                        );
                        let cutoff =
                            Utc::now() - chrono::Duration::hours(aggregate::RECENT_RETENTION_HOURS);
                        self.cache
                            .recent_events
                            .retain(|e| e.source != SourceId::ClaudeCode);
                        self.cache.recent_events.extend(
                            outcome
                                .events
                                .iter()
                                .filter(|e| e.timestamp >= cutoff)
                                .cloned(),
                        );
                    }
                }
                SourceId::Codex => {
                    // One-time rescan so Codex history carries effort/subagent
                    // tags (they ride on parser state the old cursors lack).
                    if !self.cache.codex_tags_backfilled {
                        self.cache.codex_cursors = SourceCursors::default();
                        self.cache.codex_tags_backfilled = true;
                    }
                    let mut outcome = rt.source.scan(&self.cache.codex_cursors.clone());
                    if outcome.needs_rebuild {
                        // Truncation backstop: discard codex state, rescan
                        // once from scratch (always-correct recovery).
                        self.cache.codex_cursors = SourceCursors::default();
                        outcome = rt.source.scan(&SourceCursors::default());
                    }
                    if self.cache.codex_cursors.0.is_empty() {
                        // Full scan: replace everything additive.
                        self.cache.daily_codex.clear();
                        self.cache.hourly_codex.clear();
                        self.cache.sessions_codex.clear();
                        self.cache.attribution_codex.clear();
                        self.cache.turn_timings.clear();
                        self.cache.recent_events.retain(|e| e.source != SourceId::Codex);
                    }
                    aggregate::ingest(&mut self.cache.daily_codex, &outcome.events, window_start);
                    aggregate::ingest_hourly(
                        &mut self.cache.hourly_codex,
                        &outcome.events,
                        window_start,
                    );
                    aggregate::ingest_sessions(
                        &mut self.cache.sessions_codex,
                        &outcome.events,
                        aggregate::session_window_start(today),
                    );
                    aggregate::ingest_attribution(
                        &mut self.cache.attribution_codex,
                        &outcome.events,
                        aggregate::attribution_window_start(today),
                    );
                    self.cache.turn_timings.extend(outcome.turn_timings.iter().cloned());
                    for (at, rl) in &outcome.rate_samples {
                        let wins = crate::pace::windows(rt.id.as_str(), rl, *at);
                        crate::quota::record(&mut self.cache.quota_history, &wins, *at);
                    }
                    if let Some(cursors) = outcome.cursors {
                        self.cache.codex_cursors = cursors;
                    }
                    let cutoff =
                        Utc::now() - chrono::Duration::hours(aggregate::RECENT_RETENTION_HOURS);
                    self.cache
                        .recent_events
                        .extend(outcome.events.iter().filter(|e| e.timestamp >= cutoff).cloned());
                }
            }));
            if result.is_err() {
                crate::logging::error(&format!(
                    "source {:?} panicked during scan (isolated)",
                    rt.id
                ));
            }
        }

        // Retention + window pruning.
        let cutoff = Utc::now() - chrono::Duration::hours(aggregate::RECENT_RETENTION_HOURS);
        self.cache.recent_events.retain(|e| e.timestamp >= cutoff);
        aggregate::prune(&mut self.cache.daily_claude, window_start);
        aggregate::prune(&mut self.cache.daily_codex, window_start);
        aggregate::prune_hourly(&mut self.cache.hourly_claude, window_start);
        aggregate::prune_hourly(&mut self.cache.hourly_codex, window_start);
        let session_start = aggregate::session_window_start(today);
        aggregate::prune_sessions(&mut self.cache.sessions_claude, session_start);
        aggregate::prune_sessions(&mut self.cache.sessions_codex, session_start);
        let attribution_start = aggregate::attribution_window_start(today);
        self.cache.attribution_codex.retain(|b| b.date >= attribution_start);
        let timing_cutoff = Utc::now() - chrono::Duration::days(aggregate::ATTRIBUTION_DAYS);
        self.cache.turn_timings.retain(|t| t.at >= timing_cutoff);

        // Real Claude /usage via the `claude` CLI — throttled (shell-out is
        // ~seconds). Keep the last good reading on failure; only bump the
        // timestamp so we retry no more than once per interval.
        let due = self.cache.claude_cli_usage.as_ref().map_or(true, |(at, _)| {
            (Utc::now() - *at).num_seconds() >= CLAUDE_USAGE_MIN_INTERVAL_SECS
        });
        if due {
            let (fetched, as_of) = crate::sources::claude_usage::fetch();
            if matches!(fetched, RateLimitStatus::Cli { .. }) {
                self.cache.claude_cli_usage = Some((Utc::now(), fetched));
                self.cache.claude_usage_as_of = as_of;
            } else if let Some((at, _)) = self.cache.claude_cli_usage.as_mut() {
                *at = Utc::now();
            } else {
                // No reading to keep, but record the attempt: without it a
                // signed-out (or fresh) install shells out on EVERY refresh —
                // and refreshes fire on each log write while the user codes.
                // `Unavailable` reads as "use the estimate" downstream.
                self.cache.claude_cli_usage = Some((Utc::now(), RateLimitStatus::Unavailable));
            }
        }

        // Real Codex plan usage via `codex app-server` — same throttle/keep-last
        // policy as Claude. This is the live number the ChatGPT panel shows, so
        // it supersedes the (often 0%) local log snapshot.
        let codex_due = self
            .cache
            .codex_appserver_usage
            .as_ref()
            .map_or(true, |(at, _)| {
                (Utc::now() - *at).num_seconds() >= CODEX_USAGE_MIN_INTERVAL_SECS
            });
        if codex_due {
            let fetched = crate::sources::codex_usage::fetch();
            if matches!(fetched, RateLimitStatus::Measured { .. }) {
                self.cache.codex_appserver_usage = Some((Utc::now(), fetched));
                self.cache.codex_usage_as_of = Some(Utc::now());
            } else if let Some((at, _)) = self.cache.codex_appserver_usage.as_mut() {
                *at = Utc::now();
            }
        }

        // Multi-device: publish this device's buckets to the shared folder.
        if let Some(dir) = self.cache.sync_dir.clone() {
            let name = hostname();
            let file = crate::devicesync::DeviceFile {
                device_id: name.clone(),
                hostname: name,
                updated_at: Utc::now(),
                daily: self.all_buckets().into_iter().cloned().collect(),
            };
            if let Err(err) = crate::devicesync::write(std::path::Path::new(&dir), &file) {
                crate::logging::warn(&format!("device usage write failed: {err}"));
            }
        }

        if let Err(err) = cache::save(&self.cache_path, &self.cache) {
            crate::logging::warn(&format!("cache save failed: {err}"));
        }

        let mut summary = self.summary();
        // Pace: record this cycle's readings (queues reset / run-out alerts),
        // then recompute the forecast with the new sample included.
        let now = Utc::now();
        for s in &summary.sources {
            let wins = crate::pace::windows(s.id.as_str(), &s.rate_limit, now);
            self.pace.record(&s.display_name, &wins, now);
            let at = s.limits_as_of.unwrap_or(now);
            crate::quota::record(&mut self.cache.quota_history, &wins, at);
        }
        crate::quota::prune(&mut self.cache.quota_history, now);
        self.fill_pace(&mut summary, now);
        // Compact per-cycle line — the main signal for "is it collecting?" on a
        // user's machine. Unhealthy sources are called out at WARN.
        let parts: Vec<String> = summary
            .sources
            .iter()
            .map(|s| {
                let health = match &s.health {
                    SourceHealth::Ok => "ok".to_string(),
                    SourceHealth::Partial { skipped_lines, .. } => {
                        format!("partial({skipped_lines})")
                    }
                    SourceHealth::Error { reason } => format!("error({reason})"),
                };
                if !matches!(s.health, SourceHealth::Ok) {
                    crate::logging::warn(&format!("{} health: {health}", s.id.as_str()));
                }
                // Also surface whether the live plan-limit % is captured — this
                // is the "Codex 현재 상태 안 잡힘" signal ("limit=n/a" = missing).
                let limit = match &s.rate_limit {
                    RateLimitStatus::Measured { primary_used_percent, .. } => {
                        format!("{primary_used_percent:.0}%")
                    }
                    RateLimitStatus::Cli { .. } => "cli".to_string(),
                    RateLimitStatus::Estimated { .. } => "est".to_string(),
                    RateLimitStatus::Unavailable => "n/a".to_string(),
                };
                format!(
                    "{}={}tok/{health}/limit={limit}",
                    s.id.as_str(),
                    format_tokens(s.today_tokens.total)
                )
            })
            .collect();
        crate::logging::info(&format!("refresh: {}", parts.join(", ")));
        self.warn_about_unpriced_models();
        summary
    }

    /// Name any model in today's buckets that the price table doesn't know.
    /// Such a model contributes tokens but no cost, and when it's the only one
    /// a source used that day the card shows "API 환산 N/A" with no hint why —
    /// so say it out loud once per cycle instead of failing silently.
    fn warn_about_unpriced_models(&self) {
        let today = Local::now().date_naive();
        let mut unpriced: Vec<&str> = self
            .all_buckets()
            .into_iter()
            // Zero-token buckets (e.g. Claude's "<synthetic>" placeholder
            // turns) cost nothing either way — not worth naming.
            .filter(|b| b.date == today && b.total() > 0)
            .filter_map(|b| b.model.as_deref())
            .filter(|m| crate::pricing::price_for(m).is_none())
            .collect();
        unpriced.sort_unstable();
        unpriced.dedup();
        if !unpriced.is_empty() {
            crate::logging::warn(&format!(
                "pricing: no price for {} — their usage is excluded from the cost figures \
                 (add them to PRICE_TABLE)",
                unpriced.join(", ")
            ));
        }
    }

    /// Per-device today usage for the combined view. The current device comes
    /// from live in-memory buckets; others from their synced files (its own
    /// file is skipped to avoid double counting). Rate-limit % is intentionally
    /// absent here — it is account-global, not per-device.
    /// Persist the cache now (best effort) — for callers outside this module
    /// that mutate `cache` (e.g. the update-notification dedup).
    pub fn save_cache_best_effort(&self) {
        if let Err(err) = cache::save(&self.cache_path, &self.cache) {
            crate::logging::warn(&format!("cache save failed: {err}"));
        }
    }

    pub fn get_devices(&self) -> DevicesData {
        let today = Local::now().date_naive();
        let current_id = hostname();
        let mut devices = Vec::new();

        let cur_buckets = self.all_buckets();
        let cur_sources = self
            .runtimes
            .iter()
            .map(|rt| {
                device_source_usage(&cur_buckets, rt.id, rt.id, rt.display_name, today)
            })
            .collect();
        devices.push(DeviceSummary {
            device_id: current_id.clone(),
            hostname: hostname(),
            updated_at: Utc::now(),
            is_current: true,
            sources: cur_sources,
        });

        if let Some(dir) = &self.cache.sync_dir {
            for df in crate::devicesync::read_all(std::path::Path::new(dir)) {
                if df.device_id == current_id {
                    continue; // our own file — already covered by live buckets.
                }
                let dev_buckets: Vec<&DailyBucket> = df.daily.iter().collect();
                let sources = self
                    .runtimes
                    .iter()
                    .map(|rt| {
                        device_source_usage(&dev_buckets, rt.id, rt.id, rt.display_name, today)
                    })
                    .collect();
                devices.push(DeviceSummary {
                    device_id: df.device_id,
                    hostname: df.hostname,
                    updated_at: df.updated_at,
                    is_current: false,
                    sources,
                });
            }
        }

        DevicesData {
            sync_enabled: self.cache.sync_dir.is_some(),
            devices,
        }
    }

    /// Build the summary from current state (no rescan).
    pub fn summary(&self) -> Summary {
        let today = Local::now().date_naive();
        let now = Utc::now();
        let sources = self
            .runtimes
            .iter()
            .map(|rt| {
                let buckets: Vec<&DailyBucket> = self
                    .all_buckets()
                    .into_iter()
                    .filter(|b| b.source == rt.id && b.date == today)
                    .collect();
                let mut tk = TokenBreakdown {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_creation: 0,
                    total: 0,
                };
                let mut cost: Option<f64> = None;
                let mut saved: Option<f64> = None;
                for b in &buckets {
                    tk.input += b.input;
                    tk.output += b.output;
                    tk.cache_read += b.cache_read;
                    tk.cache_creation += b.cache_creation;
                    if let Some(c) = b.cost_usd() {
                        *cost.get_or_insert(0.0) += c;
                    }
                    if let Some(sv) = b
                        .model
                        .as_deref()
                        .and_then(|m| crate::pricing::cache_savings_usd(m, b.cache_read))
                    {
                        *saved.get_or_insert(0.0) += sv;
                    }
                }
                tk.total = tk.input + tk.output + tk.cache_read + tk.cache_creation;
                let last7_totals: Vec<u64> = (0..7)
                    .rev()
                    .map(|days_ago| {
                        let d = today - chrono::Duration::days(days_ago);
                        self.all_buckets()
                            .into_iter()
                            .filter(|b| b.source == rt.id && b.date == d)
                            .map(|b| b.total())
                            .sum()
                    })
                    .collect();
                let rate_limit = match rt.id {
                    SourceId::ClaudeCode => match &self.cache.claude_cli_usage {
                        // Real /usage readout while BOTH its weekly and 5-hour
                        // session windows are still current; once either rolled
                        // over the reading is a previous period's, so fall back
                        // to the estimate instead.
                        Some((_, rl))
                            if crate::sources::claude_usage::reading_current(rl, now) =>
                        {
                            rl.clone()
                        }
                        _ => aggregate::claude_window_estimate(&self.cache.recent_events, now),
                    },
                    SourceId::Codex => {
                        // Live plan usage from `codex app-server` — matches the
                        // ChatGPT panel. The old local log snapshot is the
                        // source of the stale/0% reading we're replacing, so we
                        // no longer fall back to it: real number or nothing.
                        match &self.cache.codex_appserver_usage {
                            Some((_, rl @ RateLimitStatus::Measured { .. })) => rl.clone(),
                            _ => RateLimitStatus::Unavailable,
                        }
                    }
                };
                let account = match rt.id {
                    SourceId::ClaudeCode => self.claude_account.clone(),
                    SourceId::Codex => self.codex_account.clone(),
                };
                let auth = match rt.id {
                    // Codex: a definitive file check (no auth.json → signed out).
                    SourceId::Codex => {
                        if crate::sources::codex_usage::logged_in() {
                            crate::model::AuthState::Ok
                        } else {
                            crate::model::AuthState::LoggedOut
                        }
                    }
                    // Claude keeps its token in the macOS keychain, which we
                    // won't read. Infer instead: a cached /usage whose window
                    // already reset means Claude stopped refreshing it —
                    // usually a lapsed login. No cached reading → don't nag.
                    SourceId::ClaudeCode => match &self.cache.claude_cli_usage {
                        Some((_, rl))
                            if crate::sources::claude_usage::cli_current(rl, now) =>
                        {
                            crate::model::AuthState::Ok
                        }
                        Some((_, RateLimitStatus::Cli { .. })) => {
                            crate::model::AuthState::Stale
                        }
                        _ => crate::model::AuthState::Ok,
                    },
                };
                let (limits_origin, limits_as_of) = match (&rate_limit, rt.id) {
                    (RateLimitStatus::Cli { .. }, _) => (Some("usage"), self.cache.claude_usage_as_of),
                    (RateLimitStatus::Estimated { .. }, _) => (Some("estimate"), None),
                    (RateLimitStatus::Measured { .. }, SourceId::Codex) => {
                        (Some("live"), self.cache.codex_usage_as_of)
                    }
                    (RateLimitStatus::Measured { .. }, _) => (Some("live"), None),
                    (RateLimitStatus::Unavailable, _) => (None, None),
                };
                SourceSummary {
                    id: rt.id,
                    display_name: rt.display_name.to_string(),
                    health: rt.source.health(),
                    today_tokens: tk,
                    today_cost_usd: cost,
                    today_cache_saved_usd: saved,
                    rate_limit,
                    last7_totals,
                    account,
                    auth,
                    pace: Vec::new(),
                    limits_origin,
                    limits_as_of,
                    cache_timers: match rt.id {
                        SourceId::ClaudeCode => {
                            aggregate::cache_timers(&self.cache.recent_events, now)
                        }
                        SourceId::Codex => Vec::new(),
                    },
                }
            })
            .collect();
        let mut summary = Summary {
            generated_at: now,
            sources,
        };
        self.fill_pace(&mut summary, now);
        summary
    }

    /// Attach each source's plan-window forecast (no recording — read-only).
    fn fill_pace(&self, summary: &mut Summary, now: chrono::DateTime<Utc>) {
        for s in &mut summary.sources {
            s.pace = crate::pace::windows(s.id.as_str(), &s.rate_limit, now)
                .iter()
                .map(|w| self.pace.compute(w, now))
                .collect();
        }
    }

    /// Plan-limit history grouped into windows (dashboard 한도 기록).
    pub fn quota_series(&self) -> Vec<crate::quota::QuotaSeries> {
        crate::quota::series(&self.cache.quota_history, Utc::now())
    }

    /// Reset / run-out notifications queued by the last refresh.
    pub fn pace_notifications(&mut self) -> Vec<(String, String)> {
        self.pace.take_notifications()
    }

    pub fn dashboard(&self, range: &str, scope: &str) -> DashboardData {
        let today = Local::now().date_naive();
        let start = aggregate::range_start(range, today).unwrap_or(today);

        // Buckets to aggregate: this device always; other devices' synced
        // files too when scope == "all". Cloned into an owned list so local
        // (refs) and remote (owned) can be merged uniformly.
        let mut buckets: Vec<DailyBucket> = self.all_buckets().into_iter().cloned().collect();
        let mut devices: Vec<DeviceRangeUsage> = Vec::new();
        if scope == "all" {
            let current_id = hostname();
            devices.push(device_range_usage(&buckets, &current_id, true, Utc::now(), start));
            if let Some(dir) = &self.cache.sync_dir {
                for df in crate::devicesync::read_all(std::path::Path::new(dir)) {
                    if df.device_id == current_id {
                        continue; // our own file — local buckets already cover it.
                    }
                    devices.push(device_range_usage(
                        &df.daily,
                        &df.hostname,
                        false,
                        df.updated_at,
                        start,
                    ));
                    buckets.extend(df.daily.iter().cloned());
                }
            }
            devices.sort_by(|a, b| b.tokens.total.cmp(&a.tokens.total));
        } else if scope != "local" && scope != hostname() {
            // A specific other host: aggregate only that device's synced file.
            buckets = self
                .cache
                .sync_dir
                .as_ref()
                .and_then(|dir| {
                    crate::devicesync::read_all(std::path::Path::new(dir))
                        .into_iter()
                        .find(|df| df.device_id == scope)
                        .map(|df| df.daily)
                })
                .unwrap_or_default();
        }

        let mut rows: Vec<DashboardRow> = Vec::new();
        for b in &buckets {
            if b.date < start {
                continue;
            }
            let Some(period) = aggregate::period_key(range, b.date) else {
                continue;
            };
            let found = rows.iter_mut().find(|r| {
                r.period == period && r.source == b.source && r.model == b.model
            });
            match found {
                Some(row) => {
                    row.tokens.input += b.input;
                    row.tokens.output += b.output;
                    row.tokens.cache_read += b.cache_read;
                    row.tokens.cache_creation += b.cache_creation;
                    row.tokens.total += b.total();
                    if let Some(c) = b.cost_usd() {
                        *row.cost_usd.get_or_insert(0.0) += c;
                    }
                }
                None => rows.push(DashboardRow {
                    period,
                    source: b.source,
                    model: b.model.clone(),
                    tokens: TokenBreakdown {
                        input: b.input,
                        output: b.output,
                        cache_read: b.cache_read,
                        cache_creation: b.cache_creation,
                        total: b.total(),
                    },
                    cost_usd: b.cost_usd(),
                }),
            }
        }
        rows.sort_by(|a, b| a.period.cmp(&b.period));

        // Per-project totals over the range (across sources). Buckets with no
        // project (pre-project data) fold into "(기타)".
        let mut by_project: HashMap<String, ProjectUsage> = HashMap::new();
        for b in &buckets {
            if b.date < start {
                continue;
            }
            let name = b.project.clone().unwrap_or_else(|| "(미분류)".to_string());
            let pu = by_project.entry(name.clone()).or_insert_with(|| ProjectUsage {
                project: name,
                tokens: TokenBreakdown {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_creation: 0,
                    total: 0,
                },
                cost_usd: None,
                claude_tokens: 0,
                codex_tokens: 0,
            });
            pu.tokens.input += b.input;
            pu.tokens.output += b.output;
            pu.tokens.cache_read += b.cache_read;
            pu.tokens.cache_creation += b.cache_creation;
            pu.tokens.total += b.total();
            match b.source {
                SourceId::ClaudeCode => pu.claude_tokens += b.total(),
                SourceId::Codex => pu.codex_tokens += b.total(),
            }
            if let Some(c) = b.cost_usd() {
                *pu.cost_usd.get_or_insert(0.0) += c;
            }
        }
        let mut projects: Vec<ProjectUsage> = by_project.into_values().collect();
        projects.sort_by(|a, b| b.tokens.total.cmp(&a.tokens.total));

        // This calendar month + linear month-end projection (scope-aware).
        let (y, mo) = (today.year(), today.month());
        let days_in_month = days_in_month(y, mo);
        let days_elapsed = today.day().max(1);
        let mut m_tokens: u64 = 0;
        let mut m_cost: Option<f64> = None;
        for b in &buckets {
            if b.date.year() == y && b.date.month() == mo {
                m_tokens += b.total();
                if let Some(c) = b.cost_usd() {
                    *m_cost.get_or_insert(0.0) += c;
                }
            }
        }
        let scale = days_in_month as f64 / days_elapsed as f64;
        let month = MonthUsage {
            tokens: m_tokens,
            cost_usd: m_cost,
            projected_tokens: (m_tokens as f64 * scale) as u64,
            projected_cost_usd: m_cost.map(|c| c * scale),
            days_elapsed,
            days_in_month,
            budget_tokens: self.cache.monthly_budget_tokens,
        };

        DashboardData {
            range: range.to_string(),
            rows,
            timezone_note: format!(
                "'오늘' 경계는 시스템 로컬 타임존({}) 자정 기준 — UTC 기준 도구와 다를 수 있음",
                Local::now().format("%Z")
            ),
            devices,
            projects,
            month,
            weeks: aggregate::week_compare(buckets.iter(), today),
        }
    }

    fn all_buckets(&self) -> Vec<&DailyBucket> {
        self.cache
            .daily_claude
            .iter()
            .chain(self.cache.daily_codex.iter())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HeatmapCell {
    /// 0 = 월요일 … 6 = 일요일 (local tz).
    pub weekday: u8,
    pub hour: u8,
    pub total: u64,
}

/// One row of the "어디에 썼나" breakdown.
#[derive(Debug, Clone, Serialize)]
pub struct BreakdownRow {
    pub source: SourceId,
    pub name: String,
    pub requests: u64,
    pub tokens: u64,
    pub cost_usd: Option<f64>,
    /// Share of the source's cost over the range (tokens when no cost).
    pub share: f64,
}

/// Codex turn latency for one (model, effort).
#[derive(Debug, Clone, Serialize)]
pub struct TimingRow {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub turns: u64,
    pub median_ms: u64,
    pub p90_ms: u64,
    pub median_ttft_ms: Option<u64>,
}

/// Where the tokens went over the last `days` (this device): per subagent,
/// skill, plugin, MCP server/tool, effort and speed, plus Codex turn timing.
#[derive(Debug, Clone, Serialize)]
pub struct Breakdown {
    pub days: i64,
    /// kind → rows, highest cost first. Kinds as in `AttributionBucket`.
    pub kinds: std::collections::BTreeMap<String, Vec<BreakdownRow>>,
    pub timings: Vec<TimingRow>,
}

/// Waste-pattern insights over the session-detail window (this device).
#[derive(Debug, Clone, Serialize)]
pub struct Insights {
    pub days: i64,
    pub requests: u64,
    /// Average context re-read per request.
    pub avg_context: u64,
    /// Requests with a context ≥ `big_context_threshold`, and their share of
    /// all tokens (cost proxy that works for unpriced models too).
    pub big_requests: u64,
    pub big_token_share: f64,
    pub big_context_threshold: u64,
    /// Pauses (> `idle_gap_minutes`) after which a large context was written
    /// to the cache again, and what that cost over reading it.
    pub idle_rebuilds: u64,
    pub idle_rebuild_extra_usd: Option<f64>,
    pub idle_gap_minutes: i64,
    /// Sessions worth a look, worst first.
    pub sessions: Vec<SessionInsight>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInsight {
    pub session_id: String,
    pub source: SourceId,
    pub project: Option<String>,
    pub model: Option<String>,
    pub requests: u64,
    pub avg_context: u64,
    pub max_context: u64,
    pub idle_rebuilds: u64,
    pub idle_rebuild_extra_usd: Option<f64>,
    pub cost_usd: Option<f64>,
    pub last_at: chrono::DateTime<Utc>,
    /// "compact" (lives in a huge context) / "new_session" (resumed after
    /// pauses and re-paid the cache).
    pub advice: Vec<String>,
}

/// One session's usage for a day — the "가장 비싼 세션" list. Local only.
#[derive(Debug, Clone, Serialize)]
pub struct SessionUsage {
    pub session_id: String,
    pub source: SourceId,
    pub project: Option<String>,
    /// Model with the most tokens in this session.
    pub model: Option<String>,
    /// Distinct models used (>1 = main + subagent/haiku slices).
    pub model_count: usize,
    /// Distinct projects (repos) the session worked in; `project` is the one
    /// with the most tokens.
    pub project_count: usize,
    pub tokens: TokenBreakdown,
    pub cost_usd: Option<f64>,
    pub first_at: chrono::DateTime<Utc>,
    pub last_at: chrono::DateTime<Utc>,
}

impl Engine {
    /// Weekday×hour token totals over the whole backfill window. `source`
    /// narrows to one tool ("claude_code" | "codex"); anything else = both.
    pub fn heatmap(&self, source: Option<&str>) -> Vec<HeatmapCell> {
        use chrono::Datelike;
        let mut grid = [[0u64; 24]; 7];
        let only = match source {
            Some("claude_code") => Some(SourceId::ClaudeCode),
            Some("codex") => Some(SourceId::Codex),
            _ => None,
        };
        for b in self
            .cache
            .hourly_claude
            .iter()
            .chain(self.cache.hourly_codex.iter())
            .filter(|b| only.map_or(true, |s| b.source == s))
        {
            let wd = b.date.weekday().num_days_from_monday() as usize;
            grid[wd][b.hour as usize] += b.total;
        }
        let mut cells = Vec::with_capacity(7 * 24);
        for (wd, row) in grid.iter().enumerate() {
            for (h, total) in row.iter().enumerate() {
                cells.push(HeatmapCell {
                    weekday: wd as u8,
                    hour: h as u8,
                    total: *total,
                });
            }
        }
        cells
    }

    /// Most expensive sessions of one local day (this device only — synced
    /// files carry daily totals, not sessions). Model slices of a session fold
    /// into one row whose `model` is the slice with the most tokens. Ranked by
    /// API-equivalent cost, unpriced sessions by tokens after the priced ones.
    pub fn sessions(&self, date: NaiveDate, limit: usize) -> Vec<SessionUsage> {
        let mut by_session: HashMap<(SourceId, String), SessionUsage> = HashMap::new();
        // Per session: tokens by model and by project → the dominant of each.
        type Split = HashMap<Option<String>, u64>;
        let mut splits: HashMap<(SourceId, String), (Split, Split)> = HashMap::new();
        for b in self
            .cache
            .sessions_claude
            .iter()
            .chain(self.cache.sessions_codex.iter())
            .filter(|b| b.date == date)
        {
            let key = (b.source, b.session_id.clone());
            let su = by_session.entry(key.clone()).or_insert_with(|| SessionUsage {
                session_id: b.session_id.clone(),
                source: b.source,
                project: None,
                model: None,
                model_count: 0,
                project_count: 0,
                tokens: TokenBreakdown {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_creation: 0,
                    total: 0,
                },
                cost_usd: None,
                first_at: b.first_at,
                last_at: b.last_at,
            });
            su.tokens.input += b.input;
            su.tokens.output += b.output;
            su.tokens.cache_read += b.cache_read;
            su.tokens.cache_creation += b.cache_creation;
            su.tokens.total += b.total();
            if let Some(c) = b.cost_usd() {
                *su.cost_usd.get_or_insert(0.0) += c;
            }
            su.first_at = su.first_at.min(b.first_at);
            su.last_at = su.last_at.max(b.last_at);
            let (models, projects) = splits.entry(key).or_default();
            *models.entry(b.model.clone()).or_default() += b.total();
            *projects.entry(b.project.clone()).or_default() += b.total();
        }
        let dominant = |m: &Split| {
            m.iter()
                .filter(|(k, _)| k.is_some())
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .and_then(|(k, _)| k.clone())
        };
        for (key, su) in by_session.iter_mut() {
            if let Some((models, projects)) = splits.get(key) {
                su.model = dominant(models);
                su.model_count = models.len();
                su.project = dominant(projects);
                su.project_count = projects.keys().filter(|k| k.is_some()).count();
            }
        }
        let mut out: Vec<SessionUsage> = by_session.into_values().collect();
        out.sort_by(|a, b| match (a.cost_usd, b.cost_usd) {
            (Some(x), Some(y)) => y
                .partial_cmp(&x)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.tokens.total.cmp(&a.tokens.total)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.tokens.total.cmp(&a.tokens.total),
        });
        out.truncate(limit);
        out
    }

    /// Waste patterns over the last `days` (≤ the session-detail retention):
    /// big contexts and idle cache rebuilds, overall and per session.
    pub fn breakdown(&self, days: i64) -> Breakdown {
        let days = days.clamp(1, aggregate::ATTRIBUTION_DAYS);
        let from = Local::now().date_naive() - chrono::Duration::days(days - 1);
        let rows: Vec<&aggregate::AttributionBucket> = self
            .cache
            .attribution_claude
            .iter()
            .chain(self.cache.attribution_codex.iter())
            .filter(|b| b.date >= from)
            .collect();
        // Per-source denominators: the "agent" kind covers every request once.
        let mut src_cost: HashMap<SourceId, f64> = HashMap::new();
        let mut src_tokens: HashMap<SourceId, u64> = HashMap::new();
        for b in rows.iter().filter(|b| b.kind == "agent") {
            *src_cost.entry(b.source).or_default() += b.cost_usd().unwrap_or(0.0);
            *src_tokens.entry(b.source).or_default() += b.total();
        }
        let mut grouped: HashMap<(String, SourceId, String), (u64, u64, Option<f64>)> = HashMap::new();
        for b in &rows {
            let e = grouped
                .entry((b.kind.clone(), b.source, b.name.clone()))
                .or_insert((0, 0, None));
            e.0 += b.requests;
            e.1 += b.total();
            if let Some(c) = b.cost_usd() {
                *e.2.get_or_insert(0.0) += c;
            }
        }
        let mut kinds: std::collections::BTreeMap<String, Vec<BreakdownRow>> = Default::default();
        for ((kind, source, name), (requests, tokens, cost)) in grouped {
            let total_cost = src_cost.get(&source).copied().unwrap_or(0.0);
            let share = match cost {
                Some(c) if total_cost > 0.0 => c / total_cost,
                _ => tokens as f64 / src_tokens.get(&source).copied().unwrap_or(0).max(1) as f64,
            };
            kinds.entry(kind).or_default().push(BreakdownRow {
                source,
                name,
                requests,
                tokens,
                cost_usd: cost,
                share,
            });
        }
        for list in kinds.values_mut() {
            list.sort_by(|a, b| {
                b.cost_usd
                    .unwrap_or(0.0)
                    .total_cmp(&a.cost_usd.unwrap_or(0.0))
                    .then(b.tokens.cmp(&a.tokens))
            });
        }
        let cutoff = Utc::now() - chrono::Duration::days(days);
        let mut by_turn: HashMap<(Option<String>, Option<String>), (Vec<u64>, Vec<u64>)> =
            HashMap::new();
        for t in self.cache.turn_timings.iter().filter(|t| t.at >= cutoff) {
            let e = by_turn.entry((t.model.clone(), t.effort.clone())).or_default();
            e.0.push(t.duration_ms);
            if let Some(f) = t.ttft_ms {
                e.1.push(f);
            }
        }
        let pct = |v: &mut Vec<u64>, q: f64| -> u64 {
            v.sort_unstable();
            v[((v.len() - 1) as f64 * q).round() as usize]
        };
        let mut timings: Vec<TimingRow> = by_turn
            .into_iter()
            .filter(|(_, (d, _))| !d.is_empty())
            .map(|((model, effort), (mut d, mut f))| TimingRow {
                model,
                effort,
                turns: d.len() as u64,
                median_ms: pct(&mut d, 0.5),
                p90_ms: pct(&mut d, 0.9),
                median_ttft_ms: (!f.is_empty()).then(|| pct(&mut f, 0.5)),
            })
            .collect();
        timings.sort_by(|a, b| b.turns.cmp(&a.turns));
        Breakdown { days, kinds, timings }
    }

    pub fn insights(&self, days: i64) -> Insights {
        use crate::aggregate::{BIG_CONTEXT_TOKENS, IDLE_REBUILD_MIN_GAP, SESSION_RETENTION_DAYS};
        let days = days.clamp(1, SESSION_RETENTION_DAYS);
        let from = Local::now().date_naive() - chrono::Duration::days(days - 1);
        let buckets: Vec<&crate::aggregate::SessionBucket> = self
            .cache
            .sessions_claude
            .iter()
            .chain(self.cache.sessions_codex.iter())
            .filter(|b| b.date >= from)
            .collect();

        let requests: u64 = buckets.iter().map(|b| b.requests).sum();
        let ctx: u64 = buckets.iter().map(|b| b.context_tokens()).sum();
        let total: u64 = buckets.iter().map(|b| b.total()).sum();
        let big_requests: u64 = buckets.iter().map(|b| b.big_requests).sum();
        let big_tokens: u64 = buckets.iter().map(|b| b.big_tokens).sum();
        let idle_rebuilds: u64 = buckets.iter().map(|b| b.idle_rebuilds).sum();
        let mut idle_extra: Option<f64> = None;
        for b in &buckets {
            if b.idle_rebuilds > 0 {
                if let Some(x) = b.idle_rebuild_extra_usd() {
                    *idle_extra.get_or_insert(0.0) += x;
                }
            }
        }

        // Per session (folding days, models and projects).
        #[derive(Default)]
        struct Acc {
            requests: u64,
            ctx: u64,
            max: u64,
            rebuilds: u64,
            extra: Option<f64>,
            cost: Option<f64>,
            last: Option<chrono::DateTime<Utc>>,
            models: HashMap<Option<String>, u64>,
            projects: HashMap<Option<String>, u64>,
        }
        let mut per: HashMap<(SourceId, String), Acc> = HashMap::new();
        for b in &buckets {
            let a = per.entry((b.source, b.session_id.clone())).or_default();
            a.requests += b.requests;
            a.ctx += b.context_tokens();
            a.max = a.max.max(b.ctx_max);
            a.rebuilds += b.idle_rebuilds;
            if b.idle_rebuilds > 0 {
                if let Some(x) = b.idle_rebuild_extra_usd() {
                    *a.extra.get_or_insert(0.0) += x;
                }
            }
            if let Some(c) = b.cost_usd() {
                *a.cost.get_or_insert(0.0) += c;
            }
            a.last = Some(a.last.map_or(b.last_at, |l| l.max(b.last_at)));
            *a.models.entry(b.model.clone()).or_default() += b.total();
            *a.projects.entry(b.project.clone()).or_default() += b.total();
        }
        let dominant = |m: &HashMap<Option<String>, u64>| {
            m.iter()
                .filter(|(k, _)| k.is_some())
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .and_then(|(k, _)| k.clone())
        };
        let mut sessions: Vec<SessionInsight> = per
            .into_iter()
            .filter(|(_, a)| a.requests >= 10)
            .filter_map(|((source, session_id), a)| {
                let avg = a.ctx / a.requests.max(1);
                let mut advice = Vec::new();
                if avg >= BIG_CONTEXT_TOKENS {
                    advice.push("compact".to_string());
                }
                if a.rebuilds >= 1 {
                    advice.push("new_session".to_string());
                }
                (!advice.is_empty()).then(|| SessionInsight {
                    session_id,
                    source,
                    project: dominant(&a.projects),
                    model: dominant(&a.models),
                    requests: a.requests,
                    avg_context: avg,
                    max_context: a.max,
                    idle_rebuilds: a.rebuilds,
                    idle_rebuild_extra_usd: a.extra,
                    cost_usd: a.cost,
                    last_at: a.last.unwrap_or_else(Utc::now),
                    advice,
                })
            })
            .collect();
        // Worst first: what the session cost, then how big it ran.
        sessions.sort_by(|a, b| {
            b.cost_usd
                .unwrap_or(0.0)
                .partial_cmp(&a.cost_usd.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.avg_context.cmp(&a.avg_context))
        });
        sessions.truncate(5);

        Insights {
            days,
            requests,
            avg_context: ctx / requests.max(1),
            big_requests,
            big_token_share: if total > 0 { big_tokens as f64 / total as f64 } else { 0.0 },
            big_context_threshold: BIG_CONTEXT_TOKENS,
            idle_rebuilds,
            idle_rebuild_extra_usd: idle_extra,
            idle_gap_minutes: IDLE_REBUILD_MIN_GAP,
            sessions,
        }
    }

    /// Export the current range's aggregate rows to ~/Downloads.
    /// Returns the written file path.
    pub fn export(&self, range: &str, format: &str) -> Result<String, String> {
        let data = self.dashboard(range, "local");
        let today = Local::now().format("%Y%m%d-%H%M%S");
        let dir = dirs::download_dir().ok_or("다운로드 폴더를 찾을 수 없음")?;
        let ext = if format == "csv" { "csv" } else { "json" };
        let path = dir.join(format!("meterly-{range}-{today}.{ext}"));
        let body = if format == "csv" {
            let mut out = String::from(
                "period,source,model,input,output,cache_read,cache_creation,total,cost_usd\n",
            );
            for r in &data.rows {
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{}\n",
                    r.period,
                    r.source.as_str(),
                    r.model.as_deref().unwrap_or("unknown"),
                    r.tokens.input,
                    r.tokens.output,
                    r.tokens.cache_read,
                    r.tokens.cache_creation,
                    r.tokens.total,
                    r.cost_usd.map_or(String::from(""), |c| format!("{c:.4}")),
                ));
            }
            out
        } else {
            serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?
        };
        std::fs::write(&path, body).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }
}

/// Default plan-usage thresholds that trigger a notification, ascending.
pub const DEFAULT_LIMIT_THRESHOLDS: [u8; 4] = [30, 50, 70, 90];

/// Sanitize user-provided thresholds: clamp to 1..=100, sort, dedup. Empty
/// input falls back to the defaults (there must always be something to alert).
pub fn normalize_thresholds(raw: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = raw.iter().copied().filter(|t| (1..=100).contains(t)).collect();
    v.sort_unstable();
    v.dedup();
    if v.is_empty() {
        DEFAULT_LIMIT_THRESHOLDS.to_vec()
    } else {
        v
    }
}

/// Highest threshold `percent` newly crosses given the highest already
/// notified for this window (`prior_max`). Returns `None` when nothing new
/// crossed — so climbing within a band (e.g. 72→75%) stays silent.
fn threshold_crossing(prior_max: u8, percent: f64, thresholds: &[u8]) -> Option<u8> {
    let crossed = thresholds
        .iter()
        .rev()
        .copied()
        .find(|t| percent >= *t as f64)?;
    (crossed > prior_max).then_some(crossed)
}

/// One limit gauge to watch for threshold crossings.
struct Gauge {
    /// Stable per-window key (source + window) for dedup.
    key: String,
    /// Human window label (세션 / 주간 / 주간·Fable).
    label: String,
    percent: f64,
    /// Changes when the window resets → re-arms the alert.
    reset_id: String,
    /// Human reset time for the notification body, if known.
    reset_hint: Option<String>,
}

/// Flatten a source's rate limit into the gauges to watch: every plan window
/// (Claude session + weekly, Codex primary + weekly). The reset id is the
/// reset instant rounded to 30 min, so the same reset printed as ISO or as
/// `/usage` text doesn't re-arm the alerts.
fn gauges(s: &SourceSummary) -> Vec<Gauge> {
    let now = Utc::now();
    crate::pace::windows(s.id.as_str(), &s.rate_limit, now)
        .into_iter()
        .map(|w| Gauge {
            reset_id: crate::pace::period_id(w.resets_at)
                .map(|p| p.to_string())
                .unwrap_or_default(),
            reset_hint: w
                .resets_at
                .map(|r| r.with_timezone(&Local).format("%m/%d %H:%M").to_string()),
            key: w.key,
            label: w.label,
            percent: w.used_percent,
        })
        .collect()
}

impl Engine {
    /// (title, body) for every gauge that just crossed a threshold not yet
    /// notified for its current window. Each window notifies once per threshold
    /// per reset period; it re-arms when the window rolls over.
    pub fn limit_notification(&mut self, summary: &Summary) -> Vec<(String, String)> {
        let thresholds = self
            .cache
            .alert_thresholds
            .as_deref()
            .map(normalize_thresholds)
            .unwrap_or_else(|| DEFAULT_LIMIT_THRESHOLDS.to_vec());
        let mut out = Vec::new();
        for s in &summary.sources {
            for g in gauges(s) {
                let entry = self
                    .alert_state
                    .entry(g.key.clone())
                    .or_insert_with(|| (g.reset_id.clone(), 0));
                // Window rolled over → forget past notifications for it.
                if entry.0 != g.reset_id {
                    *entry = (g.reset_id.clone(), 0);
                }
                let Some(crossed) = threshold_crossing(entry.1, g.percent, &thresholds) else {
                    continue;
                };
                entry.1 = crossed;
                let body = match &g.reset_hint {
                    Some(r) => format!("{crossed}% 임계값을 넘었습니다 · 리셋 {r}"),
                    None => format!("{crossed}% 임계값을 넘었습니다"),
                };
                out.push((
                    format!("{} · {} {:.0}%", s.display_name, g.label, g.percent),
                    body,
                ));
            }
        }
        out
    }
}

/// Body of the weekly report for the week before `monday` (Mon–Sun), or
/// `None` when that week had no usage. Includes per-source tokens, cost,
/// week-over-week delta, and the top project.
fn weekly_report_body(buckets: &[&DailyBucket], monday: NaiveDate) -> Option<String> {
    let last_start = monday - chrono::Duration::days(7);
    let prev_start = monday - chrono::Duration::days(14);
    let mut last_claude: u64 = 0;
    let mut last_codex: u64 = 0;
    let mut last_cost: f64 = 0.0;
    let mut have_cost = false;
    let mut prev_total: u64 = 0;
    let mut by_project: HashMap<String, u64> = HashMap::new();
    for b in buckets {
        if b.date >= last_start && b.date < monday {
            match b.source {
                SourceId::ClaudeCode => last_claude += b.total(),
                SourceId::Codex => last_codex += b.total(),
            }
            if let Some(c) = b.cost_usd() {
                last_cost += c;
                have_cost = true;
            }
            *by_project
                .entry(b.project.clone().unwrap_or_else(|| "(미분류)".into()))
                .or_insert(0) += b.total();
        } else if b.date >= prev_start && b.date < last_start {
            prev_total += b.total();
        }
    }
    let last_total = last_claude + last_codex;
    if last_total == 0 {
        return None;
    }
    let mut body = format!(
        "지난주 Claude {} · Codex {} tok",
        format_tokens(last_claude),
        format_tokens(last_codex)
    );
    if have_cost {
        body.push_str(&format!(" · API 환산 ${last_cost:.1}"));
    }
    if prev_total > 0 {
        let pct = (last_total as f64 - prev_total as f64) / prev_total as f64 * 100.0;
        body.push_str(&format!(
            " · 전주 대비 {}{:.0}%",
            if pct >= 0.0 { "+" } else { "" },
            pct
        ));
    }
    if let Some((name, _)) = by_project.into_iter().max_by_key(|(_, v)| *v) {
        body.push_str(&format!(" · 최다 프로젝트 {name}"));
    }
    Some(body)
}

impl Engine {
    /// Weekly usage report, once per week: fires on the first refresh on/after
    /// each Monday, summarizing the previous Mon–Sun. Dedup persisted.
    pub fn weekly_report_notification(&mut self) -> Option<(String, String)> {
        let today = Local::now().date_naive();
        let monday =
            today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
        if self.cache.last_weekly_report == Some(monday) {
            return None;
        }
        // Mark first (and persist now — refresh already saved before this
        // runs) so a usage-free week doesn't recheck and a quick quit doesn't
        // re-send next launch.
        self.cache.last_weekly_report = Some(monday);
        self.save_cache_best_effort();
        let buckets = self.all_buckets();
        let body = weekly_report_body(&buckets, monday)?;
        crate::logging::info(&format!("weekly report: {body}"));
        Some(("주간 사용 리포트".into(), body))
    }
}

/// Tray title token formatter ("12.3M" style — mirrors format.ts).
pub fn format_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}K", n as f64 / 1_000.0),
        1_000_000..=999_999_999 => format!("{:.1}M", n as f64 / 1_000_000.0),
        _ => format!("{:.1}B", n as f64 / 1_000_000_000.0),
    }
}

/// Refresh once and push results to the UI + tray. Runs on a worker thread.
/// Set the tray title to the current rotation state (empty states = icon mode,
/// no title). Windows has no tray title, so it goes to the hover tooltip.
fn apply_tray_title(app: &AppHandle, info: &TrayInfo) {
    let title: Option<String> = if info.states.is_empty() {
        None
    } else {
        Some(info.states[info.idx % info.states.len()].clone())
    };
    // Every NSStatusItem mutation — and the drop of the `TrayIcon` handle that
    // `tray_by_id` clones, which can uninstall the old platform item — must run
    // on the main thread. This is called from the scheduler's watch loop; doing
    // it there tripped BoardServices' `assertBarrierOnQueue` on macOS Tahoe and
    // killed the app with SIGTRAP (DiagnosticReports 2026-09-18 22:15 / 22:22).
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        // A panic here is on the main thread, where tao re-raises it and the
        // app exits — skip one tray refresh instead (the hook logs it).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply_tray_title_on_main(&app, title)
        }));
    });
}

/// Main-thread half of [`apply_tray_title`]: look the tray up and mutate it.
/// The `TrayIcon` handle stays inside this frame so it is also dropped here.
fn apply_tray_title_on_main(app: &AppHandle, title: Option<String>) {
    let Some(tray) = app.tray_by_id("main-tray") else {
        return;
    };
    let tooltip = match &title {
        Some(t) => format!("{} — 오늘 {t}", crate::APP_LABEL),
        None => crate::APP_LABEL.to_string(),
    };

    // macOS: render the value as a FIXED-size template image instead of a text
    // title, so the menu-bar item keeps a constant width as the number changes
    // (a text title reflows on every value change). The full label lives in the
    // tooltip.
    #[cfg(target_os = "macos")]
    {
        match &title {
            Some(t) => {
                if let Some((rgba, w, h)) =
                    crate::traynum::render_macos_template(crate::traynum::value_token(t))
                {
                    let img = tauri::image::Image::new_owned(rgba, w, h);
                    let _ = tray.set_icon(Some(img));
                    let _ = tray.set_icon_as_template(true);
                }
            }
            // Icon mode: restore the colored app glyph.
            None => {
                if let Some(icon) = app.default_window_icon() {
                    let _ = tray.set_icon(Some(icon.clone()));
                }
                let _ = tray.set_icon_as_template(false);
            }
        }
        // `None` leaves the "–" placeholder title in place on macOS Tahoe (the
        // status button keeps its last string); an empty string really clears it.
        let _ = tray.set_title(Some(""));
        let _ = tray.set_tooltip(Some(tooltip));
    }

    // Windows has no tray title: render the value as the icon bitmap, and put
    // the full label in the hover tooltip.
    #[cfg(target_os = "windows")]
    {
        match &title {
            Some(t) => {
                if let Some((rgba, w, h)) =
                    crate::traynum::render(crate::traynum::value_token(t), 8)
                {
                    let img = tauri::image::Image::new_owned(rgba, w, h);
                    let _ = tray.set_icon(Some(img));
                    let _ = tray.set_icon_as_template(false);
                }
            }
            // Icon mode: restore the app glyph.
            None => {
                if let Some(icon) = app.default_window_icon() {
                    let _ = tray.set_icon(Some(icon.clone()));
                }
            }
        }
        let _ = tray.set_tooltip(Some(tooltip));
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = title; // only the tooltip carries the value here
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

pub fn refresh_and_publish(app: &AppHandle) -> Option<Summary> {
    use tauri_plugin_notification::NotificationExt;
    let state = app.state::<AppState>();
    let (summary, notifications) = {
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        let summary = engine.refresh();
        // Alerts on by default; the Settings toggle silences both kinds.
        // Always drain the pace queue (so a muted period doesn't flush later).
        let pace_notes = engine.pace_notifications();
        let mut notifications = if engine.cache.alerts_enabled.unwrap_or(true) {
            let mut n = engine.limit_notification(&summary);
            n.extend(pace_notes);
            n
        } else {
            Vec::new()
        };
        if engine.cache.alerts_enabled.unwrap_or(true) {
            if let Some(report) = engine.weekly_report_notification() {
                notifications.push(report);
            }
        }
        (summary, notifications)
    };
    for (title, body) in notifications {
        let _ = app
            .notification()
            .builder()
            .title(title)
            .body(body)
            .show();
    }
    publish_tray_and_emit(app, &summary);
    org_report_tick(app);
    Some(summary)
}

/// Rebuild the tray rotation from a summary and emit `usage-updated`. Shared by
/// the full refresh and the lightweight `republish`; does NOT rescan.
fn publish_tray_and_emit(app: &AppHandle, summary: &Summary) {
    let state = app.state::<AppState>();
    let (display, devices) = {
        let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        (
            engine.cache.tray_display.clone().unwrap_or_default(),
            engine.get_devices(),
        )
    };
    // Build the tray rotation states. Non-icon modes cycle tokens & cost; with
    // 2+ synced devices each also splits into 이 기기 / 전체.
    let this_tokens: u64 = summary.sources.iter().map(|s| s.today_tokens.total).sum();
    let this_cost: f64 = summary.sources.iter().filter_map(|s| s.today_cost_usd).sum();
    let all_srcs = || devices.devices.iter().flat_map(|d| d.sources.iter());
    let all_tokens: u64 = all_srcs().map(|s| s.today_tokens.total).sum();
    let all_cost: f64 = all_srcs().filter_map(|s| s.today_cost_usd).sum();

    let states: Vec<String> = if display == "icon" {
        Vec::new()
    } else if devices.sync_enabled && devices.devices.len() >= 2 {
        vec![
            format!("이 기기 {}", format_tokens(this_tokens)),
            format!("전체 {}", format_tokens(all_tokens)),
            format!("이 기기 ${:.2}", this_cost),
            format!("전체 ${:.2}", all_cost),
        ]
    } else {
        vec![format_tokens(this_tokens), format!("${:.2}", this_cost)]
    };

    let snapshot = {
        let tr = app.state::<TrayRotation>();
        let mut info = tr.0.lock().unwrap_or_else(|e| e.into_inner());
        if info.idx >= states.len() {
            info.idx = 0;
        }
        info.states = states;
        info.clone()
    };
    apply_tray_title(app, &snapshot);

    let _ = app.emit("usage-updated", summary);
}

/// Send an org usage report NOW (no throttle check): build the payload under
/// the engine lock, POST without it, mark last_org_report on success. Returns
/// the number of rows sent. Also used by the Settings "지금 전송" button.
pub fn send_org_report(app: &AppHandle) -> Result<usize, String> {
    // One report at a time. The due check in `org_report_tick` runs outside
    // the engine lock, so a burst of refreshes at startup (initial scan + file
    // watcher) each saw "due" and posted the same snapshot three times
    // (2026-09-21 log). Later callers simply skip; the tick retries next cycle.
    static IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("이미 전송 중입니다".into());
    }
    let _reset = Reset;

    let state = app.state::<AppState>();
    let (cfg, batch) = {
        let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = crate::orgreport::resolve(&engine.cache)
            .ok_or("조직 리포팅이 설정되지 않았습니다")?;
        if !engine.cache.org_registered {
            return Err("먼저 등록하세요".into());
        }
        // Only the sources the user opted to share (None = all).
        let allowed = engine.cache.org_sources.clone();
        let source_ok = |b: &&DailyBucket| {
            allowed
                .as_ref()
                .map_or(true, |a| a.iter().any(|s| s == b.source.as_str()))
        };
        let this_id = hostname();
        let scope = engine.cache.org_scope.as_deref().unwrap_or("this");
        let selected = engine.cache.org_devices.clone().unwrap_or_default();
        let include_this = match scope {
            "all" => true,
            // "selected" with this device chosen, or an empty selection
            // (fall back to this device so we never send nothing).
            "selected" => selected.is_empty() || selected.iter().any(|d| d == &this_id),
            _ => true, // "this"
        };

        let mut reports: Vec<crate::orgreport::ReportEntry> = Vec::new();
        if include_this {
            let buckets: Vec<&DailyBucket> =
                engine.all_buckets().into_iter().filter(source_ok).collect();
            reports.push(crate::orgreport::ReportEntry {
                user_id: cfg.user_id.clone(),
                hostname: this_id.clone(),
                daily: crate::orgreport::merge_rows(&buckets),
            });
        }
        // Other synced devices (their published files) when the scope covers them.
        if scope == "all" || scope == "selected" {
            if let Some(dir) = engine.cache.sync_dir.clone() {
                for df in crate::devicesync::read_all(std::path::Path::new(&dir)) {
                    if df.device_id == this_id {
                        continue; // this device is already covered by live buckets
                    }
                    if scope == "selected" && !selected.iter().any(|d| d == &df.device_id) {
                        continue;
                    }
                    let buckets: Vec<&DailyBucket> =
                        df.daily.iter().filter(source_ok).collect();
                    reports.push(crate::orgreport::ReportEntry {
                        user_id: cfg.user_id.clone(),
                        hostname: df.hostname.clone(),
                        daily: crate::orgreport::merge_rows(&buckets),
                    });
                }
            }
        }
        let batch = crate::orgreport::BatchPayload { schema: 1, reports };
        (cfg, batch)
    };

    let rows: usize = batch.reports.iter().map(|r| r.daily.len()).sum();
    match crate::orgreport::report_batch(&cfg, &batch) {
        Ok(()) => {
            crate::logging::info(&format!(
                "org report: {} host(s), {} rows sent to {}",
                batch.reports.len(),
                rows,
                cfg.url
            ));
            let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
            engine.cache.last_org_report = Some(Utc::now());
            engine.cache.org_last_error = None; // succeeded → clear any prior notice
            engine.save_cache_best_effort();
            Ok(rows)
        }
        Err(err) => {
            crate::logging::warn(&format!("org report failed: {err}"));
            let msg = err.message();
            if err.is_unknown_user() {
                // The identifier isn't registered — retrying unchanged is
                // pointless. Drop out of the reporting state and record the
                // server's message so Settings can tell the user what to fix.
                let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
                engine.cache.org_registered = false;
                engine.cache.org_last_error = Some(msg.clone());
                engine.save_cache_best_effort();
            }
            // Other errors: last_org_report unchanged → the tick retries next cycle.
            Err(msg)
        }
    }
}

/// Org usage reporting tick: when configured + registered and the report
/// interval elapsed, send a snapshot.
fn org_report_tick(app: &AppHandle) {
    let due = {
        let state = app.state::<AppState>();
        let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        if crate::orgreport::resolve(&engine.cache).is_none() || !engine.cache.org_registered {
            return;
        }
        engine.cache.last_org_report.map_or(true, |at| {
            (Utc::now() - at).num_seconds() >= crate::orgreport::REPORT_INTERVAL_SECS
        })
    };
    if due {
        let _ = send_org_report(app); // outcome already logged
    }
}

/// Re-emit the current summary + rebuild the tray WITHOUT rescanning — for
/// display-only setting changes (tray mode, date format) that don't need fresh
/// data. Much cheaper than `refresh_and_publish` (no file scan, no CLI calls).
pub fn republish(app: &AppHandle) {
    let summary = {
        let state = app.state::<AppState>();
        let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.summary()
    };
    publish_tray_and_emit(app, &summary);
}

/// Change the tray display mode ("tokens"|"cost"|"icon"), persist, refresh.
pub fn set_tray_display(app: &AppHandle, mode: &str) {
    {
        let state = app.state::<AppState>();
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.cache.tray_display = Some(mode.to_string());
        let path = engine.cache_path.clone();
        let _ = cache::save(&path, &engine.cache);
    }
    // Display-only change → cheap republish (no rescan).
    let app = app.clone();
    std::thread::spawn(move || republish(&app));
}

/// Toggle plan-usage threshold notifications and persist.
pub fn set_alerts_enabled(app: &AppHandle, enabled: bool) {
    let state = app.state::<AppState>();
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.alerts_enabled = Some(enabled);
    let path = engine.cache_path.clone();
    let _ = cache::save(&path, &engine.cache);
}

/// Set the limit-gauge display mode ("used" | "remaining"), persist, then
/// republish so the open popover re-reads and re-renders.
pub fn set_percent_display(app: &AppHandle, mode: String) {
    {
        let state = app.state::<AppState>();
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.cache.percent_display = Some(mode);
        let path = engine.cache_path.clone();
        let _ = cache::save(&path, &engine.cache);
    }
    let app = app.clone();
    std::thread::spawn(move || republish(&app));
}

/// Set custom alert thresholds (empty = reset to defaults) and persist.
pub fn set_alert_thresholds(app: &AppHandle, thresholds: Vec<u8>) {
    let state = app.state::<AppState>();
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.alert_thresholds = if thresholds.is_empty() {
        None
    } else {
        Some(normalize_thresholds(&thresholds))
    };
    let path = engine.cache_path.clone();
    let _ = cache::save(&path, &engine.cache);
}

/// Set (or clear with `None`) the monthly token budget and persist.
pub fn set_monthly_budget(app: &AppHandle, tokens: Option<u64>) {
    let state = app.state::<AppState>();
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.monthly_budget_tokens = tokens;
    let path = engine.cache_path.clone();
    let _ = cache::save(&path, &engine.cache);
}

/// Set the date-format preference, persist, then refresh so open windows
/// (the popover) re-read it via the usage-updated event and re-render.
pub fn set_date_format(app: &AppHandle, format: String) {
    {
        let state = app.state::<AppState>();
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.cache.date_format = Some(format);
        let path = engine.cache_path.clone();
        let _ = cache::save(&path, &engine.cache);
    }
    // Display-only change → cheap republish (no rescan).
    let app = app.clone();
    std::thread::spawn(move || republish(&app));
}

/// Set (or clear with `None`) the multi-device sync folder, persist, then
/// refresh so this device's file is written and the combined view updates.
pub fn set_sync_dir(app: &AppHandle, dir: Option<String>) {
    {
        let state = app.state::<AppState>();
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.cache.sync_dir = dir;
        let path = engine.cache_path.clone();
        let _ = cache::save(&path, &engine.cache);
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let _ = refresh_and_publish(&app);
    });
}

/// Background polling loop (plain thread — scans are blocking file IO) plus a
/// filesystem watcher for near-instant refresh when logs change.
pub fn start(app: AppHandle) {
    let watch_app = app.clone();
    std::thread::spawn(move || watch_loop(watch_app));

    // Tray-title rotation: cycle 이 기기/전체 × 토큰/비용 every few seconds
    // (only when the last refresh produced more than one state to show).
    let rot_app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(TRAY_ROTATE_SECS));
        let snapshot = {
            let tr = rot_app.state::<TrayRotation>();
            let mut info = tr.0.lock().unwrap_or_else(|e| e.into_inner());
            if info.states.len() > 1 {
                info.idx = (info.idx + 1) % info.states.len();
            }
            info.clone()
        };
        if snapshot.states.len() > 1 {
            apply_tray_title(&rot_app, &snapshot);
        }
    });

    std::thread::spawn(move || loop {
        let _ = refresh_and_publish(&app);
        crate::logging::prune(); // roll off logs past the retention window
        std::thread::sleep(Duration::from_secs(REFRESH_INTERVAL_SECS));
    });
}

/// Watch the log roots (`~/.claude/projects`, `~/.codex`) and refresh once a
/// burst of writes settles — debounced by a quiet gap, but bounded so a long
/// streaming response still refreshes every few seconds. The 180s poll loop
/// remains as a backstop (and covers dirs that don't exist yet).
fn watch_loop(app: AppHandle) {
    use notify::{RecursiveMode, Watcher};
    use std::sync::mpsc::{channel, RecvTimeoutError};

    let (tx, rx) = channel();
    let mut watcher = match notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    }) {
        Ok(w) => w,
        Err(err) => {
            crate::logging::warn(&format!("file watcher unavailable ({err}); polling only"));
            return;
        }
    };

    let mut watched = 0u32;
    for entry in sources::registry() {
        // Watch the narrow log dirs when a source declares them, else the root.
        let targets: Vec<PathBuf> = if entry.watch_subdirs.is_empty() {
            vec![entry.root_path.clone()]
        } else {
            entry
                .watch_subdirs
                .iter()
                .map(|sub| entry.root_path.join(sub))
                .collect()
        };
        for target in targets {
            if watcher.watch(&target, RecursiveMode::Recursive).is_ok() {
                watched += 1;
            }
        }
    }
    if watched == 0 {
        return; // nothing to watch yet — the poll loop still refreshes.
    }

    let quiet = Duration::from_millis(800);
    let max = Duration::from_secs(5);
    loop {
        // Block until the first change of a burst.
        if rx.recv().is_err() {
            return; // watcher dropped.
        }
        // Coalesce: refresh after `quiet` idle, or `max` since the burst began.
        let start = std::time::Instant::now();
        loop {
            let remaining = max.checked_sub(start.elapsed()).unwrap_or_default();
            match rx.recv_timeout(quiet.min(remaining)) {
                Ok(_) => {
                    if start.elapsed() >= max {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let _ = refresh_and_publish(&app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::UsageWindow;
    use chrono::TimeZone;

    #[test]
    fn threshold_crossing_fires_highest_band_once() {
        let t = &DEFAULT_LIMIT_THRESHOLDS;
        // Nothing below 30%.
        assert_eq!(threshold_crossing(0, 0.0, t), None);
        assert_eq!(threshold_crossing(0, 29.9, t), None);
        // First crossing fires the highest band reached.
        assert_eq!(threshold_crossing(0, 30.0, t), Some(30));
        assert_eq!(threshold_crossing(0, 75.0, t), Some(70));
        // Climbing within/under the last band stays silent.
        assert_eq!(threshold_crossing(70, 71.0, t), None);
        assert_eq!(threshold_crossing(70, 89.9, t), None);
        // Crossing into a higher band fires again.
        assert_eq!(threshold_crossing(70, 92.0, t), Some(90));
        assert_eq!(threshold_crossing(90, 100.0, t), None);
        // Custom thresholds apply.
        assert_eq!(threshold_crossing(0, 55.0, &[50, 95]), Some(50));
        assert_eq!(threshold_crossing(50, 94.0, &[50, 95]), None);
    }

    #[test]
    fn weekly_report_summarizes_last_week_with_delta_and_top_project() {
        let mk = |date: NaiveDate, source: SourceId, project: &str, input: u64| DailyBucket {
            date,
            source,
            model: Some("claude-sonnet-5".into()),
            project: Some(project.into()),
            input,
            output: 0,
            cache_read: 0,
            cache_creation: 0,
        };
        let monday = NaiveDate::from_ymd_opt(2026, 7, 13).unwrap(); // a Monday
        let owned = vec![
            // Last week (7/6–7/12): claude 300 (meterly), codex 100 (bizcall).
            mk(NaiveDate::from_ymd_opt(2026, 7, 7).unwrap(), SourceId::ClaudeCode, "meterly", 300),
            mk(NaiveDate::from_ymd_opt(2026, 7, 9).unwrap(), SourceId::Codex, "bizcall", 100),
            // Previous week total 200 → +100% delta.
            mk(NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(), SourceId::ClaudeCode, "meterly", 200),
            // This week (after monday) must be excluded.
            mk(NaiveDate::from_ymd_opt(2026, 7, 14).unwrap(), SourceId::ClaudeCode, "meterly", 999),
        ];
        let refs: Vec<&DailyBucket> = owned.iter().collect();
        let body = weekly_report_body(&refs, monday).expect("report");
        assert!(body.contains("Claude 300"), "{body}");
        assert!(body.contains("Codex 100"), "{body}");
        assert!(body.contains("+100%"), "{body}");
        assert!(body.contains("최다 프로젝트 meterly"), "{body}");
        // Empty week → no report.
        assert!(weekly_report_body(&[], monday).is_none());
    }

    #[test]
    fn normalize_thresholds_sorts_dedups_clamps() {
        assert_eq!(normalize_thresholds(&[90, 30, 50, 30, 0]), vec![30, 50, 90]);
        // Empty / all-invalid falls back to the defaults.
        assert_eq!(normalize_thresholds(&[]), DEFAULT_LIMIT_THRESHOLDS.to_vec());
        assert_eq!(normalize_thresholds(&[0]), DEFAULT_LIMIT_THRESHOLDS.to_vec());
    }

    fn source(id: SourceId, rate_limit: RateLimitStatus) -> SourceSummary {
        SourceSummary {
            id,
            display_name: id.as_str().to_string(),
            health: SourceHealth::Ok,
            today_tokens: TokenBreakdown {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_creation: 0,
                total: 0,
            },
            today_cost_usd: None,
            today_cache_saved_usd: None,
            rate_limit,
            last7_totals: vec![],
            account: None,
            auth: crate::model::AuthState::Ok,
            pace: vec![],
            limits_origin: None,
            limits_as_of: None,
            cache_timers: Vec::new(),
        }
    }

    #[test]
    fn gauges_cover_claude_cli_and_codex_measured() {
        let claude = source(
            SourceId::ClaudeCode,
            RateLimitStatus::Cli {
                session_percent: Some(0.0),
                session_resets_at: None,
                windows: vec![
                    UsageWindow {
                        label: "all models".into(),
                        used_percent: 72.0,
                        resets_label: Some("Jul 19 at 9pm".into()),
                    },
                    UsageWindow {
                        label: "Fable".into(),
                        used_percent: 10.0,
                        resets_label: None,
                    },
                ],
            },
        );
        // The 5-hour session is watched too (it used to be left out).
        let g = gauges(&claude);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0].label, "세션");
        assert_eq!(g[1].label, "주간");
        assert_eq!(g[1].percent, 72.0);
        assert!(!g[1].reset_id.is_empty(), "parsed reset → period id");
        assert_eq!(g[2].label, "주간·Fable");
        assert!(g[2].reset_id.is_empty(), "no reset known");

        let codex = source(
            SourceId::Codex,
            RateLimitStatus::Measured {
                primary_used_percent: 3.0,
                secondary_used_percent: None,
                window_minutes: 10080,
                resets_at: Utc.timestamp_opt(1_784_681_127, 0).unwrap(),
                secondary_resets_at: None,
            },
        );
        let cg = gauges(&codex);
        assert_eq!(cg.len(), 1);
        assert_eq!(cg[0].label, "주간");
        assert_eq!(cg[0].percent, 3.0);
    }
}
