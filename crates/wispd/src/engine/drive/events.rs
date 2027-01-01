//! Internal typed messages and bounded queues for the split desktop-control loop.
//!
//! Raw frames, window snapshots, accessibility trees, and unredacted actions stay
//! private to `wispd`. The coordinator emits redacted `wisp_protocol::TaskEvent`
//! values for external observers (#66).
use super::{Observation, Scene, Step, timing::ReplyTiming};
use crate::{linux::desktop::Window, provider::Proposal};
use anyhow::Result;
use std::sync::Arc;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

/// Small, bounded queue capacities between the parts of the desktop control loop.
pub(super) const PERCEPTION_QUEUE: usize = 4;
pub(super) const PLANNER_QUEUE: usize = 4;
pub(super) const EXECUTOR_QUEUE: usize = 8;

/// Identifies one task execution, unique across consecutive tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TaskId(pub u64);

/// Monotonic per-task observation version assigned by perception.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct ScreenVersion(pub u64);

impl ScreenVersion {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// A desktop metadata snapshot (windows + AT-SPI) tagged with its version.
#[derive(Clone)]
pub(super) struct VersionedScene {
    pub version: ScreenVersion,
    pub scene: Arc<Scene>,
}

/// A full desktop observation (scene + captured frame) tagged with its version.
#[derive(Clone)]
pub(super) struct VersionedObservation {
    pub version: ScreenVersion,
    pub observation: Arc<Observation>,
}

/// One validated action queued for the executor, carrying the task,
/// the screen version it was planned from, and the verified current screen version.
#[derive(Clone, Debug)]
pub(super) struct PlannedAction {
    pub task_id: TaskId,
    pub planned_version: ScreenVersion,
    pub screen_version: ScreenVersion,
    pub step: Step,
    pub expected_focus: Option<u64>,
    pub launch_path: Option<String>,
}

/// Each plan gets a private one-shot reply. A failure also invalidates the plan.
pub(super) enum WatchEvent {
    ScreenChanged,
    Disarmed,
}

/// Requests sent by the coordinator to the perception worker.
pub(super) enum PerceptionCommand {
    Watch {
        task_id: TaskId,
        expected: Arc<Scene>,
        disarm: oneshot::Receiver<()>,
        watch_tx: oneshot::Sender<Result<WatchEvent>>,
    },
    /// Read initial windows + AT-SPI metadata (no screenshot yet).
    ReadInitial { task_id: TaskId },
    /// Start capture (if not started) and capture the first screenshot for `scene`.
    CaptureInitial {
        task_id: TaskId,
        step_number: u32,
        scene: Arc<Scene>,
    },
    /// Freeze the HUD before a post-action observation loop.
    FreezeHud { task_id: TaskId, step_number: u32 },
    /// Authoritative synchronous recheck of windows + AT-SPI against `expected_version`.
    Recheck {
        task_id: TaskId,
        expected_version: ScreenVersion,
        expected_scene: Arc<Scene>,
    },
    /// Capture a fresh observation (frame + scene), advancing `ScreenVersion`.
    ObserveFresh {
        task_id: TaskId,
        step_number: u32,
        /// The screen before a launch or focus, whose HUD is already frozen. Waits for the
        /// window to finish appearing. Otherwise freezes the HUD first.
        opened: Option<(VersionedObservation, Step)>,
    },
    /// Read active windows (with password-manager guard) during a launch/focus wait.
    ReadActiveWindows { task_id: TaskId },
    /// Freeze HUD and wait for visual settle after an action, returning the next observation.
    ObserveSettle {
        task_id: TaskId,
        step_number: u32,
        previous: VersionedObservation,
        step: Step,
    },
}

/// Events emitted by the perception worker back to the coordinator.
pub(super) enum PerceptionEvent {
    InitialScene {
        task_id: TaskId,
        result: Result<VersionedScene>,
        observe_ms: u128,
    },
    HudFrozen {
        task_id: TaskId,
        result: Result<()>,
    },
    ObservationReady {
        task_id: TaskId,
        result: Result<VersionedObservation>,
        observe_ms: u128,
    },
    RecheckResult {
        task_id: TaskId,
        expected_version: ScreenVersion,
        result: Result<bool>,
        observe_ms: u128,
    },
    ActiveWindows {
        task_id: TaskId,
        result: Result<Vec<Window>>,
    },
    Settled {
        task_id: TaskId,
        result: Result<(VersionedObservation, bool)>,
        observe_ms: u128,
    },
}

/// Requests sent by the coordinator to the planner worker.
pub(super) enum PlannerCommand {
    /// Resolve the active vision model label once before the first cloud turn.
    ResolveModel { task_id: TaskId },
    /// Ask the configured provider for the next proposal from `screen_version`.
    Plan {
        task_id: TaskId,
        screen_version: ScreenVersion,
        context: String,
        jpeg: Vec<u8>,
        profile: bool,
    },
}

/// Events emitted by the planner worker back to the coordinator.
pub(super) enum PlannerEvent {
    ModelResolved {
        task_id: TaskId,
        result: Result<String>,
    },
    PlanCancelled {
        infer_ms: u128,
        task_id: TaskId,
        screen_version: ScreenVersion,
    },
    ProposalReady {
        task_id: TaskId,
        screen_version: ScreenVersion,
        reply: Result<Proposal>,
        infer_ms: u128,
        reply_timing: ReplyTiming,
    },
}

/// Requests sent by the coordinator to the executor worker.
/// Only the executor may send desktop input or window focus changes.
pub(super) enum ExecutorCommand {
    /// Execute one validated desktop action planned from `(task_id, screen_version)`.
    Execute(PlannedAction),
    /// Raise an unfocused newly launched window (GNOME/KDE `launches_unfocused` path).
    FocusWindow {
        task_id: TaskId,
        screen_version: ScreenVersion,
        window_id: u64,
    },
}

/// Events emitted by the executor worker back to the coordinator.
pub(super) enum ExecutorEvent {
    Executed {
        task_id: TaskId,
        screen_version: ScreenVersion,
        dispatched_at: Option<Instant>,
        result: Result<()>,
    },
    WindowFocused {
        task_id: TaskId,
        screen_version: ScreenVersion,
        result: Result<()>,
    },
}

/// Drain every pending item from a bounded receiver without processing it.
pub(super) fn drain_queue<T>(rx: &mut mpsc::Receiver<T>) -> usize {
    let mut dropped = 0;
    while rx.try_recv().is_ok() {
        dropped += 1;
    }
    dropped
}
