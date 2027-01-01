//! Model access for one desktop task. Only cloud turns acquire the provider lock.
use super::{
    Engine,
    events::{PlannerCommand, PlannerEvent, ScreenVersion, TaskId, drain_queue},
    timing::ReplyTiming,
};
use crate::provider::{Input, Proposal, Provider};
use anyhow::{Result, ensure};
use tokio::{
    sync::{MutexGuard, mpsc, watch},
    time::Instant,
};

pub(super) trait PlannerBackend {
    fn resolve_model(&mut self) -> impl Future<Output = Result<String>> + Send;

    fn infer(
        &mut self,
        context: &str,
        jpeg: &[u8],
        profile: bool,
    ) -> impl Future<Output = (Result<Proposal>, u128, ReplyTiming)> + Send;
}

pub(super) struct ProviderPlanner<'a> {
    engine: &'a Engine,
    epoch: u64,
    guard: Option<MutexGuard<'a, Provider>>,
}

impl<'a> ProviderPlanner<'a> {
    pub(super) fn new(engine: &'a Engine, epoch: u64) -> Self {
        Self {
            engine,
            epoch,
            guard: None,
        }
    }

    async fn provider(&mut self) -> &mut Provider {
        if self.guard.is_none() {
            self.guard = Some(self.engine.provider.lock().await);
        }
        self.guard.as_deref_mut().unwrap()
    }
}

impl PlannerBackend for ProviderPlanner<'_> {
    async fn resolve_model(&mut self) -> Result<String> {
        self.provider().await.vision_model().await
    }

    async fn infer(
        &mut self,
        context: &str,
        jpeg: &[u8],
        profile: bool,
    ) -> (Result<Proposal>, u128, ReplyTiming) {
        let engine = self.engine;
        let epoch = self.epoch;
        let provider = self.provider().await;
        let check = || {
            ensure!(engine.state.lock().unwrap().epoch == epoch, "Cancelled");
            Ok(())
        };
        let infer = Instant::now();
        let mut reply_timing = ReplyTiming::default();
        let reply = provider
            .infer(
                Input::DriveFrame {
                    goal: context,
                    image: Some(("image/jpeg", jpeg)),
                },
                check,
                engine.cancel.subscribe(),
                |delta| {
                    if profile {
                        reply_timing.push(delta, infer.elapsed().as_millis());
                    }
                },
            )
            .await;
        (reply, infer.elapsed().as_millis(), reply_timing)
    }
}

pub(super) async fn run_planner<B: PlannerBackend>(
    task_id: TaskId,
    epoch: u64,
    mut backend: B,
    mut cmd_rx: mpsc::Receiver<PlannerCommand>,
    event_tx: mpsc::Sender<PlannerEvent>,
    mut version_rx: watch::Receiver<ScreenVersion>,
    mut cancel_rx: watch::Receiver<u64>,
) {
    if *cancel_rx.borrow_and_update() != epoch {
        drop(backend);
        drain_queue(&mut cmd_rx);
        return;
    }
    loop {
        let command = tokio::select! {
            biased;
            _ = cancel_rx.changed() => break,
            command = cmd_rx.recv() => command,
        };
        let Some(command) = command else { break };
        let event = match command {
            PlannerCommand::ResolveModel { task_id: id } if id == task_id => {
                let result = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    result = backend.resolve_model() => result,
                };
                PlannerEvent::ModelResolved { task_id, result }
            }
            PlannerCommand::Plan {
                task_id: id,
                screen_version,
                context,
                jpeg,
                profile,
            } if id == task_id => {
                let started = Instant::now();
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    _ = version_rx.wait_for(|v| *v != screen_version) =>
                        PlannerEvent::PlanCancelled {task_id, screen_version, infer_ms: started.elapsed().as_millis()},
                    (reply, infer_ms, reply_timing) = backend.infer(&context, &jpeg, profile) =>
                        PlannerEvent::ProposalReady {task_id, screen_version, reply, infer_ms, reply_timing},
                }
            }
            _ => continue,
        };
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => break,
            result = event_tx.send(event) => if result.is_err() { break; },
        }
    }
    drop(backend);
    drain_queue(&mut cmd_rx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::poll;
    use std::{future::pending, pin::pin};

    struct Scripted;

    impl PlannerBackend for Scripted {
        async fn resolve_model(&mut self) -> Result<String> {
            Ok("scripted".into())
        }

        async fn infer(
            &mut self,
            context: &str,
            _: &[u8],
            _: bool,
        ) -> (Result<Proposal>, u128, ReplyTiming) {
            match context {
                "stall" => pending().await,
                "reply" => (
                    Err(anyhow::anyhow!("scripted error")),
                    42,
                    ReplyTiming::default(),
                ),
                _ => panic!("unexpected inference"),
            }
        }
    }

    fn plan(task_id: TaskId, context: &str) -> PlannerCommand {
        PlannerCommand::Plan {
            task_id,
            screen_version: ScreenVersion(7),
            context: context.into(),
            jpeg: vec![],
            profile: false,
        }
    }

    #[tokio::test]
    async fn ignores_foreign_tasks_and_preserves_proposal_metadata() {
        let task_id = TaskId(1);
        let (commands, rx) = mpsc::channel(3);
        let (tx, mut events) = mpsc::channel(3);
        let (_stop, cancel) = watch::channel(1);
        let (_versions, version_rx) = watch::channel(ScreenVersion(7));
        commands.try_send(plan(TaskId(2), "unexpected")).unwrap();
        commands
            .try_send(PlannerCommand::ResolveModel { task_id: TaskId(2) })
            .unwrap();
        commands.try_send(plan(task_id, "reply")).unwrap();
        drop(commands);
        run_planner(task_id, task_id.0, Scripted, rx, tx, version_rx, cancel).await;
        assert!(matches!(
            events.try_recv(),
            Ok(PlannerEvent::ProposalReady {
                task_id: TaskId(1),
                screen_version: ScreenVersion(7),
                reply: Err(_),
                infer_ms: 42,
                ..
            })
        ));
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn stop_interrupts_inference_and_blocked_event_delivery() {
        let task_id = TaskId(1);
        for context in ["stall", "reply"] {
            let (commands, rx) = mpsc::channel(3);
            let (tx, mut events) = mpsc::channel(1);
            let (_versions, version_rx) = watch::channel(ScreenVersion(7));
            let (stop, cancel) = watch::channel(1);
            commands
                .try_send(PlannerCommand::ResolveModel { task_id })
                .unwrap();
            commands.try_send(plan(task_id, context)).unwrap();
            commands.try_send(plan(task_id, "unexpected")).unwrap();
            let mut worker = pin!(run_planner(
                task_id, task_id.0, Scripted, rx, tx, version_rx, cancel
            ));
            assert!(poll!(&mut worker).is_pending());
            assert_eq!(commands.capacity(), 2);
            stop.send(2).unwrap();
            assert!(poll!(&mut worker).is_ready());
            assert!(matches!(
                events.try_recv(),
                Ok(PlannerEvent::ModelResolved { .. })
            ));
            assert!(events.is_empty());
        }
    }
}
