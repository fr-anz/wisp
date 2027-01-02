//! Native overlay. All Wayland objects and pose changes live on the UI thread.
use crate::{
    hud_state::{HitRegion, HudState, InputRegions},
    renderer::{AvatarRenderer, HudCompositor},
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{MemfdFlags, inotify, memfd_create};
use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::unix::AsyncFd,
    net::UnixStream,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    time::sleep,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry,
        wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};
use wisp_protocol::{self as ipc, Command, ControlState, RequestOwnership};

#[derive(Default)]
pub struct HudOptions {
    pub software: bool,
    pub smoke_test: bool,
}

async fn compositor(software: bool) -> HudCompositor {
    if software {
        HudCompositor::software()
    } else {
        HudCompositor::new().await
    }
}

fn smoke(mut renderer: HudCompositor) -> Result<()> {
    let mut hud = HudState::new(640, 480);
    hud.settle([500., 500.]);
    let mut draw = |hud: &HudState| -> Result<_> {
        let frame = renderer.render_to_argb8888(hud, 640, 480, 1.);
        ensure!(
            frame.0.len() == 640 * 480 * 4
                && frame.0.as_chunks::<4>().0.contains(&[0; 4])
                && frame.0.as_chunks::<4>().0.iter().any(|p| *p != [0; 4]),
            "Expected transparent HUD with visible pixels"
        );
        Ok(frame)
    };
    hud.update(ControlState::idle(1));
    ensure!(draw(&hud)?.1.grip.is_some(), "Missing idle grip");
    hud.update(ControlState {
        phase: "listening".into(),
        level: 0.7,
        ..ControlState::idle(2)
    });
    hud.tick(0.1);
    ensure!(draw(&hud)?.1.stop.is_some(), "Missing listening Stop");
    hud.update(ControlState {
        phase: "acting".into(),
        action: "Click".into(),
        points: vec![[320, 400]],
        active: true,
        ..ControlState::idle(3)
    });
    hud.tick(0.23);
    ensure!(draw(&hud)?.1.stop.is_some(), "Missing acting Stop");
    hud.update(ControlState {
        phase: "observing".into(),
        freeze_epoch: 1,
        active: true,
        ..ControlState::idle(4)
    });
    let frozen = draw(&hud)?;
    ensure!(
        hud.freeze_requested == Some((1, 4)) && frozen.1.stop.is_some(),
        "Missing frozen Stop"
    );
    hud.stop_hover = true;
    hud.tick(12.);
    ensure!(frozen == draw(&hud)?, "Frozen frame changed");
    hud.update(ControlState {
        phase: "done".into(),
        reply: "Done".into(),
        ..ControlState::idle(5)
    });
    hud.tick(0.3);
    draw(&hud)?;
    let backend = match renderer.renderer {
        AvatarRenderer::Gpu(_) => "GPU",
        AvatarRenderer::Software(_) => "software",
    };
    println!("PASS  Pure-Rust Wisp HUD ({backend}, ARGB8888, frozen frame and input regions)");
    Ok(())
}

struct Instance {
    _lock: File,
    pid: PathBuf,
}
impl Instance {
    fn acquire(dir: &Path) -> Result<Option<Self>> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("hud.lock"))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let pid = dir.join("hud.pid");
        let tmp = dir.join("hud.pid.tmp");
        let mut file = File::options()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&tmp)?;
        writeln!(file, "{}", std::process::id())?;
        fs::rename(tmp, &pid)?;
        Ok(Some(Self { _lock: lock, pid }))
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.pid);
    }
}

const APP_ID: &str = "dev.wisp.Hud";
const RETRY: Duration = Duration::from_secs(2);

#[derive(serde::Deserialize)]
struct Registration {
    version: u32,
    pid: u32,
    app_id: String,
    hud_pinning_supported: bool,
}
fn validate_registration(json: &str) -> Result<()> {
    let reply: Registration = serde_json::from_str(json)?;
    ensure!(
        reply.version == 1
            && reply.pid == std::process::id()
            && reply.app_id == APP_ID
            && reply.hud_pinning_supported,
        "GNOME Shell did not confirm safe HUD pinning"
    );
    Ok(())
}

async fn register() -> Result<zbus::Proxy<'static>> {
    let bus = zbus::Connection::session().await?;
    let proxy =
        zbus::Proxy::new_owned(bus, "org.gnome.Shell", "/dev/wisp/Shell", "dev.wisp.Shell").await?;
    let json: String = proxy.call("RegisterHud", &(APP_ID,)).await?;
    validate_registration(&json)?;
    Ok(proxy)
}

