//! Read-only desktop worker. The capture stream lives for a single task.
use super::{
    Engine, Observation, Scene, Step, Stream, Window,
    events::{
        PerceptionCommand, PerceptionEvent, ScreenVersion, TaskId, VersionedObservation,
        VersionedScene, WatchEvent, drain_queue,
    },
    output_flipped,
};
use crate::linux::desktop;
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

pub(super) trait PerceptionBackend {
    fn watch_change(&mut self, expected: &Scene)
    -> impl Future<Output = Result<Arc<Scene>>> + Send;
    fn read_scene(&mut self) -> impl Future<Output = Result<Arc<Scene>>> + Send;
    fn freeze_hud(
        &mut self,
        task_id: TaskId,
        step_number: u32,
    ) -> impl Future<Output = Result<()>> + Send;
    fn capture_initial(
        &mut self,
        scene: Arc<Scene>,
    ) -> impl Future<Output = Result<Arc<Observation>>> + Send;
    fn recheck(&mut self, expected: &Scene) -> impl Future<Output = Result<bool>> + Send;
    fn wait_until_still(
        &mut self,
        previous: &Observation,
        step: &Step,
    ) -> impl Future<Output = Result<()>> + Send;
    fn observe_fresh(&mut self) -> impl Future<Output = Result<Arc<Observation>>> + Send;
    fn active_windows(&mut self) -> impl Future<Output = Result<Vec<Window>>> + Send;
    fn observe_settle(
        &mut self,
        previous: &Observation,
        step: &Step,
    ) -> impl Future<Output = Result<(Arc<Observation>, bool)>> + Send;
}

pub(super) struct DesktopPerception<'a> {
    engine: &'a Engine,
    epoch: u64,
    stream: Option<Stream>,
    watcher: desktop::Watcher,
}

impl<'a> DesktopPerception<'a> {
    pub(super) fn new(engine: &'a Engine, epoch: u64) -> Self {
        Self {
            engine,
            epoch,
            stream: None,
            watcher: desktop::Watcher::new(),
        }
    }
}

// Only a planning watch can defer an unavailable snapshot. Check blocked apps
// even in the overview, where the focused target is otherwise ambiguous.
fn watch_snapshot(snapshot: Result<desktop::Snapshot>) -> Result<Option<desktop::Snapshot>> {
    let Ok(snapshot) = snapshot else {
        return Ok(None);
    };
    if snapshot.overview {
        Scene::guard(snapshot.windows)?;
        return Ok(None);
    }
    Scene::guard_snapshot(snapshot).map(Some)
}

/// Only poll the expensive accessibility read after metadata identifies a new target.
pub(super) async fn changed_scene<S, R>(
    expected: &Scene,
    mut snapshot: impl FnMut() -> S,
    read: impl Fn(desktop::Snapshot) -> R,
) -> Result<Option<Arc<Scene>>>
where
    S: Future<Output = Result<desktop::Snapshot>>,
    R: Future<Output = Result<Scene>>,
{
    let Some(metadata) = watch_snapshot(snapshot().await)? else {
        return Ok(None);
    };
    if expected.matches_snapshot(&metadata) {
        return Ok(None);
    }
    // Reapply the watch policy on every accessibility attempt, including retries.
    let current = super::until_complete(|| {
        let next = snapshot();
        let read = &read;
        async move {
            let Some(snapshot) = watch_snapshot(next.await)? else {
                return Ok(None);
            };
            read(snapshot).await.map(Some)
        }
    })
    .await?;
    let Some(current) = current else {
        return Ok(None);
    };
    Ok((!expected.same_target(&current)).then(|| Arc::new(current)))
}

