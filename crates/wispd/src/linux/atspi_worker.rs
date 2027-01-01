//! Isolated AT-SPI observation. Never query Text or Value interfaces.
use anyhow::{Context, Result};
use atspi::{
    AccessibilityConnection, CoordType, ObjectRefOwned, Role, State, StateSet,
    proxy::{
        accessible::{AccessibleProxy, ObjectRefExt},
        component::ComponentProxy,
    },
};
use futures_util::{
    StreamExt,
    future::try_join_all,
    stream::{self, FuturesUnordered},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::OnceCell,
    time::timeout,
};
use zbus::{fdo::DBusProxy, proxy::CacheProperties};

const BUDGET: usize = 2400;
/// Nodes of one window to ask about at the same time. Waiting for each answer before the next
/// question takes too long on a busy computer.
const PARALLEL: usize = 16;
const CONTROLS: usize = 256;
const INSPECTION: &str = "AT-SPI window inspection failed";
const DESKTOP: &str = "AT-SPI desktop unavailable";

#[derive(Deserialize)]
struct SceneInput {
    windows: Vec<Window>,
    output: Value,
}

#[derive(Deserialize)]
struct Window {
    pid: u32,
    title: String,
    is_focused: bool,
    #[serde(default)]
    layout: Value,
}

type Rect = (i32, i32, i32, i32);

trait ProcClock {
    fn start_time(&self, pid: u32) -> Option<String>;
}

fn read_proc_start_time(pid: u32) -> Option<String> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_start_time(&stat)
}

fn parse_start_time(stat: &[u8]) -> Option<String> {
    // comm may contain ')' and arbitrary non-UTF8 bytes. State is field 3.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let ticks = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace()
        .nth(19)?;
    ticks.parse::<u64>().ok()?;
    Some(ticks.to_owned())
}

trait AccessibilitySource: ProcClock {
    type Node: Clone;
    async fn desktop(&self) -> Result<()>;
    async fn apps(&self) -> Result<Vec<Self::Node>>;
    async fn pid(&self, app: &Self::Node) -> Result<u32>;
    async fn children(&self, node: &Self::Node, budget: usize) -> Result<Vec<Self::Node>, Failure>;
    async fn role(&self, node: &Self::Node) -> Result<Role>;
    async fn states(&self, node: &Self::Node) -> Result<StateSet>;
    async fn name(&self, node: &Self::Node) -> Result<String>;
    async fn description(&self, node: &Self::Node) -> Result<String>;
    async fn role_name(&self, node: &Self::Node) -> Result<String>;
    async fn extents(&self, node: &Self::Node, coord: CoordType) -> Result<Rect>;
}

struct ZbusAtspiSource(AccessibilityConnection);

impl ProcClock for ZbusAtspiSource {
    fn start_time(&self, pid: u32) -> Option<String> {
        read_proc_start_time(pid)
    }
}

async fn checked_children(
    proxy: AccessibleProxy<'_>,
    budget: usize,
) -> Result<Vec<ObjectRefOwned>, Failure> {
    let count = proxy.child_count().await.map_err(|_| Failure::Probe)?;
    let count = usize::try_from(count).map_err(|_| Failure::Probe)?;
    if count > budget {
        return Err(Failure::Budget);
    }
    let children = proxy.get_children().await.map_err(|_| Failure::Probe)?;
    if count != children.len() || children.iter().any(ObjectRefOwned::is_null) {
        return Err(Failure::Probe);
    }
    Ok(children)
}

impl AccessibilitySource for ZbusAtspiSource {
    type Node = ObjectRefOwned;

    async fn desktop(&self) -> Result<()> {
        self.0
            .root_accessible_on_registry()
            .await?
            .get_role()
            .await?;
        Ok(())
    }

    async fn apps(&self) -> Result<Vec<Self::Node>> {
        let root = self.0.root_accessible_on_registry().await?;
        checked_children(root, usize::MAX)
            .await
            .map_err(|_| anyhow::anyhow!(INSPECTION))
    }

