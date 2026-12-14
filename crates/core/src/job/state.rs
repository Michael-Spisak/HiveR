//! Job state machine. One pure function. SQL applies its result inside a transaction.

use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobState {
    Pending,
    Running,
    Retrying,
    Done,
    Dead,
    Canceled,
}

impl JobState {
    pub const ALL: [JobState; 6] = [
        JobState::Pending,
        JobState::Running,
        JobState::Retrying,
        JobState::Done,
        JobState::Dead,
        JobState::Canceled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            JobState::Pending => "PENDING",
            JobState::Running => "RUNNING",
            JobState::Retrying => "RETRYING",
            JobState::Done => "DONE",
            JobState::Dead => "DEAD",
            JobState::Canceled => "CANCELED",
        }
    }

    /// `Dead` is terminal until an admin replays it, so it is not listed here.
    pub const fn is_terminal(self) -> bool {
        matches!(self, JobState::Done | JobState::Canceled)
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown job state: {0}")]
pub struct ParseStateError(String);

impl FromStr for JobState {
    type Err = ParseStateError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        JobState::ALL
            .into_iter()
            .find(|v| v.as_str() == s)
            .ok_or_else(|| ParseStateError(s.to_owned()))
    }
}

/// Why an agent reports a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    ExitCode,
    Timeout,
    Oom,
    Internal,
    /// Agent killed the job because cancel was requested.
    Canceled,
    /// Agent is draining. Not the job's fault: the attempt is not counted.
    DrainRequeue,
}

impl FailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            FailKind::ExitCode => "exit_code",
            FailKind::Timeout => "timeout",
            FailKind::Oom => "oom",
            FailKind::Internal => "internal",
            FailKind::Canceled => "canceled",
            FailKind::DrainRequeue => "drain_requeue",
        }
    }

    /// Value for `job_attempts.outcome`.
    pub const fn attempt_outcome(self) -> &'static str {
        match self {
            FailKind::ExitCode | FailKind::Internal => "failed",
            FailKind::Timeout => "timeout",
            FailKind::Oom => "oom",
            FailKind::Canceled => "canceled",
            FailKind::DrainRequeue => "drained",
        }
    }

    /// True when the failure counts in `job_counters.failed`.
    pub const fn counts_as_failure(self) -> bool {
        !matches!(self, FailKind::Canceled | FailKind::DrainRequeue)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Claim,
    Complete,
    Fail { kind: FailKind, retryable: bool },
    LeaseExpired,
    Cancel,
    Replay,
}

impl Event {
    const fn name(self) -> &'static str {
        match self {
            Event::Claim => "claim",
            Event::Complete => "complete",
            Event::Fail { .. } => "fail",
            Event::LeaseExpired => "lease_expired",
            Event::Cancel => "cancel",
            Event::Replay => "replay",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub state: JobState,
    pub attempt: i32,
    pub max_attempts: i32,
}

/// What the caller must write. Everything else stays as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub state: JobState,
    pub attempt: i32,
    /// New `run_at` is `now + backoff`. When false, `run_at` becomes `now`.
    pub backoff: bool,
    /// Set `cancel_requested` and keep the job running.
    pub cancel_requested: bool,
    /// Write a `dead_letters` row.
    pub dead_letter: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("illegal transition: {event} from {from}")]
pub struct TransitionError {
    pub from: JobState,
    pub event: &'static str,
}

