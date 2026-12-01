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
//!   "plan": "max",
//!   "used_percent": 100, "exhausted": true, "limited_until": "2026-12-02T02:00:00Z",
//!   "windows": [
//!     {"window": "five_hour", "used_percent": 12, "resets_at": "2026-11-30T12:00:00Z"},
//!     {"window": "weekly", "used_percent": 100, "resets_at": "2026-12-02T02:00:00Z"}
//!   ]
//! }
//! ```
//!
//! `used_percent` is the fullest window, `exhausted` says one window is used
//! up. When every exhausted window has a reset time, `limited_until` is
//! the latest reset. Failed, stale and expired readings are omitted.

use super::wire::HarnessId;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

/// The most windows one harness reports; a bounded list keeps heartbeats small.
pub const MAX_WINDOWS: usize = 6;
/// The longest free-text field (`window`, `plan`, `source`, `account`) kept.
pub const MAX_LABEL: usize = 64;
/// A reading is usable for at most one collection interval plus two polls.
const MAX_AGE_SECONDS: i64 = 330;

/// The host's source of subscription usage. `usage` must answer from memory
/// at once: it runs on every heartbeat (every 12 s), and never waits on the
/// network or a lock held across I/O.
pub trait SubscriptionUsage: Send + Sync {
    /// Replace demand with the harnesses allowed in this advertisement.
    /// An empty slice revokes demand and invalidates cached and pending reads,
    /// so a reading taken before sharing was turned off is never published
    /// after it is turned back on. Required, with no default, so no host can
    /// skip revocation by accident. Implementations must answer from memory
    /// without waiting on I/O.
    fn set_offered(&self, harnesses: &[HarnessId]);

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
    /// When the provider measurement was obtained.
    pub observed_at: Option<DateTime<Utc>>,
    /// Where it came from, such as `claude-oauth-usage` or `codex-session`.
    pub source: String,
    /// The plan the login is on (`pro`, `max`, `plus`, `team`…), if known.
    pub plan: Option<String>,
    /// Optional workspace-scoped correlation token. A host may supply one only
    /// with explicit consent for that workspace and provenance from the same
    /// login as the measurement. The token must be unguessable outside the
    /// workspace. Equal tokens there identify sibling hosts on one subscription.
    pub account: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// Why the last reading failed, if it did. Failed readings are omitted.
    pub error: Option<String>,
}

impl HarnessUsage {
    /// The bounded wire form, judged against `now`.
    pub fn to_json(&self, now: DateTime<Utc>) -> Option<Value> {
        let age = now.signed_duration_since(self.observed_at?);
        if age < chrono::Duration::zero()
            || age >= chrono::Duration::seconds(MAX_AGE_SECONDS)
            || self.error.is_some()
            || self.windows.iter().any(|window| {
                window.resets_at.is_some_and(|at| at <= now)
                    || !(0.0..=100.0).contains(&window.used_percent)
                    || window.window.trim().is_empty()
            })
        {
            return None;
        }
        let windows: Vec<BoundedWindow> = self
            .windows
            .iter()
            .take(MAX_WINDOWS)
            .map(|window| {
                (
                    bounded(&window.window, MAX_LABEL),
                    percent(window.used_percent),
                    window.resets_at,
                    window.window_minutes,
                )
            })
            .collect();
        let used_percent = percent(
            self.windows
                .iter()
                .map(|window| window.used_percent)
                .reduce(f64::max)?,
        );
        let exhausted_windows = self
            .windows
            .iter()
            .filter(|window| window.used_percent >= 100.0);
        let exhausted = exhausted_windows.clone().next().is_some();
        let limited_until = if exhausted_windows
            .clone()
            .any(|window| window.resets_at.is_none())
        {
            None
        } else {
            exhausted_windows
                .filter_map(|window| window.resets_at)
                .max()
        };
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
        Some(Value::Object(out))
    }
}

/// A window as sent: name, percent used, reset, length in minutes.
type BoundedWindow = (String, f64, Option<DateTime<Utc>>, Option<u32>);

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Round to one decimal place while reserving 100 for exhausted windows.
fn percent(used: f64) -> f64 {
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
            usage.to_json(at(9) + chrono::Duration::minutes(1)).unwrap(),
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
    fn stale_future_expired_and_failed_measurements_are_omitted() {
        let mut usage = HarnessUsage {
            observed_at: Some(at(9)),
            windows: vec![window("five_hour", 100.0, None)],
            ..HarnessUsage::default()
        };
        let before_reset = usage.to_json(at(9)).unwrap();
        assert_eq!(before_reset["exhausted"], true);
        assert_eq!(before_reset["limited_until"], Value::Null);
        assert_eq!(usage.to_json(at(9) + chrono::Duration::seconds(330)), None);
        assert_eq!(usage.to_json(at(8)), None);
        usage.windows[0].resets_at = Some(at(9));
        assert_eq!(usage.to_json(at(9)), None);
        usage.windows[0].resets_at = None;
        usage.error = Some("synthetic 429".into());
        assert_eq!(usage.to_json(at(9)), None);
        usage.error = None;
        usage.windows.clear();
        assert_eq!(usage.to_json(at(9)), None);
    }

    #[test]
    fn nearly_full_stays_below_100_and_unlisted_windows_count() {
        let mut usage = HarnessUsage {
            observed_at: Some(at(9)),
            windows: (0..MAX_WINDOWS)
                .map(|i| window(&format!("w{i}"), 99.96, Some(at(12))))
                .collect(),
            ..HarnessUsage::default()
        };
        let nearly = usage.to_json(at(9)).unwrap();
        assert_eq!(nearly["used_percent"], 99.9);
        assert_eq!(nearly["windows"][0]["used_percent"], 99.9);
        assert_eq!(nearly["exhausted"], false);
        usage.windows.push(window("weekly", 100.0, Some(at(20))));
        let with_seventh = usage.to_json(at(9)).unwrap();
        assert_eq!(
            with_seventh["windows"].as_array().unwrap().len(),
            MAX_WINDOWS
        );
        assert_eq!(with_seventh["used_percent"], 100.0);
        assert_eq!(with_seventh["exhausted"], true);
        assert_eq!(with_seventh["limited_until"], "2026-11-30T20:00:00Z");
    }

    #[test]
    fn only_opted_in_attributed_siblings_can_be_correlated() {
        let measurement = HarnessUsage {
            observed_at: Some(at(9)),
            windows: vec![window("weekly", 23.0, None)],
            ..HarnessUsage::default()
        };
        let attributed = |token: &str| {
            HarnessUsage {
                account: Some(token.into()),
                ..measurement.clone()
            }
            .to_json(at(9))
            .unwrap()
        };
        assert_eq!(
            attributed("synthetic-scope-a")["account"],
            "synthetic-scope-a"
        );
        assert_ne!(
            attributed("synthetic-scope-a")["account"],
            attributed("synthetic-scope-b")["account"]
        );
        assert!(measurement.to_json(at(9)).unwrap().get("account").is_none());
    }
}
