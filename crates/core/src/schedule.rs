//! When may a node work? Pure function of mode, windows, time zone and "now".
//!
//! No windows at all (and mode `auto`) means no restriction: a new node works until an admin sets a schedule.
//! To stop a node, pause it.
//!
//! Windows are local wall-clock times in the node's zone. A window past midnight is stored as two rows
//! (Mon 22:00-24:00 and Tue 00:00-02:00); touching windows are merged, so "ends at" is the end of the whole run.
//! DST: a local time that does not exist (spring forward) moves ahead by the gap; one that happens twice
//! (fall back) uses the first. So a 01:00-02:30 window on the spring day ends at 03:30 local, and the
//! fall-back night is one hour longer in clock terms. Both follow from "wall clock decides".

use jiff::{Timestamp, ToSpan, Zoned, civil, tz::TimeZone};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// 0 = Monday.
    pub weekday: u8,
    pub start_min: u16,
    /// 1..=1440. 1440 means midnight at the end of the day.
    pub end_min: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Paused,
    Forced,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Paused => "paused",
            Self::Forced => "forced",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "paused" => Some(Self::Paused),
            "forced" => Some(Self::Forced),
            _ => None,
        }
    }
}

/// What a node needs to decide locally. The server sends it in the heartbeat response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub mode: Mode,
    /// Unix seconds. `paused` and `forced` stop applying at this time and the node goes back to `auto`.
    pub mode_until: Option<i64>,
    pub tz: String,
    pub windows: Vec<Window>,
    /// Admin asked for a drain: no new work, running jobs get the grace period.
    pub draining: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    /// Inside a window. `ends_at` is unix seconds.
    Open {
        ends_at: i64,
    },
    /// Outside every window. `next_open` is `None` when there are no windows.
    Closed {
        next_open: Option<i64>,
    },
    Paused,
    /// `until` is `None` for "until further notice".
    Forced {
        until: Option<i64>,
    },
    Draining,
}

impl State {
    /// May the node claim new work?
    pub fn allows_work(&self) -> bool {
        matches!(self, State::Open { .. } | State::Forced { .. })
    }