    async fn pid(&self, app: &Self::Node) -> Result<u32> {
        // Application.Id is a registry index, not a Unix PID. Ask the bus
        // for the credentials of the unique owner of the application root.
        let root;
        let owner = if app.path_as_str() == "/org/a11y/atspi/accessible/root" {
            app
        } else {
            root = app
                .as_accessible_proxy(self.0.connection())
                .await?
                .get_application()
                .await?;
            &root
        }
        .name()
        .context(INSPECTION)?;
        let bus = DBusProxy::new(self.0.connection()).await?;
        Ok(bus
            .get_connection_unix_process_id(owner.clone().into())
            .await?)
    }

    async fn children(&self, node: &Self::Node, budget: usize) -> Result<Vec<Self::Node>, Failure> {
        let proxy = node
            .as_accessible_proxy(self.0.connection())
            .await
            .map_err(|_| Failure::Probe)?;
        checked_children(proxy, budget).await
    }

    async fn role(&self, node: &Self::Node) -> Result<Role> {
        Ok(node
            .as_accessible_proxy(self.0.connection())
            .await?
            .get_role()
            .await?)
    }

    async fn states(&self, node: &Self::Node) -> Result<StateSet> {
        Ok(node
            .as_accessible_proxy(self.0.connection())
            .await?
            .get_state()
            .await?)
    }

    async fn name(&self, node: &Self::Node) -> Result<String> {
        Ok(node
            .as_accessible_proxy(self.0.connection())
            .await?
            .name()
            .await?)
    }

    async fn description(&self, node: &Self::Node) -> Result<String> {
        Ok(node
            .as_accessible_proxy(self.0.connection())
            .await?
            .description()
            .await?)
    }

    async fn role_name(&self, node: &Self::Node) -> Result<String> {
        Ok(node
            .as_accessible_proxy(self.0.connection())
            .await?
            .get_role_name()
            .await?)
    }

    async fn extents(&self, node: &Self::Node, coord: CoordType) -> Result<Rect> {
        Ok(ComponentProxy::builder(self.0.connection())
            .destination(node.name().context(INSPECTION)?.clone())?
            .path(node.path())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?
            .get_extents(coord)
            .await?)
    }
}

enum Failure {
    Sensitive,
    Unavailable,
    Probe,
    Changed,
    Budget,
    Timeout,
}

impl From<anyhow::Error> for Failure {
    fn from(_: anyhow::Error) -> Self {
        Self::Probe
    }
}

impl Failure {
    fn reply(self) -> Value {
        let reason = match self {
            Self::Sensitive => return json!({"status":"sensitive","sensitive":true}),
            Self::Unavailable => return json!({"status":"unavailable","reason":DESKTOP}),
            Self::Probe => INSPECTION,
            Self::Changed => "AT-SPI process changed during inspection",
            Self::Budget => "AT-SPI traversal budget exceeded",
            Self::Timeout => "AT-SPI query timed out",
        };
        json!({"status":"incomplete","reason":reason})
    }
}

fn bounds(outer: Rect, rect: Rect, layout: &Value, output: &Value) -> Option<[u32; 4]> {
    let (ox, oy, ow, oh) = outer;
    let (rx, ry, rw, rh) = rect;
    if ow <= 0 || oh <= 0 || rw <= 0 || rh <= 0 {
        return None;
    }
    let width = output["width"].as_f64()?;
    let height = output["height"].as_f64()?;
    let pair = |v: &Value| Some((v.get(0)?.as_f64()?, v.get(1)?.as_f64()?));
    let size = Some((f64::from(ow), f64::from(oh)));
    let (x, y) = if let Some((tx, ty)) = pair(&layout["tile_pos_in_workspace_view"])
        && pair(&layout["window_size"]) == size
    {
        let (dx, dy) = pair(&layout["window_offset_in_tile"])?;
        (tx + dx, ty + dy)
    } else if pair(&layout["buffer_size"]) == size {
        pair(&layout["buffer_pos"])?
    } else if ox != 0 || oy != 0 {
        (
            f64::from(ox) - output["x"].as_f64()?,
            f64::from(oy) - output["y"].as_f64()?,
        )
    } else {
        return None;
    };
    let (x, y) = (x + f64::from(rx), y + f64::from(ry));
    let (right, bottom) = (x + f64::from(rw), y + f64::from(rh));
    if width <= 0. || height <= 0. || right <= 0. || bottom <= 0. || x >= width || y >= height {
        return None;
    }
    let normalize = |p: f64, size: f64| (1000. * p / size).round().clamp(0., 999.) as u32;
    Some([
        normalize(x, width),
        normalize(y, height),
        normalize(right, width),
        normalize(bottom, height),
    ])
}

