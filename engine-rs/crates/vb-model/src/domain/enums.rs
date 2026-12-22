//! Domain enums from `sandbox/src/core/state.ts` and `sandbox/src/config.ts`.
//!
//! These are the *validated* domain-level variants. The tolerant wire readers
//! (`dto::last_exit`) accept only these exact spellings and reject unknown ones
//! (CD-06: "unknown kind/reason/failure values" are rejected), staying
//! deliberately separate from the tolerant *wire* shape (RS-01).

/// The six recorded reasons for a `stopped` `last-exit`
/// (`state.ts` STOP_REASONS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopReason {
    UserStop,
    GraceTimeout,
    WorkerCrash,
    Reaped,
    HostShutdown,
    Unknown,
}

impl StopReason {
    pub const ALL: [StopReason; 6] = [
        StopReason::UserStop,
        StopReason::GraceTimeout,
        StopReason::WorkerCrash,
        StopReason::Reaped,
        StopReason::HostShutdown,
        StopReason::Unknown,
    ];

    /// The wire spelling (also used in the one-line `stateLine` rendering).
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::UserStop => "user-stop",
            StopReason::GraceTimeout => "grace-timeout",
            StopReason::WorkerCrash => "worker-crash",
            StopReason::Reaped => "reaped",
            StopReason::HostShutdown => "host-shutdown",
            StopReason::Unknown => "unknown",
        }
    }

    /// Parse the wire spelling; `None` for unknown values (fail-closed).
    pub fn parse(s: &str) -> Option<StopReason> {
        StopReason::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// Failure subtypes recorded for a `failed` `last-exit`
/// (`state.ts` FAILURE_KINDS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureKind {
    BootTimeout,
    QemuExit,
    ConfigError,
}

impl FailureKind {
    pub const ALL: [FailureKind; 3] = [
        FailureKind::BootTimeout,
        FailureKind::QemuExit,
        FailureKind::ConfigError,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::BootTimeout => "boot-timeout",
            FailureKind::QemuExit => "qemu-exit",
            FailureKind::ConfigError => "config-error",
        }
    }

    pub fn parse(s: &str) -> Option<FailureKind> {
        FailureKind::ALL.into_iter().find(|f| f.as_str() == s)
    }
}

/// Derived VM states (`state.ts` VmState).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VmState {
    Starting,
    Running,
    Stopping,
    Stopped,
    Orphaned,
    Failed,
}

impl VmState {
    pub fn as_str(self) -> &'static str {
        match self {
            VmState::Starting => "starting",
            VmState::Running => "running",
            VmState::Stopping => "stopping",
            VmState::Stopped => "stopped",
            VmState::Orphaned => "orphaned",
            VmState::Failed => "failed",
        }
    }
}

/// Egress policy (`config.ts` EgressPolicy).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EgressPolicy {
    Allowlist,
    Denylist,
    None,
}

impl EgressPolicy {
    pub fn parse(s: &str) -> Option<EgressPolicy> {
        match s {
            "allowlist" => Some(EgressPolicy::Allowlist),
            "denylist" => Some(EgressPolicy::Denylist),
            "none" => Some(EgressPolicy::None),
            _ => None,
        }
    }
}
