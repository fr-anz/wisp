//! Coordinates perception, planning and execution over bounded queues.
//!
//! Only the executor sends desktop input or window focus changes. Every queued
//! action carries the task and screen version it was planned from. External
//! observers receive only redacted `wisp_protocol::TaskEvent` messages.
use super::{
    Controlling, Engine, LaunchTarget, Progress, Step,
    events::{
        EXECUTOR_QUEUE, ExecutorCommand, ExecutorEvent, PERCEPTION_QUEUE, PLANNER_QUEUE,
        PerceptionCommand, PerceptionEvent, PlannedAction, PlannerCommand, PlannerEvent,
        ScreenVersion, TaskId, VersionedObservation, VersionedScene, WatchEvent, drain_queue,
    },
    executor::{ExecutorBackend, run_executor},
    find_entry, launch_entry,
    perception::{PerceptionBackend, run_perception},
    planner::{PlannerBackend, run_planner},
    timing::{self, StepTiming, TaskTiming},
};
use crate::{
    fastpath,
    linux::{self, desktop, desktop::Window},
    provider::{Kind, Proposal, safe},
};
use anyhow::{Context, Result, bail, ensure};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, sleep},
};
use wisp_protocol::{ControlState, TaskEvent};

pub(super) trait CoordinatorHooks {
    fn desktop_id_exists(&self, app: &str) -> bool;
    fn launch_entry(&self, app: &str) -> impl Future<Output = Result<(String, String)>> + Send;
    fn find_entry(&self, app: &str) -> impl Future<Output = Result<(String, String)>> + Send;
    fn installed_apps(&self) -> impl Future<Output = Result<String>> + Send;
    fn launches_unfocused(&self) -> bool;
}

pub(super) struct DesktopHooks;

impl CoordinatorHooks for DesktopHooks {
    fn desktop_id_exists(&self, app: &str) -> bool {
        let id = app.strip_suffix(".desktop").unwrap_or(app);
        linux::desktop_file(&[id]).is_ok()
    }

    async fn launch_entry(&self, app: &str) -> Result<(String, String)> {
        launch_entry(app).await
    }

    async fn find_entry(&self, app: &str) -> Result<(String, String)> {
        find_entry(app).await
    }

    async fn installed_apps(&self) -> Result<String> {
        Ok(tokio::task::spawn_blocking(|| {
            linux::installed_apps(|name| super::blocked(name) || fastpath::blocked(name))
        })
        .await?)
    }

    fn launches_unfocused(&self) -> bool {
        desktop::launches_unfocused()
    }
}

struct Channels {
    perception_tx: mpsc::Sender<PerceptionCommand>,
    perception_rx: mpsc::Receiver<PerceptionEvent>,
    planner_tx: mpsc::Sender<PlannerCommand>,
    planner_rx: mpsc::Receiver<PlannerEvent>,
    executor_tx: mpsc::Sender<ExecutorCommand>,
    executor_rx: mpsc::Receiver<ExecutorEvent>,
}

impl Channels {
    fn drain(&mut self) {
        self.perception_rx.close();
        self.planner_rx.close();
        self.executor_rx.close();
        drain_queue(&mut self.perception_rx);
        drain_queue(&mut self.planner_rx);
        drain_queue(&mut self.executor_rx);
    }
}

async fn send_cancellable<T>(
    tx: &mpsc::Sender<T>,
    item: T,
    cancel_rx: &mut watch::Receiver<u64>,
    epoch: u64,
) -> Result<()> {
    ensure!(*cancel_rx.borrow_and_update() == epoch, "Cancelled");
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => bail!("Cancelled"),
        sent = tx.send(item) => {
            if sent.is_err() {
                ensure!(*cancel_rx.borrow_and_update() == epoch, "Cancelled");
                bail!("Task worker stopped unexpectedly");
            }
            Ok(())
        }
    }
}

async fn recv_cancellable<T>(
    rx: &mut mpsc::Receiver<T>,
    cancel_rx: &mut watch::Receiver<u64>,
    epoch: u64,
) -> Result<T> {
    ensure!(*cancel_rx.borrow_and_update() == epoch, "Cancelled");
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => bail!("Cancelled"),
        event = rx.recv() => match event {
            Some(event) => Ok(event),
            None => {
                ensure!(*cancel_rx.borrow_and_update() == epoch, "Cancelled");
                bail!("Task worker stopped unexpectedly");
            }
        }
    }
}

struct Coordinator<'a, H> {
    engine: &'a Engine,
    task_id: TaskId,
    epoch: u64,
    started: Instant,
    hooks: H,
    channels: Channels,
    cancel_rx: watch::Receiver<u64>,
    completed_actions: usize,
    last_step: u32,
    ended: bool,
}

impl<H> Drop for Coordinator<'_, H> {
    fn drop(&mut self) {
        self.channels.drain();
        if !self.ended && self.engine.task_events.receiver_count() > 0 {
            let elapsed = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let _ = self.engine.task_events.send(TaskEvent::end(
                self.task_id.0,
                self.last_step,
                elapsed,
                "cancelled",
                self.completed_actions,
                "",
            ));
            self.ended = true;
        }
    }
}

struct RunState {
    current: VersionedObservation,
    last_point: Option<[u32; 2]>,
    progress: Progress,
    executed: Vec<String>,
    had_error: bool,
}

fn finish_plan(
    task_id: TaskId,
    screen_version: ScreenVersion,
    event: PlannerEvent,
    watched: WatchEvent,
    timing: &mut StepTiming,
) -> Result<Option<Result<Proposal>>> {
    match event {
        PlannerEvent::PlanCancelled {
            task_id: id,
            screen_version: version,
            infer_ms,
        } if id == task_id && version == screen_version => {
            timing.infer_ms = infer_ms;
            Ok(None)
        }
        PlannerEvent::ProposalReady {
            task_id: id,
            screen_version: version,
            reply,
            infer_ms,
            reply_timing,
        } if id == task_id && version == screen_version => {
            timing.infer_ms = infer_ms;
            timing.reply = reply_timing;
            Ok(match watched {
                WatchEvent::ScreenChanged => None,
                WatchEvent::Disarmed => Some(reply),
            })
        }
        _ => bail!("Unexpected planner event"),
    }
}

impl<'a, H: CoordinatorHooks> Coordinator<'a, H> {
    fn check(&self) -> Result<()> {
        ensure!(
            self.engine.state.lock().unwrap().epoch == self.epoch,
            "Cancelled"
        );
        Ok(())
    }

    fn emit(&self, build: impl FnOnce(u64) -> TaskEvent) {
        if self.engine.task_events.receiver_count() > 0 {
            let elapsed = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let _ = self.engine.task_events.send(build(elapsed));
        }
    }

    fn emit_end(&mut self, step: u32, status: &str, actions: usize, summary: &str) {
        if !self.ended {
            self.ended = true;
            self.emit(|ms| TaskEvent::end(self.task_id.0, step, ms, status, actions, summary));
        }
    }