impl PerceptionBackend for DesktopPerception<'_> {
    async fn watch_change(&mut self, expected: &Scene) -> Result<Arc<Scene>> {
        loop {
            self.watcher.changed().await;
            if let Some(scene) = changed_scene(expected, desktop::snapshot, |snapshot| {
                Scene::from_snapshot(&self.engine.atspi, snapshot)
            })
            .await?
            {
                return Ok(scene);
            }
        }
    }

    async fn read_scene(&mut self) -> Result<Arc<Scene>> {
        Scene::read_with(&self.engine.atspi).await.map(Arc::new)
    }

    async fn freeze_hud(&mut self, _task_id: TaskId, step_number: u32) -> Result<()> {
        self.engine
            .freeze_hud_for_capture(self.epoch, step_number)
            .await
    }

    async fn capture_initial(&mut self, scene: Arc<Scene>) -> Result<Arc<Observation>> {
        let stream = match &mut self.stream {
            Some(stream) => stream,
            None => self.stream.insert(Stream::start(output_flipped(&scene))?),
        };
        Observation::capture(stream, &scene, || Scene::read_once(&self.engine.atspi))
            .await
            .map(Arc::new)
    }

    async fn recheck(&mut self, expected: &Scene) -> Result<bool> {
        expected.recheck(&self.engine.atspi).await
    }

    async fn wait_until_still(&mut self, previous: &Observation, step: &Step) -> Result<()> {
        let stream = self.stream.as_mut().context("Capture has not started")?;
        previous.wait_until_still(stream, step).await
    }

    async fn observe_fresh(&mut self) -> Result<Arc<Observation>> {
        let stream = self.stream.as_mut().context("Capture has not started")?;
        Observation::read(stream, &self.engine.atspi)
            .await
            .map(Arc::new)
    }

    async fn active_windows(&mut self) -> Result<Vec<Window>> {
        Scene::active_windows().await
    }

    async fn observe_settle(
        &mut self,
        previous: &Observation,
        step: &Step,
    ) -> Result<(Arc<Observation>, bool)> {
        let stream = self.stream.as_mut().context("Capture has not started")?;
        let atspi = &self.engine.atspi;
        let next = match previous.wait_for_visual_settle(stream, step).await? {
            Some(frame) => {
                let (frame, scene) =
                    Observation::checked_frame(stream, Some(frame), || Scene::read_once(atspi))
                        .await?;
                if previous.scene.same_target(&scene) {
                    Observation::from_frame(scene, frame)?
                } else {
                    // Focus or workspace changed while settling. Discard transitional pixels.
                    drop(frame);
                    Observation::capture_after_action(stream, &scene, || Scene::read_once(atspi))
                        .await?
                }
            }
            None => Observation::read(stream, atspi).await?,
        };
        let pixels = previous.reacted(&next.frame, step);
        Ok((Arc::new(next), pixels))
    }
}

impl PerceptionCommand {
    fn task_id(&self) -> TaskId {
        match self {
            Self::Watch { task_id, .. }
            | Self::ReadInitial { task_id }
            | Self::CaptureInitial { task_id, .. }
            | Self::FreezeHud { task_id, .. }
            | Self::Recheck { task_id, .. }
            | Self::ObserveFresh { task_id, .. }
            | Self::ReadActiveWindows { task_id }
            | Self::ObserveSettle { task_id, .. } => *task_id,
        }
    }
}