fn gnome_session(desktop: &str, niri: Option<&std::ffi::OsStr>) -> bool {
    desktop.contains("GNOME") && niri.is_none_or(|s| s.is_empty())
}

/// Runs its own runtime, so this crate compiles the HUD once instead of each caller.
pub fn run_hud(opts: HudOptions) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(hud(opts))
}

async fn hud(opts: HudOptions) -> Result<()> {
    if opts.smoke_test {
        return smoke(compositor(opts.software).await);
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let Some(_instance) = Instance::acquire(ipc::socket_path()?.parent().unwrap())? else {
        return Ok(());
    };
    let gnome = gnome_session(
        &env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        env::var_os("NIRI_SOCKET").as_deref(),
    );
    let mut registration = None;
    let session = async {
        let renderer = compositor(opts.software).await;
        if gnome {
            loop {
                match register().await {
                    Ok(proxy) => {
                        registration = Some(proxy);
                        break;
                    }
                    Err(e) => {
                        eprintln!("Wisp HUD hidden until GNOME can pin it: {e:#}");
                        sleep(RETRY).await;
                    }
                }
            }
        }
        display(renderer, gnome).await
    };
    let result = tokio::select! {
        biased;
        _ = term.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        result = session => result,
    };
    if let Some(proxy) = registration {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            proxy.call::<_, _, ()>("UnregisterHud", &()),
        )
        .await;
    }
    result
}

enum Update {
    Control(Option<ControlState>),
    Mic(bool),
    Settings,
}

async fn request(command: Command) -> Result<String> {
    let mut socket = UnixStream::connect(ipc::socket_path()?).await?;
    ipc::check_peer(&socket)?;
    let wait = command.timeout() + RETRY;
    let request = ipc::Request::with_ownership(command, 0, RequestOwnership::Connection);
    ipc::write(&mut socket, &request).await?;
    let reply: ipc::Reply = ipc::read_with_timeout(&mut socket, wait).await?;
    ensure!(
        reply.version == ipc::VERSION && reply.id == request.id && reply.ok,
        "Invalid HUD response"
    );
    Ok(reply.message)
}

// The daemon also returns the current value on long-poll timeout. Filter
// heartbeats here so they never schedule a frame or repeat a Frozen ack.
async fn watch(tx: mpsc::Sender<Update>, mic: bool) {
    let mut after = None;
    let mut after_seq = None;
    loop {
        let result: Result<Option<Update>> = async {
            if mic {
                let on = request(Command::Mic { after }).await? == "on";
                Ok((after.replace(on) != Some(on)).then_some(Update::Mic(on)))
            } else {
                let state: ControlState =
                    serde_json::from_str(&request(Command::WatchControlJson { after_seq }).await?)?;
                Ok((after_seq.replace(state.seq) != Some(state.seq))
                    .then_some(Update::Control(Some(state))))
            }
        }
        .await;
        match result {
            Ok(Some(update)) => {
                if tx.send(update).await.is_err() {
                    return;
                }
            }
            Ok(None) => (),
            Err(_) => {
                let disconnected = if mic {
                    after.take().map(|_| Update::Mic(false))
                } else {
                    after_seq.take().map(|_| Update::Control(None))
                };
                if let Some(update) = disconnected
                    && tx.send(update).await.is_err()
                {
                    return;
                }
                sleep(RETRY).await;
            }
        }
    }
}

async fn settings(dir: &Path, tx: mpsc::Sender<Update>) -> Result<()> {
    use inotify::{CreateFlags, WatchFlags};
    fs::create_dir_all(dir)?;
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(
        &fd,
        dir,
        WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVED_TO
            | WatchFlags::MOVED_FROM
            | WatchFlags::DELETE,
    )?;
    // SAFETY: AsyncFd owns the inotify descriptor until deregistration.
    let fd = unsafe { AsyncFd::register(fd) }?;
    while tx.send(Update::Settings).await.is_ok() {
        fd.async_io(tokio::io::Interest::READABLE, |fd| {
            let mut buf = [0u8; 4096];
            rustix::io::read(fd, &mut buf[..]).map_err(io::Error::from)
        })
        .await?;
    }
    Ok(())
}

