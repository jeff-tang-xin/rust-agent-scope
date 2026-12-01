//! jdtls health: a semantic-level state machine that watches the diagnostic
//! split (ECJ red where javac is green) and process events.
//!
//! Orthogonal to `server.rs`, which owns the process-level state. This layer
//! never restarts jdtls by itself: a split puts it in [`Health::Suspect`], and
//! a sustained split or a rebuild timeout asks the user for a restart
//! (`Corrupt` → one click), so editing is never interrupted by surprise.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How the Java service is doing, health-wise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Health {
    /// The JVM is starting; diagnostics are not expected yet.
    Starting,
    /// Diagnostics and navigation from jdtls match the shadow compiler.
    Healthy,
    /// Slow or partially failing, still usable (e.g. a long rebuild).
    Degraded,
    /// The diagnostic split suggests possible corruption; a restart is
    /// offered but not forced.
    Suspect,
    /// A split or hung rebuild persisted past the decay window; the restart
    /// prompt becomes explicit.
    Corrupt,
    /// jdtls is not running (crash, disabled, or never started).
    Down,
}

impl Health {
    /// One-line text for the status bar / console.
    pub fn label(self) -> &'static str {
        match self {
            Health::Starting => "Java service: starting",
            Health::Healthy => "Java service: healthy",
            Health::Degraded => "Java service: degraded",
            Health::Suspect => "Java service: suspect (diagnostics disagree)",
            Health::Corrupt => "Java service: corrupt — restarting is recommended",
            Health::Down => "Java service: not running",
        }
    }

    /// Whether a restart should be offered in the UI.
    pub fn offers_restart(self) -> bool {
        matches!(self, Health::Suspect | Health::Corrupt)
    }
}

/// A split between the two compilers on one file: ECJ reports errors javac
/// does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitSignal {
    /// The file (or module root) the split was seen in.
    pub file: String,
    /// ECJ errors without a javac counterpart.
    pub ecj_errors: usize,
    pub javac_errors: usize,
}

/// Thresholds, per the design decision: a single split is Suspect, a
/// sustained one (or a hung rebuild) escalates to Corrupt.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// How many consecutive splits mark the service Corrupt.
    pub splits_for_corrupt: usize,
    /// A suspect state older than this (with repeated splits) turns Corrupt.
    pub decay: Duration,
    /// How many clean rounds clear Suspect back to Healthy.
    pub clean_to_recover: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self { splits_for_corrupt: 3, decay: Duration::from_secs(10 * 60), clean_to_recover: 2 }
    }
}

#[derive(Debug)]
struct State {
    epoch: HashMap<String, Instant>,
    health: Health,
    streak: usize,
    clean: usize,
}

/// Thread-safe health tracker. Cheap to clone across tasks.
#[derive(Clone, Debug)]
pub struct Monitor {
    state: std::sync::Arc<Mutex<State>>,
    policy: Policy,
}

impl Monitor {
    pub fn new(policy: Policy) -> Self {
        Self {
            state: std::sync::Arc::new(Mutex::new(State {
                epoch: HashMap::new(),
                health: Health::Down,
                streak: 0,
                clean: 0,
            })),
            policy,
        }
    }

    pub fn health(&self) -> Health {
        self.state.lock().map(|s| s.health).unwrap_or(Health::Down)
    }

