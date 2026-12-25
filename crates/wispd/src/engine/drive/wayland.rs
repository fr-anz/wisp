//! Single-output wlr capture. A watch slot overwrites queued frames even during inference.
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_pointer, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols_wlr::{
    screencopy::v1::client::{
        zwlr_screencopy_frame_v1 as frame,
        zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as Capture,
    },
    virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Manager,
        zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Pointer,
    },
};

#[derive(Default)]
struct State {
    layout: Option<(u32, u32)>,
    done: bool,
    failed: bool,
}
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore Capture);
delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Pointer);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event,wl_registry::Event::Global{ref interface,..} if interface=="wl_output") {
            state.failed = true;
        }
    }
}
impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Buffer {
                format: WEnum::Value(wl_shm::Format::Xrgb8888),
                width,
                height,
                stride,
            } if (1..=8192).contains(&width)
                && (1..=8192).contains(&height)
                && stride == width * 4
                && stride * height <= 80_000_000 =>
            {
                s.layout = Some((width, height))
            }
            frame::Event::Flags {
                flags: WEnum::Value(flags),
            } if flags.is_empty() => (),
            frame::Event::Ready { .. } => s.done = true,
            _ => s.failed = true,
        }
    }
}
fn output(globals: &GlobalList) -> Result<u32> {
    let ids = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .map(|g| g.name)
            .collect::<Vec<_>>()
    });
    let [id] = ids[..] else {
        bail!("Drive requires exactly one output")
    };
    Ok(id)
}

pub struct Frame {
    pub size: (u32, u32),
    pub rgb: Vec<u8>,
    pub started: Instant,
}
impl Frame {
    pub fn png(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let (w, h) = self.size;
        let mut enc = png::Encoder::new(&mut bytes, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header()?.write_image_data(&self.rgb)?;
        ensure!(bytes.len() <= 4_194_304, "Screen image too large");
        Ok(bytes)
    }
}
type Slot = Option<Result<Arc<Frame>, String>>;
pub struct Stream {
    frames: watch::Receiver<Slot>,
    socket: std::os::unix::net::UnixStream,
}
impl Drop for Stream {
    fn drop(&mut self) {
        // Interrupt a blocked dispatch if the output sleeps during capture.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}
impl Stream {
    pub fn start(flip_y: bool) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let socket = std::os::unix::net::UnixStream::from(conn.as_fd().try_clone_to_owned()?);
        let (tx, rx) = watch::channel(None);
        std::thread::spawn(move || {
            if let Err(e) = produce(conn, &tx, flip_y) {
                let _ = tx.send(Some(Err(e.to_string())));
            }
        });
        Ok(Self { frames: rx, socket })
    }
    pub async fn fresh(&mut self) -> Result<Arc<Frame>> {
        let after = Instant::now();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                self.frames.changed().await.context("Capture closed")?;
                match self.frames.borrow_and_update().as_ref() {
                    Some(Ok(f)) if f.started >= after => return Ok(f.clone()),
                    Some(Err(e)) => bail!("{e}"),
                    _ => (),
                }
            }
        })
        .await
        .context("No fresh desktop frame")?
    }
}
fn produce(conn: Connection, tx: &watch::Sender<Slot>, flip_y: bool) -> Result<()> {
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let q = &queue.handle();
    let id = output(&globals)?;
    let monitor: wl_output::WlOutput = globals.registry().bind(id, 1, q, ());
    let capture: Capture = globals.bind(q, 1..=1, ())?;
    let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
    let mut state = State::default();
    let file = File::from(memfd_create("wisp", MemfdFlags::CLOEXEC)?);
    let mut raw = Vec::new();
    let mut initial = None;
    while !tx.is_closed() {
        let started = Instant::now();
        state.done = false;
        state.layout = None;
        let request = capture.capture_output(0, &monitor, q, ());
        queue.roundtrip(&mut state)?;
        ensure!(
            !state.failed && output(&globals)? == id,
            "Output changed or unsupported capture"
        );
        let (w, h) = state.layout.context("Unsupported screen format")?;
        ensure!(
            *initial.get_or_insert((w, h)) == (w, h),
            "Screen size changed"
        );
        let len = (w * h * 4) as usize;
        if raw.is_empty() {
            file.set_len(len as u64)?;
            raw.resize(len, 0);
        }
        let pool = shm.create_pool(file.as_fd(), len as i32, q, ());
        let buf = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            wl_shm::Format::Xrgb8888,
            q,
            (),
        );
        request.copy(&buf);
        while !state.done && !state.failed {
            queue.blocking_dispatch(&mut state)?;
        }
        ensure!(!state.failed, "Screen capture failed");
        file.read_exact_at(&mut raw, 0)?;
        request.destroy();
        buf.destroy();
        pool.destroy();
        let scale = (w as f64 / 1200.).max(h as f64 / 760.).max(1.);
        let (width, height) = (
            ((w as f64 / scale) as u32).max(1),
            ((h as f64 / scale) as u32).max(1),
        );
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            let line = y * h / height;
            let row = if flip_y { h - 1 - line } else { line } * w;
            for x in 0..width {
                let i = ((row + x * w / width) * 4) as usize;
                rgb.extend_from_slice(&[raw[i + 2], raw[i + 1], raw[i]]);
            }
        }
        if tx
            .send(Some(Ok(Arc::new(Frame {
                size: (width, height),
                rgb,
                started,
            }))))
            .is_err()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(150).saturating_sub(started.elapsed()));
    }
    Ok(())
}

pub struct Mouse {
    pointer: Pointer,
    conn: Connection,
}
impl Mouse {
    pub fn open() -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        output(&globals)?;
        let manager: Manager = globals.bind(q, 2..=2, ())?;
        let pointer = manager.create_virtual_pointer(None, q, ());
        conn.flush()?;
        Ok(Self { pointer, conn })
    }
    fn time() -> u32 {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        (t.tv_sec * 1000 + t.tv_nsec / 1_000_000) as u32
    }
    pub fn motion(&self, x: u32, y: u32) -> Result<()> {
        self.pointer.motion_absolute(Self::time(), x, y, 1000, 1000);
        self.flush()
    }
    pub fn button(&self, code: u32, down: bool) -> Result<()> {
        use wl_pointer::ButtonState::*;
        self.pointer
            .button(Self::time(), code, if down { Pressed } else { Released });
        self.flush()
    }
    pub fn scroll(&self, steps: i32) -> Result<()> {
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        self.pointer.axis_discrete(
            Self::time(),
            wl_pointer::Axis::VerticalScroll,
            steps as f64 * 15.,
            steps,
        );
        self.flush()
    }
    // Closing the socket after flush alone can discard the last release or wheel
    // event. Keep the connection alive until the compositor acknowledges it.
    pub async fn finish(self) -> Result<()> {
        tokio::task::spawn_blocking(move || self.conn.roundtrip()).await??;
        Ok(())
    }
    pub fn emergency_release(&self) {
        let _ = self.button(0x110, false);
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || conn.roundtrip());
    }
    fn flush(&self) -> Result<()> {
        self.pointer.frame();
        self.conn.flush()?;
        Ok(())
    }
}