struct Slot {
    file: File,
    buffer: wl_buffer::WlBuffer,
    size: [i32; 2],
    busy: bool,
}
impl Slot {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<Window>,
        [w, h]: [i32; 2],
        len: i32,
    ) -> Result<Self> {
        let file = File::from(memfd_create("wisp-hud", MemfdFlags::CLOEXEC)?);
        file.set_len(len as u64)?;
        let pool = shm.create_pool(file.as_fd(), len, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, ());
        pool.destroy();
        Ok(Self {
            file,
            buffer,
            size: [w, h],
            busy: false,
        })
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.buffer.destroy()
    }
}

struct Window {
    hud: HudState,
    slots: [Option<Slot>; 2],
    pointer: Option<wl_pointer::WlPointer>,
    cursor: Option<[f32; 2]>,
    regions: Option<InputRegions>,
    scale: i32,
    output: [i32; 2],
    configured: bool,
    dirty: bool,
    closed: bool,
    synced: Option<(u64, u64)>,
    listening: bool,
    settings_pending: bool,
}

impl Window {
    fn new(gnome: bool) -> Self {
        let mut hud = HudState::new(1, 1);
        hud.gnome = gnome;
        Self {
            hud,
            slots: [None, None],
            pointer: None,
            cursor: None,
            regions: None,
            scale: 1,
            output: [0, 0],
            configured: false,
            dirty: false,
            closed: false,
            synced: None,
            listening: false,
            settings_pending: false,
        }
    }
    fn resize(&mut self, w: i32, h: i32) {
        let width = if w > 0 {
            w
        } else {
            self.output[0] / self.scale
        };
        let height = if h > 0 {
            h
        } else {
            self.output[1] / self.scale
        };
        if width > 0 && height > 0 {
            self.hud.resize(width as u32, height as u32);
            self.dirty = true;
        }
    }
    fn update(&mut self, event: Update, dir: &Path) {
        match event {
            Update::Control(state) => {
                if let Some(state) = state {
                    let rest = self.hud.rest;
                    self.hud.update(state);
                    if self.hud.action() == "Mascot" && self.hud.rest != rest {
                        self.save_home();
                    }
                } else {
                    self.hud.disconnect()
                }
                self.dirty = true;
            }
            Update::Mic(on) => self.listening = on,
            Update::Settings => self.settings_pending = true,
        }
        // Preserve the displayed bytes until the daemon releases the freeze.
        if self.hud.freeze_requested.is_some() {
            return;
        }
        self.synced = None;
        if self.hud.listening != self.listening {
            self.hud.set_listening(self.listening);
            self.dirty = true;
        }
        if std::mem::take(&mut self.settings_pending) {
            match self.hud.reload_color(dir) {
                Ok(changed) => self.dirty |= changed && self.hud.shown(),
                Err(e) => eprintln!("Wisp HUD color: {e}"),
            }
            if let Err(e) = self.hud.reload_motion(dir) {
                eprintln!("Wisp HUD movement setting: {e}");
            }
            let before = self.hud.show_heard;
            if let Err(e) = self.hud.reload_show_heard(dir) {
                eprintln!("Wisp HUD transcript setting: {e}");
            }
            self.dirty |= before != self.hud.show_heard && self.hud.shown();
        }
    }

    fn pending_frame(&self) -> Option<(u64, u64)> {
        self.hud
            .frame_requested()
            .filter(|&key| self.synced != Some(key))
    }

    fn tick(&mut self, dt: f32, timer: bool) {
        let (animated, menu, heard) = (
            self.hud.needs_redraw(),
            self.hud.menu_open(),
            self.hud.heard().is_some(),
        );
        self.hud.tick(dt);
        self.dirty |= timer
            || self.pending_frame().is_some()
            || (animated && !self.hud.needs_redraw())
            || menu != self.hud.menu_open()
            || heard != self.hud.heard().is_some();
    }

    fn set_regions(&mut self, regions: InputRegions) {
        self.regions = Some(regions);
        self.hud.stop_hover = self.over(|r| r.stop);
    }

    fn delay(&self) -> Option<Duration> {
        if !self.configured || self.dirty {
            // Await configure or wl_buffer.release before drawing again.
            None
        } else if self.hud.needs_redraw() {
            Some(Duration::from_millis(16))
        } else {
            self.hud
                .next_wakeup()
                .map(|s| Duration::from_secs_f32(s.max(0.)))
        }
    }

