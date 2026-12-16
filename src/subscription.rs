use crate::{i18n::tr, usage_history::DAY};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, ptr::null, str::FromStr};
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
        TzSpecificLocalTimeToSystemTime,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plan {
    Free,
    Go,
    Plus,
    Pro,
    ProMore,
    ProMax,
    Business,
    Enterprise,
    Edu,
    EduPlus,
    EduPro,
    Academic,
    AcademicPlus,
}

impl Plan {
    pub fn parse(value: &Value) -> Option<Self> {
        Some(match value.as_str()? {
            "free" => Self::Free,
            "go" => Self::Go,
            "plus" => Self::Plus,
            "prolite" => Self::Pro,
            "pro" => Self::ProMore,
            "promax" => Self::ProMax,
            "team"
            | "business"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based" => Self::Business,
            "enterprise"
            | "ent26"
            | "hc"
            | "hc_consumption"
            | "law"
            | "finserv"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based" => Self::Enterprise,
            "edu" | "education" => Self::Edu,
            "edu_plus" => Self::EduPlus,
            "edu_pro" => Self::EduPro,
            "sci" => Self::Academic,
            "sci_plus" => Self::AcademicPlus,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Free => "Free",
            Self::Go => "Go",
            Self::Plus => "Plus",
            Self::Pro => "Pro",
            Self::ProMore => "Pro (More)",
            Self::ProMax => "Pro (Max)",
            Self::Business => "Business",
            Self::Enterprise => "Enterprise",
            Self::Edu => "Edu",
            Self::EduPlus => "Edu Plus",
            Self::EduPro => "Edu Pro",
            Self::Academic => "Academic Researchers",
            Self::AcademicPlus => "Academic Researchers Plus",
        }
    }

    pub fn paid(self) -> bool {
        self != Self::Free
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Date {
    year: u16,
    month: u16,
    day: u16,
}

impl FromStr for Date {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = tr(
            "Enter a valid date in YYYY-MM-DD format.",
            "Введите дату в формате ГГГГ-ММ-ДД.",
        );
        let mut parts = text.split('-');
        let mut number = |width| {
            parts
                .next()
                .filter(|part| part.len() == width && part.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|part| part.parse().ok())
                .ok_or(error)
        };
        let date = Self {
            year: number(4)?,
            month: number(2)?,
            day: number(2)?,
        };
        if parts.next().is_some() || !(1970..=9999).contains(&date.year) || date.end_at().is_none()
        {
            return Err(error);
        }
        Ok(date)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;

impl Date {
    pub fn end_at(self) -> Option<u64> {
        let local = SYSTEMTIME {
            wYear: self.year,
            wMonth: self.month,
            wDay: self.day,
            wHour: 23,
            wMinute: 59,
            wSecond: 59,
            ..SYSTEMTIME::default()
        };
        let mut utc = SYSTEMTIME::default();
        let mut ticks = FILETIME::default();
        unsafe {
            if TzSpecificLocalTimeToSystemTime(null(), &local, &mut utc) == 0
                || SystemTimeToFileTime(&utc, &mut ticks) == 0
            {
                return None;
            }
        }
        let ticks = (u64::from(ticks.dwHighDateTime) << 32) | u64::from(ticks.dwLowDateTime);
        Some((ticks.checked_sub(UNIX_EPOCH_TICKS)? / TICKS_PER_SECOND) + 1)
    }
}

pub fn local_time(stamp: u64) -> String {
    let Some(ticks) = stamp
        .checked_mul(TICKS_PER_SECOND)
        .and_then(|t| t.checked_add(UNIX_EPOCH_TICKS))
    else {
        return "—".into();
    };
    let ticks = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&ticks, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) == 0
        {
            return "—".into();
        }
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

#[derive(Clone, Copy)]
pub struct Observation {
    pub plan: Plan,
    pub at: u64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Period {
    pub plan: Plan,
    pub first: u64,
    pub last: u64,
    pub expected_end: Option<Date>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Subscription {
    pub expected_end: Option<Date>,
    pub periods: Vec<Period>,
}

impl Subscription {
    pub fn current(&self) -> Option<Period> {
        self.periods.last().copied()
    }

    pub fn last_paid_run(&self) -> Option<(u64, u64)> {
        let mut recent = self.periods.iter().rev().skip_while(|p| !p.plan.paid());
        let last = recent.next()?;
        let first = recent.take_while(|p| p.plan.paid()).last().unwrap_or(last);
        Some((first.first, last.last))
    }

    pub fn last_loss(&self) -> Option<(Period, Period)> {
        self.periods
            .windows(2)
            .rev()
            .find(|p| p[0].plan.paid() && !p[1].plan.paid())
            .map(|p| (p[0], p[1]))
    }

    pub fn observe(&mut self, Observation { plan, at }: Observation) -> bool {
        if let Some(last) = self.periods.last_mut() {
            if last.last >= at {
                return false;
            }
            if plan == last.plan {
                last.last = at;
                return false;
            }
        }
        let ended = self
            .current()
            .is_some_and(|last| last.plan.paid() && !plan.paid());
        let expected_end = if ended {
            self.expected_end.take()
        } else {
            None
        };
        self.periods.push(Period {
            plan,
            first: at,
            last: at,
            expected_end,
        });
        ended
    }

    pub fn is_past_date(&self) -> bool {
        self.current().is_some_and(|current| {
            current.plan.paid()
                && self
                    .expected_end
                    .and_then(Date::end_at)
                    .is_some_and(|end| current.last >= end)
        })
    }

    pub fn next_check(&self) -> u64 {
        let end = self.expected_end.and_then(Date::end_at);
        let Some(current) = self.current() else {
            return 0;
        };
        if !current.plan.paid() {
            return current.last.saturating_add(3 * DAY);
        }
        let regular = current.last.saturating_add(DAY);
        end.map_or(regular, |end| {
            if end <= current.last {
                current.last.saturating_add(DAY / 2)
            } else {
                regular.min(end)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_the_paid_run_through_plan_changes_and_only_ends_on_free() {
        let mut sub = Subscription::default();
        let date: Date = "2026-12-16".parse().unwrap();
        sub.expected_end = Some(date);
        let end = date.end_at().unwrap();
        assert!(!sub.observe(Observation {
            plan: Plan::Plus,
            at: end - DAY
        }));
        assert_eq!(sub.next_check(), end);
        assert!(!sub.is_past_date());
        assert!(!sub.observe(Observation {
            plan: Plan::Pro,
            at: end + DAY
        }));
        assert!(sub.is_past_date());
        assert_eq!(sub.next_check(), end + DAY + DAY / 2);
        assert!(!sub.observe(Observation {
            plan: Plan::Free,
            at: end
        }));
        assert!(sub.observe(Observation {
            plan: Plan::Free,
            at: end + 2 * DAY
        }));
        assert_eq!(sub.last_paid_run(), Some((end - DAY, end + DAY)));
        let (last_paid, first_free) = sub.last_loss().unwrap();
        assert_eq!(
            (last_paid.last, first_free.first),
            (end + DAY, end + 2 * DAY)
        );
        assert_eq!(first_free.expected_end, Some(date));
        assert_eq!(sub.next_check(), end + 5 * DAY);
    }

    #[test]
    fn absent_or_unknown_plan_does_not_mean_free_and_dates_are_validated() {
        assert_eq!(Plan::parse(&Value::Null), None);
        assert_eq!(Plan::parse(&json!("unknown")), None);
        assert_eq!(Plan::parse(&json!("free")), Some(Plan::Free));
        assert!("2026-02-29".parse::<Date>().is_err());
        assert!("2028-02-29".parse::<Date>().is_ok());
        assert!("2028-2-29".parse::<Date>().is_err());
    }
}