fn credential_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    let mut previous = "";
    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        if matches!(
            word,
            "password" | "passphrase" | "passcode" | "2fa" | "totp" | "otp"
        ) || matches!(
            (previous, word),
            (
                "pin" | "recovery" | "verification" | "security" | "auth",
                "code"
            ) | ("secret" | "api" | "private" | "recovery" | "master", "key")
                | ("one", "time")
                | ("access", "token")
        ) {
            return true;
        }
        previous = word;
    }
    false
}

fn control_role(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::CheckBox
            | Role::RadioButton
            | Role::PageTab
            | Role::Link
            | Role::MenuItem
            | Role::ToggleButton
            | Role::PushButtonMenu
            | Role::Entry
            | Role::ComboBox
            | Role::ListItem
            | Role::TreeItem
            | Role::SpinButton
            | Role::Icon
    )
}

struct Node {
    role: Role,
    focused: bool,
    editable: bool,
    /// Worth describing to the model, if it turns out to have a name.
    listed: bool,
}

struct Control {
    node: Node,
    role_name: String,
    name: String,
    outer: Rect,
    rect: Rect,
}

/// What one accessible window holds, whichever desktop window it belongs to.
struct Scan {
    /// The focused element accepts text.
    editable: bool,
    controls: Vec<Control>,
}

async fn look<T: AccessibilitySource>(
    source: &T,
    node: &T::Node,
    budget: usize,
) -> Result<(Node, Vec<T::Node>), Failure> {
    let (role, states, children) = tokio::join!(
        source.role(node),
        source.states(node),
        source.children(node, budget)
    );
    let (role, states) = (role?, states?);
    let showing = states.contains(State::Showing);
    let focused = showing && states.contains(State::Focused);
    let editable = showing && states.contains(State::Editable);
    if showing {
        if role == Role::PasswordText {
            return Err(Failure::Sensitive);
        }
        if editable || role == Role::Entry {
            let (name, description) = tokio::join!(source.name(node), source.description(node));
            if credential_label(&name?) || credential_label(&description?) {
                return Err(Failure::Sensitive);
            }
        }
    }
    let listed = showing
        && (control_role(role)
            || (focused
                && !editable
                && !matches!(role, Role::Frame | Role::Text | Role::DocumentWeb)));
    let node = Node {
        role,
        focused,
        editable,
        listed,
    };
    Ok((node, children?))
}

/// Checks every node for passwords before it describes any control.
async fn scan<T: AccessibilitySource>(source: &T, frame: &T::Node) -> Result<Scan, Failure> {
    let mut budget = BUDGET;
    let mut nodes = vec![frame.clone()];
    let mut found = vec![None];
    let mut next = 0;
    let mut pending = FuturesUnordered::new();
    loop {
        while next < nodes.len() && pending.len() < PARALLEL {
            let (i, node) = (next, nodes[next].clone());
            pending.push(async move { (i, look(source, &node, budget).await) });
            next += 1;
        }
        let Some((i, result)) = pending.next().await else {
            break;
        };
        let (node, children) = result?;
        budget = budget.checked_sub(children.len()).ok_or(Failure::Budget)?;
        found[i] = Some((node, nodes.len()..nodes.len() + children.len()));
        nodes.extend(children);
        found.resize_with(nodes.len(), || None);
    }
    // Answers arrive in any order, so list the controls in the order of the tree.
    let mut editable = false;
    let mut listed = Vec::new();
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        let (node, children) = found[i].take().ok_or(Failure::Probe)?;
        editable |= node.focused && node.editable;
        if node.listed {
            listed.push((i, node));
        }
        stack.extend(children);
    }
    let outer = OnceCell::new();
    let mut described = stream::iter(listed)
        .map(|(i, node)| describe(source, frame, &nodes[i], node, &outer))
        .buffered(PARALLEL);
    let mut controls = Vec::new();
    // This limit never cuts off password checks.
    while controls.len() < CONTROLS
        && let Some(control) = described.next().await
    {
        controls.extend(control?);
    }
    drop(described);
    Ok(Scan { editable, controls })
}