    fn over(&self, region: impl FnOnce(InputRegions) -> Option<HitRegion>) -> bool {
        self.cursor
            .zip(self.regions.and_then(region))
            .is_some_and(|([x, y], r)| r.contains(x, y))
    }
    fn motion(&mut self, position: Option<[f32; 2]>) {
        self.cursor = position;
        let hover = self.over(|r| r.stop);
        if hover != self.hud.stop_hover {
            self.hud.stop_hover = hover;
            self.dirty |= !self.hud.still();
        }
        if let Some([x, y]) = position
            && self.hud.held()
        {
            self.hud.drag_to(x, y);
            self.dirty = true;
        }
    }
    fn save_home(&self) {
        if let Err(e) = self.hud.save_home() {
            eprintln!("Wisp mascot position: {e}")
        }
    }
    fn release(&mut self) {
        if self.hud.end_drag().is_some() {
            self.dirty = true;
            self.save_home();
        }
    }
    fn press(&mut self) {
        if self.over(|r| r.stop) {
            tokio::task::spawn_blocking(|| {
                if let Err(e) = ipc::request_sync(Command::Stop, 0, RequestOwnership::Connection) {
                    eprintln!("Wisp Stop: {e}")
                }
            });
        } else if self.hud.menu_open()
            && self
                .cursor
                .zip(self.regions.and_then(|r| r.close))
                .is_some_and(|([x, y], r)| r.contains(x, y))
        {
            self.closed = true;
        } else if let Some([x, y]) = self.cursor
            && self.over(|r| r.grip)
        {
            self.dirty |= self.hud.begin_drag(x, y);
        }
    }
    fn menu(&mut self) {
        if self.over(|r| r.grip) {
            self.hud.toggle_menu();
            self.dirty = true;
        }
    }
}

struct Surface {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    renderer: HudCompositor,
}

fn geometry(hud: &HudState, scale: i32) -> Result<([i32; 2], i32)> {
    let w = (hud.width as i32)
        .checked_mul(scale)
        .context("HUD width overflow")?;
    let h = (hud.height as i32)
        .checked_mul(scale)
        .context("HUD height overflow")?;
    let len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .context("HUD buffer overflow")?;
    ensure!(
        w > 0 && h > 0 && len <= 512 * 1024 * 1024,
        "Invalid HUD size"
    );
    Ok(([w, h], len))
}

impl Surface {
    fn present(
        &mut self,
        win: &mut Window,
        conn: &Connection,
        qh: &QueueHandle<Window>,
    ) -> Result<()> {
        if !win.dirty || !win.configured {
            return Ok(());
        }
        // Never write into a buffer before wl_buffer.release, even on resize.
        let Some(slot) = win
            .slots
            .iter_mut()
            .find(|s| s.as_ref().is_none_or(|b| !b.busy))
        else {
            return Ok(());
        };
        let (size, len) = geometry(&win.hud, win.scale)?;
        if slot.as_ref().is_none_or(|b| b.size != size) {
            *slot = Some(Slot::new(&self.shm, qh, size, len)?);
        }
        let slot = slot.as_mut().unwrap();
        let [w, h] = size;
        let (pixels, regions) =
            self.renderer
                .render_to_argb8888(&win.hud, w as u32, h as u32, win.scale as f32);
        // A failed GPU falls back to software while running.
        win.hud.fidgets = matches!(self.renderer.renderer, AvatarRenderer::Gpu(_));
        ensure!(
            pixels.len() == len as usize,
            "HUD renderer returned invalid frame"
        );
        slot.file.write_all_at(&pixels, 0)?;
        self.surface.set_buffer_scale(win.scale);
        self.surface.attach(Some(&slot.buffer), 0, 0);
        slot.busy = true;
        if win.regions != Some(regions) {
            let region = self.compositor.create_region(qh, ());
            for hit in [regions.stop, regions.grip].into_iter().flatten() {
                for (x, y, width, height) in hit.rows() {
                    region.add(x, y, width, height)
                }
            }
            if let Some(hit) = regions.close {
                for (x, y, width, height) in hit.rows() {
                    region.add(x, y, width, height)
                }
            }
            self.surface.set_input_region(Some(&region));
            region.destroy();
            win.set_regions(regions);
        }
        self.surface.damage(0, 0, w / win.scale, h / win.scale);
        self.surface.commit();
        win.dirty = false;
        if let Some(key) = win.pending_frame() {
            // Asynchronous roundtrip ordered after the frame and input region commit.
            conn.display().sync(qh, key);
            win.synced = Some(key);
        }
        Ok(())
    }
}

fn socket_has_pending_input(fd: BorrowedFd<'_>) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: valid single-element pollfd with non-blocking timeout 0.
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && (pfd.revents & libc::POLLIN) != 0 }
}