    pub fn name(&self) -> &'static str {
        match self {
            State::Open { .. } => "open",
            State::Closed { .. } => "closed",
            State::Paused => "paused",
            State::Forced { .. } => "forced",
            State::Draining => "draining",
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScheduleError {
    #[error("unknown time zone")]
    BadZone,
    #[error("bad window")]
    BadWindow,
}

pub fn validate(windows: &[Window]) -> Result<(), ScheduleError> {
    if windows.iter().all(|w| {
        w.weekday <= 6
            && w.start_min < 1440
            && (1..=1440).contains(&w.end_min)
            && w.end_min > w.start_min
    }) {
        Ok(())
    } else {
        Err(ScheduleError::BadWindow)
    }
}

pub fn evaluate(spec: &Spec, now_unix: i64) -> Result<State, ScheduleError> {
    validate(&spec.windows)?;
    let tz = TimeZone::get(&spec.tz).map_err(|_| ScheduleError::BadZone)?;
    if spec.draining {
        return Ok(State::Draining);
    }
    let mode_live = spec.mode_until.is_none_or(|u| now_unix < u);
    match spec.mode {
        Mode::Paused if mode_live => return Ok(State::Paused),
        Mode::Forced if mode_live => {
            return Ok(State::Forced {
                until: spec.mode_until,
            });
        }
        _ => {}
    }
    if spec.windows.is_empty() {
        return Ok(State::Open { ends_at: i64::MAX });
    }
    let now = Timestamp::from_second(now_unix).map_err(|_| ScheduleError::BadZone)?;
    let runs = intervals(&spec.windows, &tz, &now.to_zoned(tz.clone()));
    for (a, b) in &runs {
        if *a <= now_unix && now_unix < *b {
            return Ok(State::Open { ends_at: *b });
        }
    }
    Ok(State::Closed {
        next_open: runs.iter().map(|(a, _)| *a).find(|a| *a > now_unix),
    })
}

/// Merged [start, end) runs in unix seconds, from yesterday to 8 days ahead. Sorted.
fn intervals(windows: &[Window], tz: &TimeZone, now: &Zoned) -> Vec<(i64, i64)> {
    let today = now.date();
    let mut v: Vec<(i64, i64)> = vec![];
    for d in -1i64..=8 {
        let Ok(date) = today.checked_add(d.days()) else {
            continue;
        };
        let wd = date.weekday().to_monday_zero_offset();
        for w in windows
            .iter()
            .filter(|w| i8::try_from(w.weekday).is_ok_and(|x| x == wd))
        {
            let at = |m: u16| -> Option<i64> {
                let (date, m) = if m >= 1440 {
                    (date.checked_add(1.day()).ok()?, 0)
                } else {
                    (date, m)
                };
                let t = civil::time(i8::try_from(m / 60).ok()?, i8::try_from(m % 60).ok()?, 0, 0);
                date.to_datetime(t)
                    .to_zoned(tz.clone())
                    .ok()
                    .map(|z| z.timestamp().as_second())
            };
            if let (Some(a), Some(b)) = (at(w.start_min), at(w.end_min))
                && b > a
            {
                v.push((a, b));
            }
        }
    }
    v.sort_unstable();
    let mut merged: Vec<(i64, i64)> = vec![];
    for (a, b) in v {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        s.parse::<Timestamp>().unwrap().as_second()
    }
    fn w(weekday: u8, from: (u16, u16), to: (u16, u16)) -> Window {
        Window {
            weekday,
            start_min: from.0 * 60 + from.1,
            end_min: to.0 * 60 + to.1,
        }
    }
    fn spec(tz: &str, windows: Vec<Window>) -> Spec {
        Spec {
            mode: Mode::Auto,
            mode_until: None,
            tz: tz.into(),
            windows,
            draining: false,
        }
    }

    // 2026-03-02 is a Monday.
    #[test]
    fn midnight_crossing_window_is_one_run() {
        // Mon 22:00-24:00 + Tue 00:00-02:00, UTC.
        let s = spec("UTC", vec![w(0, (22, 0), (24, 0)), w(1, (0, 0), (2, 0))]);
        let cases = [
            (
                "2026-03-02T21:59:59Z",
                State::Closed {
                    next_open: Some(ts("2026-03-02T22:00:00Z")),
                },
            ),
            (
                "2026-03-02T22:00:00Z",
                State::Open {
                    ends_at: ts("2026-03-03T02:00:00Z"),
                },
            ),
            (
                "2026-03-02T23:59:59Z",
                State::Open {
                    ends_at: ts("2026-03-03T02:00:00Z"),
                },
            ),
            (
                "2026-03-03T00:00:00Z",
                State::Open {
                    ends_at: ts("2026-03-03T02:00:00Z"),
                },
            ), // no gap at midnight
            (
                "2026-03-03T01:59:59Z",
                State::Open {
                    ends_at: ts("2026-03-03T02:00:00Z"),
                },
            ),
            (
                "2026-03-03T02:00:00Z",
                State::Closed {
                    next_open: Some(ts("2026-03-09T22:00:00Z")),
                },
            ),
        ];
        for (now, want) in cases {
            assert_eq!(evaluate(&s, ts(now)).unwrap(), want, "{now}");
        }
    }

    #[test]
    fn local_zone_shifts_the_window() {
        // 22:00-24:00 Monday in Vienna (UTC+1 in March before DST) = 21:00 UTC.
        let s = spec("Europe/Vienna", vec![w(0, (22, 0), (24, 0))]);
        assert_eq!(
            evaluate(&s, ts("2026-03-02T20:59:59Z")).unwrap(),
            State::Closed {
                next_open: Some(ts("2026-03-02T21:00:00Z"))
            }
        );
        assert_eq!(
            evaluate(&s, ts("2026-03-02T21:00:00Z")).unwrap(),
            State::Open {
                ends_at: ts("2026-03-02T23:00:00Z")
            }
        );
    }

    #[test]
    fn dst_start_day() {
        // New York, Sunday 2026-03-08: 02:00 -> 03:00 (clocks jump). Sunday = weekday 6.
        // Window 01:00-02:30 local. 02:30 does not exist, so it ends at 03:30 EDT = 07:30Z.
        let s = spec("America/New_York", vec![w(6, (1, 0), (2, 30))]);
        assert_eq!(
            evaluate(&s, ts("2026-03-08T05:59:59Z")).unwrap(),
            State::Closed {
                next_open: Some(ts("2026-03-08T06:00:00Z"))
            }
        ); // 00:59 EST
        assert_eq!(
            evaluate(&s, ts("2026-03-08T06:00:00Z")).unwrap(),
            State::Open {
                ends_at: ts("2026-03-08T07:30:00Z")
            }
        ); // 01:00 EST
        assert_eq!(
            evaluate(&s, ts("2026-03-08T07:29:59Z")).unwrap(),
            State::Open {
                ends_at: ts("2026-03-08T07:30:00Z")
            }
        );
        assert!(matches!(
            evaluate(&s, ts("2026-03-08T07:30:00Z")).unwrap(),
            State::Closed { .. }
        ));
        // A window starting inside the gap starts when the gap ends: 02:30 -> 03:30 EDT = 07:30Z.
        let g = spec("America/New_York", vec![w(6, (2, 30), (4, 0))]);
        assert_eq!(
            evaluate(&g, ts("2026-03-08T07:00:00Z")).unwrap(),
            State::Closed {
                next_open: Some(ts("2026-03-08T07:30:00Z"))
            }
        );
    }

    #[test]
    fn dst_end_day() {
        // New York, Sunday 2026-11-01: 02:00 EDT -> 01:00 EST (hour repeats).
        // Window 00:30-02:30 local: starts 00:30 EDT = 04:30Z, ends 02:30 EST = 07:30Z. Three clock hours.
        let s = spec("America/New_York", vec![w(6, (0, 30), (2, 30))]);
        assert_eq!(
            evaluate(&s, ts("2026-11-01T04:30:00Z")).unwrap(),
            State::Open {
                ends_at: ts("2026-11-01T07:30:00Z")
            }
        );
        assert_eq!(
            evaluate(&s, ts("2026-11-01T06:30:00Z")).unwrap(),
            State::Open {
                ends_at: ts("2026-11-01T07:30:00Z")
            },
            "second 01:30 is still inside"
        );
        assert!(matches!(
            evaluate(&s, ts("2026-11-01T07:30:00Z")).unwrap(),
            State::Closed { .. }
        ));
    }

    #[test]
    fn modes() {
        let base = spec("UTC", vec![w(0, (8, 0), (9, 0))]);
        let inside = ts("2026-03-02T08:30:00Z");
        let outside = ts("2026-03-02T12:00:00Z");
        let paused = Spec {
            mode: Mode::Paused,
            ..base.clone()
        };
        assert_eq!(
            evaluate(&paused, inside).unwrap(),
            State::Paused,
            "paused beats an open window"
        );
        let forced = Spec {
            mode: Mode::Forced,
            ..base.clone()
        };
        assert_eq!(
            evaluate(&forced, outside).unwrap(),
            State::Forced { until: None }
        );
        // forced until 13:00
        let until = ts("2026-03-02T13:00:00Z");
        let fu = Spec {
            mode: Mode::Forced,
            mode_until: Some(until),
            ..base.clone()
        };
        assert_eq!(
            evaluate(&fu, outside).unwrap(),
            State::Forced { until: Some(until) }
        );
        assert!(
            matches!(evaluate(&fu, until).unwrap(), State::Closed { .. }),
            "expired: back to windows"
        );
        assert!(matches!(
            evaluate(&fu, ts("2026-03-09T08:10:00Z")).unwrap(),
            State::Open { .. }
        ));
        // paused until 13:00: window at 08:30 is blocked only before the deadline
        let pu = Spec {
            mode: Mode::Paused,
            mode_until: Some(until),
            ..base.clone()
        };
        assert_eq!(evaluate(&pu, outside).unwrap(), State::Paused);
        assert!(matches!(
            evaluate(&pu, ts("2026-03-09T08:30:00Z")).unwrap(),
            State::Open { .. }
        ));
        // drain beats everything, forced included
        let dr = Spec {
            draining: true,
            mode: Mode::Forced,
            ..base
        };
        assert_eq!(evaluate(&dr, inside).unwrap(), State::Draining);
    }

    #[test]
    fn no_windows_means_no_restriction_and_bad_input_is_an_error() {
        assert_eq!(
            evaluate(&spec("UTC", vec![]), 0).unwrap(),
            State::Open { ends_at: i64::MAX }
        );
        let paused = Spec {
            mode: Mode::Paused,
            ..spec("UTC", vec![])
        };
        assert_eq!(evaluate(&paused, 0).unwrap(), State::Paused);
        assert_eq!(
            evaluate(&spec("Mars/Olympus", vec![]), 0),
            Err(ScheduleError::BadZone)
        );
        for bad in [
            w(7, (1, 0), (2, 0)),
            Window {
                weekday: 0,
                start_min: 600,
                end_min: 600,
            },
            Window {
                weekday: 0,
                start_min: 0,
                end_min: 1441,
            },
        ] {
            assert_eq!(
                evaluate(&spec("UTC", vec![bad]), 0),
                Err(ScheduleError::BadWindow)
            );
        }
    }

    #[test]
    fn allows_work_only_when_open_or_forced() {
        assert!(
            State::Open { ends_at: 1 }.allows_work() && State::Forced { until: None }.allows_work()
        );
        assert!(
            ![
                State::Closed { next_open: None },
                State::Paused,
                State::Draining
            ]
            .iter()
            .any(State::allows_work)
        );
    }
}
