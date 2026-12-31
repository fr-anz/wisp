//! Serial desktop input and focus changes for the agent and Gemini Live.
use super::super::{Engine, Permit};
use super::{
    Button, Scene, Step,
    events::{ExecutorCommand, ExecutorEvent, PlannedAction, ScreenVersion, TaskId, drain_queue},
    find_entry,
    wayland::{Keyboard, Mouse},
};
use crate::linux::desktop;
use anyhow::{Context, Result, bail, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{
    process::Command,
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

// Release a pressed button even when Stop drops a drag future.
struct Held<'a>(Option<&'a Mouse>);
impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(mouse) = self.0.take() {
            mouse.emergency_release();
        }
    }
}

struct HeldKeys<'a>(Option<&'a Keyboard>);
impl Drop for HeldKeys<'_> {
    fn drop(&mut self) {
        if let Some(keyboard) = self.0.take() {
            keyboard.emergency_release();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum InputPart<'a> {
    Text(&'a str),
    Key(&'a str),
}

pub(super) trait KeySink {
    async fn send(&mut self, part: InputPart<'_>) -> Result<()>;
}

struct DesktopKeys<'a> {
    keyboard: &'a Keyboard,
    state: &'a std::sync::Mutex<super::super::State>,
    epoch: u64,
}

impl KeySink for DesktopKeys<'_> {
    async fn send(&mut self, part: InputPart<'_>) -> Result<()> {
        let permit = Permit {
            state: self.state,
            epoch: self.epoch,
        };
        let keys = match part {
            InputPart::Text(text) => self.keyboard.text(text)?,
            InputPart::Key(key) => self.keyboard.combo(key)?,
        };
        permit.dispatch(|| self.keyboard.send(&keys))?;
        // Only a dropped acknowledgement future needs emergency cleanup.
        // A reported transport error must never cause another input command.
        let mut held = HeldKeys(Some(self.keyboard));
        let result = self.keyboard.finish().await;
        held.0 = None;
        result
    }
}

pub(super) async fn type_text_checked<F: Future<Output = Option<u64>>>(
    mut text: &str,
    submit: bool,
    expected: Option<u64>,
    mut focus: impl FnMut() -> F,
    sink: &mut impl KeySink,
) -> Result<()> {
    while !text.is_empty() || submit {
        if let Some(id) = expected {
            ensure!(focus().await == Some(id), "Focus changed during text entry");
        }
        if text.is_empty() {
            return sink.send(InputPart::Key("Return")).await;
        }
        let end = text.char_indices().nth(8).map_or(text.len(), |(i, _)| i);
        sink.send(InputPart::Text(&text[..end])).await?;
        text = &text[end..];
    }
    Ok(())
}

pub(super) struct DesktopExecutor<'a> {
    engine: &'a Engine,
    pointer: Option<Mouse>,
    keyboard: Option<Keyboard>,
}

impl<'a> DesktopExecutor<'a> {
    pub(super) fn new(engine: &'a Engine) -> Self {
        Self::from_parts(engine, None, None)
    }

    pub(super) fn from_parts(
        engine: &'a Engine,
        pointer: Option<Mouse>,
        keyboard: Option<Keyboard>,
    ) -> Self {
        Self {
            engine,
            pointer,
            keyboard,
        }
    }

    pub(super) fn into_parts(self) -> (Option<Mouse>, Option<Keyboard>) {
        (self.pointer, self.keyboard)
    }

    pub(super) fn release_all(&mut self) {
        if let Some(mouse) = self.pointer.take() {
            mouse.emergency_release();
        }
        if let Some(keyboard) = self.keyboard.take() {
            keyboard.emergency_release();
        }
    }

    pub(super) async fn focus_window(&mut self, epoch: u64, window_id: u64) -> Result<()> {
        Permit {
            state: &self.engine.state,
            epoch,
        }
        .dispatch(|| Ok(()))?;
        desktop::focus_window(window_id).await
    }

    pub(super) async fn dispatch_step(
        &mut self,
        step: &Step,
        epoch: u64,
        expected_focus: Option<u64>,
        launch: Option<&str>,
    ) -> Result<()> {
        let permit = || Permit {
            state: &self.engine.state,
            epoch,
        };
        match step {
            // Mascot movement is announced and acknowledged separately, never desktop input.
            Step::Mascot(..) => bail!("Unsupported desktop action"),
            Step::Wait => sleep(Duration::from_secs(1)).await,
            Step::Workspace(n) => {
                permit().dispatch(|| Ok(()))?;
                desktop::focus_workspace(*n).await?;
            }
            Step::Focus(id) => self.focus_window(epoch, *id).await?,
            Step::Place(id, x, y) => {
                let mut tries = 0;
                loop {
                    permit().dispatch(|| Ok(()))?;
                    if desktop::place_window(*id, *x, *y).await? {
                        break;
                    }
                    tries += 1;
                    ensure!(tries < 4, "The window did not leave its maximized state");
                    sleep(Duration::from_millis(250)).await;
                }
            }
            Step::Text(_) | Step::Submit(_) | Step::Key(_) => {
                // A flush or acknowledgement failure can mean partial delivery.
                // Never retry, and only cache the keyboard after the entire step succeeds.
                let kb = match self.keyboard.take() {
                    Some(kb) => kb,
                    None => tokio::task::spawn_blocking(Keyboard::open)
                        .await?
                        .context("Virtual keyboard unavailable")?,
                };
                let mut sink = DesktopKeys {
                    keyboard: &kb,
                    state: &self.engine.state,
                    epoch,
                };
                match step {
                    Step::Key(key) => sink.send(InputPart::Key(key)).await?,
                    Step::Text(text) | Step::Submit(text) => {
                        kb.preflight_text(text).await?;
                        type_text_checked(
                            text,
                            matches!(step, Step::Submit(_)),
                            expected_focus,
                            desktop::focus_id,
                            &mut sink,
                        )
                        .await?;
                    }
                    _ => unreachable!(),
                }
                self.keyboard = Some(kb);
            }
            Step::Launch(_) => {
                let mut cmd = Command::new("gio");
                cmd.args(["launch", launch.context("Missing desktop file")?])
                    .kill_on_drop(true)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut child = permit().dispatch(|| Ok(cmd.spawn()?))?;
                ensure!(
                    timeout(Duration::from_secs(4), child.wait())
                        .await??
                        .success(),
                    "Desktop input failed"
                );
            }
            _ => {
                let mut mouse = match self.pointer.take() {
                    Some(mouse) => mouse,
                    None => tokio::task::spawn_blocking(Mouse::open).await??,
                };
                let [x, y] = step.points()[0];
                // Only retry positioning. Replaying a click or scroll could duplicate input.
                // Keep transport errors inside the outer cancellation result.
                if permit().dispatch(|| Ok(mouse.motion(x, y)))?.is_err() {
                    mouse = tokio::task::spawn_blocking(Mouse::open).await??;
                    permit().dispatch(|| mouse.motion(x, y))?;
                }
                match *step {
                    Step::Scroll(_, _, n) => permit().dispatch(|| mouse.scroll(n))?,
                    Step::Move(..) => (),
                    Step::Click(_, _, button) => {
                        for i in 0..=usize::from(button == Button::Double) {
                            if i > 0 {
                                sleep(Duration::from_millis(65)).await;
                            }
                            permit().dispatch(|| {
                                mouse.button(button.code(), true)?;
                                mouse.button(button.code(), false)
                            })?;
                        }
                    }
                    Step::Drag(_, _, u, v) => {
                        permit().dispatch(|| mouse.button(0x110, true))?;
                        let mut held = Held(Some(&mouse));
                        sleep(Duration::from_millis(30)).await;
                        for i in 1..=10 {
                            sleep(Duration::from_millis(10)).await;
                            permit().dispatch(|| {
                                mouse.motion(
                                    (x * (10 - i) + u * i) / 10,
                                    (y * (10 - i) + v * i) / 10,
                                )
                            })?;
                        }
                        mouse.button(0x110, false)?;
                        held.0 = None;
                    }
                    _ => unreachable!(),
                }
                mouse.finish().await?;
                self.pointer = Some(mouse);
            }
        }
        Ok(())
    }

    pub(super) async fn execute_live_tool_step(
        &mut self,
        scene: &Scene,
        raw: &str,
        epoch: u64,
    ) -> Result<String> {
        let step = Step::parse(raw)?;
        scene.validate(&step)?;
        let launch = match &step {
            Step::Launch(app) => Some(find_entry(app).await?),
            _ => None,
        };
        self.dispatch_step(
            &step,
            epoch,
            scene.id(),
            launch.as_ref().map(|(_, path)| path.as_str()),
        )
        .await?;
        Ok(format!("Executed {}", step.label()))
    }
}

pub(super) trait ExecutorBackend {
    fn execute(
        &mut self,
        epoch: u64,
        action: &PlannedAction,
    ) -> impl Future<Output = Result<()>> + Send;
    fn focus_window(
        &mut self,
        epoch: u64,
        window_id: u64,
    ) -> impl Future<Output = Result<()>> + Send;
    fn release_all(&mut self);
}

impl ExecutorBackend for DesktopExecutor<'_> {
    async fn execute(&mut self, epoch: u64, action: &PlannedAction) -> Result<()> {
        self.dispatch_step(
            &action.step,
            epoch,
            action.expected_focus,
            action.launch_path.as_deref(),
        )
        .await
    }

    async fn focus_window(&mut self, epoch: u64, window_id: u64) -> Result<()> {
        self.focus_window(epoch, window_id).await
    }

    fn release_all(&mut self) {
        self.release_all();
    }
}

