//! OS update runs: one machine at a time, every step explicit.
//! CHECKING -> AWAITING_APPROVAL -> APPROVED -> DRAINING -> INSTALLING -> REBOOT_REQUIRED -> REBOOTING -> DONE.
//! Any live state can end in FAILED.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RunState {
    Checking,
    AwaitingApproval,
    Approved,
    Draining,
    Installing,
    RebootRequired,
    Rebooting,
    Done,
    Failed,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checking => "CHECKING",
            Self::AwaitingApproval => "AWAITING_APPROVAL",
            Self::Approved => "APPROVED",
            Self::Draining => "DRAINING",
            Self::Installing => "INSTALLING",
            Self::RebootRequired => "REBOOT_REQUIRED",
            Self::Rebooting => "REBOOTING",
            Self::Done => "DONE",
            Self::Failed => "FAILED",
        }
    }

    pub fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }

    /// Legal moves. Nothing skips a step; in particular nothing reaches REBOOTING except from REBOOT_REQUIRED.
    pub fn can_go(self, to: Self) -> bool {
        use RunState::*;
        if to == Failed {
            return !self.is_final();
        }
        matches!(
            (self, to),
            (Checking, AwaitingApproval)
                | (Checking, Done) // nothing to install
                | (AwaitingApproval, Approved)
                | (Approved, Draining)
                | (Draining, Installing)
                | (Installing, RebootRequired)
                | (Installing, Done)
                | (RebootRequired, Rebooting)
                | (Rebooting, Done)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RunState::*;

    const ALL: [RunState; 9] = [
        Checking,
        AwaitingApproval,
        Approved,
        Draining,
        Installing,
        RebootRequired,
        Rebooting,
        Done,
        Failed,
    ];

    #[test]
    fn happy_path_is_allowed_and_nothing_skips() {
        for w in [
            Checking,
            AwaitingApproval,
            Approved,
            Draining,
            Installing,
            RebootRequired,
            Rebooting,
            Done,
        ]
        .windows(2)
        {
            assert!(w[0].can_go(w[1]), "{:?} -> {:?}", w[0], w[1]);
        }
        for from in ALL {
            for to in ALL {
                if to == Rebooting && from != RebootRequired {
                    assert!(!from.can_go(to), "{from:?} must not reach REBOOTING");
                }
                if to == Installing && from != Draining {
                    assert!(!from.can_go(to), "{from:?} must not reach INSTALLING");
                }
            }
        }
    }

    #[test]
    fn final_states_are_final_and_live_states_can_fail() {
        for to in ALL {
            assert!(!Done.can_go(to) && !Failed.can_go(to));
        }
        assert!(
            ALL.iter()
                .filter(|s| !s.is_final())
                .all(|s| s.can_go(Failed))
        );
    }
}