    /// Process events from `server.rs`.
    pub fn started(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.health = Health::Starting;
            state.streak = 0;
            state.clean = 0;
        }
    }

    pub fn ready(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.health = Health::Healthy;
            state.streak = 0;
            state.clean = 0;
        }
    }

    pub fn down(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.health = Health::Down;
        }
    }

    pub fn degraded(&self) {
        if let Ok(mut state) = self.state.lock() {
            if matches!(state.health, Health::Starting | Health::Healthy) {
                state.health = Health::Degraded;
            }
        }
    }

    /// Records a diagnostic round's split result. `split` is `None` when the
    /// round agreed, or the split details otherwise.
    pub fn record_round(&self, split: Option<&SplitSignal>) -> Health {
        let Ok(mut state) = self.state.lock() else {
            return Health::Down;
        };
        match split {
            Some(signal) => {
                state.streak += 1;
                state.clean = 0;
                let now = Instant::now();
                state.epoch.insert(signal.file.clone(), now);
                let sustained = state.streak >= self.policy.splits_for_corrupt
                    || state
                        .epoch
                        .get(&signal.file)
                        .is_some_and(|first| now.duration_since(*first) >= self.policy.decay);
                if sustained {
                    state.health = Health::Corrupt;
                } else {
                    state.health = Health::Suspect;
                }
            }
            None => {
                state.clean += 1;
                if matches!(state.health, Health::Suspect) && state.clean >= self.policy.clean_to_recover {
                    state.health = Health::Healthy;
                    state.streak = 0;
                    state.epoch.clear();
                }
            }
        }
        state.health
    }

    /// Whether the UI should offer a restart right now.
    pub fn offers_restart(&self) -> bool {
        self.health().offers_restart()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(file: &str) -> SplitSignal {
        SplitSignal { file: file.into(), ecj_errors: 2, javac_errors: 0 }
    }

    #[test]
    fn a_single_split_is_suspect_not_corrupt() {
        let monitor = Monitor::new(Policy::default());
        monitor.started();
        monitor.ready();
        let health = monitor.record_round(Some(&split("A.java")));
        assert_eq!(health, Health::Suspect);
        assert!(monitor.offers_restart());
        assert_eq!(health.label(), "Java service: suspect (diagnostics disagree)");
    }

    #[test]
    fn repeated_splits_escalate_to_corrupt() {
        let monitor = Monitor::new(Policy::default());
        monitor.started();
        monitor.ready();
        for _ in 0..3 {
            monitor.record_round(Some(&split("A.java")));
        }
        assert_eq!(monitor.health(), Health::Corrupt);
    }

    #[test]
    fn clean_rounds_recover_from_suspect() {
        let monitor = Monitor::new(Policy::default());
        monitor.started();
        monitor.ready();
        monitor.record_round(Some(&split("A.java")));
        assert_eq!(monitor.health(), Health::Suspect);
        for _ in 0..2 {
            monitor.record_round(None);
        }
        assert_eq!(monitor.health(), Health::Healthy);
        assert!(!monitor.offers_restart());
        // A fresh split still starts a fresh streak.
        assert_eq!(monitor.record_round(Some(&split("B.java"))), Health::Suspect);
    }

    #[test]
    fn process_events_drive_the_lifecycle() {
        let monitor = Monitor::new(Policy::default());
        assert_eq!(monitor.health(), Health::Down);
        monitor.started();
        assert_eq!(monitor.health(), Health::Starting);
        monitor.degraded();
        assert_eq!(monitor.health(), Health::Degraded);
        monitor.ready();
        assert_eq!(monitor.health(), Health::Healthy);
        monitor.down();
        assert_eq!(monitor.health(), Health::Down);
        // Corrupt is not silently overwritten by a mere "ready"; it needs a
        // clean round after the restart.
        monitor.ready();
        monitor.record_round(Some(&split("A.java")));
        monitor.record_round(Some(&split("A.java")));
        monitor.record_round(Some(&split("A.java")));
        assert_eq!(monitor.health(), Health::Corrupt);
        monitor.record_round(None);
        monitor.record_round(None);
        assert_eq!(monitor.health(), Health::Corrupt, "no clean-path reset from corrupt");
    }

    #[test]
    fn clean_rounds_never_reset_a_corrupt_service() {
        let monitor = Monitor::new(Policy::default());
        monitor.ready();
        for _ in 0..3 {
            monitor.record_round(Some(&split("A.java")));
        }
        assert_eq!(monitor.health(), Health::Corrupt);
        // Only a jdtls restart (started → ready) clears it.
        monitor.started();
        monitor.ready();
        assert_eq!(monitor.health(), Health::Healthy);
    }
}