async fn display(renderer: HudCompositor, gnome: bool) -> Result<()> {
    let conn = Connection::connect_to_env().context("Connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<Window>(&conn)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 3..=4, ())?;
    let shm = globals.bind(&qh, 1..=1, ())?;
    let output: wl_output::WlOutput = globals.bind(&qh, 2..=3, ())?;
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 3..=5, ())?;
    let surface = compositor.create_surface(&qh, ());
    if gnome {
        let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ())?;
        let xdg = base.get_xdg_surface(&surface, &qh, ());
        let top = xdg.get_toplevel(&qh, ());
        top.set_app_id(APP_ID.into());
        top.set_title("wisp-cursor".into());
    } else {
        let shell: shell::ZwlrLayerShellV1 = globals
            .bind(&qh, 1..=4, ())
            .context("This desktop does not provide wlr-layer-shell")?;
        let overlay = shell.get_layer_surface(
            &surface,
            Some(&output),
            shell::Layer::Overlay,
            "wisp-cursor".into(),
            &qh,
            (),
        );
        use layer::Anchor;
        overlay.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        overlay.set_size(0, 0);
        overlay.set_exclusive_zone(-1);
        overlay.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
    }
    let empty = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty));
    empty.destroy();
    surface.commit();
    let mut view = Surface {
        compositor,
        shm,
        surface,
        renderer,
    };
    let mut win = Window::new(gnome);
    if let Err(e) = win.hud.load_home() {
        eprintln!("Wisp mascot position: {e}")
    }

    let dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .context("Set HOME or XDG_CONFIG_HOME")?
        .join("wisp");
    win.update(Update::Settings, &dir);
    let (tx, mut rx) = mpsc::channel(16);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(watch(tx.clone(), false));
    tasks.spawn(watch(tx.clone(), true));
    let config = dir.clone();
    tasks.spawn(async move {
        if let Err(e) = settings(&config, tx).await {
            eprintln!("Wisp HUD settings watch: {e}")
        }
    });
    // SAFETY: the borrowed display socket stays open and stable until fd drops.
    let fd = unsafe { AsyncFd::register(conn.as_fd()) }.map_err(io::Error::from)?;
    let mut last = Instant::now();
    loop {
        queue.dispatch_pending(&mut win)?;
        if win.closed {
            return Ok(());
        }
        view.present(&mut win, &conn, &qh)?;
        let blocked = match conn.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => true,
            Err(e) => return Err(e.into()),
        };
        let Some(read) = conn.prepare_read() else {
            continue;
        };
        let delay = win.delay();
        let mut update = None;
        let mut timer = false;
        tokio::select! {
            ready = fd.readable() => {
                let mut ready = ready?;
                match read.read() {
                    Ok(_) => {
                        // libwayland's wl_display_read_events returns 0 even after
                        // draining the socket to EAGAIN; clear edge-triggered readiness
                        // whenever no unread bytes remain so we never busy-loop.
                        if !socket_has_pending_input(conn.as_fd()) {
                            ready.clear_ready();
                        }
                    }
                    Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => ready.clear_ready(),
                    Err(e) => return Err(e.into()),
                }
            }
            ready = fd.writable(), if blocked => ready?.clear_ready(),
            event = rx.recv() => update = Some(event.context("HUD watchers stopped")?),
            _ = sleep(delay.unwrap_or_default().saturating_sub(last.elapsed())), if delay.is_some() => timer = true,
        }
        let now = Instant::now();
        win.tick((now - last).as_secs_f32(), timer);
        last = now;
        if let Some(event) = update {
            win.update(event, &dir)
        }
    }
}

