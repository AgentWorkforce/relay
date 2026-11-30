//! How much of each harness's subscription this computer's login has left,
//! as the host measured it, so a requester can send a spawn to a computer
//! whose Claude or Codex plan still has room instead of one that is used up.
//!
//! The core knows no provider: it never reads a credential or calls a
//! vendor. A host plugin (`daemon::Plugins::subscription_usage`) keeps a
//! snapshot per harness and refreshes it on its own schedule; each heartbeat
//! reads that snapshot without waiting, bounds it, and puts it under
//! `metadata.live.usage` of the harness's `spawn:<harness>` capability.
//! A harness the host has nothing for carries no `usage` at all: unknown is
//! never reported as unused.
//!
//! ```text
//! "usage": {
//!   "observed_at": "2026-11-30T09:00:00Z", "source": "claude-oauth-usage",
//!   "plan": "max", "account": "acct_3f2a9c…",
//!   "used_percent": 100, "exhausted": true, "limited_until": "2026-12-02T02:00:00Z",
//!   "windows": [
//!     {"window": "five_hour", "used_percent": 12, "resets_at": "2026-11-30T12:00:00Z"},
//!     {"window": "weekly", "used_percent": 100, "resets_at": "2026-12-02T02:00:00Z"}
//!   ]
//! }
//! ```
//!
//! `used_percent` is the fullest window, `exhausted` says one window is used
//! up, and `limited_until` is when the last used-up window resets. A reading
//! that failed carries `error` and no windows, so a requester can tell
//! "could not read" from "plenty left".

use super::wire::HarnessId;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

/// The most windows one harness reports; a bounded list keeps heartbeats small.
pub const MAX_WINDOWS: usize = 6;
/// The longest free-text field (`window`, `plan`, `source`, `account`) kept.
pub const MAX_LABEL: usize = 64;
/// The longest `error` kept.
pub const MAX_ERROR: usize = 160;

/// The host's source of subscription usage. `usage` must answer from memory
/// at once: it runs on every heartbeat (every 12 s), and never waits on the
/// network or a lock held across I/O.
pub trait SubscriptionUsage: Send + Sync {
    /// The latest reading for `harness`, or `None` when the host has none
    /// (the harness is not signed in, is billed by API key, or is not known).
    fn usage(&self, harness: HarnessId) -> Option<HarnessUsage>;
}

/// One rolling limit, such as Claude's five-hour or weekly window.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    /// A stable id: `five_hour`, `weekly`, `weekly_opus`, `weekly_sonnet`,
    /// or the provider's own name for a window this list does not know.
    pub window: String,
    /// How much of the window is used, 0 to 100.
    pub used_percent: f64,
    /// When the window resets, if the provider said.
    pub resets_at: Option<DateTime<Utc>>,
    /// The window's length in minutes, if the provider said.
    pub window_minutes: Option<u32>,
}

/// One harness's reading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HarnessUsage {
    /// When the host read it.
    pub observed_at: Option<DateTime<Utc>>,
    /// Where it came from, such as `claude-oauth-usage` or `codex-session`.
    pub source: String,
    /// The plan the login is on (`pro`, `max`, `plus`, `team`…), if known.
    pub plan: Option<String>,
    /// An opaque, stable id for the login, never an email address: two
    /// computers with the same id share one subscription, so moving a spawn
    /// between them frees nothing.
    pub account: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// Why the last reading failed, if it did. Kept short; never a
    /// credential or a response body.
    pub error: Option<String>,
}

impl HarnessUsage {
    /// The bounded wire form, judged against `now`.
    pub fn to_json(&self, now: DateTime<Utc>) -> Value {
        // Every readable window counts towards the summary; only the list
        // sent is bounded.
        let valid: Vec<&UsageWindow> = self
            .windows
            .iter()
            .filter(|window| window.used_percent.is_finite() && !window.window.trim().is_empty())
            .collect();
        // A window whose reset has passed since the reading starts over: it
        // limits nothing and counts as unused until the next reading. Judged
        // on the reading itself, never on the rounded number sent.
        let current = |window: &UsageWindow| match window.resets_at {
            Some(at) if at <= now => 0.0,
            _ => window.used_percent.clamp(0.0, 100.0),
        };
        let limiting = |window: &UsageWindow| current(window) >= 100.0;
        let used_percent = valid
            .iter()
            .map(|window| current(window))
            .fold(None, |max: Option<f64>, used| {
                Some(max.map_or(used, |m: f64| m.max(used)))
            })
            .map(percent);
        let exhausted = valid.iter().any(|window| limiting(window));
        let limited_until = valid
            .iter()
            .filter(|window| limiting(window))
            .filter_map(|window| window.resets_at)
            .max();
        let windows: Vec<BoundedWindow> = valid
            .iter()
            .take(MAX_WINDOWS)
            .map(|window| {
                (
                    bounded(&window.window, MAX_LABEL),
                    percent(current(window)),
                    window.resets_at,
                    window.window_minutes,
                )
            })
            .collect();
        let mut out = Map::new();
        out.insert("observed_at".into(), json!(self.observed_at.map(iso)));
        out.insert("source".into(), json!(bounded(&self.source, MAX_LABEL)));
        if let Some(plan) = self.plan.as_deref().filter(|p| !p.trim().is_empty()) {
            out.insert("plan".into(), json!(bounded(plan, MAX_LABEL)));
        }
        if let Some(account) = self.account.as_deref().filter(|a| !a.trim().is_empty()) {
            out.insert("account".into(), json!(bounded(account, MAX_LABEL)));
        }
        out.insert("used_percent".into(), json!(used_percent));
        out.insert("exhausted".into(), json!(exhausted));
        out.insert("limited_until".into(), json!(limited_until.map(iso)));
        out.insert(
            "windows".into(),
            Value::Array(
                windows
                    .into_iter()
                    .map(|(window, used, resets_at, minutes)| {
                        let mut w = Map::new();
                        w.insert("window".into(), json!(window));
                        w.insert("used_percent".into(), json!(used));
                        w.insert("resets_at".into(), json!(resets_at.map(iso)));
                        if let Some(minutes) = minutes {
                            w.insert("window_minutes".into(), json!(minutes));
                        }
                        Value::Object(w)
                    })
                    .collect(),
            ),
        );
        if let Some(error) = self.error.as_deref().filter(|e| !e.trim().is_empty()) {
            out.insert("error".into(), json!(bounded(error, MAX_ERROR)));
        }
        Value::Object(out)
    }
}

