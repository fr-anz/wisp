//! Bounded, locally validated desktop control. Only this module accepts pointer proposals.
mod wayland;
use super::{Engine, Permit};
use crate::{
    linux,
    provider::{Input, Kind, safe},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};
use wayland::{Frame, Mouse, Stream};
use wisp_protocol::ControlState;

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
enum Button {
    Left,
    Double,
    Right,
    Middle,
}
impl Button {
    fn code(self) -> u32 {
        match self {
            Self::Left | Self::Double => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }
}
fn key_args(key: &str) -> Vec<String> {
    let mut parts = key.split('+').collect::<Vec<_>>();
    let key = parts.pop().unwrap();
    let mut args = Vec::new();
    for m in &parts {
        args.extend(["-M".into(), m.to_lowercase()]);
    }
    args.extend([
        "-k".into(),
        if key == "Space" { "space" } else { key }.into(),
    ]);
    for m in parts.iter().rev() {
        args.extend(["-m".into(), m.to_lowercase()]);
    }
    args
}
fn blocked(app: &str) -> bool {
    matches!(
        app.to_ascii_lowercase().as_str(),
        "bitwarden"
            | "com.bitwarden.desktop"
            | "keepassxc"
            | "org.keepassxc.keepassxc"
            | "1password"
            | "com.1password.1password"
            | "org.gnome.passwordsafe"
            | "seahorse"
            | "org.gnome.seahorse"
            | "org.gnome.world.secrets"
    )
}
fn launch_entry(app: &str) -> Result<(String, String)> {
    let id = app.strip_suffix(".desktop").unwrap_or(app);
    ensure!(!blocked(id), "Password manager blocked");
    let ids: &[&str] = match id {
        "chromium" => &["chromium", "org.chromium.Chromium"],
        "chrome" => &["google-chrome", "com.google.Chrome", "google-chrome-stable"],
        "terminal" => &[
            "foot",
            "kitty",
            "Alacritty",
            "org.gnome.Terminal",
            "org.gnome.Console",
            "org.kde.konsole",
            "com.mitchellh.ghostty",
            "org.wezfurlong.wezterm",
        ],
        _ => linux::application(id).unwrap_or(std::slice::from_ref(&id)),
    };
    let entry = linux::desktop_file(ids).or_else(|_| linux::desktop_named(id))?;
    ensure!(!blocked(&entry.0), "Password manager blocked");
    Ok(entry)
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
enum Step {
    Wait,
    Move(u32, u32),
    Click(u32, u32, Button),
    Workspace(u8),
    Drag(u32, u32, u32, u32),
    Scroll(u32, u32, i32),
    Key(String),
    Text(String),
    Submit(String),
    Focus(u64),
    Launch(String),
}
impl Step {
    fn parse(raw: &str) -> Result<Self> {
        fn point(s: &str) -> Result<u32> {
            let n = s.parse()?;
            ensure!(n < 1000, "Coordinate outside screen");
            Ok(n)
        }
        if let Some((kind @ ("type" | "submit"), text)) = raw.split_once(' ') {
            ensure!(safe(text, 512), "Invalid text input");
            return Ok(if kind == "submit" {
                Self::Submit(text.into())
            } else {
                Self::Text(text.into())
            });
        }
        Ok(match raw.split(' ').collect::<Vec<_>>().as_slice() {
            ["wait"] => Self::Wait,
            ["move", x, y] => Self::Move(point(x)?, point(y)?),
            [kind @ ("click" | "double" | "right" | "middle"), x, y] => Self::Click(
                point(x)?,
                point(y)?,
                match *kind {
                    "right" => Button::Right,
                    "middle" => Button::Middle,
                    "double" => Button::Double,
                    _ => Button::Left,
                },
            ),
            ["drag", x, y, u, v] => Self::Drag(point(x)?, point(y)?, point(u)?, point(v)?),
            ["scroll", x, y, count] => {
                let count: i32 = count.parse()?;
                ensure!(matches!(count,-5..=-1|1..=5), "Invalid scroll distance");
                Self::Scroll(point(x)?, point(y)?, count)
            }
            [
                "key",
                key @ ("Return" | "Escape" | "Tab" | "Shift+Tab" | "BackSpace" | "Delete" | "Space"
                | "Up" | "Down" | "Left" | "Right" | "Page_Up" | "Page_Down" | "Home"
                | "End" | "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9"
                | "F10" | "F11" | "F12" | "Ctrl+a" | "Ctrl+c" | "Ctrl+v" | "Ctrl+x"
                | "Ctrl+z" | "Ctrl+Shift+z" | "Ctrl+y" | "Ctrl+f" | "Ctrl+l" | "Ctrl+t"
                | "Ctrl+w" | "Ctrl+r" | "Ctrl+n" | "Ctrl+s" | "Ctrl+k" | "Ctrl+Tab"
                | "Ctrl+Shift+Tab" | "Alt+Left" | "Alt+Right"),
            ] => Self::Key(key.to_string()),
            ["focus", id] => Self::Focus(id.parse()?),
            ["workspace", n] => {
                let n = n.parse()?;
                ensure!((1..=99).contains(&n), "Invalid workspace");
                Self::Workspace(n)
            }
            ["launch", app]
                if (1..=64).contains(&app.len())
                    && app
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    && app.bytes().any(|c| c.is_ascii_alphanumeric()) =>
            {
                Self::Launch(app.to_string())
            }
            _ => bail!("Unsupported desktop action"),
        })
    }
    fn label(&self) -> String {
        match self {
            Self::Wait => "Waiting",
            Self::Move(..) => "Move",
            Self::Click(_, _, b) => match b {
                Button::Left => "Click",
                Button::Double => "Double-click",
                Button::Right => "Right-click",
                Button::Middle => "Middle-click",
            },
            Self::Drag(..) => "Drag",
            Self::Scroll(..) => "Scroll",
            Self::Text(_) => "Type",
            Self::Submit(_) => "Submit",
            Self::Key(k) => return format!("Key {k}"),
            Self::Workspace(n) => return format!("Workspace {n}"),
            Self::Focus(id) => return format!("Focus {id}"),
            Self::Launch(app) => return format!("Launch {app}"),
        }
        .into()
    }
    fn points(&self) -> Vec<[u32; 2]> {
        match *self {
            Self::Move(x, y) | Self::Click(x, y, _) | Self::Scroll(x, y, _) => vec![[x, y]],
            Self::Drag(x, y, u, v) => vec![[x, y], [u, v]],
            _ => vec![],
        }
    }
}

#[derive(Default, Deserialize, PartialEq)]
struct Access {
    #[serde(default)]
    accessible: bool,
    editable: bool,
    controls: Vec<Control>,
}

impl Access {
    fn inspect(code: Option<i32>, data: &[u8]) -> Result<Self> {
        ensure!(
            code != Some(10),
            "Close sensitive fields before desktop control"
        );
        Ok(if code == Some(0) {
            let mut access: Self = serde_json::from_slice(data).unwrap_or_default();
            for control in &mut access.controls {
                control.center = control
                    .bounds
                    .map(|[x, y, u, v]| [x.midpoint(u), y.midpoint(v)]);
            }
            access.controls.sort_by_key(|c| c.bounds.is_none());
            access
        } else {
            Self::default()
        })
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Control {
    name: String,
    role: String,
    focused: bool,
    bounds: Option<[u32; 4]>,
    #[serde(skip_deserializing)]
    center: Option<[u32; 2]>,
}

#[derive(Default)]
struct Progress {
    history: Vec<Value>,
    failures: usize,
    waits: usize,
    actions: usize,
}
impl Progress {
    fn attempt(&mut self, step: &Step) -> Result<()> {
        self.waits = if *step == Step::Wait {
            self.waits + 1
        } else {
            0
        };
        ensure!(self.waits <= 3, "Stopped after three consecutive waits");
        Ok(())
    }
    fn record(&mut self, step: &str, status: &str, note: &str) -> Result<()> {
        self.history
            .push(json!({"step":step,"status":status,"note":note}));
        if status != "rejected" {
            self.actions += 1;
        }
        match status {
            "changed" | "waited" => self.failures = 0,
            _ => self.failures += 1,
        }
        ensure!(
            self.failures < 4,
            "Stopped after four unsuccessful attempts"
        );
        Ok(())
    }
}

struct Controlling<'a>(&'a tokio::sync::watch::Sender<ControlState>);
impl Controlling<'_> {
    fn update(&self, phase: &str, step: u32, action: Option<&Step>) {
        self.0.send_if_modified(|s| {
            if !s.active {
                return false;
            }
            s.seq += 1;
            s.phase = phase.into();
            s.step = step;
            s.action = action.map(Step::label).unwrap_or_default();
            s.points = action.map(Step::points).unwrap_or_default();
            true
        });
    }
}
impl Drop for Controlling<'_> {
    fn drop(&mut self) {
        self.0.send_if_modified(|s| {
            if !s.active {
                return false;
            }
            *s = ControlState {
                heard: std::mem::take(&mut s.heard),
                ..ControlState::idle(s.seq + 1)
            };
            true
        });
    }
}

#[derive(Deserialize, Serialize, PartialEq, Clone)]
struct Window {
    id: u64,
    pid: u32,
    app_id: String,
    title: String,
    is_focused: bool,
    workspace_id: u64,
    #[serde(default)]
    layout: Value,
}
#[derive(PartialEq)]
struct Scene {
    workspace: u64,
    windows: Vec<Window>,
    access: Access,
    outputs: Value,
}
impl Scene {
    async fn read() -> Result<Self> {
        let (overview, outputs, all, workspaces) = tokio::try_join!(
            linux::query("niri", &["msg", "-j", "overview-state"]),
            linux::query("niri", &["msg", "-j", "outputs"]),
            linux::query("niri", &["msg", "-j", "windows"]),
            linux::query("niri", &["msg", "-j", "workspaces"]),
        )?;
        let overview: Value = serde_json::from_str(&overview)?;
        ensure!(overview["is_open"] == false, "Close the workspace overview");
        let outputs: Value = serde_json::from_str(&outputs)?;
        let active = outputs
            .as_object()
            .context("Missing Niri outputs")?
            .values()
            .filter(|v| v["logical"].is_object())
            .collect::<Vec<_>>();
        ensure!(
            active.len() == 1
                && (active[0]["logical"]["transform"] == "Normal"
                    || (outputs.get("winit").is_some()
                        && active[0]["logical"]["transform"] == "Flipped180")),
            "Use one unrotated output"
        );
        let all: Vec<Value> = serde_json::from_str(&all)?;
        let workspaces: Vec<Value> = serde_json::from_str(&workspaces)?;
        let workspace = workspaces
            .iter()
            .find(|w| w["is_focused"] == true)
            .and_then(|w| w["id"].as_u64())
            .context("No active workspace")?;
        let mut windows = all
            .into_iter()
            .filter(|v| v["workspace_id"] == workspace)
            .map(|mut v| {
                for key in ["app_id", "title"] {
                    if v[key].is_null() {
                        v[key] = json!("");
                    }
                }
                if v["pid"].is_null() {
                    v["pid"] = json!(0);
                }
                serde_json::from_value::<Window>(v)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Unidentified workspace window")?;
        windows.sort_by_key(|w| w.id);
        ensure!(
            !windows.iter().any(|w| blocked(&w.app_id)),
            "Password manager on active workspace"
        );
        let inspect = async {
            let mut child = helper(include_str!("drive/context.py"))?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(
                    &json!({"windows":windows,"output":active[0]["logical"]}),
                )?)
                .await?;
            Ok::<_, anyhow::Error>(child.wait_with_output().await?)
        };
        let access = match timeout(Duration::from_secs(4), inspect).await {
            Ok(Ok(out)) => Access::inspect(out.status.code(), &out.stdout)?,
            _ => Access::default(),
        };
        Ok(Self {
            workspace,
            windows,
            access,
            outputs,
        })
    }
    fn focus(&self) -> Option<&Window> {
        self.windows.iter().find(|w| w.is_focused)
    }
    fn id(&self) -> Option<u64> {
        self.focus().map(|w| w.id)
    }
    fn same_target(&self, other: &Self) -> bool {
        self.workspace == other.workspace
            && self.outputs == other.outputs
            && self.id() == other.id()
            && self
                .windows
                .iter()
                .map(|w| (w.id, &w.app_id))
                .eq(other.windows.iter().map(|w| (w.id, &w.app_id)))
    }
    fn context(&self, goal: &str, history: &[Value], memory: &[super::Turn]) -> Value {
        let windows = self
            .windows
            .iter()
            .map(|w| json!({"id":w.id,"app":w.app_id,"focused":w.is_focused}))
            .collect::<Vec<_>>();
        let controls = self
            .access
            .controls
            .iter()
            .filter(|c| safe(&c.name, 64))
            .take(36)
            .collect::<Vec<_>>();
        json!({"goal":goal,"session_memory":memory,"windows":windows,"history":history,
               "accessibility":{"accessible":self.access.accessible,"editable":self.access.editable,"controls":controls}})
    }
    fn validate(&self, step: &Step) -> Result<()> {
        match step {
            Step::Text(_) | Step::Submit(_) | Step::Key(_) => {
                ensure!(self.focus().is_some(), "Focus a window first")
            }

            Step::Focus(id) => ensure!(
                self.windows.iter().any(|w| w.id == *id && !w.is_focused),
                "Unknown or already focused window"
            ),
            _ => (),
        }
        Ok(())
    }
}
fn helper(script: &str) -> Result<tokio::process::Child> {
    Command::new("/usr/bin/python3")
        .args(["-I", "-c", script])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Python and PyGObject required")
}

struct Observation {
    scene: Scene,
    frame: Arc<Frame>,
}
impl Observation {
    async fn read(stream: &mut Stream) -> Result<Self> {
        Self::capture(stream, Scene::read().await?).await
    }
    async fn capture(stream: &mut Stream, scene: Scene) -> Result<Self> {
        let frame = stream.fresh().await?;
        ensure!(frame.rgb.iter().any(|c| *c > 0), "Blank desktop capture");
        Ok(Self { scene, frame })
    }
    fn same(&self, other: &Self, step: &Step) -> bool {
        self.scene.same_target(&other.scene)
            && self.scene.access == other.scene.access
            && self.frame.size == other.frame.size
            && !pixel_change(
                &self.frame.rgb,
                &other.frame.rgb,
                if matches!(step, Step::Text(_) | Step::Submit(_)) {
                    0.00018
                } else {
                    0.0005
                },
            )
    }
}
fn pixel_change(a: &[u8], b: &[u8], ratio: f64) -> bool {
    if a.len() != b.len() {
        return true;
    }
    let limit = ((a.len() / 3) as f64 * ratio).ceil() as usize;
    let mut changed = 0;
    for (a, b) in a.as_chunks::<3>().0.iter().zip(b.as_chunks::<3>().0) {
        if a[0].abs_diff(b[0]) > 16 || a[1].abs_diff(b[1]) > 16 || a[2].abs_diff(b[2]) > 16 {
            changed += 1;
            if changed >= limit {
                return true;
            }
        }
    }
    false
}

// Release a pressed button even when Stop drops a drag future.
struct Held<'a>(Option<&'a Mouse>);
impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(mouse) = self.0.take() {
            mouse.emergency_release();
        }
    }
}
impl Engine {
    async fn dispatch_step(
        &self,
        step: &Step,
        epoch: u64,
        launch: Option<&str>,
        pointer: &mut Option<Mouse>,
    ) -> Result<()> {
        let permit = || Permit {
            state: &self.state,
            epoch,
        };
        match step {
            Step::Wait => sleep(Duration::from_secs(1)).await,
            Step::Launch(_)
            | Step::Workspace(_)
            | Step::Focus(_)
            | Step::Text(_)
            | Step::Submit(_)
            | Step::Key(_) => {
                let mut cmd = match step {
                    Step::Launch(_) => {
                        let mut cmd = Command::new("gio");
                        cmd.args(["launch", launch.context("Missing desktop file")?]);
                        cmd
                    }
                    Step::Workspace(n) => {
                        let mut cmd = Command::new("niri");
                        cmd.args(["msg", "action", "focus-workspace", &n.to_string()]);
                        cmd
                    }
                    Step::Focus(id) => {
                        let mut cmd = Command::new("niri");
                        cmd.args(["msg", "action", "focus-window", "--id", &id.to_string()]);
                        cmd
                    }
                    Step::Text(_) | Step::Submit(_) => {
                        let mut cmd = Command::new("wtype");
                        cmd.arg("-").stdin(Stdio::piped());
                        if matches!(step, Step::Submit(_)) {
                            cmd.args(["-k", "Return"]);
                        }
                        cmd
                    }
                    Step::Key(key) => {
                        let mut cmd = Command::new("wtype");
                        cmd.args(key_args(key));
                        cmd
                    }
                    _ => unreachable!(),
                };
                cmd.kill_on_drop(true)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut child = permit().dispatch(|| Ok(cmd.spawn()?))?;
                if let Step::Text(text) | Step::Submit(text) = step {
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(text.as_bytes())
                        .await?;
                }
                ensure!(
                    timeout(Duration::from_secs(4), child.wait())
                        .await??
                        .success(),
                    "Desktop input failed"
                );
            }
            _ => {
                let mut mouse = match pointer.take() {
                    Some(mouse) => mouse,
                    None => Mouse::open()?,
                };
                let [x, y] = step.points()[0];
                // Let the HUD arrive before moving the virtual pointer once.
                sleep(Duration::from_millis(180)).await;
                // Only retry positioning. Replaying a click or scroll could duplicate input.
                permit().dispatch(|| {
                    if mouse.motion(x, y).is_err() {
                        mouse = Mouse::open()?;
                        mouse.motion(x, y)?;
                    }
                    Ok(())
                })?;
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
                        // Match the brief pickup pause in the overlay.
                        sleep(Duration::from_millis(65)).await;
                        for i in 1..=20 {
                            sleep(Duration::from_millis(16)).await;
                            permit().dispatch(|| {
                                mouse.motion(
                                    (x * (20 - i) + u * i) / 20,
                                    (y * (20 - i) + v * i) / 20,
                                )
                            })?;
                        }
                        mouse.button(0x110, false)?;
                        held.0 = None;
                    }
                    _ => unreachable!(),
                }
                mouse.finish().await?;
                *pointer = Some(mouse);
            }
        }
        Ok(())
    }

    pub(super) async fn drive(&self, goal: &str, epoch: u64) -> Result<String> {
        ensure!(safe(goal, 1024), "Expected a plain text goal");
        let mut provider = self.provider.lock().await;
        let initial = Scene::read().await?;
        let model = provider.vision_model().await?;
        let check = || {
            ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
            Ok(())
        };
        let memory = self.state.lock().unwrap().memory.clone();
        {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.control.send_modify(|s| {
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
        let indicator = Controlling(&self.control);
        // Let the passive indicator map before taking the reference image.
        sleep(Duration::from_millis(80)).await;
        check()?;
        let mut stream =
            Stream::start(initial.outputs["winit"]["logical"]["transform"] == "Flipped180")?;
        let mut current = Observation::capture(&mut stream, initial).await?;
        let mut pointer = None;
        let mut last_point = None;
        let mut progress = Progress::default();
        let limit = 25;
        for turn in 0..=limit {
            let number = progress.actions as u32 + 1;
            if let Some(turn) = &mut self.state.lock().unwrap().current {
                turn.actions = progress.actions;
            }
            let context = serde_json::to_string_pretty(&current.scene.context(
                goal,
                &progress.history,
                &memory,
            ))?;
            let png = current.frame.annotated_png(last_point.take())?;
            {
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                state.current.get_or_insert_with(|| super::Turn {
                    goal: super::plain(goal, 120),
                    status: "running",
                    summary: String::new(),
                    actions: 0,
                });
            }
            indicator.update("thinking", number, None);
            let reply = provider
                .infer(
                    Input::Drive {
                        goal: &context,
                        png: &png,
                    },
                    check,
                )
                .await?;
            check()?;
            match reply.kind {
                Kind::Answer | Kind::Clarify => {
                    let mut state = self.state.lock().unwrap();
                    ensure!(state.epoch == epoch, "Cancelled");
                    let turn = state.current.as_mut().context("Missing active task")?;
                    turn.summary = super::plain(&reply.text, 200);
                    if matches!(reply.kind, Kind::Clarify) {
                        turn.status = "clarify";
                    }
                    let noun = if progress.actions == 1 {
                        "action"
                    } else {
                        "actions"
                    };
                    return Ok(format!(
                        "{model} · {} {noun} · {}",
                        progress.actions, reply.text
                    ));
                }
                Kind::Action => (),
            }
            ensure!(turn < limit, "Stopped after {limit} attempts");
            // Recheck sensitive fields after inference, without comparing screen pixels.
            let latest = Scene::read().await?;
            let proposal = Step::parse(&reply.text).and_then(|step| {
                latest.validate(&step)?;
                if matches!(step, Step::Text(_) | Step::Submit(_) | Step::Key(_)) {
                    ensure!(
                        latest.id() == current.scene.id(),
                        "Reassess the newly focused window"
                    );
                }
                let launch = match &step {
                    Step::Launch(app) => Some(launch_entry(app)?),
                    _ => None,
                };
                Ok((step, launch))
            });
            let (step, launch) = match proposal {
                Ok(step) => step,
                Err(error) => {
                    progress.record(&reply.text, "rejected", &error.to_string())?;
                    indicator.update("observing", number, None);
                    current = Observation::read(&mut stream).await?;
                    continue;
                }
            };
            progress.attempt(&step)?;
            let target = current.scene.id();
            indicator.update(
                if step == Step::Wait {
                    "waiting"
                } else {
                    "acting"
                },
                number,
                Some(&step),
            );
            self.dispatch_step(
                &step,
                epoch,
                launch.as_ref().map(|(_, path)| path.as_str()),
                &mut pointer,
            )
            .await?;
            let points = step.points();
            if let [point] = points.as_slice() {
                last_point = Some(*point);
            }
            if step != Step::Wait {
                sleep(Duration::from_millis(if points.is_empty() {
                    120
                } else {
                    200
                }))
                .await;
            }
            indicator.update("observing", number, None);
            // Compare frames with the HUD in the same phase, after the compositor repaints.
            sleep(Duration::from_millis(50)).await;
            let mut next = Observation::read(&mut stream).await?;
            let mut changed = !current.same(&next, &step);
            if !changed && !matches!(step, Step::Wait | Step::Move(..)) {
                sleep(Duration::from_millis(280)).await;
                next = Observation::read(&mut stream).await?;
                changed = !current.same(&next, &step);
            }
            let expected = launch.map(|(id, _)| id);
            let verified = |scene: &Scene| match &step {
                Step::Focus(id) => scene.id() == Some(*id),
                Step::Launch(app) => scene.focus().is_some_and(|w| {
                    Some(w.id) != target
                        && (expected
                            .as_ref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(&w.app_id))
                            || linux::application(app).is_ok_and(|ids| {
                                ids.iter().any(|id| id.eq_ignore_ascii_case(&w.app_id))
                            }))
                }),
                _ => true,
            };
            let until = tokio::time::Instant::now()
                + Duration::from_millis(if expected.is_some() { 8000 } else { 1250 });
            while matches!(step, Step::Launch(_) | Step::Focus(_))
                && tokio::time::Instant::now() < until
            {
                if verified(&next.scene) {
                    break;
                }
                next = Observation::read(&mut stream).await?;
            }
            if !verified(&next.scene) {
                progress.record(
                    &reply.text,
                    "no_effect",
                    "Focus or launch unverified. Check the new screen",
                )?;
            } else if step == Step::Wait {
                progress.record(&reply.text, "waited", "Check the latest screen")?;
            } else if changed || matches!(step, Step::Move(..) | Step::Focus(_) | Step::Launch(_)) {
                progress.record(&reply.text, "changed", "Verify the visible result")?;
            } else {
                progress.record(
                    &reply.text,
                    "no_effect",
                    "Screen unchanged. Reassess and try another method",
                )?;
            }
            current = next;
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_unbounded_or_unrecognized_actions() {
        for bad in [
            "click 1000 2",
            "click 1 -1",
            "click 1 2 twice",
            "drag 0 0 0 1000",
            "scroll 1 1 0",
            "scroll 1 1 6",
            "key Alt+F4",
            "key Ctrl+bad",
            "type x\ny",
            "launch /usr/bin/foo",
            "launch ../shell",
            "launch sh;id",
            "launch $(id)",
            "workspace 0",
            "workspace 100",
            "launch firefox --private",
            "focus -1",
            "run echo",
        ] {
            assert!(Step::parse(bad).is_err(), "{bad}");
        }
        assert!(Step::parse(&format!("launch {}", "a".repeat(65))).is_err());
        assert!(Step::parse(&format!("type {}", "a".repeat(513))).is_err());
        assert_eq!(
            Step::parse("drag 0 0 999 999").unwrap().points(),
            [[0, 0], [999, 999]]
        );
        assert_eq!(
            Step::parse("type -k Return").unwrap(),
            Step::Text("-k Return".into())
        );
    }
    #[test]
    fn submit_is_one_safe_line() {
        let step = Step::parse("submit two words").unwrap();
        assert_eq!(step, Step::Submit("two words".into()));
        assert_eq!(step.label(), "Submit");
        for raw in [
            "submit",
            "submit ",
            "submit   ",
            "submit a\nb",
            "submit a\tb",
            "submit a\0",
        ] {
            assert!(Step::parse(raw).is_err());
        }
        assert!(Step::parse(&format!("submit {}", "x".repeat(513))).is_err());
    }
    #[test]
    fn bounded_controls_precede_unbounded_labels() {
        let mut controls =
            vec![json!({"name":"label","role":"link","focused":false,"bounds":null}); 40];
        controls
            .push(json!({"name":"target","role":"entry","focused":true,"bounds":[10,21,31,99]}));
        let data = json!({"editable":true,"controls":controls}).to_string();
        let scene = Scene {
            workspace: 1,
            windows: vec![],
            outputs: Value::Null,
            access: Access::inspect(Some(0), data.as_bytes()).unwrap(),
        };
        let context = scene.context("goal", &[], &[]);
        let shown = context["accessibility"]["controls"].as_array().unwrap();
        assert_eq!(shown.len(), 36);
        assert_eq!(shown[0]["center"], json!([20, 60]));
        assert!(shown[1]["center"].is_null());
    }
    #[test]
    fn input_requires_current_context() {
        let mut scene = Scene {
            workspace: 1,
            windows: vec![Window {
                id: 8,
                pid: 6,
                app_id: "zen".into(),
                title: "Fixture".into(),
                is_focused: true,
                workspace_id: 1,
                layout: Value::Null,
            }],
            access: Access::default(),
            outputs: json!({}),
        };
        assert!(scene.validate(&Step::Focus(8)).is_err());
        assert!(scene.validate(&Step::Focus(7)).is_err());
        assert!(scene.validate(&Step::Text("a".into())).is_ok());
        scene.windows[0].is_focused = false;
        assert!(scene.validate(&Step::Text("a".into())).is_err());
        assert!(scene.validate(&Step::Key("Tab".into())).is_err());
        assert!(scene.validate(&Step::Submit("a".into())).is_err());
        scene.windows[0].is_focused = true;
        scene.access.editable = true;
        assert!(scene.validate(&Step::Text("a".into())).is_ok());
        let turn = super::super::tests::turn("launch firefox");
        let context = scene.context("test", &[], &[turn]);
        assert_eq!(context["session_memory"][0]["goal"], "launch firefox");
        let data = context.to_string();
        assert!(!data.contains("Fixture") && !data.contains("pid"));
    }
    #[test]
    fn bounded_vocabulary() {
        for raw in [
            "move 1 2",
            "middle 3 4",
            "right 5 6",
            "workspace 99",
            "launch org.example_Test-1.desktop",
            "key Ctrl+v",
            "key Ctrl+Shift+Tab",
            "key F12",
            "key Space",
            "key Alt+Left",
            "click 0 999",
            "double 100 100",
            "drag 0 0 8 9",
            "scroll 3 4 -5",
            "key Return",
            "type hello",
            "launch files",
            "focus 6",
            "wait",
        ] {
            assert!(Step::parse(raw).is_ok(), "{raw}");
        }
        assert_eq!(Step::parse("wait").unwrap(), Step::Wait);
        assert!(Step::parse("wait 60").is_err());
    }

    #[test]
    fn best_effort_inspection() {
        assert!(Access::inspect(Some(10), b"").is_err());
        for code in [None, Some(11), Some(0)] {
            assert!(!Access::inspect(code, b"").unwrap().accessible);
        }
        assert!(blocked("ORG.keepassXC.KeepassXC") && blocked("Bitwarden") && !blocked("Discord"));
        assert_eq!(
            key_args("Ctrl+Shift+z"),
            [
                "-M", "ctrl", "-M", "shift", "-k", "z", "-m", "shift", "-m", "ctrl"
            ]
        );
    }
    #[test]
    fn pixel_thresholds() {
        let a = vec![0; 30000];
        let mut b = vec![16; 30000];
        for n in [1, 5, 20, 300] {
            b[..3 * n].fill(17);
            assert_eq!(pixel_change(&a, &b, 0.0005), n >= 5);
            assert_eq!(pixel_change(&a, &b, 0.002), n >= 20);
            assert_eq!(pixel_change(&a, &b, 0.03), n >= 300);
        }
    }

    #[test]
    fn live_control_redacts_text_and_resets_on_drop() {
        let (sender, receiver) = tokio::sync::watch::channel(ControlState {
            active: true,
            ..ControlState::idle(3)
        });
        {
            let guard = Controlling(&sender);
            guard.update("acting", 1, Some(&Step::Text("private".into())));
            assert_eq!(receiver.borrow().action, "Type");
            assert_eq!(receiver.borrow().seq, 4);
            guard.update("acting", 2, Some(&Step::Drag(1, 2, 3, 4)));
            assert_eq!(receiver.borrow().points, [[1, 2], [3, 4]]);
        }
        let idle = receiver.borrow();
        assert!(!idle.active && idle.points.is_empty());
        assert_eq!(idle.phase, "idle");
        assert_eq!(idle.seq, 6);
    }

    #[test]
    fn recovery_and_wait_limits() {
        let mut p = Progress::default();
        p.record("focus 0", "rejected", "Unknown").unwrap();
        p.record("key Up", "no_effect", "Try another method")
            .unwrap();
        assert_eq!(p.actions, 1);
        assert_eq!(
            p.history[1],
            json!({"step":"key Up","status":"no_effect","note":"Try another method"})
        );
        p.record("key Down", "changed", "Verify").unwrap();
        assert_eq!(p.failures, 0);
        for _ in 0..3 {
            p.attempt(&Step::Wait).unwrap();
        }
        assert!(p.attempt(&Step::Wait).is_err());
        p.attempt(&Step::Focus(1)).unwrap();
        p.attempt(&Step::Wait).unwrap();
        p.record("focus 0", "rejected", "").unwrap();
        p.record("wait", "waited", "").unwrap();
        p.record("key Up", "no_effect", "").unwrap();
        p.record("key Down", "no_effect", "").unwrap();
        p.record("key Left", "no_effect", "").unwrap();
        assert!(p.record("focus 0", "rejected", "").is_err());
    }
}