async fn execute_command(
    backend: &mut impl ExecutorBackend,
    task_id: TaskId,
    epoch: u64,
    version_rx: &watch::Receiver<ScreenVersion>,
    command: ExecutorCommand,
) -> ExecutorEvent {
    let validate = |id, version| {
        ensure!(id == task_id, "Cancelled");
        ensure!(
            *version_rx.borrow() == version,
            "Reassess the changed workspace"
        );
        Ok(())
    };
    match command {
        ExecutorCommand::Execute(action) => {
            let valid = validate(action.task_id, action.screen_version).and_then(|()| {
                ensure!(
                    action.planned_version <= action.screen_version,
                    "Reassess the changed workspace"
                );
                Ok(())
            });
            let (dispatched_at, result) = match valid {
                Ok(()) => {
                    let at = Instant::now();
                    (Some(at), backend.execute(epoch, &action).await)
                }
                Err(error) => (None, Err(error)),
            };
            ExecutorEvent::Executed {
                task_id: action.task_id,
                screen_version: action.screen_version,
                dispatched_at,
                result,
            }
        }
        ExecutorCommand::FocusWindow {
            task_id: id,
            screen_version,
            window_id,
        } => {
            let result = match validate(id, screen_version) {
                Ok(()) => backend.focus_window(epoch, window_id).await,
                Err(error) => Err(error),
            };
            ExecutorEvent::WindowFocused {
                task_id: id,
                screen_version,
                result,
            }
        }
    }
}