pub(super) async fn run_perception<B: PerceptionBackend>(
    task_id: TaskId,
    epoch: u64,
    mut backend: B,
    mut cmd_rx: mpsc::Receiver<PerceptionCommand>,
    event_tx: mpsc::Sender<PerceptionEvent>,
    version_tx: watch::Sender<ScreenVersion>,
    mut cancel_rx: watch::Receiver<u64>,
) {
    // Check Stop at every await, including between the HUD handshake and capture.
    macro_rules! cancellable {
        ($future:expr) => {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    drain_queue(&mut cmd_rx);
                    return;
                }
                value = $future => value,
            }
        };
    }

    if *cancel_rx.borrow_and_update() != epoch {
        drain_queue(&mut cmd_rx);
        return;
    }

    let mut version = ScreenVersion(0);
    while let Some(cmd) = cancellable!(cmd_rx.recv()) {
        if cmd.task_id() != task_id {
            continue;
        }
        let mut advance = || {
            version = if version == ScreenVersion(0) {
                ScreenVersion::INITIAL
            } else {
                version.next()
            };
            version_tx.send_replace(version);
            version
        };
        let event = match cmd {
            PerceptionCommand::Watch {
                expected,
                disarm,
                watch_tx,
                ..
            } => {
                let result = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => { drain_queue(&mut cmd_rx); return; }
                    change = backend.watch_change(&expected) => {
                        advance();
                        change.map(|_| WatchEvent::ScreenChanged)
                    }
                    _ = disarm => Ok(WatchEvent::Disarmed),
                };
                let _ = watch_tx.send(result);
                continue;
            }
            PerceptionCommand::ReadInitial { .. } => {
                let started = Instant::now();
                let result = cancellable!(backend.read_scene()).map(|scene| VersionedScene {
                    version: advance(),
                    scene,
                });
                PerceptionEvent::InitialScene {
                    task_id,
                    result,
                    observe_ms: started.elapsed().as_millis(),
                }
            }
            PerceptionCommand::CaptureInitial {
                step_number, scene, ..
            } => {
                let started = Instant::now();
                let result = match cancellable!(backend.freeze_hud(task_id, step_number)) {
                    Ok(()) => cancellable!(backend.capture_initial(scene)),
                    Err(error) => Err(error),
                }
                .map(|observation| VersionedObservation {
                    version: advance(),
                    observation,
                });
                PerceptionEvent::ObservationReady {
                    task_id,
                    result,
                    observe_ms: started.elapsed().as_millis(),
                }
            }
            PerceptionCommand::FreezeHud { step_number, .. } => PerceptionEvent::HudFrozen {
                task_id,
                result: cancellable!(backend.freeze_hud(task_id, step_number)),
            },
            PerceptionCommand::Recheck {
                expected_version,
                expected_scene,
                ..
            } => {
                let started = Instant::now();
                let result = if expected_version == version {
                    cancellable!(backend.recheck(&expected_scene))
                } else {
                    Ok(false)
                };
                PerceptionEvent::RecheckResult {
                    task_id,
                    expected_version,
                    result,
                    observe_ms: started.elapsed().as_millis(),
                }
            }
            PerceptionCommand::ObserveFresh {
                step_number,
                opened,
                ..
            } => {
                let ready = match opened {
                    Some((previous, step)) => {
                        cancellable!(backend.wait_until_still(&previous.observation, &step))
                    }
                    None => cancellable!(backend.freeze_hud(task_id, step_number)),
                };
                let started = Instant::now();
                let result = match ready {
                    Ok(()) => cancellable!(backend.observe_fresh()),
                    Err(error) => Err(error),
                }
                .map(|observation| VersionedObservation {
                    version: advance(),
                    observation,
                });
                PerceptionEvent::ObservationReady {
                    task_id,
                    result,
                    observe_ms: started.elapsed().as_millis(),
                }
            }
            PerceptionCommand::ReadActiveWindows { .. } => PerceptionEvent::ActiveWindows {
                task_id,
                result: cancellable!(backend.active_windows()),
            },
            PerceptionCommand::ObserveSettle {
                step_number,
                previous,
                step,
                ..
            } => {
                let frozen = cancellable!(backend.freeze_hud(task_id, step_number));
                let started = Instant::now();
                let result = match frozen {
                    Ok(()) => cancellable!(backend.observe_settle(&previous.observation, &step)),
                    Err(error) => Err(error),
                }
                .map(|(observation, pixels)| {
                    (
                        VersionedObservation {
                            version: advance(),
                            observation,
                        },
                        pixels,
                    )
                });
                PerceptionEvent::Settled {
                    task_id,
                    result,
                    observe_ms: started.elapsed().as_millis(),
                }
            }
        };
        if cancellable!(event_tx.send(event)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scripted;

    impl PerceptionBackend for Scripted {
        async fn watch_change(&mut self, _: &Scene) -> Result<Arc<Scene>> {
            unreachable!()
        }
        async fn read_scene(&mut self) -> Result<Arc<Scene>> {
            std::future::pending().await
        }

        async fn active_windows(&mut self) -> Result<Vec<Window>> {
            Ok(Vec::new())
        }

        async fn freeze_hud(&mut self, _: TaskId, _: u32) -> Result<()> {
            unreachable!()
        }

        async fn capture_initial(&mut self, _: Arc<Scene>) -> Result<Arc<Observation>> {
            unreachable!()
        }

        async fn recheck(&mut self, _: &Scene) -> Result<bool> {
            unreachable!()
        }

        async fn wait_until_still(&mut self, _: &Observation, _: &Step) -> Result<()> {
            unreachable!()
        }

        async fn observe_fresh(&mut self) -> Result<Arc<Observation>> {
            unreachable!()
        }

        async fn observe_settle(
            &mut self,
            _: &Observation,
            _: &Step,
        ) -> Result<(Arc<Observation>, bool)> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn stop_interrupts_pending_read_and_blocked_event_send() {
        let task_id = TaskId(1);
        for blocked in [
            PerceptionCommand::ReadInitial { task_id },
            PerceptionCommand::ReadActiveWindows { task_id },
        ] {
            let (commands, cmd_rx) = mpsc::channel(4);
            let (events, mut event_rx) = mpsc::channel(1);
            let (versions, _) = watch::channel(ScreenVersion(0));
            let (cancel, cancel_rx) = watch::channel(task_id.0);
            let worker = run_perception(
                task_id, task_id.0, Scripted, cmd_rx, events, versions, cancel_rx,
            );
            tokio::pin!(worker);

            // A foreign command must be ignored. The first valid reply fills the queue.
            for cmd in [
                PerceptionCommand::FreezeHud {
                    task_id: TaskId(0),
                    step_number: 1,
                },
                PerceptionCommand::ReadActiveWindows { task_id },
                blocked,
                PerceptionCommand::FreezeHud {
                    task_id,
                    step_number: 2,
                },
            ] {
                commands.try_send(cmd).unwrap();
            }
            assert!(futures_util::poll!(&mut worker).is_pending());
            assert_eq!(commands.capacity(), 3);
            assert_eq!(event_rx.len(), 1);
            cancel.send(2).unwrap();
            assert!(futures_util::poll!(&mut worker).is_ready());
            assert!(commands.is_closed());
            assert!(matches!(
                event_rx.try_recv(),
                Ok(PerceptionEvent::ActiveWindows { result: Ok(_), .. })
            ));
            assert!(event_rx.is_empty());
        }
    }
}