/// A window as sent: name, percent used, reset, length in minutes.
type BoundedWindow = (String, f64, Option<DateTime<Utc>>, Option<u32>);

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// 0 to 100, to one decimal place. Only a window that is used up reads
/// 100: anything short of it stays at most 99.9 once rounded.
fn percent(used: f64) -> f64 {
    let used = used.clamp(0.0, 100.0);
    let rounded = (used * 10.0).round() / 10.0;
    if used < 100.0 {
        rounded.min(99.9)
    } else {
        rounded
    }
}

fn bounded(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((end, _)) => text[..end].to_string(),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 30, hour, 0, 0).unwrap()
    }

    fn window(name: &str, used: f64, resets_at: Option<DateTime<Utc>>) -> UsageWindow {
        UsageWindow {
            window: name.into(),
            used_percent: used,
            resets_at,
            window_minutes: None,
        }
    }

    #[test]
    fn a_used_up_window_marks_the_harness_exhausted_until_it_resets() {
        let usage = HarnessUsage {
            observed_at: Some(at(9)),
            source: "claude-oauth-usage".into(),
            plan: Some("max".into()),
            account: Some("acct_1".into()),
            windows: vec![
                window("five_hour", 12.04, Some(at(12))),
                window("weekly", 100.0, Some(at(20))),
            ],
            error: None,
        };
        assert_eq!(
            usage.to_json(at(10)),
            json!({
                "observed_at": "2026-11-30T09:00:00Z", "source": "claude-oauth-usage",
                "plan": "max", "account": "acct_1", "used_percent": 100.0,
                "exhausted": true, "limited_until": "2026-11-30T20:00:00Z",
                "windows": [
                    {"window": "five_hour", "used_percent": 12.0, "resets_at": "2026-11-30T12:00:00Z"},
                    {"window": "weekly", "used_percent": 100.0, "resets_at": "2026-11-30T20:00:00Z"}
                ]
            })
        );
    }

    #[test]
    fn a_window_whose_reset_has_passed_no_longer_limits() {
        let usage = HarnessUsage {
            windows: vec![
                window("five_hour", 100.0, Some(at(9))),
                window("weekly", 40.0, Some(at(20))),
            ],
            ..HarnessUsage::default()
        };
        let json = usage.to_json(at(10));
        assert_eq!(json["exhausted"], false);
        assert_eq!(json["limited_until"], Value::Null);
        assert_eq!(json["used_percent"], 40.0);
        // The list agrees with the summary: the window starts over at 0.
        assert_eq!(json["windows"][0]["used_percent"], 0.0);
        assert_eq!(json["windows"][0]["resets_at"], "2026-11-30T09:00:00Z");
    }

    #[test]
    fn nearly_full_is_not_used_up_and_a_seventh_window_still_counts() {
        let nearly = HarnessUsage {
            windows: vec![window("weekly", 99.96, Some(at(20)))],
            ..HarnessUsage::default()
        }
        .to_json(at(10));
        assert_eq!(nearly["exhausted"], false);
        assert_eq!(nearly["limited_until"], Value::Null);
        assert_eq!(nearly["used_percent"], 99.9);
        assert_eq!(nearly["windows"][0]["used_percent"], 99.9);
        let seventh = HarnessUsage {
            windows: (0..MAX_WINDOWS)
                .map(|i| window(&format!("w{i}"), 10.0, Some(at(20))))
                .chain([window("weekly_opus", 100.0, Some(at(22)))])
                .collect(),
            ..HarnessUsage::default()
        }
        .to_json(at(10));
        assert_eq!(seventh["windows"].as_array().unwrap().len(), MAX_WINDOWS);
        assert_eq!(seventh["exhausted"], true);
        assert_eq!(seventh["used_percent"], 100.0);
        assert_eq!(seventh["limited_until"], "2026-11-30T22:00:00Z");
    }

    #[test]
    fn readings_are_bounded_and_never_invent_a_number() {
        let usage = HarnessUsage {
            source: "x".repeat(200),
            windows: (0..10)
                .map(|i| window(&format!("w{i}"), 150.0, None))
                .chain([window("bad", f64::NAN, None)])
                .collect(),
            error: Some("e".repeat(500)),
            ..HarnessUsage::default()
        };
        let json = usage.to_json(at(10));
        assert_eq!(json["source"].as_str().unwrap().len(), MAX_LABEL);
        assert_eq!(json["windows"].as_array().unwrap().len(), MAX_WINDOWS);
        assert_eq!(json["windows"][0]["used_percent"], 100.0);
        assert_eq!(json["error"].as_str().unwrap().len(), MAX_ERROR);
        let failed = HarnessUsage {
            error: Some("not signed in".into()),
            ..HarnessUsage::default()
        }
        .to_json(at(10));
        assert_eq!(failed["used_percent"], Value::Null);
        assert_eq!(failed["exhausted"], false);
        assert_eq!(failed["windows"], json!([]));
        assert!(failed.get("plan").is_none() && failed.get("account").is_none());
    }
}