struct ExecutorState<B: ExecutorBackend> {
    backend: B,
    cmd_rx: mpsc::Receiver<ExecutorCommand>,
    cleanup_on_drop: bool,
}

impl<B: ExecutorBackend> Drop for ExecutorState<B> {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            self.backend.release_all();
            self.cmd_rx.close();
            drain_queue(&mut self.cmd_rx);
        }
    }
}

pub(super) async fn run_executor<B: ExecutorBackend>(
    task_id: TaskId,
    epoch: u64,
    backend: B,
    cmd_rx: mpsc::Receiver<ExecutorCommand>,
    event_tx: mpsc::Sender<ExecutorEvent>,
    version_rx: watch::Receiver<ScreenVersion>,
    mut cancel_rx: watch::Receiver<u64>,
) {
    let mut state = ExecutorState {
        backend,
        cmd_rx,
        cleanup_on_drop: true,
    };
    if *cancel_rx.borrow_and_update() != epoch {
        return;
    }
    loop {
        let command = tokio::select! {
            biased;
            _ = cancel_rx.changed() => return,
            command = state.cmd_rx.recv() => match command {
                Some(command) => command,
                None => {
                    if *cancel_rx.borrow_and_update() == epoch {
                        state.cleanup_on_drop = false;
                    }
                    return;
                }
            },
        };
        let event = tokio::select! {
            biased;
            _ = cancel_rx.changed() => return,
            event = execute_command(&mut state.backend, task_id, epoch, &version_rx, command) => event,
        };
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => return,
            sent = event_tx.send(event) => if sent.is_err() {
                if *cancel_rx.borrow_and_update() == epoch {
                    state.cleanup_on_drop = false;
                }
                return;
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn action(task_id: TaskId, screen_version: ScreenVersion) -> ExecutorCommand {
        ExecutorCommand::Execute(PlannedAction {
            task_id,
            planned_version: screen_version,
            screen_version,
            step: Step::Key("Ctrl+a".into()),
            expected_focus: None,
            launch_path: None,
        })
    }

    #[tokio::test]
    async fn stop_releases_pending_keys_and_discards_queued_input() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path().join("config.toml")).unwrap();
        let log = dir.path().join("input");
        let lease = super::super::portal::tests::fake(
            r#"
for line in sys.stdin:
    op = json.loads(line)
    if op["op"] == "start": send({"started": {"token": ""}})
    elif op["op"] == "sync":
        if op["id"] != 0: send({"done": {"id": op["id"]}})
    else: log.write(op["op"] + "\n")
"#,
            &log,
        );
        lease.ready().await.unwrap();
        let backend =
            DesktopExecutor::from_parts(&engine, None, Some(Keyboard::portal(lease.clone())));
        let (tx, rx) = mpsc::channel(2);
        let (events, mut received) = mpsc::channel(1);
        let (_version, current) = watch::channel(ScreenVersion::INITIAL);
        let mut worker = Box::pin(run_executor(
            TaskId(1),
            0,
            backend,
            rx,
            events,
            current,
            engine.cancel.subscribe(),
        ));
        for _ in 0..2 {
            tx.try_send(action(TaskId(1), ScreenVersion::INITIAL))
                .unwrap();
        }
        assert!(worker.as_mut().now_or_never().is_none());
        engine.handle(wisp_protocol::Command::Stop).await.unwrap();
        assert!(worker.now_or_never().is_some());
        assert!(tx.is_closed());
        assert!(received.recv().await.is_none());
        lease.sync().await.unwrap();
        assert_eq!(std::fs::read_to_string(log).unwrap(), "keys\nrelease\n");
    }

    struct RejectInput<'a>(&'a mut bool);

    impl ExecutorBackend for RejectInput<'_> {
        async fn execute(&mut self, _: u64, _: &PlannedAction) -> Result<()> {
            panic!("stale input dispatched")
        }

        async fn focus_window(&mut self, _: u64, _: u64) -> Result<()> {
            panic!("stale focus dispatched")
        }

        fn release_all(&mut self) {
            *self.0 = true;
        }
    }

    #[tokio::test]
    async fn stale_commands_are_rejected_and_stop_interrupts_a_full_event_queue() {
        let (tx, rx) = mpsc::channel(3);
        let (events, mut received) = mpsc::channel(2);
        let version = ScreenVersion::INITIAL;
        let (_version, current) = watch::channel(version.next());
        let (cancel, cancelled) = watch::channel(0);
        let mut released = false;
        let mut worker = Box::pin(run_executor(
            TaskId(0),
            0,
            RejectInput(&mut released),
            rx,
            events,
            current,
            cancelled,
        ));
        tx.try_send(action(TaskId(1), version.next())).unwrap();
        tx.try_send(action(TaskId(0), version)).unwrap();
        tx.try_send(ExecutorCommand::FocusWindow {
            task_id: TaskId(0),
            screen_version: version,
            window_id: 1,
        })
        .unwrap();
        assert!(worker.as_mut().now_or_never().is_none());
        assert_eq!(tx.capacity(), 3);
        cancel.send_replace(1);
        assert!(worker.now_or_never().is_some());
        assert!(released);
        for message in ["Cancelled", "Reassess the changed workspace"] {
            let Some(ExecutorEvent::Executed { result, .. }) = received.recv().await else {
                panic!("missing rejection");
            };
            assert_eq!(result.unwrap_err().to_string(), message);
        }
    }
}