async fn describe<T: AccessibilitySource>(
    source: &T,
    frame: &T::Node,
    target: &T::Node,
    node: Node,
    outer: &OnceCell<Rect>,
) -> Result<Option<Control>> {
    let field =
        node.editable || matches!(node.role, Role::Entry | Role::ComboBox | Role::SpinButton);
    let role_name = source.role_name(target).await?;
    let name = if field {
        role_name.clone()
    } else {
        source.name(target).await?
    };
    if name.is_empty() || name.len() > 512 {
        return Ok(None);
    }
    let outer = *outer
        .get_or_try_init(|| source.extents(frame, CoordType::Screen))
        .await?;
    let rect = source.extents(target, CoordType::Window).await?;
    Ok(Some(Control {
        node,
        role_name,
        name,
        outer,
        rect,
    }))
}

async fn observe<T: AccessibilitySource>(source: &T, scene: &SceneInput) -> Result<Value, Failure> {
    source.desktop().await.map_err(|_| Failure::Unavailable)?;
    // Snapshot before bus enumeration, so reuse during PID lookup or
    // while inspecting another window cannot silently change the match.
    let mut starts = HashMap::new();
    for window in &scene.windows {
        starts
            .entry(window.pid)
            .or_insert_with(|| source.start_time(window.pid));
    }
    let mut apps = HashMap::new();
    if !scene.windows.is_empty() {
        let found = source.apps().await?;
        let pids = try_join_all(found.iter().map(|app| source.pid(app))).await?;
        for (app, pid) in found.into_iter().zip(pids) {
            if pid == 0 {
                return Err(Failure::Probe);
            }
            apps.entry(pid).or_insert_with(Vec::new).push(app);
        }
    }
    let wanted: HashSet<(u32, &str)> = scene
        .windows
        .iter()
        .map(|window| (window.pid, window.title.as_str()))
        .collect();
    let mut frames = Vec::new();
    for (pid, start) in &starts {
        for app in apps.get(pid).into_iter().flatten() {
            if start.is_none() {
                return Err(Failure::Changed);
            }
            for frame in source.children(app, usize::MAX).await? {
                if matches!(
                    source.role(&frame).await?,
                    Role::Frame | Role::Dialog | Role::Alert
                ) {
                    let title = source.name(&frame).await?;
                    if wanted.contains(&(*pid, title.as_str())) {
                        frames.push((*pid, title, frame));
                    }
                }
            }
        }
    }
    // Windows of one app can share a title, so read each once and match them afterwards.
    let scans = try_join_all(frames.iter().map(|(_, _, frame)| scan(source, frame))).await?;
    let mut accessible = false;
    let mut editable = false;
    let mut controls = Vec::new();
    for window in &scene.windows {
        for ((pid, title, _), scan) in frames.iter().zip(&scans) {
            if *pid != window.pid || *title != window.title {
                continue;
            }
            accessible |= window.is_focused;
            editable |= window.is_focused && scan.editable;
            for control in &scan.controls {
                let focused = window.is_focused && control.node.focused;
                if focused || control_role(control.node.role) {
                    let bounds = bounds(control.outer, control.rect, &window.layout, &scene.output);
                    controls.push(json!({"role":control.role_name,"name":control.name,
                        "focused":focused,"bounds":bounds}));
                }
            }
        }
    }
    for (pid, before) in starts {
        if apps.contains_key(&pid) && source.start_time(pid) != before {
            return Err(Failure::Changed);
        }
    }
    Ok(json!({"status":"safe","accessible":accessible,"editable":editable,"controls":controls}))
}

async fn observe_scene<T: AccessibilitySource>(source: &T, scene: &SceneInput) -> Value {
    observe(source, scene).await.unwrap_or_else(Failure::reply)
}

async fn query(source: &mut Option<ZbusAtspiSource>, scene: &SceneInput) -> Value {
    if source.is_none() {
        *source = AccessibilityConnection::new()
            .await
            .ok()
            .map(ZbusAtspiSource);
    }
    match source {
        Some(bus) => observe_scene(bus, scene).await,
        None => Failure::Unavailable.reply(),
    }
}

