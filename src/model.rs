use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub email: String,
    pub label: String,
    pub password: String,
    pub secret: String,
    pub thread: String,
    pub usage: Option<Usage>,
    pub subscription: crate::subscription::Subscription,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<AccountAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purchase: Option<crate::purchase::Purchase>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub codex_usage_ids: Vec<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct AccountAccess {
    pub at: u64,
    pub deactivated: bool,
}

impl Account {
    pub fn key(&self) -> String {
        self.email.to_lowercase()
    }
    pub fn name(&self) -> &str {
        if self.label.is_empty() {
            &self.email
        } else {
            &self.label
        }
    }

    pub fn deactivated_at(&self) -> Option<u64> {
        self.access
            .filter(|status| status.deactivated)
            .map(|status| status.at)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled == Some(true)
    }

    pub fn eligible(&self) -> bool {
        !self.is_disabled() && self.deactivated_at().is_none()
    }

    pub fn current_usage(&self) -> Option<&Usage> {
        self.usage.as_ref().filter(|usage| {
            !self.is_disabled()
                && self
                    .access
                    .is_none_or(|status| !status.deactivated && usage.checked_at >= status.at)
        })
    }

    pub fn observe_access(&mut self, deactivated: bool, at: u64) -> bool {
        if deactivated == self.deactivated_at().is_some() {
            return false;
        }
        self.access = Some(AccountAccess { at, deactivated });
        if !deactivated {
            self.usage = None;
        }
        true
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub checked_at: u64,
    pub five_hour: Option<Window>,
    pub weekly: Option<Window>,
    pub saved_resets: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub remaining: u8,
    pub resets_at: Option<u64>,
}

impl Window {
    fn next_reset(self) -> Option<u64> {
        self.resets_at.filter(|_| self.remaining < 100)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Usage {
    pub fn from_rpc(reply: &Value, checked_at: u64) -> Option<Self> {
        let main = codex_quota(reply);
        if main["limitId"].as_str().is_some_and(|id| id != "codex") {
            return None;
        }
        let mut usage = Self {
            checked_at,
            saved_resets: reply
                .pointer("/rateLimitResetCredits/availableCount")
                .and_then(Value::as_u64)
                .and_then(|n| n.try_into().ok()),
            ..Self::default()
        };
        for key in ["primary", "secondary"] {
            let entry = &main[key];
            let Some(used) = entry["usedPercent"].as_u64() else {
                continue;
            };
            let resets_at = entry["resetsAt"].as_u64().filter(|&t| t != 0 && used != 0);
            let window = Some(Window {
                remaining: 100u64.saturating_sub(used) as u8,
                resets_at,
            });
            match entry["windowDurationMins"].as_u64() {
                Some(300) => usage.five_hour = window,
                Some(10080) => usage.weekly = window,
                _ => {}
            }
        }
        (usage.five_hour.is_some() || usage.weekly.is_some()).then_some(usage)
    }

    pub fn expired(&self, now: u64) -> [Option<u64>; 2] {
        [self.five_hour, self.weekly]
            .map(|window| window.and_then(Window::next_reset).filter(|&t| t <= now))
    }

    pub fn reset_times(&self) -> impl Iterator<Item = u64> {
        [self.five_hour, self.weekly]
            .into_iter()
            .flatten()
            .filter_map(Window::next_reset)
    }

    pub fn available(&self, now: u64) -> Option<(u8, u8)> {
        let remaining = (
            self.five_hour?.remaining.min(100),
            self.weekly?.remaining.min(100),
        );
        (remaining.0 != 0 && remaining.1 != 0 && self.expired(now) == [None; 2])
            .then_some(remaining)
    }

    pub fn recovered_from(&self, previous: Option<&Self>, now: u64) -> bool {
        self.available(now).is_some()
            && previous.is_some_and(|old| {
                [old.five_hour, old.weekly]
                    .into_iter()
                    .flatten()
                    .any(|w| w.remaining == 0)
            })
    }

    pub fn display_update_after(&self, now: u64) -> u64 {
        let age = now.saturating_sub(self.checked_at);
        let age_step = if age >= 86400 { 3600 } else { 60 };
        let next_age = age_step - age % age_step;
        self.reset_times()
            .filter(|&at| at > now)
            .map(|at| {
                let remaining = at - now;
                let step = if remaining >= 86400 {
                    3600
                } else if remaining >= 60 {
                    60
                } else {
                    1
                };
                remaining % step + 1
            })
            .fold(next_age, u64::min)
    }
}

pub fn codex_quota(reply: &Value) -> &Value {
    reply
        .pointer("/rateLimitsByLimitId/codex")
        .filter(|v| v.is_object())
        .unwrap_or(&reply["rateLimits"])
}

pub fn best_for_swap<'a>(
    accounts: &'a [Account],
    active: Option<&str>,
    now: u64,
    balance_limits: bool,
) -> Option<(&'a Account, u8)> {
    accounts
        .iter()
        .filter(|a| active != Some(a.key().as_str()))
        .filter_map(|a| {
            let usage = a.current_usage()?;
            let (five_hour, weekly) = usage.available(now)?;
            Some((a, five_hour, weekly, usage.checked_at))
        })
        .max_by_key(|(_, five_hour, weekly, checked)| {
            let primary = if balance_limits {
                (*five_hour).min(*weekly)
            } else {
                *five_hour
            };
            (primary, *five_hour, *weekly, *checked)
        })
        .map(|(account, five_hour, _, _)| (account, five_hour))
}

pub fn low_limit(usage: &Usage, now: u64, threshold: u8) -> Option<u8> {
    if now.saturating_sub(usage.checked_at) > 120 {
        return None;
    }
    [usage.five_hour, usage.weekly]
        .into_iter()
        .flatten()
        .filter(|window| window.next_reset().is_none_or(|at| at > now))
        .map(|window| window.remaining)
        .filter(|&remaining| remaining < threshold)
        .min()
}

pub fn better_quota(usage: Option<&Usage>, now: u64, low: u8) -> Option<(u8, u8, u8)> {
    let (five, week) = usage?.available(now)?;
    let score = five.min(week);
    (score > low).then_some((score, five, week))
}

pub fn rank(
    usage: Option<&Usage>,
    now: u64,
    weekly_first: bool,
    descending: bool,
) -> (u8, u64, u64) {
    let Some(usage) = usage else { return (3, 0, 0) };
    let mut windows = [usage.five_hour, usage.weekly];
    if weekly_first {
        windows.swap(0, 1);
    }
    if windows[0].is_none() {
        return (3, 0, 0);
    }
    let expired = usage.expired(now);
    let blocking = windows
        .iter()
        .flatten()
        .filter(|w| w.remaining == 0 && w.resets_at.is_none_or(|t| t > now))
        .map(|w| w.resets_at.unwrap_or(u64::MAX))
        .max();
    if let Some(reset) = blocking {
        return (2, reset, 0);
    }
    if expired.iter().any(Option::is_some) {
        return (1, 0, 0);
    }
    let scores = windows.map(|w| {
        w.map_or(101, |w| {
            let remaining = u64::from(w.remaining.min(100));
            if descending {
                100 - remaining
            } else {
                remaining
            }
        })
    });
    (0, scores[0], scores[1])
}

pub fn countdown(seconds: u64) -> String {
    use crate::i18n::tr;
    let [day, hour, minute, second] = tr(&["d", "h", "min", "s"], &["д", "ч", "мин", "с"]);
    match seconds {
        n if n >= 86400 => format!("{} {day} {} {hour}", n / 86400, n % 86400 / 3600),
        n if n >= 3600 => format!("{} {hour} {:02} {minute}", n / 3600, n % 3600 / 60),
        n if n >= 60 => format!("{} {minute}", n / 60),
        n => format!("{n} {second}"),
    }
}

pub fn describe(window: Option<Window>, now: u64) -> String {
    let Some(w) = window else { return "—".into() };
    match w.next_reset() {
        None => format!("{}%", w.remaining),
        Some(t) if t <= now => format!(
            "{}% · {}",
            w.remaining,
            crate::i18n::tr("checking", "сверяю")
        ),
        Some(t) => format!("{}% · {}", w.remaining, countdown(t - now)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deactivation_preserves_the_previous_snapshot_but_prevents_its_reuse() {
        let usage = Usage {
            checked_at: 100,
            five_hour: Some(Window {
                remaining: 100,
                resets_at: None,
            }),
            weekly: Some(Window {
                remaining: 100,
                resets_at: None,
            }),
            ..Usage::default()
        };
        let mut account = Account {
            usage: Some(usage),
            ..Account::default()
        };
        assert!(account.current_usage().is_some());
        assert!(account.observe_access(true, 110));
        assert!(!account.observe_access(true, 120));
        assert_eq!(account.deactivated_at(), Some(110));
        assert!(account.usage.is_some());
        assert!(best_for_swap(std::slice::from_ref(&account), None, 120, false).is_none());
        assert!(account.observe_access(false, 130));
        assert!(account.deactivated_at().is_none());
        assert!(account.current_usage().is_none());
    }
    use serde_json::json;

    fn limits(five_hour: u8, weekly: u8) -> Usage {
        Usage {
            five_hour: Some(Window {
                remaining: five_hour,
                resets_at: None,
            }),
            weekly: Some(Window {
                remaining: weekly,
                resets_at: None,
            }),
            ..Usage::default()
        }
    }

    #[test]
    fn automatic_switch_uses_the_lower_quota_and_requires_an_improvement() {
        let now = 1000;
        let current = Usage {
            checked_at: now,
            ..limits(90, 0)
        };
        assert_eq!(low_limit(&current, now, 15), Some(0));
        let low = low_limit(&current, now, 15).unwrap();
        assert_eq!(better_quota(Some(&limits(80, 0)), now, low), None);
        assert_eq!(
            better_quota(Some(&limits(70, 40)), now, low),
            Some((40, 70, 40))
        );
        assert_eq!(better_quota(Some(&limits(15, 15)), now, 15), None);
        assert_eq!(low_limit(&current, now + 121, 15), None);
        assert_eq!(
            low_limit(
                &Usage {
                    checked_at: now,
                    ..limits(15, 90)
                },
                now,
                15
            ),
            None
        );
    }

    #[test]
    fn background_notification_requires_a_previous_block_and_two_confirmed_windows() {
        let blocked = limits(0, 25);
        let weekly_blocked = limits(25, 0);
        let ready = limits(15, 25);
        assert!(ready.recovered_from(Some(&blocked), 100));
        assert!(ready.recovered_from(Some(&weekly_blocked), 100));
        assert!(!ready.recovered_from(Some(&ready), 100));
        assert!(!ready.recovered_from(None, 100));
        assert!(!limits(100, 0).recovered_from(Some(&blocked), 100));
        let partial = Usage {
            weekly: None,
            ..ready.clone()
        };
        assert!(!partial.recovered_from(Some(&blocked), 100));
        let expired = Usage {
            five_hour: Some(Window {
                remaining: 15,
                resets_at: Some(100),
            }),
            ..ready
        };
        assert!(!expired.recovered_from(Some(&blocked), 100));
    }

    #[test]
    fn auto_swap_excludes_current_blocked_and_unconfirmed_accounts() {
        let account = |email: &str, usage: Usage| Account {
            email: email.to_owned(),
            usage: Some(usage),
            ..Account::default()
        };
        let mut accounts = [
            account("current@example.test", limits(100, 100)),
            account("weekly-blocked@example.test", limits(100, 0)),
            account(
                "unknown@example.test",
                Usage {
                    weekly: None,
                    ..limits(100, 90)
                },
            ),
            account(
                "expired@example.test",
                Usage {
                    five_hour: Some(Window {
                        remaining: 90,
                        resets_at: Some(100),
                    }),
                    ..limits(90, 90)
                },
            ),
            account("smaller@example.test", limits(15, 50)),
            account("selected@example.test", limits(15, 70)),
            account("secondary@example.test", limits(14, 100)),
        ];
        let (best, remaining) =
            best_for_swap(&accounts, Some("current@example.test"), 100, false).unwrap();
        assert_eq!(best.email, "selected@example.test");
        assert_eq!(remaining, 15);
        assert!(best_for_swap(&accounts[..4], Some("current@example.test"), 100, false).is_none());
        accounts[5].disabled = Some(true);
        assert!(!accounts[5].eligible());
        assert!(accounts[5].usage.is_some());
        assert_eq!(
            best_for_swap(&accounts, Some("current@example.test"), 100, false)
                .unwrap()
                .0
                .email,
            "smaller@example.test"
        );
        accounts[5].disabled = Some(false);
        assert_eq!(
            best_for_swap(&accounts, Some("current@example.test"), 100, false)
                .unwrap()
                .0
                .email,
            "selected@example.test"
        );
    }

    #[test]
    fn display_timer_wakes_at_the_next_visible_change() {
        let usage = Usage {
            checked_at: 100,
            five_hour: Some(Window {
                remaining: 15,
                resets_at: Some(162),
            }),
            ..limits(15, 100)
        };
        assert_eq!(usage.display_update_after(100), 3);
        assert_eq!(usage.display_update_after(103), 1);
        assert_eq!(usage.display_update_after(162), 58);
    }

    #[test]
    fn longer_tasks_choose_the_best_of_the_lower_limits() {
        let accounts = [
            Account {
                email: "weekly-low@example.test".into(),
                usage: Some(limits(100, 1)),
                ..Account::default()
            },
            Account {
                email: "balanced@example.test".into(),
                usage: Some(limits(60, 80)),
                ..Account::default()
            },
        ];
        assert_eq!(
            best_for_swap(&accounts, None, 100, false).unwrap().0.email,
            accounts[0].email
        );
        assert_eq!(
            best_for_swap(&accounts, None, 100, true).unwrap().0.email,
            accounts[1].email
        );
    }

    #[test]
    fn limits_reorder_only_after_confirmation() {
        let now = 2_000_000_000;
        let make = |used, reset| {
            Usage::from_rpc(
                &json!({"rateLimits":{"limitId":"codex",
            "primary":{"usedPercent":used,"windowDurationMins":300,"resetsAt":reset},
            "secondary":{"usedPercent":20,"windowDurationMins":10080,"resetsAt":now+500}}}),
                now,
            )
            .unwrap()
        };
        let expired = make(100, now - 1);
        let renewed = make(0, now + 500);
        let weekly_block = Usage {
            weekly: Some(Window {
                remaining: 0,
                resets_at: Some(now + 900),
            }),
            ..renewed.clone()
        };
        assert_eq!(expired.expired(now), [Some(now - 1), None]);
        assert!(rank(Some(&renewed), now, false, true) < rank(Some(&expired), now, false, true));
        assert!(rank(Some(&renewed), now, true, true) < rank(Some(&weekly_block), now, true, true));
    }

    #[test]
    fn missing_limit_stays_below_zero_in_both_sort_directions() {
        let window = |remaining| {
            Some(Window {
                remaining,
                resets_at: Some(1000),
            })
        };
        let only_week = Usage {
            weekly: window(90),
            ..Usage::default()
        };
        let only_five = Usage {
            five_hour: window(90),
            ..Usage::default()
        };
        let blocked = Usage {
            five_hour: window(0),
            weekly: window(0),
            ..Usage::default()
        };
        for descending in [true, false] {
            assert!(
                rank(Some(&blocked), 100, false, descending)
                    < rank(Some(&only_week), 100, false, descending)
            );
            assert!(
                rank(Some(&blocked), 100, true, descending)
                    < rank(Some(&only_five), 100, true, descending)
            );
            assert!(
                rank(Some(&blocked), 100, true, descending) < rank(None, 100, true, descending)
            );
        }
    }

    #[test]
    fn full_windows_do_not_count_down_or_schedule_rechecks() {
        let now = 2_000_000_000;
        let payload = json!({"rateLimits":{
            "primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":now+300},
            "secondary":{"usedPercent":0,"windowDurationMins":10080,"resetsAt":now+500}
        }});
        let usage = Usage::from_rpc(&payload, now).unwrap();
        assert_eq!(usage.five_hour.unwrap().resets_at, None);
        assert_eq!(usage.weekly.unwrap().resets_at, None);

        let legacy = Usage {
            five_hour: Some(Window {
                remaining: 100,
                resets_at: Some(now + 100),
            }),
            weekly: Some(Window {
                remaining: 84,
                resets_at: Some(now + 200),
            }),
            ..Usage::default()
        };
        assert_eq!(describe(legacy.five_hour, now), "100%");
        assert_eq!(describe(legacy.five_hour, now + 150), "100%");
        assert_eq!(legacy.expired(now + 150), [None, None]);
        assert_eq!(legacy.expired(now + 200), [None, Some(now + 200)]);
    }
}
