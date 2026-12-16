use crate::model::Usage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DAY: u64 = 86_400;
const SAMPLE: u64 = 300;
const RETENTION: u64 = 31 * DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point(pub u64, pub Option<u8>, pub Option<u8>, pub Option<u8>);

pub type Bucket = [Option<(u8, usize)>; 2];

impl Point {
    pub fn values(self) -> [Option<u8>; 2] {
        [self.1, self.2]
    }

    pub fn lowest_five_hour(self) -> Option<u8> {
        self.3
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct History(BTreeMap<String, Vec<Point>>);

impl History {
    pub fn prune(&mut self, now: u64) -> bool {
        let earliest = now.saturating_sub(RETENTION);
        let mut changed = false;
        self.0.retain(|_, series| {
            let expired = series.partition_point(|point| point.0 < earliest);
            series.drain(..expired);
            changed |= expired != 0;
            !series.is_empty()
        });
        changed
    }

    pub fn record(&mut self, id: &str, usage: &Usage, now: u64) -> bool {
        let stamp = usage.checked_at;
        let five = usage.five_hour.map(|window| window.remaining.min(100));
        let week = usage.weekly.map(|window| window.remaining.min(100));
        if stamp == 0
            || stamp > now
            || stamp < now.saturating_sub(RETENTION)
            || (five.is_none() && week.is_none())
        {
            return false;
        }
        let series = self.0.entry(id.to_owned()).or_default();
        if let Some(last) = series.last_mut() {
            if stamp < last.0 {
                return false;
            }
            if stamp / SAMPLE == last.0 / SAMPLE {
                let merged = [five.or(last.1), week.or(last.2)];
                let minimum = last.3.into_iter().chain(five).min();
                if merged == last.values() && minimum == last.3 {
                    return false;
                }
                *last = Point(stamp, merged[0], merged[1], minimum);
                return true;
            }
        }
        series.push(Point(stamp, five, week, five));
        true
    }

    pub fn since(&self, id: &str, start: u64) -> &[Point] {
        let Some(series) = self.0.get(id) else {
            return &[];
        };
        &series[series.partition_point(|point| point.0 < start)..]
    }
}

/// In each interval, keep the last observation of each window per account.
/// Give each observed account one vote. Leave gaps where no account was checked.
pub fn trend<'a>(
    series: impl IntoIterator<Item = &'a [Point]>,
    start: u64,
    end: u64,
    buckets: usize,
) -> Vec<Bucket> {
    let mut totals = vec![[(0_u64, 0_usize); 2]; buckets];
    let mut latest = vec![[None; 2]; buckets];
    let span = (end - start).max(1);
    for points in series {
        latest.fill([None; 2]);
        for point in points.iter().take_while(|point| point.0 <= end) {
            let index =
                ((point.0.saturating_sub(start) * buckets as u64 / span) as usize).min(buckets - 1);
            for (slot, value) in latest[index].iter_mut().zip(point.values()) {
                *slot = value.map(|value| value.min(100)).or(*slot);
            }
        }
        for (bucket, values) in totals.iter_mut().zip(&latest) {
            for ((total, count), value) in bucket.iter_mut().zip(values) {
                if let Some(value) = value {
                    *total += u64::from(*value);
                    *count += 1;
                }
            }
        }
    }
    totals
        .into_iter()
        .map(|bucket| {
            bucket.map(|(total, count)| {
                (count > 0).then(|| (((total + count as u64 / 2) / count as u64) as u8, count))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Window;

    fn usage(time: u64, five: Option<u8>, week: Option<u8>) -> Usage {
        let window = |remaining| Window {
            remaining,
            resets_at: None,
        };
        Usage {
            checked_at: time,
            five_hour: five.map(window),
            weekly: week.map(window),
            saved_resets: None,
        }
    }

    #[test]
    fn keeps_missing_windows_and_compacts_only_within_the_same_five_minutes() {
        let mut history = History::default();
        assert!(history.record("a", &usage(601, Some(0), None), 1000));
        assert!(history.record("a", &usage(650, None, Some(76)), 1000));
        assert!(!history.record("a", &usage(610, Some(90), None), 1000));
        assert!(history.record("a", &usage(901, Some(100), None), 1000));
        assert_eq!(
            history.since("a", 600),
            &[
                Point(650, Some(0), Some(76), Some(0)),
                Point(901, Some(100), None, Some(100))
            ]
        );
        assert!(history.prune(RETENTION + 800));
        assert_eq!(
            history.since("a", 0),
            &[Point(901, Some(100), None, Some(100))]
        );
    }

    #[test]
    fn averages_accounts_equally_and_leaves_unobserved_intervals_empty() {
        let a = [
            Point(11, Some(70), Some(0), Some(70)),
            Point(16, Some(50), None, Some(50)),
        ];
        let b = [
            Point(13, Some(90), None, Some(90)),
            Point(39, None, Some(100), None),
        ];
        let buckets = trend([a.as_slice(), b.as_slice()], 10, 40, 3);
        assert_eq!(
            buckets,
            vec![
                [Some((70, 2)), Some((0, 1))],
                [None, None],
                [None, Some((100, 1))]
            ]
        );
    }

    #[test]
    fn keeps_the_low_point_when_a_limit_resets_in_the_same_bucket() {
        let mut history = History::default();
        history.record("a", &usage(601, Some(0), None), 1000);
        history.record("a", &usage(650, Some(100), None), 1000);
        assert_eq!(
            history.since("a", 0),
            &[Point(650, Some(100), None, Some(0))]
        );
    }
}
