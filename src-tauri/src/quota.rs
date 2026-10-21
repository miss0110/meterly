//! Plan-limit history: every gauge reading over time, kept long enough to
//! compare this window's burn-down with the even-pace line and with the last
//! few windows (dashboard "한도 기록"). Claude readings come from the live
//! `/usage` polls; Codex readings are also read back from its session logs,
//! which carry a `rate_limits` snapshot on every response.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::pace::{period_id, LimitWindow};

/// How long readings are kept: five weekly windows.
pub const HISTORY_DAYS: i64 = 35;
/// An unchanged reading is still stored this often, so a flat stretch draws.
const HEARTBEAT_MINUTES: i64 = 60;
/// Smaller moves than this between readings are not worth a point.
const MIN_STEP_PERCENT: f64 = 0.5;
/// Past windows returned per series (beside the current one).
const PAST_PERIODS: usize = 4;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaPoint {
    /// Window key, as in `pace::windows` (e.g. "claude_code:session").
    pub key: String,
    pub label: String,
    pub at: DateTime<Utc>,
    pub used_percent: f64,
    pub resets_at: DateTime<Utc>,
    pub length_minutes: i64,
}

/// Append this cycle's readings, skipping ones that add nothing: the same
/// value again within the heartbeat, a reading taken after its own reset
/// (stale), and a 0% that contradicts a non-zero reading of the same window.
pub fn record(history: &mut Vec<QuotaPoint>, wins: &[LimitWindow], at: DateTime<Utc>) {
    for w in wins {
        let Some(resets_at) = w.resets_at else {
            continue;
        };
        if at > resets_at || !w.used_percent.is_finite() {
            continue;
        }
        let last = history.iter().rev().find(|p| p.key == w.key);
        if let Some(last) = last {
            let same_period = period_id(Some(last.resets_at)) == period_id(Some(resets_at));
            if same_period && at <= last.at {
                continue; // out of order within a window: keep the series monotone in time
            }
            let unchanged = (last.used_percent - w.used_percent).abs() < MIN_STEP_PERCENT;
            if same_period && unchanged && at - last.at < Duration::minutes(HEARTBEAT_MINUTES) {
                continue;
            }
            if same_period && w.used_percent == 0.0 && last.used_percent > 0.0 {
                continue;
            }
        }
        history.push(QuotaPoint {
            key: w.key.clone(),
            label: w.label.clone(),
            at,
            used_percent: w.used_percent,
            resets_at,
            length_minutes: w.length.num_minutes(),
        });
    }
}

pub fn prune(history: &mut Vec<QuotaPoint>, now: DateTime<Utc>) {
    let cutoff = now - Duration::days(HISTORY_DAYS);
    history.retain(|p| p.at >= cutoff);
}

/// One window's readings, `(hours since the window opened, used %)`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaPeriod {
    pub resets_at: DateTime<Utc>,
    pub current: bool,
    pub points: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaSeries {
    pub key: String,
    /// "claude_code" | "codex" — the key's prefix.
    pub source: String,
    pub label: String,
    pub length_hours: f64,
    /// Current window first, then up to `PAST_PERIODS` earlier ones.
    pub periods: Vec<QuotaPeriod>,
}