    async fn read_initial_scene(&mut self) -> Result<(VersionedScene, u128)> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::ReadInitial { task_id },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::InitialScene {
                task_id: id,
                result,
                observe_ms,
            } if id == task_id => Ok((result?, observe_ms)),
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn capture_initial(
        &mut self,
        step_number: u32,
        scene: Arc<super::Scene>,
    ) -> Result<(VersionedObservation, u128)> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::CaptureInitial {
                task_id,
                step_number,
                scene,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::ObservationReady {
                task_id: id,
                result,
                observe_ms,
            } if id == task_id => Ok((result?, observe_ms)),
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn freeze_hud(&mut self, step_number: u32) -> Result<()> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::FreezeHud {
                task_id,
                step_number,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::HudFrozen {
                task_id: id,
                result,
            } if id == task_id => result,
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn recheck(
        &mut self,
        expected_version: ScreenVersion,
        expected_scene: Arc<super::Scene>,
    ) -> Result<(bool, u128)> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::Recheck {
                task_id,
                expected_version,
                expected_scene,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::RecheckResult {
                task_id: id,
                expected_version: version,
                result,
                observe_ms,
            } if id == task_id && version == expected_version => Ok((result?, observe_ms)),
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn observe_fresh(
        &mut self,
        step_number: u32,
        opened: Option<(VersionedObservation, Step)>,
    ) -> Result<(VersionedObservation, u128)> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::ObserveFresh {
                task_id,
                step_number,
                opened,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::ObservationReady {
                task_id: id,
                result,
                observe_ms,
            } if id == task_id => Ok((result?, observe_ms)),
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn read_active_windows(&mut self) -> Result<Vec<Window>> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::ReadActiveWindows { task_id },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::ActiveWindows {
                task_id: id,
                result,
            } if id == task_id => result,
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn observe_settle(
        &mut self,
        step_number: u32,
        previous: VersionedObservation,
        step: Step,
    ) -> Result<(VersionedObservation, bool, u128)> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::ObserveSettle {
                task_id,
                step_number,
                previous,
                step,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.perception_rx, &mut self.cancel_rx, epoch).await?
        {
            PerceptionEvent::Settled {
                task_id: id,
                result,
                observe_ms,
            } if id == task_id => {
                let (next, pixels) = result?;
                Ok((next, pixels, observe_ms))
            }
            _ => bail!("Unexpected perception event"),
        }
    }

    async fn resolve_model(&mut self) -> Result<String> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.planner_tx,
            PlannerCommand::ResolveModel { task_id },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.planner_rx, &mut self.cancel_rx, epoch).await? {
            PlannerEvent::ModelResolved {
                task_id: id,
                result,
            } if id == task_id => result,
            _ => bail!("Unexpected planner event"),
        }
    }

    async fn plan_step(
        &mut self,
        current: &VersionedObservation,
        context: String,
        jpeg: Vec<u8>,
        profile: bool,
        timing: &mut StepTiming,
    ) -> Result<Option<Result<Proposal>>> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        let screen_version = current.version;
        let (watch_tx, mut watch_rx) = oneshot::channel();
        let (disarm_tx, disarm) = oneshot::channel();
        send_cancellable(
            &self.channels.perception_tx,
            PerceptionCommand::Watch {
                task_id,
                expected: current.observation.scene.clone(),
                disarm,
                watch_tx,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        send_cancellable(
            &self.channels.planner_tx,
            PlannerCommand::Plan {
                task_id,
                screen_version,
                context,
                jpeg,
                profile,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        // Consume exactly one planner reply and one watch reply. Even if the model
        // wins, wait for disarm so a concurrent safety failure takes precedence.
        let (event, watched) = tokio::select! {
            biased;
            _ = self.cancel_rx.changed() => bail!("Cancelled"),
            result = &mut watch_rx => {
                let watched = match result {
                    Ok(watched) => watched?,
                    Err(_) => {
                        self.check()?;
                        bail!("Perception stopped");
                    }
                };
                let event = recv_cancellable(&mut self.channels.planner_rx, &mut self.cancel_rx, epoch).await?;
                (event, watched)
            }
            event = self.channels.planner_rx.recv() => {
                let _ = disarm_tx.send(());
                let watched = tokio::select! {
                    biased;
                    _ = self.cancel_rx.changed() => bail!("Cancelled"),
                    result = watch_rx => match result {
                        Ok(watched) => watched?,
                        Err(_) => {
                            self.check()?;
                            bail!("Perception stopped");
                        }
                    },
                };
                let Some(event) = event else {
                    self.check()?;
                    bail!("Planner stopped");
                };
                (event, watched)
            }
        };
        self.check()?;
        finish_plan(task_id, screen_version, event, watched, timing)
    }

    async fn execute_action(&mut self, action: PlannedAction) -> Result<Option<Instant>> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        let expected_version = action.screen_version;
        send_cancellable(
            &self.channels.executor_tx,
            ExecutorCommand::Execute(action),
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.executor_rx, &mut self.cancel_rx, epoch).await? {
            ExecutorEvent::Executed {
                task_id: id,
                screen_version,
                dispatched_at,
                result,
            } if id == task_id && screen_version == expected_version => {
                result?;
                Ok(dispatched_at)
            }
            _ => bail!("Unexpected executor event"),
        }
    }

    async fn focus_window(&mut self, screen_version: ScreenVersion, window_id: u64) -> Result<()> {
        let task_id = self.task_id;
        let epoch = self.epoch;
        send_cancellable(
            &self.channels.executor_tx,
            ExecutorCommand::FocusWindow {
                task_id,
                screen_version,
                window_id,
            },
            &mut self.cancel_rx,
            epoch,
        )
        .await?;
        match recv_cancellable(&mut self.channels.executor_rx, &mut self.cancel_rx, epoch).await? {
            ExecutorEvent::WindowFocused {
                task_id: id,
                screen_version: version,
                result,
            } if id == task_id && version == screen_version => result,
            _ => bail!("Unexpected executor event"),
        }
    }

    async fn run(
        &mut self,
        goal: &str,
        recording_focus: Option<&crate::voice::Focus>,
    ) -> Result<String> {
        let outcome = self.run_inner(goal, recording_focus).await;
        if let Err(error) = &outcome {
            let status = if error.to_string() == "Cancelled" {
                "cancelled"
            } else {
                "error"
            };
            self.emit(|ms| {
                TaskEvent::error(self.task_id.0, self.last_step, ms, &error.to_string())
            });
            self.emit_end(self.last_step, status, self.completed_actions, "");
        }
        outcome
    }

    async fn run_inner(
        &mut self,
        goal: &str,
        recording_focus: Option<&crate::voice::Focus>,
    ) -> Result<String> {
        ensure!(safe(goal, 1024), "Expected a plain text goal");
        let epoch = self.epoch;
        let mut task = TaskTiming::start();
        let started = Instant::now();
        let (mut initial, _) = self.read_initial_scene().await?;
        let plan = initial.scene.local_plan(goal, recording_focus, &|app| {
            self.hooks.desktop_id_exists(app)
        })?;
        let initial_ms = started.elapsed().as_millis();
        let initial_app = initial.scene.focus().map(|w| w.app_id.clone());
        let memory = self.engine.state.lock().unwrap().memory.clone();
        {
            let state = self.engine.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.engine.control.send_modify(|s| {
                *s = ControlState {
                    heard: if s.phase == "thinking" {
                        s.heard.clone()
                    } else {
                        String::new()
                    },
                    active: true,
                    phase: "observing".into(),
                    step: 1,
                    ..ControlState::idle(s.seq + 1)
                }
            });
        }
        let indicator = Controlling(&self.engine.control);
        self.check()?;

        // Tier 5: 0-LLM deterministic local fast-path router + exact AT-SPI clicker.
        let mut local_executed = 0usize;
        if let Some(plan) = plan {
            let mut ok = true;
            for action in &plan.actions {
                ensure!(local_executed < 25, "Stopped after 25 actions");
                let raw = action.to_command();
                let Ok(step) = Step::parse(&raw) else {
                    ok = false;
                    break;
                };
                if initial.scene.validate(&step).is_err() {
                    ok = false;
                    break;
                }
                let launch = match &step {
                    Step::Launch(app) => {
                        let lookup = tokio::select! {
                            biased;
                            _ = self.cancel_rx.changed() => bail!("Cancelled"),
                            entry = self.hooks.launch_entry(app) => entry,
                        };
                        match lookup {
                            Ok(entry) => Some(entry),
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    _ => None,
                };
                if local_executed > 0
                    && !self
                        .recheck(initial.version, initial.scene.clone())
                        .await?
                        .0
                {
                    ok = false;
                    break;
                }
                let number = local_executed as u32 + 1;
                let version = initial.version;
                let scene = initial.scene.clone();
                if !self
                    .engine
                    .wait_for_pointer_arrival(
                        epoch,
                        || indicator.update("acting", number, Some(&step)),
                        || async { Ok(self.recheck(version, scene).await?.0) },
                    )
                    .await?
                {
                    ok = false;
                    break;
                }
                let label = step.label();
                self.last_step = number;
                self.emit(|ms| {
                    TaskEvent::action_attempt(self.task_id.0, number, ms, initial.version.0, &label)
                });
                let planned = PlannedAction {
                    task_id: self.task_id,
                    planned_version: initial.version,
                    screen_version: initial.version,
                    step,
                    expected_focus: initial.scene.id(),
                    launch_path: launch.map(|(_, path)| path),
                };
                let dispatched_at = self.execute_action(planned).await?;
                task.input_at(dispatched_at);
                local_executed += 1;
                self.completed_actions = local_executed;
                self.emit(|ms| {
                    TaskEvent::action_result(
                        self.task_id.0,
                        number,
                        ms,
                        initial.version.0,
                        &label,
                        "changed",
                        "Local action executed",
                    )
                });
            }
            // An empty local plan means the requested app already has focus.
            if ok {
                let mut state = self.engine.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                state.current.get_or_insert_with(|| super::super::Turn {
                    goal: super::super::plain(goal, 120),
                    status: "running",
                    summary: String::new(),
                    actions: local_executed,
                });
                if let Some(turn) = state.current.as_mut() {
                    turn.actions = local_executed;
                    turn.summary = super::super::plain(&plan.summary, 200);
                }
                drop(state);
                self.emit_end(local_executed as u32, "done", local_executed, &plan.summary);
                let noun = if local_executed == 1 {
                    "action"
                } else {
                    "actions"
                };
                return Ok(format!(
                    "local · {local_executed} {noun} · {}",
                    plan.summary
                ));
            }
            if local_executed > 0 {
                initial = self.read_initial_scene().await?.0;
            }
        }

        // Tier 5: Parameterized skill replay cache (verified local replay, falls back to cloud).
        let cached_skill = self
            .engine
            .skills
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|cache| cache.match_goal(goal, initial_app.as_deref()));
        let (current, capture_ms) = self
            .capture_initial(local_executed as u32 + 1, initial.scene.clone())
            .await?;
        let mut session = RunState {
            current,
            last_point: None,
            progress: Progress {
                actions: local_executed,
                ..Progress::default()
            },
            executed: Vec::new(),
            had_error: false,
        };
        let mut observe_ms = initial_ms + capture_ms;
        if let Some(skill) = cached_skill {
            let mut replay_timing = StepTiming::after_observing(observe_ms);
            observe_ms = 0;
            let replay_start = session.progress.actions;
            let replay_version = session.current.version;
            let replayed = self
                .execute_steps(
                    &skill.steps,
                    replay_version,
                    &indicator,
                    &mut session,
                    &mut replay_timing,
                )
                .await;
            task.input_at(replay_timing.first_input);
            if replayed.is_ok()
                && !session.had_error
                && session.progress.actions == replay_start + skill.steps.len()
            {
                if let Some(cache) = self.engine.skills.lock().unwrap().as_mut() {
                    let _ = cache.record_hit(skill.skill_id);
                }
                let mut state = self.engine.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                state.current.get_or_insert_with(|| super::super::Turn {
                    goal: super::super::plain(goal, 120),
                    status: "running",
                    summary: super::super::plain(&skill.summary, 200),
                    actions: session.progress.actions,
                });
                drop(state);
                self.emit_end(
                    session.progress.actions as u32,
                    "done",
                    session.progress.actions,
                    &skill.summary,
                );
                let noun = if session.progress.actions == 1 {
                    "action"
                } else {
                    "actions"
                };
                return Ok(format!(
                    "cached · {} {noun} · {}",
                    session.progress.actions, skill.summary
                ));
            }
            if let Some(cache) = self.engine.skills.lock().unwrap().as_mut() {
                let _ = cache.record_failure(skill.skill_id);
            }
            // A failed observation leaves the previous frame in the session.
            // Only fall back to the model after a completed replay attempt.
            replayed?;
        }

        // Refresh once per cloud task, off the async runtime. Stop can drop this
        // read-only future without waiting for filesystem I/O or dispatching input.
        let installed_apps = tokio::select! {
            biased;
            _ = self.cancel_rx.changed() => bail!("Cancelled"),
            apps = self.hooks.installed_apps() => apps?,
        };
        self.check()?;
        let model = self.resolve_model().await?;
        let limit = 25;
        let mut dropped_plans = 0;
        for turn in 0..=limit {
            let mut timing = StepTiming::after_observing(observe_ms);
            observe_ms = 0;
            let number = session.progress.actions as u32 + 1;
            self.last_step = number;
            if let Some(turn) = &mut self.engine.state.lock().unwrap().current {
                turn.actions = session.progress.actions;
            }
            let encode = Instant::now();
            let context = session.current.observation.scene.context(
                goal,
                &session.progress.history,
                &memory,
                &installed_apps,
            )?;
            let jpeg = session
                .current
                .observation
                .frame
                .annotated_jpeg(session.last_point.take(), 75)?;
            {
                let mut state = self.engine.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                state.current.get_or_insert_with(|| super::super::Turn {
                    goal: super::super::plain(goal, 120),
                    status: "running",
                    summary: String::new(),
                    actions: session.progress.actions,
                });
            }
            indicator.update("thinking", number, None);
            timing.encode_ms = encode.elapsed().as_millis();
            task.requests += 1;
            let profile = timing::enabled();
            let screen_version = session.current.version;
            self.emit(|ms| TaskEvent::model_request(self.task_id.0, number, ms, screen_version.0));
            let Some(reply) = self
                .plan_step(&session.current, context, jpeg, profile, &mut timing)
                .await?
            else {
                self.emit(|ms| {
                    TaskEvent::retry(
                        self.task_id.0,
                        number,
                        ms,
                        session.current.version.0,
                        "Screen changed during planning",
                    )
                });
                dropped_plans += 1;
                ensure!(
                    dropped_plans < 4,
                    "Stopped after four unsuccessful attempts"
                );
                ensure!(turn < limit, "Stopped after {limit} attempts");
                (session.current, observe_ms) = self.observe_fresh(number, None).await?;
                continue;
            };
            let planned_version = screen_version;
            dropped_plans = 0;
            let Some(reply) = session.progress.proposal(reply)? else {
                session.had_error = true;
                self.emit(|ms| {
                    TaskEvent::retry(
                        self.task_id.0,
                        number,
                        ms,
                        planned_version.0,
                        "Invalid provider reply",
                    )
                });
                ensure!(turn < limit, "Stopped after {limit} attempts");
                continue;
            };
            match reply.kind {
                Kind::Answer | Kind::Clarify => {
                    let kind_label = if matches!(reply.kind, Kind::Answer) {
                        "answer"
                    } else {
                        "clarify"
                    };
                    self.emit(|ms| {
                        TaskEvent::model_reply(
                            self.task_id.0,
                            number,
                            ms,
                            planned_version.0,
                            kind_label,
                            &reply.text,
                            0,
                        )
                    });
                    if matches!(reply.kind, Kind::Answer)
                        && !session.had_error
                        && (1..=crate::skills::MAX_SKILL_STEPS).contains(&session.executed.len())
                        && let Some(cache) = self.engine.skills.lock().unwrap().as_mut()
                    {
                        let _ = cache.record(goal, initial_app.as_deref(), &session.executed);
                    }
                    let mut state = self.engine.state.lock().unwrap();
                    ensure!(state.epoch == epoch, "Cancelled");
                    let turn = state.current.as_mut().context("Missing active task")?;
                    turn.summary = super::super::plain(&reply.text, 200);
                    if matches!(reply.kind, Kind::Clarify) {
                        turn.status = "clarify";
                    }
                    drop(state);
                    let status = if matches!(reply.kind, Kind::Clarify) {
                        "clarify"
                    } else {
                        "done"
                    };
                    self.emit_end(
                        self.last_step,
                        status,
                        session.progress.actions,
                        &reply.text,
                    );
                    let noun = if session.progress.actions == 1 {
                        "action"
                    } else {
                        "actions"
                    };
                    return Ok(format!(
                        "{model} · {} {noun} · {}",
                        session.progress.actions, reply.text
                    ));
                }
                Kind::Action => {
                    let actions: Vec<String> =
                        reply.steps().into_iter().map(str::to_owned).collect();
                    self.emit(|ms| {
                        TaskEvent::model_reply(
                            self.task_id.0,
                            number,
                            ms,
                            planned_version.0,
                            "action",
                            "",
                            actions.len(),
                        )
                    });
                    ensure!(turn < limit, "Stopped after {limit} attempts");
                    let before = session.progress.history.len();
                    let executed = self
                        .execute_steps(
                            &actions,
                            planned_version,
                            &indicator,
                            &mut session,
                            &mut timing,
                        )
                        .await;
                    if profile {
                        timing.steps = session.progress.kinds(before);
                    }
                    task.input_at(timing.first_input);
                    executed?;
                    session.progress.keep_note(before, reply.note());
                }
            }
        }
        unreachable!()
    }

    async fn execute_steps(
        &mut self,
        actions: &[String],
        planned_version: ScreenVersion,
        indicator: &Controlling<'_>,
        session: &mut RunState,
        timing: &mut StepTiming,
    ) -> Result<()> {
        let epoch = self.epoch;
        let steps = match Step::batch(actions) {
            Ok(steps) => steps,
            Err(error) => {
                session.had_error = true;
                let note = error.to_string();
                let number = session.progress.actions as u32 + 1;
                self.last_step = number;
                let recorded = session.progress.record(
                    actions.first().map_or("", String::as_str),
                    "rejected",
                    &note,
                );
                self.completed_actions = session.progress.actions;
                self.emit(|ms| {
                    TaskEvent::action_result(
                        self.task_id.0,
                        number,
                        ms,
                        session.current.version.0,
                        "Invalid",
                        "rejected",
                        &note,
                    )
                });
                recorded?;
                let (next, obs_ms) = self.observe_fresh(number, None).await?;
                session.current = next;
                timing.observe_ms += obs_ms;
                return Ok(());
            }
        };
        let total = steps.len();
        for (idx, (raw, step)) in actions.iter().zip(steps).enumerate() {
            self.check()?;
            ensure!(session.progress.actions < 25, "Stopped after 25 actions");
            let number = session.progress.actions as u32 + 1;
            self.last_step = number;
            let version = session.current.version;
            let label = step.label();
            let (unchanged, recheck_ms) = self
                .recheck(version, session.current.observation.scene.clone())
                .await?;
            timing.observe_ms += recheck_ms;
            let proposal = match (unchanged, session.current.observation.scene.validate(&step)) {
                (false, _) => Err((anyhow::anyhow!("Reassess the changed workspace"), None)),
                (true, Err(error)) => Err((error, None)),
                (true, Ok(())) => match &step {
                    Step::Launch(app) => {
                        let entry = tokio::select! {
                            biased;
                            _ = self.cancel_rx.changed() => bail!("Cancelled"),
                            entry = self.hooks.find_entry(app) => entry,
                        };
                        match entry {
                            Ok(entry) => Ok((step, Some(entry))),
                            Err(error) => Err((error, Some("Launch target rejected"))),
                        }
                    }
                    _ => Ok((step, None)),
                },
            };
            let (step, launch) = match proposal {
                Ok(step) => step,
                Err((error, observer_note)) => {
                    session.had_error = true;
                    let note = error.to_string();
                    let recorded = session.progress.record(raw, "rejected", &note);
                    self.completed_actions = session.progress.actions;
                    let public_note = observer_note.unwrap_or(&note);
                    self.emit(|ms| {
                        TaskEvent::action_result(
                            self.task_id.0,
                            number,
                            ms,
                            version.0,
                            &label,
                            "rejected",
                            public_note,
                        )
                    });
                    recorded?;
                    let (next, obs_ms) = self.observe_fresh(number, None).await?;
                    session.current = next;
                    timing.observe_ms += obs_ms;
                    break;
                }
            };
            let acting = Instant::now();
            session.progress.attempt(&step)?;
            self.emit(|ms| {
                TaskEvent::action_attempt(self.task_id.0, number, ms, version.0, &label)
            });
            if matches!(step, Step::Mascot(..)) {
                let scene = session.current.observation.scene.clone();
                let before_history = session.progress.history.len();
                let mascot_result = self
                    .engine
                    .execute_mascot_step(
                        raw,
                        &step,
                        epoch,
                        indicator,
                        &mut session.progress,
                        || async { Ok(self.recheck(version, scene).await?.0) },
                    )
                    .await;
                self.completed_actions = session.progress.actions;
                timing.act_ms += acting.elapsed().as_millis();
                if session.progress.history.len() > before_history {
                    let entry = session.progress.history.last();
                    let status = entry
                        .and_then(|entry| entry["status"].as_str())
                        .unwrap_or("rejected");
                    let note = entry
                        .and_then(|entry| entry["note"].as_str())
                        .unwrap_or("Rejected");
                    if status == "changed" {
                        // Keep the whole run ineligible for skill caching, including mixed batches.
                        session.executed.push(raw.clone());
                    } else {
                        session.had_error = true;
                    }
                    self.emit(|ms| {
                        TaskEvent::action_result(
                            self.task_id.0,
                            number,
                            ms,
                            version.0,
                            &label,
                            status,
                            note,
                        )
                    });
                }
                mascot_result?;
                let (next, obs_ms) = self.observe_fresh(number, None).await?;
                let target_changed = !session
                    .current
                    .observation
                    .scene
                    .same_target(&next.observation.scene);
                session.current = next;
                timing.observe_ms += obs_ms;
                if session.progress.failures > 0 || target_changed {
                    break;
                }
                continue;
            }
            let target = session.current.observation.scene.id();
            let arriving = Instant::now();
            let scene = session.current.observation.scene.clone();
            let arrived = self
                .engine
                .wait_for_pointer_arrival(
                    epoch,
                    || {
                        indicator.update(
                            if step == Step::Wait {
                                "waiting"
                            } else {
                                "acting"
                            },
                            number,
                            Some(&step),
                        )
                    },
                    || async { Ok(self.recheck(version, scene).await?.0) },
                )
                .await?;
            timing.arrive_ms += arriving.elapsed().as_millis();
            if !arrived {
                session.had_error = true;
                let recorded =
                    session
                        .progress
                        .record(raw, "rejected", "Reassess the changed workspace");
                self.completed_actions = session.progress.actions;
                self.emit(|ms| {
                    TaskEvent::action_result(
                        self.task_id.0,
                        number,
                        ms,
                        version.0,
                        &label,
                        "rejected",
                        "Reassess the changed workspace",
                    )
                });
                recorded?;
                let (next, obs_ms) = self.observe_fresh(number, None).await?;
                session.current = next;
                timing.observe_ms += obs_ms;
                break;
            }
            let planned = PlannedAction {
                task_id: self.task_id,
                planned_version,
                screen_version: version,
                step: step.clone(),
                expected_focus: target,
                launch_path: launch.as_ref().map(|(_, path)| path.clone()),
            };
            let dispatched_at = self.execute_action(planned).await?;
            self.completed_actions = session.progress.actions + 1;
            if let Some(at) = dispatched_at {
                timing.first_input.get_or_insert(at);
            }
            let points = step.points();
            if let [point] = points.as_slice() {
                session.last_point = Some(*point);
            }
            timing.act_ms += acting.elapsed().as_millis();
            let has_more = idx + 1 < total;
            // Between intra-batch deterministic keyboard/move steps, defer capture until the batch ends.
            if has_more
                && matches!(
                    step,
                    Step::Key(_) | Step::Text(_) | Step::Submit(_) | Step::Move(..)
                )
            {
                session.executed.push(raw.clone());
                let recorded = session
                    .progress
                    .record(raw, "changed", "Batched step executed");
                self.completed_actions = session.progress.actions;
                self.emit(|ms| {
                    TaskEvent::action_result(
                        self.task_id.0,
                        number,
                        ms,
                        version.0,
                        &label,
                        "changed",
                        "Batched step executed",
                    )
                });
                recorded?;
                continue;
            }
            let expected = launch.map(LaunchTarget::from_entry);
            let verified = |focus: Option<&Window>| match &step {
                Step::Focus(id) => focus.is_some_and(|w| w.id == *id),
                Step::Launch(app) => expected
                    .as_ref()
                    .is_some_and(|target| target.verified(app, focus)),
                _ => true,
            };
            let (next, pixels, obs_ms) = if matches!(step, Step::Launch(_) | Step::Focus(_)) {
                self.freeze_hud(number).await?;
                let observing = Instant::now();
                let until = Instant::now()
                    + Duration::from_millis(if expected.is_some() { 8000 } else { 1250 });
                // Give a running app time to open a new window before raising an old one.
                let reuse = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < until {
                    self.check()?;
                    let windows = self.read_active_windows().await?;
                    if verified(windows.iter().find(|w| w.is_focused)) {
                        break;
                    }
                    if self.hooks.launches_unfocused()
                        && matches!(step, Step::Launch(_))
                        && let Some(window) = windows.iter().find(|w| {
                            verified(Some(w))
                                && (Instant::now() >= reuse
                                    || !session
                                        .current
                                        .observation
                                        .scene
                                        .windows
                                        .iter()
                                        .any(|old| old.id == w.id))
                        })
                    {
                        self.focus_window(version, window.id).await?;
                    }
                    tokio::select! {
                        biased;
                        _ = self.cancel_rx.changed() => bail!("Cancelled"),
                        () = sleep(Duration::from_millis(25)) => (),
                    }
                }
                let opened = Some((session.current.clone(), step.clone()));
                let (next, _) = self.observe_fresh(number, opened).await?;
                (next, false, observing.elapsed().as_millis())
            } else if step == Step::Wait {
                let (next, obs_ms) = self.observe_fresh(number, None).await?;
                (next, false, obs_ms)
            } else {
                self.observe_settle(number, session.current.clone(), step.clone())
                    .await?
            };
            timing.observe_ms += obs_ms;
            let target_changed = !session
                .current
                .observation
                .scene
                .same_target(&next.observation.scene);
            let changed = if let Step::Place(id, ..) = step {
                // Other pixels may change too, so only the window's own position counts.
                session.current.observation.scene.layout(id) != next.observation.scene.layout(id)
            } else {
                pixels
                    || target_changed
                    || session.current.observation.scene.access != next.observation.scene.access
            };
            let unexpected_target =
                target_changed && !matches!(step, Step::Focus(_) | Step::Launch(_));
            let (status, note) = if !verified(next.observation.scene.focus()) {
                session.had_error = true;
                (
                    "no_effect",
                    "Focus or launch unverified. Check the new screen",
                )
            } else if step == Step::Wait {
                ("waited", "Check the latest screen")
            } else if changed || matches!(step, Step::Move(..) | Step::Focus(_) | Step::Launch(_)) {
                session.executed.push(raw.clone());
                ("changed", "Verify the visible result")
            } else {
                session.had_error = true;
                (
                    "no_effect",
                    "Screen unchanged. Reassess and try another method",
                )
            };
            let recorded = session.progress.record(raw, status, note);
            self.completed_actions = session.progress.actions;
            self.emit(|ms| {
                TaskEvent::action_result(
                    self.task_id.0,
                    number,
                    ms,
                    version.0,
                    &label,
                    status,
                    note,
                )
            });
            recorded?;
            session.current = next;
            if session.progress.failures > 0 || unexpected_target {
                break;
            }
        }
        Ok(())
    }
}

pub(super) struct PipelineBackends<P, L, E, H> {
    pub perception: P,
    pub planner: L,
    pub executor: E,
    pub hooks: H,
}

pub(super) async fn run_pipeline<P, L, E, H>(
    engine: &Engine,
    goal: &str,
    epoch: u64,
    recording_focus: Option<&crate::voice::Focus>,
    backends: PipelineBackends<P, L, E, H>,
) -> Result<String>
where
    P: PerceptionBackend,
    L: PlannerBackend,
    E: ExecutorBackend,
    H: CoordinatorHooks,
{
    ensure!(safe(goal, 1024), "Expected a plain text goal");
    let task_id = TaskId(engine.next_task_id());
    let (perception_tx, perception_cmd_rx) = mpsc::channel(PERCEPTION_QUEUE);
    let (perception_evt_tx, perception_rx) = mpsc::channel(PERCEPTION_QUEUE);
    let (planner_tx, planner_cmd_rx) = mpsc::channel(PLANNER_QUEUE);
    let (planner_evt_tx, planner_rx) = mpsc::channel(PLANNER_QUEUE);
    let (executor_tx, executor_cmd_rx) = mpsc::channel(EXECUTOR_QUEUE);
    let (executor_evt_tx, executor_rx) = mpsc::channel(EXECUTOR_QUEUE);
    let (version_tx, version_rx) = watch::channel(ScreenVersion(0));

    let perception = run_perception(
        task_id,
        epoch,
        backends.perception,
        perception_cmd_rx,
        perception_evt_tx,
        version_tx,
        engine.cancel.subscribe(),
    );
    let planner = run_planner(
        task_id,
        epoch,
        backends.planner,
        planner_cmd_rx,
        planner_evt_tx,
        version_rx.clone(),
        engine.cancel.subscribe(),
    );
    let executor = run_executor(
        task_id,
        epoch,
        backends.executor,
        executor_cmd_rx,
        executor_evt_tx,
        version_rx,
        engine.cancel.subscribe(),
    );
    let mut coordinator = Coordinator {
        engine,
        task_id,
        epoch,
        started: Instant::now(),
        hooks: backends.hooks,
        channels: Channels {
            perception_tx,
            perception_rx,
            planner_tx,
            planner_rx,
            executor_tx,
            executor_rx,
        },
        cancel_rx: engine.cancel.subscribe(),
        completed_actions: 0,
        last_step: 0,
        ended: false,
    };
    let coordinate = async move {
        let result = coordinator.run(goal, recording_focus).await;
        drop(coordinator);
        result
    };
    let (outcome, (), (), ()) = tokio::join!(coordinate, perception, planner, executor);
    outcome
}

#[cfg(test)]
mod tests {
    use super::super::{Frame, Observation, Scene};
    use super::*;
    use futures_util::FutureExt;
    use serde_json::json;
    use std::{collections::VecDeque, sync::Mutex};
    use tokio::{sync::Notify, time::timeout};
    use wisp_protocol::{Command, TaskEventKind};

    const EPOCH: u64 = 42;
    const CLOUD: &str = "Complete the task shown on screen";

    fn actions(steps: &[&str]) -> Proposal {
        Proposal {
            kind: Kind::Action,
            text: String::new(),
            actions: steps.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn answer(text: &str) -> Proposal {
        Proposal {
            kind: Kind::Answer,
            text: text.into(),
            actions: vec![],
        }
    }

    fn scene() -> Arc<Scene> {
        Arc::new(Scene {
            workspace: 1,
            windows: vec![Window {
                id: 8,
                pid: 6,
                app_id: "zen".into(),
                title: "SecretWindowTitle".into(),
                is_focused: true,
                workspace_id: 1,
                layout: serde_json::Value::Null,
            }],
            access: Default::default(),
            output: serde_json::from_value(json!({
                "x": 0, "y": 0, "width": 1366, "height": 768, "scale": 1.0, "transform": "Normal"
            }))
            .unwrap(),
        })
    }

    fn observation(scene: Arc<Scene>) -> Arc<Observation> {
        Arc::new(Observation {
            scene,
            frame: Arc::new(Frame {
                size: (8, 8),
                rgb: vec![123; 8 * 8 * 3],
                started: std::time::Instant::now(),
            }),
        })
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Block {
        Read,
        Settle,
        Infer,
        Refresh,
        Execute,
        Apps,
        Arrival,
        Lookup,
    }

    #[derive(Default)]
    struct Log {
        rechecks: usize,
        fresh: usize,
        tasks: Vec<serde_json::Value>,
        attempts: usize,
        contexts: Vec<String>,
        executed: Vec<PlannedAction>,
        released: bool,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum DuringPlan {
        Target,
        Sensitive,
        Manager,
        Clock,
        RacingManager,
        OverviewManager,
        Transient,
        Change,
    }

    struct Script {
        during_plan: Vec<DuringPlan>,
        inferring: Notify,
        checked: Notify,
        engine: Engine,
        _dir: tempfile::TempDir,
        replies: Mutex<VecDeque<Proposal>>,
        block: Option<Block>,
        entered: Notify,
        changed_during_capture: bool,
        changed_on_arrival: bool,
        refreshed_scene: Option<Arc<Scene>>,
        log: Mutex<Log>,
    }

    impl Script {
        fn new(replies: impl IntoIterator<Item = Proposal>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::with_sessions(
                dir.path().join("config.toml"),
                crate::chatgpt::Sessions::isolated(),
            )
            .unwrap();
            *engine.skills.lock().unwrap() = None;
            engine.state.lock().unwrap().epoch = EPOCH;
            engine.cancel.send_replace(EPOCH);
            Self {
                engine,
                _dir: dir,
                replies: Mutex::new(replies.into_iter().collect()),
                block: None,
                during_plan: vec![],
                inferring: Notify::new(),
                checked: Notify::new(),
                entered: Notify::new(),
                changed_during_capture: false,
                changed_on_arrival: false,
                refreshed_scene: None,
                log: Mutex::default(),
            }
        }

        async fn run(&self, goal: &str) -> Result<String> {
            run_pipeline(
                &self.engine,
                goal,
                EPOCH,
                None,
                PipelineBackends {
                    perception: self,
                    planner: self,
                    executor: self,
                    hooks: self,
                },
            )
            .await
        }

        fn change_target(&mut self) {
            self.during_plan = vec![DuringPlan::Target];
            let mut next = (*scene()).clone();
            next.windows[0].id += 1;
            next.windows[0].app_id = "new-target".into();
            self.refreshed_scene = Some(Arc::new(next));
        }

        async fn pause(&self, part: Block) {
            if self.block == Some(part) {
                self.entered.notify_one();
                std::future::pending::<()>().await;
            }
        }

        // Keep the long poll connected while the coordinator announces the click.
        fn watcher(&self) -> impl Future<Output = Result<String>> + '_ {
            let mut poll = Box::pin(self.engine.handle(Command::WatchControlJson {
                after_seq: Some(self.engine.control.borrow().seq),
            }));
            assert!(poll.as_mut().now_or_never().is_none());
            poll
        }

        async fn arrival(&self) -> u64 {
            let mut control = self.engine.control.subscribe();
            let state = control
                .wait_for(|s| s.phase == "acting" && !s.points.is_empty())
                .await
                .unwrap();
            assert_eq!(state.points, [[100, 200]]);
            let log = self.log.lock().unwrap();
            assert_eq!(log.rechecks, 1);
            assert_eq!(log.attempts, 0);
            state.seq
        }
    }

    impl PerceptionBackend for &Script {
        async fn watch_change(&mut self, expected: &Scene) -> Result<Arc<Scene>> {
            self.inferring.notified().await;
            let event = self.during_plan[self.log.lock().unwrap().contexts.len() - 1];
            let mut current = expected.clone();
            match event {
                DuringPlan::Target => current = (**self.refreshed_scene.as_ref().unwrap()).clone(),
                DuringPlan::Sensitive | DuringPlan::Change => current.windows[0].id += 1,
                DuringPlan::Manager | DuringPlan::RacingManager | DuringPlan::OverviewManager => {
                    current.windows[0].app_id = "KeePassXC".into()
                }
                DuringPlan::Transient => (),
                DuringPlan::Clock => {
                    current.windows[0].title = "12:01".into();
                    current.windows[0].layout = json!({"x":42});
                }
            }
            let snapshot = |overview, workspace| {
                Ok(desktop::Snapshot {
                    workspace,
                    output: current.output.clone(),
                    overview,
                    outputs: 1,
                    windows: current.windows.clone(),
                })
            };
            let workspace = current.workspace;
            let mut samples = if event == DuringPlan::Transient {
                // Fail each of the two reads in turn, then return to the original target.
                vec![
                    Err(anyhow::anyhow!("unavailable")),
                    snapshot(true, workspace),
                    snapshot(false, workspace + 1),
                    Err(anyhow::anyhow!("unavailable")),
                    snapshot(false, workspace + 1),
                    snapshot(true, workspace),
                    snapshot(false, workspace),
                ]
            } else {
                vec![
                    snapshot(event == DuringPlan::OverviewManager, workspace),
                    snapshot(false, workspace),
                ]
            }
            .into_iter();
            while samples.len() > 0 {
                let changed = super::super::perception::changed_scene(
                    expected,
                    || std::future::ready(samples.next().unwrap()),
                    |_| async {
                        let mut scene = current.clone();
                        match event {
                            DuringPlan::Sensitive => {
                                scene.access =
                                    super::super::Access::from_value(json!({"status":"sensitive"}))?
                            }
                            DuringPlan::Target | DuringPlan::Change => (),
                            _ => panic!("unexpected accessibility check"),
                        }
                        Ok(scene)
                    },
                )
                .await?;
                if let Some(scene) = changed {
                    return Ok(scene);
                }
            }
            self.checked.notify_one();
            std::future::pending().await
        }
        async fn read_scene(&mut self) -> Result<Arc<Scene>> {
            self.pause(Block::Read).await;
            Ok(scene())
        }
        async fn freeze_hud(&mut self, _: TaskId, _: u32) -> Result<()> {
            Ok(())
        }
        async fn capture_initial(&mut self, scene: Arc<Scene>) -> Result<Arc<Observation>> {
            let mut frames = vec![observation(scene.clone()).frame.clone()].into_iter();
            Observation::capture(&mut frames, &scene, || async {
                let mut after = (*scene).clone();
                if self.changed_during_capture {
                    after.windows[0].id += 1;
                    after.windows[0].app_id = "other".into();
                }
                Ok(after)
            })
            .await
            .map(Arc::new)
        }
        async fn recheck(&mut self, _: &Scene) -> Result<bool> {
            let mut log = self.log.lock().unwrap();
            log.rechecks += 1;
            Ok(!(self.changed_on_arrival && log.rechecks == 2))
        }
        async fn wait_until_still(&mut self, _: &Observation, _: &Step) -> Result<()> {
            panic!("unexpected launch")
        }
        async fn observe_fresh(&mut self) -> Result<Arc<Observation>> {
            self.pause(Block::Refresh).await;
            self.log.lock().unwrap().fresh += 1;
            Ok(observation(
                self.refreshed_scene.clone().unwrap_or_else(scene),
            ))
        }
        async fn active_windows(&mut self) -> Result<Vec<Window>> {
            panic!("unexpected launch")
        }
        async fn observe_settle(
            &mut self,
            previous: &Observation,
            _: &Step,
        ) -> Result<(Arc<Observation>, bool)> {
            self.pause(Block::Settle).await;
            let next = self
                .refreshed_scene
                .clone()
                .unwrap_or_else(|| previous.scene.clone());
            Ok((observation(next), true))
        }
    }

    impl PlannerBackend for &Script {
        async fn resolve_model(&mut self) -> Result<String> {
            assert!(
                !self.replies.lock().unwrap().is_empty(),
                "unexpected model lookup"
            );
            Ok("scripted".into())
        }
        async fn infer(
            &mut self,
            context: &str,
            _: &[u8],
            _: bool,
        ) -> (Result<Proposal>, u128, timing::ReplyTiming) {
            self.pause(Block::Infer).await;
            let request: serde_json::Value = serde_json::from_str(context).unwrap();
            self.log.lock().unwrap().tasks.push(request["task"].clone());
            self.log.lock().unwrap().contexts.push(context.into());
            let index = self.log.lock().unwrap().contexts.len() - 1;
            if let Some(&event) = self.during_plan.get(index) {
                self.inferring.notify_one();
                if event != DuringPlan::RacingManager {
                    // Only a harmless update allows this request to finish.
                    self.checked.notified().await;
                }
            }
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected inference");
            (Ok(reply), 0, timing::ReplyTiming::default())
        }
    }

    impl ExecutorBackend for &Script {
        async fn execute(&mut self, _: u64, action: &PlannedAction) -> Result<()> {
            self.log.lock().unwrap().attempts += 1;
            self.pause(Block::Execute).await;
            self.log.lock().unwrap().executed.push(action.clone());
            Ok(())
        }
        async fn focus_window(&mut self, _: u64, _: u64) -> Result<()> {
            panic!("unexpected focus")
        }
        fn release_all(&mut self) {
            self.log.lock().unwrap().released = true;
        }
    }

    impl CoordinatorHooks for &Script {
        fn desktop_id_exists(&self, _: &str) -> bool {
            false
        }
        async fn launch_entry(&self, _: &str) -> Result<(String, String)> {
            panic!("unexpected launch")
        }
        async fn find_entry(&self, app: &str) -> Result<(String, String)> {
            self.pause(Block::Lookup).await;
            bail!("No desktop entry for {app}")
        }
        async fn installed_apps(&self) -> Result<String> {
            self.pause(Block::Apps).await;
            Ok("[]".into())
        }
        fn launches_unfocused(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn initial_capture_cannot_redirect_a_cached_skill() {
        let mut script = Script::new([]);
        script.changed_during_capture = true;
        let mut cache =
            crate::skills::SkillCache::open(script._dir.path().join("skills.json")).unwrap();
        cache
            .record(CLOUD, Some("zen"), &["move 100 200".into()])
            .unwrap();
        assert!(cache.match_goal(CLOUD, Some("zen")).is_some());
        *script.engine.skills.lock().unwrap() = Some(cache);

        let error = script.run(CLOUD).await.unwrap_err();
        assert_eq!(error.to_string(), "Desktop changed during capture");
        assert_eq!(script.log.lock().unwrap().attempts, 0);
    }

    #[tokio::test]
    async fn target_change_cancels_inference_and_replans_from_one_fresh_frame() {
        let mut script = Script::new([answer("new plan")]);
        script.change_target();
        let mut events = script.engine.task_events.subscribe();
        let result = timeout(Duration::from_secs(2), script.run(CLOUD))
            .await
            .unwrap()
            .unwrap();
        assert!(result.contains("new plan"));
        let log = script.log.lock().unwrap();
        assert_eq!((log.fresh, log.contexts.len(), log.attempts), (1, 2, 0));
        assert!(!log.contexts[0].contains("new-target"));
        assert!(log.contexts[1].contains("new-target"));
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e.kind, TaskEventKind::Retry {reason, ..} if reason == "Screen changed during planning")));
    }

    #[test]
    fn dropped_plans_keep_inference_time() {
        let task_id = TaskId(1);
        let screen_version = ScreenVersion::INITIAL;
        for event in [
            PlannerEvent::PlanCancelled {
                task_id,
                screen_version,
                infer_ms: 42,
            },
            PlannerEvent::ProposalReady {
                task_id,
                screen_version,
                reply: Ok(answer("stale")),
                infer_ms: 42,
                reply_timing: timing::ReplyTiming::default(),
            },
        ] {
            let mut timing = StepTiming::default();
            assert!(
                finish_plan(
                    task_id,
                    screen_version,
                    event,
                    WatchEvent::ScreenChanged,
                    &mut timing
                )
                .unwrap()
                .is_none()
            );
            assert_eq!(timing.infer_ms, 42);
        }
    }

    #[tokio::test]
    async fn four_consecutive_changes_stop_before_another_capture() {
        let mut script = Script::new([answer("unused")]);
        script.during_plan = vec![DuringPlan::Change; 4];
        let err = timeout(Duration::from_secs(2), script.run(CLOUD))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "Stopped after four unsuccessful attempts");
        let log = script.log.lock().unwrap();
        assert_eq!((log.contexts.len(), log.fresh, log.attempts), (4, 3, 0));
    }

    #[tokio::test]
    async fn used_plan_resets_consecutive_changes() {
        let mut script = Script::new([actions(&["key Return"]), answer("done")]);
        script.during_plan = vec![DuringPlan::Change; 7];
        script.during_plan[3] = DuringPlan::Clock;
        timeout(Duration::from_secs(2), script.run(CLOUD))
            .await
            .unwrap()
            .unwrap();
        let log = script.log.lock().unwrap();
        assert_eq!((log.contexts.len(), log.fresh, log.attempts), (8, 6, 1));
    }

    #[tokio::test]
    async fn overview_and_snapshot_failures_keep_the_pending_plan() {
        let mut script = Script::new([answer("done")]);
        script.during_plan = vec![DuringPlan::Transient];
        timeout(Duration::from_secs(2), script.run(CLOUD))
            .await
            .unwrap()
            .unwrap();
        let log = script.log.lock().unwrap();
        assert_eq!((log.fresh, log.contexts.len()), (0, 1));
    }

    #[tokio::test]
    async fn password_warning_beats_pending_or_simultaneous_proposal() {
        use super::super::SafeMessage;
        for (event, expected) in [
            (DuringPlan::Sensitive, SafeMessage::SENSITIVE_FIELDS),
            (DuringPlan::Manager, SafeMessage::PASSWORD_WORKSPACE),
            (DuringPlan::OverviewManager, SafeMessage::PASSWORD_WORKSPACE),
            (DuringPlan::RacingManager, SafeMessage::PASSWORD_WORKSPACE),
        ] {
            let mut script = Script::new([actions(&["key Return"])]);
            script.during_plan = vec![event];
            let err = timeout(Duration::from_secs(2), script.run(CLOUD))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(err.downcast_ref::<SafeMessage>(), Some(&expected));
            let log = script.log.lock().unwrap();
            assert_eq!((log.fresh, log.contexts.len(), log.attempts), (0, 1, 0));
        }
    }

    #[tokio::test]
    async fn clock_and_layout_updates_keep_the_pending_plan() {
        let mut script = Script::new([answer("done")]);
        script.during_plan = vec![DuringPlan::Clock];
        timeout(Duration::from_secs(2), script.run(CLOUD))
            .await
            .unwrap()
            .unwrap();
        let log = script.log.lock().unwrap();
        assert_eq!((log.fresh, log.contexts.len()), (0, 1));
    }

    #[tokio::test]
    async fn stop_during_replan_capture() {
        stop_at(Block::Refresh).await;
    }

    async fn stop_at(part: Block) {
        let mut script = Script::new([actions(&["click 100 200", "key Return"])]);
        script.block = Some(part);
        if part == Block::Refresh {
            script.change_target();
        }
        let mut events = script.engine.task_events.subscribe();
        let _watcher = (part == Block::Arrival).then(|| script.watcher());
        let mut run = Box::pin(script.run(CLOUD));
        timeout(Duration::from_secs(1), async {
            tokio::select! {
                result = &mut run => panic!("finished before {part:?}: {result:?}"),
                _ = async {
                    if part == Block::Arrival { script.arrival().await; }
                    else { script.entered.notified().await; }
                } => {}
            }
        })
        .await
        .expect("did not reach blocking operation");
        script.engine.handle(Command::Stop).await.unwrap();
        let error = timeout(Duration::from_millis(200), run)
            .await
            .expect("Stop stalled")
            .unwrap_err();
        assert_eq!(error.to_string(), "Cancelled");
        let log = script.log.lock().unwrap();
        assert!(log.released);
        let expected_executed = usize::from(part == Block::Settle);
        assert_eq!(
            log.attempts,
            usize::from(matches!(part, Block::Settle | Block::Execute))
        );
        assert_eq!(log.executed.len(), expected_executed);
        let mut ends = Vec::new();
        while let Ok(event) = events.try_recv() {
            if matches!(event.kind, wisp_protocol::TaskEventKind::End { .. }) {
                ends.push(event);
            }
        }
        assert_eq!(ends.len(), 1);
        assert!(matches!(
            &ends[0].kind,
            wisp_protocol::TaskEventKind::End { status, actions, .. }
                if status == "cancelled" && *actions == expected_executed
        ));
    }

    #[tokio::test]
    async fn stop_during_initial_scene() {
        stop_at(Block::Read).await;
    }
    #[tokio::test]
    async fn stop_during_settle() {
        stop_at(Block::Settle).await;
    }
    #[tokio::test]
    async fn stop_during_inference() {
        stop_at(Block::Infer).await;
    }
    #[tokio::test]
    async fn stop_during_execution() {
        stop_at(Block::Execute).await;
    }
    #[tokio::test]
    async fn stop_during_installed_apps() {
        stop_at(Block::Apps).await;
    }
    #[tokio::test]
    async fn stop_during_pointer_arrival() {
        stop_at(Block::Arrival).await;
    }
    #[tokio::test]
    async fn stop_during_launch_lookup() {
        let mut script = Script::new([actions(&["launch firefox"])]);
        script.block = Some(Block::Lookup);
        let mut run = Box::pin(script.run(CLOUD));
        timeout(Duration::from_secs(1), async {
            tokio::select! {
                result = &mut run => panic!("finished before Lookup: {result:?}"),
                _ = script.entered.notified() => {}
            }
        })
        .await
        .expect("did not reach lookup");
        script.engine.handle(Command::Stop).await.unwrap();
        let error = timeout(Duration::from_millis(200), run)
            .await
            .expect("Stop stalled")
            .unwrap_err();
        assert_eq!(error.to_string(), "Cancelled");
        assert!(script.log.lock().unwrap().released);
    }

    #[tokio::test]
    async fn partial_local_plan_counts_toward_25_action_limit() {
        // Firefox is focused: "open firefox and search for cats" produces a 2-step
        // local plan (`key Ctrl+l`, `submit cats`). Fail the recheck before step 2 so
        // 1 local action runs and cloud fallback receives the remaining 24-action budget.
        let mut script = Script::new((0..13).map(|_| actions(&["key Down", "key Up"])));
        let mut firefox = (*scene()).clone();
        firefox.windows[0].app_id = "org.mozilla.Firefox".into();
        let firefox = Arc::new(firefox);
        struct FallbackScript {
            inner: Script,
            scene: Arc<Scene>,
        }
        impl PerceptionBackend for &FallbackScript {
            async fn watch_change(&mut self, _: &Scene) -> Result<Arc<Scene>> {
                std::future::pending().await
            }
            async fn read_scene(&mut self) -> Result<Arc<Scene>> {
                Ok(self.scene.clone())
            }
            async fn freeze_hud(&mut self, _: TaskId, _: u32) -> Result<()> {
                Ok(())
            }
            async fn capture_initial(&mut self, scene: Arc<Scene>) -> Result<Arc<Observation>> {
                Ok(observation(scene))
            }
            async fn recheck(&mut self, _: &Scene) -> Result<bool> {
                let mut log = self.inner.log.lock().unwrap();
                log.rechecks += 1;
                // First recheck is between local step 1 and step 2 -> trigger fallback.
                Ok(log.rechecks != 1)
            }
            async fn wait_until_still(&mut self, _: &Observation, _: &Step) -> Result<()> {
                panic!("unexpected launch")
            }
            async fn observe_fresh(&mut self) -> Result<Arc<Observation>> {
                Ok(observation(self.scene.clone()))
            }
            async fn active_windows(&mut self) -> Result<Vec<Window>> {
                panic!("unexpected launch")
            }
            async fn observe_settle(
                &mut self,
                previous: &Observation,
                _: &Step,
            ) -> Result<(Arc<Observation>, bool)> {
                Ok((observation(previous.scene.clone()), true))
            }
        }
        script.changed_on_arrival = false;
        let wrapper = FallbackScript {
            inner: script,
            scene: firefox,
        };
        let err = run_pipeline(
            &wrapper.inner.engine,
            "open firefox and search for cats",
            EPOCH,
            None,
            PipelineBackends {
                perception: &wrapper,
                planner: &wrapper.inner,
                executor: &wrapper.inner,
                hooks: &wrapper.inner,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "Stopped after 25 actions");
        let log = wrapper.inner.log.lock().unwrap();
        assert_eq!(log.executed.len(), 25);
        assert_eq!(log.executed[0].step, Step::Key("Ctrl+l".into()));
    }

    #[tokio::test]
    async fn cloud_batch_shares_version_until_settle() {
        let script = Script::new([
            actions(&["key Ctrl+l", "submit hello"]),
            actions(&["click 100 200", "click 150 250"]),
            answer("Done"),
        ]);
        assert!(script.run(CLOUD).await.unwrap().ends_with("Done"));
        let log = script.log.lock().unwrap();
        assert_eq!(log.executed.len(), 4);
        for (action, (raw, planned, verified)) in log.executed.iter().zip([
            ("key Ctrl+l", 2, 2),
            ("submit hello", 2, 2),
            ("click 100 200", 3, 3),
            ("click 150 250", 3, 4),
        ]) {
            assert_eq!(action.task_id, TaskId(1));
            assert_eq!(action.planned_version, ScreenVersion(planned));
            assert_eq!(action.screen_version, ScreenVersion(verified));
            assert_eq!(action.step, Step::parse(raw).unwrap());
        }
    }

    #[tokio::test]
    async fn local_typing_uses_executor_without_planner() {
        let script = Script::new([]);
        script.run("type hello").await.unwrap();
        let log = script.log.lock().unwrap();
        let [action] = log.executed.as_slice() else {
            panic!("expected one local action")
        };
        assert_eq!(action.task_id, TaskId(1));
        assert_eq!(action.planned_version, ScreenVersion::INITIAL);
        assert_eq!(action.screen_version, ScreenVersion::INITIAL);
        assert_eq!(action.step, Step::Text("hello".into()));
    }

    #[tokio::test]
    async fn consecutive_successful_tasks_get_distinct_task_ids() {
        let script = Script::new([]);
        script.run("type first").await.unwrap();
        script.run("type second").await.unwrap();
        let log = script.log.lock().unwrap();
        assert_eq!(log.executed.len(), 2);
        assert_eq!(log.executed[0].task_id, TaskId(1));
        assert_eq!(log.executed[1].task_id, TaskId(2));
    }

    #[tokio::test]
    async fn dropping_pipeline_releases_executor_and_emits_cancelled_end() {
        let mut script = Script::new([actions(&["click 100 200"])]);
        script.block = Some(Block::Execute);
        let mut events = script.engine.task_events.subscribe();
        {
            let mut run = Box::pin(script.run(CLOUD));
            timeout(Duration::from_secs(1), async {
                tokio::select! {
                    result = &mut run => panic!("finished before Execute: {result:?}"),
                    _ = script.entered.notified() => {}
                }
            })
            .await
            .expect("did not reach execute");
            // Simulate Engine::handle_delayed dropping drive() directly on Stop.
        }
        assert!(script.log.lock().unwrap().released);
        let mut ended = Vec::new();
        while let Ok(event) = events.try_recv() {
            if matches!(event.kind, wisp_protocol::TaskEventKind::End { .. }) {
                ended.push(event);
            }
        }
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].task_id, 1);
        assert!(matches!(
            &ended[0].kind,
            wisp_protocol::TaskEventKind::End { status, actions: 0, .. } if status == "cancelled"
        ));
    }

    #[tokio::test]
    async fn action_limit_stops_mid_batch() {
        let script = Script::new((0..13).map(|_| actions(&["key Down", "key Up"])));
        assert_eq!(
            script.run(CLOUD).await.unwrap_err().to_string(),
            "Stopped after 25 actions"
        );
        let log = script.log.lock().unwrap();
        assert_eq!(log.attempts, 25);
        assert_eq!(log.executed.len(), 25);
    }

    #[tokio::test]
    async fn click_waits_for_hud_and_rechecks_before_input() {
        for changed in [false, true] {
            let mut script = Script::new([actions(&["click 100 200"]), answer("Done")]);
            script.changed_on_arrival = changed;
            let _watcher = script.watcher();
            let mut run = Box::pin(script.run(CLOUD));
            let seq = tokio::select! {
                result = &mut run => panic!("finished before arrival: {result:?}"),
                seq = script.arrival() => seq,
            };
            assert!(run.as_mut().now_or_never().is_none());
            assert_eq!(script.log.lock().unwrap().rechecks, 1);
            script
                .engine
                .handle(Command::HudFrozen { epoch: seq, seq })
                .await
                .unwrap();
            timeout(Duration::from_millis(200), run)
                .await
                .unwrap()
                .unwrap();
            let log = script.log.lock().unwrap();
            assert_eq!(log.rechecks, 2);
            assert_eq!(log.fresh, usize::from(changed));
            assert_eq!(log.attempts, usize::from(!changed));
            assert_eq!(log.executed.len(), usize::from(!changed));
        }
    }

    #[tokio::test]
    async fn immediate_answer_ends_on_first_step() {
        let script = Script::new([answer("Done")]);
        let mut events = script.engine.task_events.subscribe();
        script.run(CLOUD).await.unwrap();
        let end = std::iter::from_fn(|| events.try_recv().ok())
            .last()
            .unwrap();
        assert_eq!(end.step, 1);
        assert!(matches!(end.kind, TaskEventKind::End { actions: 0, .. }));
    }

    #[tokio::test]
    async fn mascot_batch_stops_when_refresh_changes_target() {
        let mut script = Script::new([actions(&["mascot 100 200", "type hello"]), answer("Done")]);
        let mut next = scene();
        Arc::make_mut(&mut next).windows[0].id = 9;
        script.refreshed_scene = Some(next);
        let _watcher = script.watcher();
        let mut run = Box::pin(script.run(CLOUD));
        let seq = tokio::select! {
            result = &mut run => panic!("finished before arrival: {result:?}"),
            seq = script.arrival() => seq,
        };
        script
            .engine
            .handle(Command::HudFrozen { epoch: seq, seq })
            .await
            .unwrap();
        run.await.unwrap();

        let log = script.log.lock().unwrap();
        assert_eq!(log.attempts, 0);
        let task = &log.tasks[1];
        assert_eq!(task["windows"][0]["id"], 9);
        assert_eq!(task["windows"][0]["focused"], true);
        assert_eq!(task["history"][0]["step"], "mascot 100 200");
        assert_eq!(task["history"][0]["status"], "changed");
    }

    #[tokio::test]
    async fn batch_stops_when_refresh_changes_workspace_with_same_focus() {
        for first in ["wait", "click 100 200"] {
            let mut script = Script::new([actions(&[first, "type hello"]), answer("Done")]);
            let mut next = scene();
            let changed = Arc::make_mut(&mut next);
            changed.workspace = 2;
            changed.windows[0].workspace_id = 2;
            script.refreshed_scene = Some(next);
            script.run(CLOUD).await.unwrap();
            let log = script.log.lock().unwrap();
            assert_eq!(log.attempts, 1, "{first}");
            assert_eq!(log.executed[0].step, Step::parse(first).unwrap());
        }
    }

    #[tokio::test]
    async fn fourth_mascot_rejection_still_emits_action_result() {
        let script = Script::new((0..4).map(|_| actions(&["mascot 100 200"])));
        let mut events = script.engine.task_events.subscribe();
        assert_eq!(
            script.run(CLOUD).await.unwrap_err().to_string(),
            "Stopped after four unsuccessful attempts"
        );
        let mut rejected = 0;
        while let Ok(event) = events.try_recv() {
            if let TaskEventKind::ActionResult { status, note, .. } = event.kind {
                assert_eq!(status, "rejected");
                assert_eq!(note, "Mascot is not on screen");
                rejected += 1;
            }
        }
        assert_eq!(rejected, 4);
    }

    #[tokio::test]
    async fn failed_launch_lookup_keeps_app_name_out_of_events() {
        let script = Script::new([actions(&["launch privateapp"]), answer("Done")]);
        let mut events = script.engine.task_events.subscribe();
        script.run(CLOUD).await.unwrap();
        let mut rejected = false;
        while let Ok(event) = events.try_recv() {
            assert!(
                !serde_json::to_string(&event)
                    .unwrap()
                    .contains("privateapp")
            );
            if let TaskEventKind::ActionResult { status, note, .. } = event.kind {
                assert_eq!(status, "rejected");
                assert_eq!(note, "Launch target rejected");
                rejected = true;
            }
        }
        assert!(rejected);
    }

    #[tokio::test]
    async fn notes_reach_later_requests_but_never_events() {
        let noted = |text: &str, steps: &[&str]| Proposal {
            text: text.into(),
            ..actions(steps)
        };
        let long = "é ".repeat(200);
        let script = Script::new([
            noted("12 × 34 = 408 is visible", &["key Ctrl+w", "key Tab"]),
            noted("The password is hunter2", &["key Down"]),
            noted(&long, &["click 1000 1"]),
            actions(&["key Up"]),
            answer("Done"),
        ]);
        let mut events = script.engine.task_events.subscribe();
        script.run(CLOUD).await.unwrap();
        let log = script.log.lock().unwrap();
        assert!(!log.contexts[0].contains("408"));
        // Both the next request and the last one still have it.
        for context in &log.contexts[1..] {
            assert_eq!(context.matches("12 × 34 = 408 is visible").count(), 1);
            assert!(!context.contains("hunter2"));
        }
        let last = log.contexts.last().unwrap();
        let task: serde_json::Value = serde_json::from_str(
            last.split_once("\"task\":")
                .unwrap()
                .1
                .strip_suffix('}')
                .unwrap(),
        )
        .unwrap();
        let seen = |i: usize| task["history"][i]["seen"].as_str();
        assert_eq!(seen(0), Some("12 × 34 = 408 is visible"));
        assert_eq!(seen(1), None);
        assert_eq!(seen(2), Some("[redacted]"));
        // A rejected step keeps its note too.
        assert_eq!(task["history"][3]["status"], "rejected");
        assert_eq!(seen(3).unwrap(), "é ".repeat(100));
        assert_eq!(seen(4), None);
        while let Ok(event) = events.try_recv() {
            let event = serde_json::to_string(&event).unwrap();
            for private in ["408", "hunter2", "é é"] {
                assert!(!event.contains(private), "{event}");
            }
        }
    }

    #[tokio::test]
    async fn task_events_are_versioned_and_redacted() {
        let script = Script::new([
            actions(&["type hunter2 password=supersecret"]),
            answer("Done sk-secret123456"),
        ]);
        let mut events = script.engine.task_events.subscribe();
        script.run(CLOUD).await.unwrap();
        for (kind, version) in [
            ("model_request", Some(2)),
            ("model_reply", Some(2)),
            ("action_attempt", Some(2)),
            ("action_result", Some(2)),
            ("model_request", Some(3)),
            ("model_reply", Some(3)),
            ("end", None),
        ] {
            let event = events.try_recv().unwrap();
            assert_eq!(event.task_id, 1);
            let serialized = serde_json::to_string(&event).unwrap();
            for secret in [
                "hunter2",
                "supersecret",
                "sk-secret123456",
                "SecretWindowTitle",
            ] {
                assert!(!serialized.contains(secret), "leak in {kind}");
            }
            let value = serde_json::to_value(event.kind).unwrap();
            assert_eq!(value["type"], kind);
            assert_eq!(value["screen_version"].as_u64(), version);
        }
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
}