pub async fn run_worker(doctor: bool) -> Result<()> {
    if doctor {
        return timeout(Duration::from_millis(1500), async {
            ZbusAtspiSource(AccessibilityConnection::new().await?)
                .desktop()
                .await
        })
        .await
        .context("AT-SPI desktop probe timed out")?
        .context(DESKTOP);
    }
    let mut source = None;
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    while let Some(line) = input.next_line().await? {
        let reply = match serde_json::from_str(&line) {
            Ok(scene) => timeout(Duration::from_millis(1400), query(&mut source, &scene))
                .await
                .unwrap_or_else(|_| Failure::Timeout.reply()),
            Err(_) => Failure::Probe.reply(),
        };
        if reply["status"] == "unavailable" || reply["status"] == "incomplete" {
            source = None;
        }
        let mut bytes = serde_json::to_vec(&reply)?;
        bytes.push(b'\n');
        output.write_all(&bytes).await?;
        output.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Node {
        App,
        Frame,
        Field,
        Button,
        Password,
    }

    struct Fixture {
        failure: &'static str,
        children: Vec<Node>,
        field: Role,
        name: &'static str,
        description: &'static str,
        button: String,
        editable: bool,
        time: Cell<Option<&'static str>>,
        after: Option<&'static str>,
        frame_reads: Cell<usize>,
        busy: Cell<usize>,
        peak: Cell<usize>,
    }

    impl Default for Fixture {
        fn default() -> Self {
            Self {
                failure: "",
                children: vec![Node::Field, Node::Button],
                field: Role::Entry,
                name: "private",
                description: "",
                button: "Save".into(),
                editable: true,
                time: Cell::new(Some("123")),
                after: Some("123"),
                frame_reads: Cell::new(0),
                busy: Cell::new(0),
                peak: Cell::new(0),
            }
        }
    }

    impl ProcClock for Fixture {
        fn start_time(&self, pid: u32) -> Option<String> {
            assert_eq!(pid, 7);
            self.time.replace(self.after).map(String::from)
        }
    }

    impl AccessibilitySource for Fixture {
        type Node = Node;

        async fn desktop(&self) -> Result<()> {
            anyhow::ensure!(self.failure != "missing");
            Ok(())
        }

        async fn apps(&self) -> Result<Vec<Node>> {
            anyhow::ensure!(self.failure != "apps");
            Ok(vec![Node::App])
        }

        async fn pid(&self, _: &Node) -> Result<u32> {
            anyhow::ensure!(self.failure != "pid");
            Ok(7)
        }

        async fn children(&self, node: &Node, _: usize) -> Result<Vec<Node>, Failure> {
            match node {
                Node::App if self.failure == "children" => Err(Failure::Probe),
                Node::App => Ok(vec![Node::Frame]),
                Node::Frame => {
                    self.frame_reads.set(self.frame_reads.get() + 1);
                    Ok(self.children.clone())
                }
                _ => Ok(vec![]),
            }
        }

        async fn role(&self, node: &Node) -> Result<Role> {
            anyhow::ensure!(self.failure != "frame");
            Ok(match node {
                Node::Frame => Role::Frame,
                Node::Button => Role::Button,
                Node::Field => self.field,
                Node::Password => Role::PasswordText,
                Node::App => unreachable!(),
            })
        }

        async fn states(&self, node: &Node) -> Result<StateSet> {
            anyhow::ensure!(self.failure != "states");
            self.busy.set(self.busy.get() + 1);
            self.peak.set(self.peak.get().max(self.busy.get()));
            // Fields and passwords answer after every button that was asked at the same time.
            for _ in 0..if *node == Node::Button { 1 } else { 50 } {
                tokio::task::yield_now().await;
            }
            self.busy.set(self.busy.get() - 1);
            let mut states = StateSet::from(State::Showing);
            if *node == Node::Field {
                states.insert(State::Focused);
                if self.editable {
                    states.insert(State::Editable);
                }
            }
            Ok(states)
        }

        async fn name(&self, node: &Node) -> Result<String> {
            Ok(match node {
                Node::Frame => "test",
                Node::Button => &self.button,
                Node::Field => self.name,
                _ => unreachable!(),
            }
            .into())
        }

        async fn description(&self, _: &Node) -> Result<String> {
            anyhow::ensure!(self.failure != "description");
            Ok(self.description.into())
        }

        async fn role_name(&self, node: &Node) -> Result<String> {
            Ok(if *node == Node::Button {
                "push button"
            } else {
                self.field.name()
            }
            .into())
        }

        async fn extents(&self, node: &Node, coord: CoordType) -> Result<Rect> {
            assert_eq!(
                coord,
                if *node == Node::Frame {
                    CoordType::Screen
                } else {
                    CoordType::Window
                }
            );
            Ok((10, 20, 100, 40))
        }
    }

    fn scene() -> SceneInput {
        serde_json::from_value(json!({
            "windows":[{"pid":7,"title":"test","layout":{},"is_focused":true}],
            "output":{"x":0,"y":0,"width":1000,"height":500}
        }))
        .unwrap()
    }

    // Golden replies captured from context.py's reply_for with a stub gi
    // module and the same desktop -> app -> frame -> [entry, button] tree.
    #[tokio::test]
    async fn context_py_parity() {
        let mut tree = Fixture::default();
        let scene = scene();
        assert_eq!(
            observe_scene(&tree, &scene).await,
            json!({
                "status":"safe","accessible":true,"editable":true,
                "controls":[
                    {"role":"push button","name":"Save","focused":false,"bounds":[20,80,120,160]},
                    {"role":"entry","name":"entry","focused":true,"bounds":[20,80,120,160]}
                ]
            })
        );
        tree.children[1] = Node::Password;
        assert_eq!(
            observe_scene(&tree, &scene).await,
            json!({"status":"sensitive","sensitive":true})
        );
        tree.children = vec![Node::Button; 2401];
        assert_eq!(
            observe_scene(&tree, &scene).await,
            json!({"status":"incomplete","reason":"AT-SPI traversal budget exceeded"})
        );
        tree = Fixture::default();
        for failure in ["pid", "frame", "children", "apps", "states", "description"] {
            tree.failure = failure;
            assert_eq!(
                observe_scene(&tree, &scene).await,
                json!({"status":"incomplete","reason":"AT-SPI window inspection failed"})
            );
        }
        tree.failure = "missing";
        assert_eq!(
            observe_scene(&tree, &scene).await,
            json!({"status":"unavailable","reason":"AT-SPI desktop unavailable"})
        );
    }

    #[tokio::test]
    async fn credentials_in_names_and_descriptions_block_even_background_windows() {
        let mut scene = scene();
        scene.windows[0].is_focused = false;
        let mut tree = Fixture {
            editable: false,
            ..Fixture::default()
        };
        for name in [
            "Password",
            "API Key",
            "2FA Code",
            "Enter passphrase:",
            "Passcode",
            "PIN code",
            "Secret key",
            "private key",
            "recovery key",
            "recovery code",
            "one-time",
            "TOTP",
            "OTP",
            "verification code",
            "security code",
            "auth code",
            "access token",
            "master key",
        ] {
            tree.name = name;
            assert_eq!(
                observe_scene(&tree, &scene).await,
                Failure::Sensitive.reply(),
                "{name}"
            );
        }
        for name in [
            "Search",
            "Email",
            "Username",
            "Address",
            "Notes",
            "Spinning",
            "passwordless",
            "hotpot",
        ] {
            tree.name = name;
            assert_eq!(
                observe_scene(&tree, &scene).await["status"],
                "safe",
                "{name}"
            );
        }
        tree.field = Role::Text;
        tree.editable = true;
        tree.description = "Enter your API key";
        assert_eq!(
            observe_scene(&tree, &scene).await,
            Failure::Sensitive.reply()
        );
    }

    #[tokio::test]
    async fn limits_never_skip_sensitive_nodes_or_expose_field_names() {
        let mut tree = Fixture {
            button: "é".repeat(257),
            ..Fixture::default()
        };
        for field in [Role::Entry, Role::ComboBox, Role::SpinButton, Role::Link] {
            tree.field = field;
            let reply = observe_scene(&tree, &scene()).await;
            assert_eq!(reply["controls"].as_array().unwrap().len(), 1);
            assert_eq!(reply["controls"][0]["name"], field.name());
            assert!(!reply.to_string().contains("private"));
        }
        tree.button = "é".repeat(256);
        tree.children = vec![Node::Button; 2400];
        assert_eq!(
            observe_scene(&tree, &scene()).await["controls"]
                .as_array()
                .unwrap()
                .len(),
            256
        );
        tree.children[0] = Node::Password;
        assert_eq!(
            observe_scene(&tree, &scene()).await,
            Failure::Sensitive.reply()
        );
    }

    #[tokio::test]
    async fn slow_answers_keep_the_order_and_still_block() {
        let mut tree = Fixture {
            children: [Node::Button, Node::Field, Node::Button].repeat(40),
            ..Fixture::default()
        };
        let reply = observe_scene(&tree, &scene()).await;
        let names: Vec<_> = reply["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|control| control["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Save", "entry", "Save"].repeat(40));
        assert!((2..=PARALLEL).contains(&tree.peak.get()));

        for place in [0, 1000, 2399] {
            tree.children = vec![Node::Button; 2400];
            tree.children[place] = Node::Password;
            assert_eq!(
                observe_scene(&tree, &scene()).await,
                Failure::Sensitive.reply()
            );
        }
    }

    #[tokio::test]
    async fn windows_with_the_same_title_are_read_once() {
        let mut scene = scene();
        for _ in 0..4 {
            scene.windows.push(Window {
                pid: 7,
                title: "test".into(),
                is_focused: false,
                layout: json!({}),
            });
        }
        let mut tree = Fixture::default();
        let reply = observe_scene(&tree, &scene).await;
        assert_eq!(tree.frame_reads.get(), 1);
        assert_eq!(reply["editable"], true);
        let controls = reply["controls"].as_array().unwrap();
        assert_eq!(controls.len(), 10);
        assert_eq!(controls.iter().filter(|c| c["focused"] == true).count(), 1);
        tree.children.push(Node::Password);
        assert_eq!(
            observe_scene(&tree, &scene).await,
            Failure::Sensitive.reply()
        );
    }

    #[tokio::test]
    async fn process_must_survive_the_scan_without_pid_reuse() {
        for after in [None, Some("124")] {
            let tree = Fixture {
                after,
                ..Fixture::default()
            };
            assert_eq!(
                observe_scene(&tree, &scene()).await,
                json!({"status":"incomplete","reason":"AT-SPI process changed during inspection"})
            );
        }
    }

    #[test]
    fn proc_stat_comm_may_contain_parentheses_and_spaces() {
        assert_eq!(
            parse_start_time(
                b"7 (foo) \xff bar) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 987 23"
            )
            .as_deref(),
            Some("987")
        );
        assert_eq!(parse_start_time(b"7 (truncated) S 4"), None);
        assert!(read_proc_start_time(std::process::id()).is_some());
    }

    #[test]
    fn layout_precedence_screen_fallback_and_clipping() {
        let output = json!({"x":1000,"y":100,"width":1000,"height":500});
        let mut layout = json!({"tile_pos_in_workspace_view":[10,20],"window_offset_in_tile":[5,10],
            "window_size":[800,400],"buffer_size":[800,400],"buffer_pos":[50,60]});
        let outer = (1100, 200, 800, 400);
        let rect = (5, 10, 100, 50);
        assert_eq!(
            bounds(outer, rect, &layout, &output),
            Some([20, 80, 120, 180])
        );
        layout["window_size"] = json!([42, 42]);
        assert_eq!(
            bounds(outer, rect, &layout, &output),
            Some([55, 140, 155, 240])
        );
        layout = json!({});
        assert_eq!(
            bounds(outer, rect, &layout, &output),
            Some([105, 220, 205, 320])
        );
        assert_eq!(
            bounds(outer, (-101, -101, 1100, 600), &layout, &output),
            Some([0, 0, 999, 999])
        );
        assert_eq!(bounds(outer, (-200, 0, 100, 10), &layout, &output), None);
        assert_eq!(bounds(outer, (0, 0, 0, 10), &layout, &output), None);
        assert_eq!(bounds((0, 0, 800, 400), rect, &layout, &output), None);
    }
}