/// Group readings into windows per gauge for the dashboard chart.
pub fn series(history: &[QuotaPoint], now: DateTime<Utc>) -> Vec<QuotaSeries> {
    let mut keys: Vec<&str> = Vec::new();
    for p in history {
        if !keys.contains(&p.key.as_str()) {
            keys.push(&p.key);
        }
    }
    let mut out = Vec::new();
    for key in keys {
        let mut points: Vec<&QuotaPoint> = history.iter().filter(|p| p.key == key).collect();
        points.sort_by_key(|p| p.at);
        let Some(latest) = points.last() else {
            continue;
        };
        let length = Duration::minutes(latest.length_minutes);
        let mut periods: Vec<QuotaPeriod> = Vec::new();
        let mut ids: Vec<i64> = Vec::new();
        for p in &points {
            let id = period_id(Some(p.resets_at)).unwrap_or_default();
            let opened = p.resets_at - length;
            let x = (p.at - opened).num_seconds() as f64 / 3600.0;
            match ids.iter().position(|i| *i == id) {
                Some(i) => periods[i].points.push((x, p.used_percent)),
                None => {
                    ids.push(id);
                    periods.push(QuotaPeriod {
                        resets_at: p.resets_at,
                        current: false,
                        points: vec![(x, p.used_percent)],
                    });
                }
            }
        }
        periods.sort_by(|a, b| b.resets_at.cmp(&a.resets_at));
        // Only the window holding the latest reading is current: Codex starts
        // a fresh weekly window early (e.g. right after one hits 100%), so an
        // older window can still have a reset time in the future.
        let latest_id = period_id(Some(latest.resets_at));
        for p in &mut periods {
            p.current = p.resets_at > now && period_id(Some(p.resets_at)) == latest_id;
        }
        periods.truncate(PAST_PERIODS + 1);
        out.push(QuotaSeries {
            key: key.to_string(),
            source: key.split(':').next().unwrap_or_default().to_string(),
            label: latest.label.clone(),
            length_hours: length.num_minutes() as f64 / 60.0,
            periods,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(key: &str, pct: f64, resets_at: DateTime<Utc>) -> LimitWindow {
        LimitWindow {
            key: key.into(),
            label: "주간".into(),
            used_percent: pct,
            resets_at: Some(resets_at),
            length: Duration::days(7),
        }
    }

    fn t(h: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::hours(h)
    }

    #[test]
    fn record_skips_repeats_stale_and_contradicting_zero() {
        let reset = t(100);
        let mut h = Vec::new();
        record(&mut h, &[win("codex:primary", 10.0, reset)], t(0));
        record(&mut h, &[win("codex:primary", 10.2, reset)], t(0) + Duration::minutes(5)); // tiny move
        record(&mut h, &[win("codex:primary", 0.0, reset)], t(1)); // stale zero
        record(&mut h, &[win("codex:primary", 12.0, reset)], t(2));
        record(&mut h, &[win("codex:primary", 12.0, reset)], t(4)); // heartbeat
        record(&mut h, &[win("codex:primary", 50.0, reset)], t(101)); // after its reset
        let pct: Vec<f64> = h.iter().map(|p| p.used_percent).collect();
        assert_eq!(pct, vec![10.0, 12.0, 12.0]);
    }

    #[test]
    fn series_groups_windows_newest_first_with_elapsed_hours() {
        let mut h = Vec::new();
        let last_reset = t(-1);
        let this_reset = t(167);
        record(&mut h, &[win("codex:primary", 30.0, last_reset)], t(-169 + 24));
        record(&mut h, &[win("codex:primary", 5.0, this_reset)], t(1));
        record(&mut h, &[win("codex:primary", 9.0, this_reset)], t(3));
        let s = series(&h, t(4));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].source, "codex");
        assert_eq!(s[0].length_hours, 168.0);
        assert!(s[0].periods[0].current && !s[0].periods[1].current);
        assert_eq!(s[0].periods[0].points, vec![(2.0, 5.0), (4.0, 9.0)]);
        assert_eq!(s[0].periods[1].points, vec![(24.0, 30.0)]);
    }

    #[test]
    fn a_window_replaced_early_is_not_current() {
        // Window A (resets t(150)) hit 100% and Codex opened window B early.
        let mut h = Vec::new();
        record(&mut h, &[win("codex:primary", 100.0, t(150))], t(10));
        record(&mut h, &[win("codex:primary", 4.0, t(180))], t(12));
        let s = series(&h, t(13));
        let current: Vec<bool> = s[0].periods.iter().map(|p| p.current).collect();
        assert_eq!(current, vec![true, false]);
    }

    /// Live check: backfill from the real ~/.codex and print each window's
    /// readings. `cargo test --lib live_codex_quota_backfill -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_codex_quota_backfill() {
        let root = dirs::home_dir().unwrap().join(".codex");
        let source = crate::sources::codex::make(root);
        let now = Utc::now();
        let t0 = std::time::Instant::now();
        let samples = source.rate_history_since(now - Duration::days(HISTORY_DAYS));
        let mut h = Vec::new();
        for (at, rl) in &samples {
            record(&mut h, &crate::pace::windows("codex", rl, *at), *at);
        }
        println!("{} snapshots -> {} points in {:?}", samples.len(), h.len(), t0.elapsed());
        for s in series(&h, now) {
            println!("{} ({}, {}h)", s.key, s.label, s.length_hours);
            for p in &s.periods {
                let last = p.points.last().unwrap();
                println!(
                    "  resets {} current={} points={} last=({:.1}h, {:.0}%)",
                    p.resets_at, p.current, p.points.len(), last.0, last.1
                );
            }
        }
    }
}