delegate_noop!(Window: ignore wl_shm::WlShm);
delegate_noop!(Window: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Window: ignore wl_region::WlRegion);
delegate_noop!(Window: ignore wl_surface::WlSurface);
delegate_noop!(Window: ignore wl_compositor::WlCompositor);
delegate_noop!(Window: ignore shell::ZwlrLayerShellV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Window {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_buffer::WlBuffer, ()> for Window {
    fn event(
        win: &mut Self,
        b: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        for slot in win.slots.iter_mut().flatten() {
            if &slot.buffer == b {
                slot.busy = false
            }
        }
    }
}
impl Dispatch<wl_callback::WlCallback, (u64, u64)> for Window {
    fn event(
        win: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        &key: &(u64, u64),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if win.hud.frame_requested() == Some(key) {
            tokio::task::spawn_blocking(move || {
                if let Err(e) = ipc::hud_frozen_sync(key.0, key.1) {
                    eprintln!("Wisp Frozen: {e}")
                }
            });
        }
    }
}
impl Dispatch<wl_output::WlOutput, ()> for Window {
    fn event(
        win: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Scale { factor } if factor > 0 => {
                win.scale = factor;
                win.dirty = true
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => win.output = [width, height],
            _ => (),
        }
    }
}
impl Dispatch<layer::ZwlrLayerSurfaceV1, ()> for Window {
    fn event(
        win: &mut Self,
        s: &layer::ZwlrLayerSurfaceV1,
        event: layer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                s.ack_configure(serial);
                win.resize(width as i32, height as i32);
                win.configured = true;
            }
            layer::Event::Closed => win.closed = true,
            _ => (),
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Window {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial)
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for Window {
    fn event(
        win: &mut Self,
        s: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            s.ack_configure(serial);
            if !win.configured && win.hud.width == 1. {
                win.resize(0, 0)
            }
            win.configured = true;
            win.dirty = true;
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Window {
    fn event(
        win: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => win.resize(width, height),
            xdg_toplevel::Event::Close => win.closed = true,
            _ => (),
        }
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for Window {
    fn event(
        win: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                win.pointer.get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(pointer) = win.pointer.take() {
                pointer.release();
                win.motion(None);
                win.release();
            }
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for Window {
    fn event(
        win: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::{ButtonState, Event};
        match event {
            Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | Event::Motion {
                surface_x,
                surface_y,
                ..
            } => win.motion(Some([surface_x as f32, surface_y as f32])),
            Event::Leave { .. } => win.motion(None),
            Event::Button {
                button: 0x110,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } => win.press(),
            Event::Button {
                button: 0x110,
                state: WEnum::Value(ButtonState::Released),
                ..
            } => win.release(),
            Event::Button {
                button: 0x111,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } => win.menu(),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gnome_requires_explicit_matching_capabilities() {
        assert!(gnome_session("ubuntu:GNOME", None));
        assert!(gnome_session("GNOME", Some("".as_ref())));
        assert!(!gnome_session("GNOME", Some("niri.sock".as_ref())));
        assert!(!gnome_session("KDE", None));
        let reply = json!({"version":1,"pid":std::process::id(),"app_id":APP_ID,"hud_pinning_supported":true});
        validate_registration(&reply.to_string()).unwrap();
        for (key, value) in [
            ("version", json!(2)),
            ("pid", json!(0)),
            ("app_id", json!("other")),
            ("hud_pinning_supported", json!(false)),
            ("hud_pinning_supported", json!("true")),
        ] {
            let mut bad = reply.clone();
            bad[key] = value;
            assert!(validate_registration(&bad.to_string()).is_err());
            bad.as_object_mut().unwrap().remove(key);
            assert!(validate_registration(&bad.to_string()).is_err());
        }
    }

    #[test]
    fn exclusive_lock_replaces_stale_pid_and_cleans_up() -> Result<()> {
        let dir = env::temp_dir().join(format!("wisp-hud-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let pid = dir.join("hud.pid");
        fs::write(&pid, "0")?;
        let owner = Instance::acquire(&dir)?.unwrap();
        assert!(Instance::acquire(&dir)?.is_none());
        assert_eq!(
            fs::read_to_string(&pid)?.trim(),
            std::process::id().to_string()
        );
        drop(owner);
        assert!(!pid.exists());
        assert!(Instance::acquire(&dir)?.is_some());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn non_timer_arrival_moves_stop_away_from_stationary_cursor() {
        let mut win = Window::new(false);
        win.resize(1366, 768);
        win.hud.reduced_motion = false;
        win.hud.settle([363. * 1000. / 1366., 284. * 1000. / 768.]);
        win.hud.update(ControlState {
            phase: "thinking".into(),
            active: true,
            ..ControlState::idle(1)
        });
        win.set_regions(win.hud.input_regions(win.hud.pill(160.)));
        win.motion(Some([489., 229.]));
        assert!(win.over(|r| r.stop) && win.hud.stop_hover);
        win.hud.update(ControlState {
            phase: "acting".into(),
            active: true,
            action: "Click".into(),
            points: vec![[358, 298]],
            ..ControlState::idle(2)
        });
        win.dirty = false;
        assert_eq!(win.pending_frame(), None);
        for _ in 0..70 {
            win.tick(0.01, false);
            if win.pending_frame().is_some() {
                break;
            }
            assert!(!win.dirty);
        }
        assert_eq!(win.pending_frame(), Some((2, 2)));
        assert!(win.dirty && win.hud.needs_redraw());
        win.set_regions(win.hud.input_regions(win.hud.pill(160.)));
        assert!(!win.over(|r| r.stop) && !win.hud.stop_hover);
        let stop = win.regions.unwrap().stop.unwrap().0;
        win.motion(Some([stop.x + 18., stop.y + 18.]));
        assert!(win.over(|r| r.stop) && win.hud.stop_hover);
        win.synced = Some((2, 2));
        win.dirty = false;
        win.tick(0., false);
        assert!(!win.dirty);
    }

    #[test]
    fn frozen_updates_wait_for_thaw_and_hover_never_repaints() {
        let mut win = Window::new(false);
        let dir = Path::new(".");
        win.resize(800, 600);
        win.update(
            Update::Control(Some(ControlState {
                phase: "observing".into(),
                active: true,
                freeze_epoch: 7,
                ..ControlState::idle(4)
            })),
            dir,
        );
        win.regions = Some(win.hud.input_regions(win.hud.pill(50.)));
        let stop = win.regions.unwrap().stop.unwrap().0;
        win.dirty = false;
        win.motion(Some([stop.x + 18., stop.y + 18.]));
        assert!(win.hud.stop_hover);
        win.update(Update::Mic(true), dir);
        assert!(!win.hud.listening && !win.dirty);
        win.update(Update::Control(Some(ControlState::idle(5))), dir);
        assert!(win.hud.listening && win.dirty);
    }

    #[test]
    fn transcript_setting_applies_live_and_invalid_values_disable_it() -> Result<()> {
        use crate::app_backend::{Toggle, write_toggle};
        let dir = tempfile::tempdir()?;
        let mut win = Window::new(false);
        win.resize(800, 600);
        win.hud.reduced_motion = true;
        win.update(
            Update::Control(Some(ControlState {
                phase: "thinking".into(),
                heard: "open downloads".into(),
                active: true,
                ..ControlState::idle(1)
            })),
            dir.path(),
        );
        win.update(Update::Settings, dir.path());
        assert!(!win.hud.show_heard && win.hud.heard().is_none());
        write_toggle(dir.path(), Toggle::ShowHeard, true)?;
        win.dirty = false;
        win.update(Update::Settings, dir.path());
        assert_eq!(win.hud.heard(), Some("open downloads"));
        assert!(win.dirty);
        win.dirty = false;
        win.update(Update::Settings, dir.path());
        assert!(!win.dirty, "Unchanged settings must not schedule a frame");
        write_toggle(dir.path(), Toggle::ShowHeard, false)?;
        win.update(Update::Settings, dir.path());
        assert!(!win.hud.show_heard && win.hud.heard().is_none() && win.dirty);
        write_toggle(dir.path(), Toggle::ShowHeard, true)?;
        win.update(Update::Settings, dir.path());
        fs::write(dir.path().join("show-heard"), "invalid")?;
        win.dirty = false;
        win.update(Update::Settings, dir.path());
        assert!(!win.hud.show_heard && win.hud.heard().is_none() && win.dirty);
        fs::remove_file(dir.path().join("show-heard"))?;
        win.dirty = false;
        win.update(Update::Settings, dir.path());
        assert!(!win.hud.show_heard && !win.dirty);
        Ok(())
    }

    #[test]
    fn transcript_setting_changes_wait_for_the_frozen_frame_to_be_released() -> Result<()> {
        use crate::app_backend::{Toggle, write_toggle};
        let dir = tempfile::tempdir()?;
        write_toggle(dir.path(), Toggle::ShowHeard, true)?;
        let mut win = Window::new(false);
        win.resize(800, 600);
        win.update(Update::Settings, dir.path());
        win.update(
            Update::Control(Some(ControlState {
                phase: "observing".into(),
                heard: "open downloads".into(),
                active: true,
                freeze_epoch: 2,
                ..ControlState::idle(2)
            })),
            dir.path(),
        );
        assert!(win.hud.heard().is_none());
        write_toggle(dir.path(), Toggle::ShowHeard, false)?;
        win.dirty = false;
        win.update(Update::Settings, dir.path());
        assert!(win.hud.show_heard && !win.dirty);
        win.update(
            Update::Control(Some(ControlState {
                phase: "thinking".into(),
                heard: "open downloads".into(),
                active: true,
                ..ControlState::idle(3)
            })),
            dir.path(),
        );
        assert!(!win.hud.show_heard && win.hud.heard().is_none() && win.dirty);
        Ok(())
    }

    #[test]
    fn grip_only_starts_inside_the_ellipse() {
        let mut win = Window::new(false);
        win.resize(800, 600);
        win.hud.settle([500., 500.]);
        win.hud.update(ControlState::idle(1));
        win.regions = Some(win.hud.input_regions(win.hud.pill(50.)));
        let r = win.regions.unwrap().grip.unwrap().0;
        win.motion(Some([r.x, r.y]));
        win.press();
        assert!(!win.hud.held());
        win.motion(Some([r.x + r.width / 2., r.y + r.height / 2.]));
        win.press();
        assert!(win.hud.held());
        win.motion(Some([250., 250.]));
        assert_ne!(win.hud.rest, [500., 500.]);
    }

    #[test]
    fn right_click_offers_close_and_a_task_withdraws_it() {
        let mut win = Window::new(false);
        win.resize(800, 600);
        win.hud.settle([500., 500.]);
        win.hud.update(ControlState::idle(1));
        let refresh = |win: &mut Window| {
            win.regions = Some(win.hud.input_regions(win.hud.pill(90.)));
            win.regions.unwrap()
        };
        let center = |r: crate::hud_state::HitRect| Some([r.x + r.width / 2., r.y + r.height / 2.]);
        let grip = refresh(&mut win).grip.unwrap();
        win.motion(Some([1., 1.]));
        win.menu();
        assert!(!win.hud.menu_open());
        win.motion(center(grip.0));
        win.menu();
        let close = refresh(&mut win).close.unwrap();
        win.motion(center(close.0));
        // The daemon starts work before the next frame, so the old button is still on screen.
        win.hud.update(ControlState {
            phase: "thinking".into(),
            active: true,
            ..ControlState::idle(2)
        });
        win.press();
        assert!(!win.closed);
        win.hud.update(ControlState::idle(3));
        win.motion(center(grip.0));
        win.menu();
        refresh(&mut win);
        win.motion(center(close.0));
        win.press();
        assert!(win.closed);
    }

    #[test]
    fn settled_and_backpressured_windows_do_not_poll() {
        let mut win = Window::new(false);
        win.configured = true;
        assert_eq!(win.delay(), None);
        win.hud.reduced_motion = false;
        win.hud.update(ControlState::idle(1));
        assert_eq!(win.delay(), Some(Duration::from_millis(16)));
        win.dirty = true;
        assert_eq!(win.delay(), None);
        win.dirty = false;
        win.hud.tick(3.);
        assert_eq!(win.delay(), Some(Duration::from_secs(6)));
        win.hud.reduced_motion = true;
        assert_eq!(win.delay(), None);
    }

    #[test]
    fn buffer_size_is_scaled_and_checked() {
        let h = HudState::new(800, 600);
        assert_eq!(geometry(&h, 2).unwrap(), ([1600, 1200], 7_680_000));
        assert!(geometry(&h, 0).is_err());
        assert!(geometry(&h, i32::MAX).is_err());
        assert!(geometry(&HudState::new(32768, 32768), 1).is_err());
    }
    #[test]
    fn software_smoke_is_headless() {
        smoke(HudCompositor::software()).unwrap()
    }

    #[tokio::test]
    async fn drained_socket_clears_async_fd_readiness_without_spinning() -> Result<()> {
        use std::io::Read;
        let (mut writer, reader) = std::os::unix::net::UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        // SAFETY: `async_fd` owns `reader` and unregisters it on drop.
        let async_fd = unsafe { AsyncFd::register(reader) }?;
        assert!(!socket_has_pending_input(async_fd.get_ref().as_fd()));

        writer.write_all(b"ev")?;
        let mut ready = tokio::time::timeout(Duration::from_secs(1), async_fd.readable()).await??;
        let mut buf = [0u8; 8];
        let n = async_fd.get_ref().read(&mut buf)?;
        assert_eq!(&buf[..n], b"ev");
        // Emulate wl_display_read_events returning Ok(0) after draining the socket.
        if !socket_has_pending_input(async_fd.get_ref().as_fd()) {
            ready.clear_ready();
        }
        // Must not spin immediately readable again when the socket is empty.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), async_fd.readable())
                .await
                .is_err(),
            "AsyncFd remained readable after socket drain"
        );
        Ok(())
    }
}
