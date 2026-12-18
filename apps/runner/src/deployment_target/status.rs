//! Closed deployment-attempt lifecycle for unified targets (stack spec §3.2).
//!
//! One persisted enum, one transition table. Every writer lives in
//! [`super::store`] and reports `Applied` / `Refused`; nothing sets a status
//! unconditionally, and no caller compares status strings or combines flags
//! to infer a state — branch this enum exhaustively.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Queued: desired advanced (generation bumped)
//!   Queued --> Building: claim_heavy_slot (generation matches)
//!   Queued --> Superseded: newer desired_sha coalesced
//!   Queued --> Cancelled: operator/API cancel
//!   Building --> Checking: artifact_ready
//!   Building --> Failed: build_error / timeout / oom
//!   Building --> Cancelled: cancel (kill proc/container)
//!   Checking --> Staging: checks_passed (or none required)
//!   Checking --> Failed: check_failed / stale_sha
//!   Staging --> Migrating: candidate_fleet_healthy
//!   Staging --> Failed: boot_timeout / health_failed
//!   Migrating --> Activating: d1_migrations_ok
//!   Migrating --> Failed: migration_error (old route untouched)
//!   Activating --> Serving: route_flipped (generation matches)
//!   Activating --> Superseded: newer generation won
//!   Serving --> Superseded: next deployment activated
//!   Serving --> Stopped: operator stop / rollback
//! ```
//!
//! Terminal states (`Serving`, `Superseded`, `Failed`, `Cancelled`,
//! `Stopped`) are their own predecessor only, plus the legal closers above:
//! a finished row never moves again, and a retry of an already-applied close
//! (republished `Serving`, re-reported `Failed`) is idempotent instead of a
//! second transition.
//!
//! `Cancelled` deliberately has no `Activating` predecessor: cancelling
//! mid-route-flip would split the edge from the database. An activation that
//! lost its generation is refused as stale; the reconciler supersedes it
//! explicitly instead.

/// One attempt's persisted state. Stored as lowercase TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
pub enum TargetDeployStatus {
    Queued,
    Building,
    Checking,
    Staging,
    Migrating,
    Activating,
    Serving,
    Superseded,
    Failed,
    Cancelled,
    Stopped,
}

impl TargetDeployStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Building => "building",
            Self::Checking => "checking",
            Self::Staging => "staging",
            Self::Migrating => "migrating",
            Self::Activating => "activating",
            Self::Serving => "serving",
            Self::Superseded => "superseded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
        }
    }

    /// Still running: holds no durable promise about what serves traffic.
    pub fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Building
                | Self::Checking
                | Self::Staging
                | Self::Migrating
                | Self::Activating
        )
    }

    /// Closed: the row, its log and its error never change again, except for
    /// the idempotent self-rewrite its own predecessor entry allows.
    // REMAINDER (Delivery): read by the activation publisher + reconciler
    // loop, not yet landed.
    #[allow(dead_code)]
    pub fn is_terminal(self) -> bool {
        !self.is_in_flight()
    }

    /// The states a row may hold immediately before it is written as `self`:
    /// the one transition table for the guarded writers. See the module doc
    /// for the diagram each entry comes from.
    pub fn predecessors(self) -> &'static [TargetDeployStatus] {
        match self {
            Self::Queued => &[Self::Queued],
            Self::Building => &[Self::Queued, Self::Building],
            Self::Checking => &[Self::Building, Self::Checking],
            Self::Staging => &[Self::Checking, Self::Staging],
            Self::Migrating => &[Self::Staging, Self::Migrating],
            Self::Activating => &[Self::Migrating, Self::Activating],
            Self::Serving => &[Self::Activating, Self::Serving],
            // A newer generation wins over anything that has not served;
            // the previously serving row is superseded when the next one
            // activates.
            Self::Superseded => &[
                Self::Queued,
                Self::Building,
                Self::Checking,
                Self::Staging,
                Self::Migrating,
                Self::Activating,
                Self::Serving,
                Self::Superseded,
            ],
            Self::Failed => &[
                Self::Queued,
                Self::Building,
                Self::Checking,
                Self::Staging,
                Self::Migrating,
                Self::Activating,
                Self::Failed,
            ],
            // Pre-activation stages only: never out of `Activating`, where a
            // route flip may already be in flight.
            Self::Cancelled => &[
                Self::Queued,
                Self::Building,
                Self::Checking,
                Self::Staging,
                Self::Migrating,
                Self::Cancelled,
            ],
            Self::Stopped => &[Self::Serving, Self::Stopped],
        }
    }
}

/// Which target a row belongs to: the app's single production target, or one
/// preview row per source ref. Stored as lowercase TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
pub enum TargetKind {
    Production,
    Preview,
}

impl TargetKind {
    // REMAINDER (Delivery): read by the activation publisher + reconciler
    // loop, not yet landed.
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Preview => "preview",
        }
    }
}

/// Why one attempt row exists: set once at creation, never rewritten. A
/// rollback that then fails is still a rollback. Stored as lowercase TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
pub enum TargetIntent {
    Deploy,
    Rollback,
    Resume,
    /// A prebuilt upload from the Void platform surface (stack spec §13): the
    /// row's SHA is the synthetic mirror commit, not a pushed source SHA.
    /// Drives exactly like a deploy; recorded distinctly for Replay
    /// eligibility (only a pushed client SHA replays).
    Upload,
}

impl TargetIntent {
    // REMAINDER (Delivery): read by the activation publisher + reconciler
    // loop, not yet landed.
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Rollback => "rollback",
            Self::Resume => "resume",
            Self::Upload => "upload",
        }
    }
}

/// Why a target is pinned: an operator stop, or a rollback to an older SHA.
/// Stored as lowercase TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
pub enum PinReason {
    Stop,
    Rollback,
}

impl PinReason {
    // REMAINDER (Delivery): read by the activation publisher + reconciler
    // loop, not yet landed.
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Rollback => "rollback",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transition table is total: every variant names at least itself or
    /// a real predecessor, and exactly the terminal set refuses fresh work.
    #[test]
    fn transition_table_covers_every_state() {
        for status in [
            TargetDeployStatus::Queued,
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
            TargetDeployStatus::Serving,
            TargetDeployStatus::Superseded,
            TargetDeployStatus::Failed,
            TargetDeployStatus::Cancelled,
            TargetDeployStatus::Stopped,
        ] {
            assert!(
                !status.predecessors().is_empty(),
                "{status:?} names no predecessor"
            );
            assert_eq!(
                status.is_terminal(),
                !status.is_in_flight(),
                "{status:?} must be exactly one of terminal / in-flight"
            );
        }
        for terminal in [
            TargetDeployStatus::Serving,
            TargetDeployStatus::Superseded,
            TargetDeployStatus::Failed,
            TargetDeployStatus::Cancelled,
            TargetDeployStatus::Stopped,
        ] {
            assert!(terminal.is_terminal(), "{terminal:?} must be terminal");
            assert!(
                terminal.predecessors().contains(&terminal),
                "{terminal:?} must allow its idempotent self-rewrite"
            );
        }
        // Cancelling mid-route-flip is refused: activation races resolve
        // through the generation guard, never through Cancelled.
        assert!(!TargetDeployStatus::Cancelled
            .predecessors()
            .contains(&TargetDeployStatus::Activating));
    }
}