pub fn transition(s: Snapshot, event: Event) -> Result<Outcome, TransitionError> {
    use JobState::*;
    let out = |state, attempt| Outcome {
        state,
        attempt,
        backoff: false,
        cancel_requested: false,
        dead_letter: false,
    };
    let illegal = || TransitionError {
        from: s.state,
        event: event.name(),
    };

    match (s.state, event) {
        (Pending | Retrying, Event::Claim) if s.attempt < s.max_attempts => {
            Ok(out(Running, s.attempt + 1))
        }
        (Running, Event::Complete) => Ok(out(Done, s.attempt)),
        (Running, Event::Fail { kind, retryable }) => Ok(match kind {
            FailKind::Canceled => out(Canceled, s.attempt),
            FailKind::DrainRequeue => out(Pending, (s.attempt - 1).max(0)),
            _ if retryable && s.attempt < s.max_attempts => Outcome {
                backoff: true,
                ..out(Retrying, s.attempt)
            },
            _ => Outcome {
                dead_letter: true,
                ..out(Dead, s.attempt)
            },
        }),
        (Running, Event::LeaseExpired) => Ok(if s.attempt < s.max_attempts {
            out(Pending, s.attempt)
        } else {
            Outcome {
                dead_letter: true,
                ..out(Dead, s.attempt)
            }
        }),
        (Pending | Retrying, Event::Cancel) => Ok(out(Canceled, s.attempt)),
        (Running, Event::Cancel) => Ok(Outcome {
            cancel_requested: true,
            ..out(Running, s.attempt)
        }),
        (Dead, Event::Replay) => Ok(out(Pending, 0)),
        _ => Err(illegal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn snap(state: JobState, attempt: i32, max: i32) -> Snapshot {
        Snapshot {
            state,
            attempt,
            max_attempts: max,
        }
    }
    fn fail(kind: FailKind, retryable: bool) -> Event {
        Event::Fail { kind, retryable }
    }

    #[test]
    fn happy_path() {
        let o = transition(snap(JobState::Pending, 0, 3), Event::Claim).unwrap();
        assert_eq!((o.state, o.attempt), (JobState::Running, 1));
        let o = transition(snap(JobState::Running, 1, 3), Event::Complete).unwrap();
        assert_eq!(o.state, JobState::Done);
    }

    #[test]
    fn retryable_failure_backs_off_then_dies_at_max() {
        let o = transition(
            snap(JobState::Running, 1, 3),
            fail(FailKind::ExitCode, true),
        )
        .unwrap();
        assert_eq!(o.state, JobState::Retrying);
        assert!(o.backoff && !o.dead_letter);
        let o = transition(
            snap(JobState::Running, 3, 3),
            fail(FailKind::ExitCode, true),
        )
        .unwrap();
        assert_eq!(o.state, JobState::Dead);
        assert!(o.dead_letter);
    }

    #[test]
    fn non_retryable_failure_is_dead_at_once() {
        let o = transition(
            snap(JobState::Running, 1, 5),
            fail(FailKind::Internal, false),
        )
        .unwrap();
        assert_eq!(o.state, JobState::Dead);
        assert!(o.dead_letter);
    }

    #[test]
    fn drain_requeue_gives_the_attempt_back() {
        let o = transition(
            snap(JobState::Running, 2, 5),
            fail(FailKind::DrainRequeue, true),
        )
        .unwrap();
        assert_eq!((o.state, o.attempt), (JobState::Pending, 1));
        let o = transition(
            snap(JobState::Running, 0, 5),
            fail(FailKind::DrainRequeue, true),
        )
        .unwrap();
        assert_eq!(o.attempt, 0);
    }

    #[test]
    fn lease_expiry_requeues_or_kills() {
        let o = transition(snap(JobState::Running, 2, 3), Event::LeaseExpired).unwrap();
        assert_eq!(o.state, JobState::Pending);
        let o = transition(snap(JobState::Running, 3, 3), Event::LeaseExpired).unwrap();
        assert_eq!(o.state, JobState::Dead);
    }

    #[test]
    fn cancel_rules() {
        for st in [JobState::Pending, JobState::Retrying] {
            assert_eq!(
                transition(snap(st, 1, 3), Event::Cancel).unwrap().state,
                JobState::Canceled
            );
        }
        let o = transition(snap(JobState::Running, 1, 3), Event::Cancel).unwrap();
        assert_eq!(o.state, JobState::Running);
        assert!(o.cancel_requested);
        let o = transition(
            snap(JobState::Running, 1, 3),
            fail(FailKind::Canceled, false),
        )
        .unwrap();
        assert_eq!(o.state, JobState::Canceled);
    }

    #[test]
    fn replay_only_from_dead() {
        let o = transition(snap(JobState::Dead, 5, 5), Event::Replay).unwrap();
        assert_eq!((o.state, o.attempt), (JobState::Pending, 0));
        for st in JobState::ALL.into_iter().filter(|s| *s != JobState::Dead) {
            assert!(transition(snap(st, 1, 5), Event::Replay).is_err());
        }
    }

    #[test]
    fn claim_refused_when_attempts_exhausted() {
        assert!(transition(snap(JobState::Pending, 3, 3), Event::Claim).is_err());
    }

    #[test]
    fn terminal_states_accept_nothing() {
        let events = [
            Event::Claim,
            Event::Complete,
            fail(FailKind::ExitCode, true),
            Event::LeaseExpired,
            Event::Cancel,
            Event::Replay,
        ];
        for st in [JobState::Done, JobState::Canceled] {
            for e in events {
                assert!(
                    transition(snap(st, 1, 3), e).is_err(),
                    "{st} accepted {e:?}"
                );
            }
        }
    }

    #[test]
    fn state_string_round_trip() {
        for st in JobState::ALL {
            assert_eq!(st.as_str().parse::<JobState>().unwrap(), st);
        }
        assert!("nope".parse::<JobState>().is_err());
    }

    fn any_kind() -> impl Strategy<Value = FailKind> {
        prop::sample::select(vec![
            FailKind::ExitCode,
            FailKind::Timeout,
            FailKind::Oom,
            FailKind::Internal,
            FailKind::Canceled,
            FailKind::DrainRequeue,
        ])
    }
    fn any_event() -> impl Strategy<Value = Event> {
        prop_oneof![
            Just(Event::Claim),
            Just(Event::Complete),
            (any_kind(), any::<bool>())
                .prop_map(|(kind, retryable)| Event::Fail { kind, retryable }),
            Just(Event::LeaseExpired),
            Just(Event::Cancel),
            Just(Event::Replay),
        ]
    }

    proptest! {
        /// Random event sequences from a fresh job never break the invariants.
        #[test]
        fn random_sequences_keep_invariants(
            max in 1i32..=6,
            events in prop::collection::vec(any_event(), 0..60),
        ) {
            let mut s = snap(JobState::Pending, 0, max);
            for e in events {
                let Ok(o) = transition(s, e) else { continue };
                prop_assert!(o.attempt >= 0 && o.attempt <= max);
                prop_assert!(!(o.backoff && o.state != JobState::Retrying));
                prop_assert!(!(o.dead_letter && o.state != JobState::Dead));
                prop_assert!(!(o.cancel_requested && o.state != JobState::Running));
                // Done and Canceled never leave.
                prop_assert!(!(s.state.is_terminal() && o.state != s.state));
                // Only a claim moves into Running from elsewhere.
                if o.state == JobState::Running && s.state != JobState::Running {
                    prop_assert_eq!(e, Event::Claim);
                    prop_assert_eq!(o.attempt, s.attempt + 1);
                }
                s = Snapshot { state: o.state, attempt: o.attempt, max_attempts: max };
            }
        }
    }
}
