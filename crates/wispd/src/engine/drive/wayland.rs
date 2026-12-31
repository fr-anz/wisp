//! Single-output capture and input: direct wlr protocols or a portal lease.
//! A watch slot overwrites queued frames even during inference.
use super::portal::{Failure, Lease};
use crate::linux::desktop::Desktop;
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
fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf {
        // SAFETY: each exclusive reference points to a live, aligned byte.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for Frame {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.rgb);
    }
}

impl Frame {
    fn annotated_rgb(&self, last_point: Option<[u32; 2]>) -> Vec<u8> {
        let mut rgb = self.rgb.clone();
        let (width, height) = self.size;
        let mut paint = |x: i32, y: i32, color: [u8; 3], alpha: u16| {
            if x as u32 >= width || y as u32 >= height {
                return;
            }
            let offset = ((y as u32 * width + x as u32) * 3) as usize;
            for (dst, src) in rgb[offset..offset + 3].iter_mut().zip(color) {
                *dst =
                    ((u16::from(*dst) * (255 - alpha) + u16::from(src) * alpha + 127) / 255) as u8;
            }
        };
        let position = |n: u32, extent: u32| ((2 * n + 1) * extent / 2000) as i32;
        const DIGITS: [[u8; 5]; 10] = [
            [7, 5, 5, 5, 7],
            [2, 6, 2, 2, 7],
            [7, 1, 7, 4, 7],
            [7, 1, 7, 1, 7],
            [5, 5, 7, 1, 1],
            [7, 4, 7, 1, 7],
            [7, 4, 7, 5, 7],
            [7, 1, 2, 2, 2],
            [7, 5, 7, 5, 7],
            [7, 5, 7, 1, 7],
        ];
        for i in 1..=9 {
            let x = position(i * 100, width);
            let y = position(i * 100, height);
            for (left, top) in [(x - 6, 0), (0, y - 3)] {
                for dy in 0..7 {
                    for dx in 0..13 {
                        paint(left + dx, top + dy, [0; 3], 155);
                    }
                }
                for (k, digit) in [i, 0, 0].into_iter().enumerate() {
                    for (row, bits) in DIGITS[digit as usize].iter().enumerate() {
                        for col in 0..3 {
                            if bits & (4 >> col) != 0 {
                                paint(
                                    left + 1 + 4 * k as i32 + col,
                                    top + 1 + row as i32,
                                    [255; 3],
                                    235,
                                );
                            }
                        }
                    }
                }
            }
            for d in 0..3 {
                paint(x, 7 + d, [0; 3], 175);
                paint(x + 1, 7 + d, [255; 3], 190);
                paint(13 + d, y, [0; 3], 175);
                paint(13 + d, y + 1, [255; 3], 190);
            }
            for j in 1..=9 {
                let cy = position(j * 100, height);
                for d in -3..=3 {
                    paint(x + d, cy, [0; 3], 64);
                    paint(x + d, cy + 1, [255; 3], 64);
                    if d != 0 && d != 1 {
                        paint(x, cy + d, [0; 3], 64);
                        paint(x + 1, cy + d, [255; 3], 64);
                    }
                }
            }
        }
        if let Some([x, y]) = last_point {
            let (x, y) = (position(x, width), position(y, height));
            for dy in -11..=11 {
                for dx in -11..=11 {
                    let color = match dx * dx + dy * dy {
                        0..=2 | 64..=99 => [255, 32, 24],
                        3..=5 | 49..=63 | 100..=120 => [255, 192, 32],
                        _ => continue,
                    };
                    paint(x + dx, y + dy, color, 255);
                }
            }
        }
        rgb
    }

    pub fn annotated_jpeg(&self, last_point: Option<[u32; 2]>, quality: u8) -> Result<Vec<u8>> {
        jpeg(&self.annotated_rgb(last_point), self.size, quality)
    }

    /// Inclusive [left, top, right, bottom] in thousandths, before annotations.
    #[allow(dead_code)]
    pub fn crop_jpeg(&self, [left, top, right, bottom]: [u32; 4], quality: u8) -> Result<Vec<u8>> {
        ensure!(
            left <= right && top <= bottom && right < 1000 && bottom < 1000,
            "Invalid crop bounds"
        );
        let (w, h) = self.size;
        let x = left * w / 1000;
        let y = top * h / 1000;
        let end_x = ((right + 1) * w).div_ceil(1000);
        let end_y = ((bottom + 1) * h).div_ceil(1000);
        let size = (end_x - x, end_y - y);
        let mut rgb = Vec::with_capacity((size.0 * size.1 * 3) as usize);
        for row in y..end_y {
            rgb.extend_from_slice(
                &self.rgb[((row * w + x) * 3) as usize..((row * w + end_x) * 3) as usize],
            );
        }
        jpeg(&rgb, size, quality)
    }

    #[allow(dead_code)]
    pub fn annotated_png(&self, last_point: Option<[u32; 2]>) -> Result<Vec<u8>> {
        let rgb = self.annotated_rgb(last_point);
        let mut bytes = Vec::new();
        let (w, h) = self.size;
        let mut enc = png::Encoder::new(&mut bytes, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header()?.write_image_data(&rgb)?;
        ensure!(bytes.len() <= 4_194_304, "Screen image too large");
        Ok(bytes)
    }
}
fn jpeg(rgb: &[u8], (w, h): (u32, u32), quality: u8) -> Result<Vec<u8>> {
    ensure!((1..=100).contains(&quality), "Invalid JPEG quality");
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, quality).encode(
        rgb,
        w.try_into()?,
        h.try_into()?,
        jpeg_encoder::ColorType::Rgb,
    )?;
    ensure!(bytes.len() <= 4_194_304, "Screen image too large");
    Ok(bytes)
}

pub(super) type Slot = Option<Result<Arc<Frame>, Failure>>;
enum Source {
    Wlr(std::os::unix::net::UnixStream),
    Portal(Lease),
}
pub struct Stream {
    frames: watch::Receiver<Slot>,
    source: Source,
}
impl Drop for Stream {
    fn drop(&mut self) {
        // Interrupt a blocked dispatch if the output sleeps during capture.
        if let Source::Wlr(socket) = &self.source {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}
impl Stream {
    pub fn start(flip_y: bool) -> Result<Self> {
        let desktop = Desktop::current();
        ensure!(desktop.supports_automation(), Desktop::UNSUPPORTED);
        if desktop.uses_portal() {
            let lease = Lease::acquire()?;
            return Ok(Self {
                frames: lease.frames(),
                source: Source::Portal(lease),
            });
        }
        let conn = Connection::connect_to_env()?;
        let socket = std::os::unix::net::UnixStream::from(conn.as_fd().try_clone_to_owned()?);
        let (tx, rx) = watch::channel(None);
        std::thread::spawn(move || {
            if let Err(e) = produce(conn, &tx, flip_y) {
                let _ = tx.send(Some(Err(Failure::new(e))));
            }
        });
        Ok(Self {
            frames: rx,
            source: Source::Wlr(socket),
        })
    }
    #[cfg(test)]
    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.frames.borrow().as_ref()?.as_ref().ok().cloned()
    }

    #[allow(dead_code)]
    pub async fn wait_for_change(
        &mut self,
        baseline: &Frame,
        min_ratio: f64,
        max_wait: Duration,
    ) -> Result<(Arc<Frame>, bool)> {
        ensure!(
            (0.0..=1.0).contains(&min_ratio),
            "Invalid pixel change ratio"
        );
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            // Drop the watch guard before scanning pixels so capture can continue.
            let current = self.frames.borrow_and_update().clone();
            let frame = current.transpose().map_err(|e| e.error())?;
            if let Some(f) = &frame
                && f.started > baseline.started
                && (f.size != baseline.size
                    || super::pixel_change(&baseline.rgb, &f.rgb, min_ratio))
            {
                return Ok((f.clone(), true));
            }
            if tokio::time::Instant::now() < deadline
                && let Ok(result) = tokio::time::timeout_at(deadline, self.frames.changed()).await
            {
                result.context("Capture closed")?;
                continue;
            }
            return Ok((frame.context("No desktop frame")?, false));
        }
    }

    /// Pixels known current at or after the call. Never an older frame.
    pub async fn fresh(&mut self) -> Result<Arc<Frame>> {
        let after = Instant::now();
        if let Source::Portal(lease) = &self.source {
            lease.ready().await?;
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                self.frames.changed().await.context("Capture closed")?;
                match self.frames.borrow_and_update().as_ref() {
                    Some(Ok(f)) if f.started >= after => return Ok(f.clone()),
                    Some(Err(e)) => return Err(e.error()),
                    _ => (),
                }
            }
        })
        .await
        .context("No fresh desktop frame")?
    }
}
pub(super) fn scaled_size(w: u32, h: u32) -> (u32, u32) {
    if w <= 1280 && h <= 800 {
        (w, h)
    } else if w * 800 >= h * 1280 {
        (1280, (h * 1280 / w).max(1))
    } else {
        ((w * 800 / h).max(1), 800)
    }
}

// Measure overlap in integer subpixels: each source pixel spans dst units,
// each output pixel spans src units. Fractional edge pixels contribute to both boxes.
fn overlaps(index: u32, src: u32, dst: u32) -> impl Iterator<Item = (u32, u32)> {
    let start = index * src;
    let end = start + src;
    (start / dst..end.div_ceil(dst)).map(move |i| (i, end.min((i + 1) * dst) - start.max(i * dst)))
}

pub(super) fn downscale(
    raw: &[u8],
    w: u32,
    h: u32,
    width: u32,
    height: u32,
    flip_y: bool,
) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    if (w, h) == (width, height) {
        for y in 0..h {
            let start = ((if flip_y { h - 1 - y } else { y }) * w * 4) as usize;
            for pixel in raw[start..start + w as usize * 4].as_chunks::<4>().0 {
                rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        return rgb;
    }
    let columns = (0..width)
        .flat_map(|x| {
            overlaps(x, w, width).map(move |(sx, weight)| (x as usize, (sx * 4) as usize, weight))
        })
        .collect::<Vec<_>>();
    let area = u64::from(w * h);
    let mut row = vec![[0u64; 3]; width as usize];
    for y in 0..height {
        row.fill([area / 2; 3]);
        for (sy, wy) in overlaps(y, h, height) {
            let line = if flip_y { h - 1 - sy } else { sy };
            let pixels = &raw[(line * w * 4) as usize..];
            for &(x, offset, wx) in &columns {
                let weight = u64::from(wx * wy);
                let sum = &mut row[x];
                sum[0] += weight * u64::from(pixels[offset + 2]);
                sum[1] += weight * u64::from(pixels[offset + 1]);
                sum[2] += weight * u64::from(pixels[offset]);
            }
        }
        for sum in &row {
            rgb.extend_from_slice(&sum.map(|v| (v / area) as u8));
        }
    }
    rgb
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
        let (width, height) = scaled_size(w, h);
        let rgb = downscale(&raw, w, h, width, height, flip_y);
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
        std::thread::sleep(Duration::from_millis(60).saturating_sub(started.elapsed()));
    }
    Ok(())
}

use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as KeyboardManager,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as VirtualKeyboard,
};
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore KeyboardManager);
delegate_noop!(State: ignore VirtualKeyboard);

pub struct Keyboard(Typist);

pub(super) enum PreparedKeys {
    Portal(serde_json::Value),
    Wlr {
        file: File,
        len: u32,
        keys: Vec<u32>,
        mask: u32,
    },
}

enum Typist {
    Wlr {
        device: VirtualKeyboard,
        conn: Connection,
    },
    Portal(Lease),
}

impl Keyboard {
    /// Scene validation must not open a portal session to probe capabilities.
    pub fn check_text(text: &str) -> Result<()> {
        if Desktop::current().uses_portal() && !Lease::current_supports_unicode_text() {
            ascii_keysyms(text)?;
        }
        Ok(())
    }

    fn manager_error(error: wayland_client::globals::BindError) -> anyhow::Error {
        anyhow::Error::new(error).context(crate::safe_message::SafeMessage::VIRTUAL_KEYBOARD)
    }

    pub fn open() -> Result<Self> {
        let desktop = Desktop::current();
        ensure!(desktop.supports_automation(), Desktop::UNSUPPORTED);
        if desktop.uses_portal() {
            return Ok(Self(Typist::Portal(Lease::acquire()?)));
        }
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        let manager: KeyboardManager = globals.bind(q, 1..=1, ()).map_err(Self::manager_error)?;
        let seat: WlSeat = globals.bind(q, 1..=1, ()).context("No Wayland seat")?;
        let device = manager.create_virtual_keyboard(&seat, q, ());
        conn.roundtrip()
            .context("Compositor rejected virtual keyboard")?;
        Ok(Self(Typist::Wlr { device, conn }))
    }

    /// The session may have changed since scene validation. Check the entire
    /// input against this keyboard before splitting it at focus boundaries.
    pub(super) async fn preflight_text(&self, text: &str) -> Result<()> {
        if let Typist::Portal(lease) = &self.0 {
            lease.ready().await?;
            if !lease.supports_unicode_text() {
                ascii_keysyms(text)?;
            }
        }
        ensure!(
            !text.chars().any(char::is_control),
            "Control character in text"
        );
        Ok(())
    }

    pub(super) fn text(&self, text: &str) -> Result<PreparedKeys> {
        ensure!(
            !text.chars().any(char::is_control),
            "Control character in text"
        );
        if let Typist::Portal(lease) = &self.0 {
            return Ok(PreparedKeys::Portal(if lease.supports_unicode_text() {
                serde_json::json!({"op": "text_utf8", "text": text})
            } else {
                serde_json::json!({"op": "text", "keys": ascii_keysyms(text)?})
            }));
        }
        Self::wlr_text(text)
    }

    fn wlr_text(text: &str) -> Result<PreparedKeys> {
        // The caller splits input at focus checks. XKB codes 9..=255 are usable.
        let symbols: Vec<_> = text
            .chars()
            .map(|ch| format!("U{:04X}", ch as u32))
            .collect();
        ensure!(symbols.len() <= 247, "Too many keys");
        Self::keymap(&symbols, (1..=symbols.len() as u32).collect(), 0)
    }

    pub(super) fn combo(&self, combo: &str) -> Result<PreparedKeys> {
        let (symbol, mask) = combo_symbol(combo)?;
        if matches!(self.0, Typist::Portal(_)) {
            let mut keys: Vec<u32> = [(1, 0xffe1), (4, 0xffe3), (8, 0xffe9), (64, 0xffeb)]
                .into_iter()
                .filter(|(bit, _)| mask & bit != 0)
                .map(|(_, keysym)| keysym)
                .collect();
            keys.push(keysym(symbol)?);
            return Ok(PreparedKeys::Portal(
                serde_json::json!({"op": "keys", "keys": keys}),
            ));
        }
        Self::keymap(&[symbol.to_owned()], vec![1], mask)
    }

    /// Resolves once every queued key has reached the compositor.
    pub async fn finish(&self) -> Result<()> {
        match &self.0 {
            Typist::Wlr { conn, .. } => {
                let conn = conn.clone();
                tokio::task::spawn_blocking(move || conn.roundtrip()).await??;
                Ok(())
            }
            Typist::Portal(lease) => lease.sync().await,
        }
    }

    /// Reset Wlr modifier state on Stop. On the portal backend, key chords
    /// release atomically inside the helper; `release` clears any held pointer buttons.
    pub fn emergency_release(&self) {
        match &self.0 {
            Typist::Wlr { device, conn } => {
                device.modifiers(0, 0, 0, 0);
                let _ = conn.flush();
                let conn = conn.clone();
                tokio::task::spawn_blocking(move || conn.roundtrip());
            }
            Typist::Portal(lease) => lease.send(serde_json::json!({"op": "release"})),
        }
    }

    fn keymap(symbols: &[String], keys: Vec<u32>, mask: u32) -> Result<PreparedKeys> {
        let mut map = String::from("xkb_keymap { xkb_keycodes \"wisp\" { minimum=8; maximum=255;");
        for i in 0..symbols.len() {
            map.push_str(&format!("<K{i}>={};", i + 9));
        }
        map.push_str(
            r#"};
            xkb_types "wisp" { type "ONE_LEVEL" { modifiers=None; map[None]=Level1; }; };
            xkb_compatibility "wisp" {};
            xkb_symbols "wisp" {"#,
        );
        for (i, symbol) in symbols.iter().enumerate() {
            map.push_str(&format!("key <K{i}> {{ [ {symbol} ] }};"));
        }
        map.push_str("}; };\0");
        let file = File::from(memfd_create("wisp-keymap", MemfdFlags::CLOEXEC)?);
        file.write_all_at(map.as_bytes(), 0)?;
        Ok(PreparedKeys::Wlr {
            file,
            len: map.len() as u32,
            keys,
            mask,
        })
    }

    pub(super) fn send(&self, prepared: &PreparedKeys) -> Result<()> {
        let (device, conn, file, len, keys, mask) = match (&self.0, prepared) {
            (Typist::Portal(lease), PreparedKeys::Portal(message)) => {
                lease.send(message.clone());
                return Ok(());
            }
            (
                Typist::Wlr { device, conn },
                PreparedKeys::Wlr {
                    file,
                    len,
                    keys,
                    mask,
                },
            ) => (device, conn, file, *len, keys, *mask),
            _ => bail!("Keyboard backend changed"),
        };
        device.keymap(1, file.as_fd(), len);
        device.modifiers(mask, 0, 0, 0);
        for &code in keys {
            let time = Mouse::time();
            device.key(time, code, 1);
            device.key(time, code, 0);
        }
        device.modifiers(0, 0, 0, 0);
        conn.flush().context("Virtual keyboard dispatch failed")?;
        Ok(())
    }
}

fn ascii_keysyms(text: &str) -> Result<Vec<u32>> {
    // Printable ASCII keysyms equal their code points.
    text.chars()
        .map(|c| match c {
            ' '..='~' => Ok(c as u32),
            _ => bail!(
                "This portal session can only type plain ASCII. Retype the text using ASCII characters only."
            ),
        })
        .collect()
}

fn keysym(symbol: &str) -> Result<u32> {
    Ok(match symbol {
        "space" => 0x20,
        "ISO_Left_Tab" => 0xfe20,
        "BackSpace" => 0xff08,
        "Tab" => 0xff09,
        "Return" => 0xff0d,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "Left" => 0xff51,
        "Up" => 0xff52,
        "Right" => 0xff53,
        "Down" => 0xff54,
        "Page_Up" => 0xff55,
        "Page_Down" => 0xff56,
        "End" => 0xff57,
        "Delete" => 0xffff,
        _ => match symbol.strip_prefix('F').map(str::parse::<u32>) {
            Some(Ok(n @ 1..=12)) => 0xffbe + n - 1,
            _ => match symbol.as_bytes() {
                [c] if c.is_ascii_alphanumeric() => u32::from(*c),
                _ => bail!("Unsupported virtual key"),
            },
        },
    })
}

// Only emit known XKB names into the keymap. Modifier bits follow XKB core order.
fn combo_symbol(combo: &str) -> Result<(&str, u32)> {
    let mut parts = combo.rsplit('+');
    let key = parts.next().unwrap();
    let mut mask = 0;
    for modifier in parts {
        mask |= match modifier {
            "Shift" => 1,
            "Ctrl" | "Control" => 4,
            "Alt" => 8,
            "Super" => 64,
            _ => bail!("Unsupported modifier"),
        };
    }
    let symbol = match key {
        "Space" => "space",
        "Tab" if mask & 1 != 0 => "ISO_Left_Tab",
        "Return" | "Escape" | "Tab" | "BackSpace" | "Delete" | "Up" | "Down" | "Left" | "Right"
        | "Page_Up" | "Page_Down" | "Home" | "End" | "F1" | "F2" | "F3" | "F4" | "F5" | "F6"
        | "F7" | "F8" | "F9" | "F10" | "F11" | "F12" => key,
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => key,
        _ => bail!("Unsupported virtual key"),
    };
    Ok((symbol, mask))
}

pub struct Mouse(Pointing);
enum Pointing {
    Wlr { pointer: Pointer, conn: Connection },
    Portal(Lease),
}
impl Mouse {
    pub fn open() -> Result<Self> {
        let desktop = Desktop::current();
        ensure!(desktop.supports_automation(), Desktop::UNSUPPORTED);
        if desktop.uses_portal() {
            return Ok(Self(Pointing::Portal(Lease::acquire()?)));
        }
        let conn = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        output(&globals)?;
        let manager: Manager = globals.bind(q, 2..=2, ())?;
        let pointer = manager.create_virtual_pointer(None, q, ());
        conn.flush()?;
        Ok(Self(Pointing::Wlr { pointer, conn }))
    }
    fn time() -> u32 {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        (t.tv_sec * 1000 + t.tv_nsec / 1_000_000) as u32
    }
    // Coordinates are thousandths of the output on both backends.
    pub fn motion(&self, x: u32, y: u32) -> Result<()> {
        match &self.0 {
            Pointing::Wlr { pointer, .. } => {
                pointer.motion_absolute(Self::time(), x * 2 + 1, y * 2 + 1, 2000, 2000)
            }
            Pointing::Portal(lease) => {
                lease.send(serde_json::json!({"op": "motion", "x": x, "y": y}))
            }
        }
        self.flush()
    }
    pub fn button(&self, code: u32, down: bool) -> Result<()> {
        use wl_pointer::ButtonState::*;
        match &self.0 {
            Pointing::Wlr { pointer, .. } => {
                pointer.button(Self::time(), code, if down { Pressed } else { Released })
            }
            Pointing::Portal(lease) => {
                lease.send(serde_json::json!({"op": "button", "code": code, "down": down}))
            }
        }
        self.flush()
    }
    pub fn scroll(&self, steps: i32) -> Result<()> {
        match &self.0 {
            Pointing::Wlr { pointer, .. } => {
                pointer.axis_source(wl_pointer::AxisSource::Wheel);
                pointer.axis_discrete(
                    Self::time(),
                    wl_pointer::Axis::VerticalScroll,
                    steps as f64 * 15.,
                    steps,
                );
            }
            Pointing::Portal(lease) => {
                lease.send(serde_json::json!({"op": "scroll", "steps": steps}))
            }
        }
        self.flush()
    }
    // Closing the socket after flush alone can discard the last release or wheel
    // event. Keep the connection alive until the compositor acknowledges it.
    pub async fn finish(&self) -> Result<()> {
        match &self.0 {
            Pointing::Wlr { conn, .. } => {
                let conn = conn.clone();
                tokio::task::spawn_blocking(move || conn.roundtrip()).await??;
                Ok(())
            }
            Pointing::Portal(lease) => lease.sync().await,
        }
    }
    pub fn emergency_release(&self) {
        match &self.0 {
            Pointing::Wlr { conn, .. } => {
                let _ = self.button(0x110, false);
                let conn = conn.clone();
                tokio::task::spawn_blocking(move || conn.roundtrip());
            }
            // The helper releases every button it holds, even after a stop.
            Pointing::Portal(lease) => lease.send(serde_json::json!({"op": "release"})),
        }
    }
    fn flush(&self) -> Result<()> {
        if let Pointing::Wlr { pointer, conn } = &self.0 {
            pointer.frame();
            conn.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl Keyboard {
    pub(super) fn portal(lease: Lease) -> Self {
        Self(Typist::Portal(lease))
    }
}

#[cfg(test)]
impl Mouse {
    pub(super) fn portal(lease: Lease) -> Self {
        Self(Pointing::Portal(lease))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gnome_refuses_untypeable_text_before_typing_any_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let lease = super::super::portal::tests::fake(
            r#"
for line in sys.stdin:
    op = json.loads(line)
    log.write(line)
    if op["op"] == "start": send({"started": {"token": ""}})
    if op["op"] == "sync": send({"done": {"id": op["id"], "error": None}})
"#,
            &log,
        );
        lease.ready().await.unwrap();
        assert!(!lease.supports_unicode_text());
        let keyboard = Keyboard::portal(lease);
        for text in ["abcdefghé", "naïve", "日本", "tab\there"] {
            assert!(keyboard.preflight_text(text).await.is_err(), "{text}");
            assert!(keyboard.text(text).is_err(), "{text}");
        }
        keyboard.send(&keyboard.text("Hi ~").unwrap()).unwrap();
        keyboard
            .send(&keyboard.combo("Shift+Tab").unwrap())
            .unwrap();
        keyboard.send(&keyboard.combo("Ctrl+F5").unwrap()).unwrap();
        keyboard.finish().await.unwrap();
        let sent: Vec<serde_json::Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            sent[1..],
            [
                serde_json::json!({"op": "text", "keys": [72, 105, 32, 126]}),
                serde_json::json!({"op": "keys", "keys": [0xffe1, 0xfe20]}),
                serde_json::json!({"op": "keys", "keys": [0xffe3, 0xffc2]}),
                serde_json::json!({"op": "sync", "id": 0}),
            ]
        );
    }

    #[tokio::test]
    async fn unicode_portal_sends_utf8_without_key_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let lease = super::super::portal::tests::fake(
            r#"
for line in sys.stdin:
    op = json.loads(line)
    if op["op"] == "start": send({"started": {"token": "", "input": "eis", "unicode_text": True}})
    elif op["op"] == "sync": send({"done": {"id": op["id"]}})
    else: log.write(line)
"#,
            &log,
        );
        let keyboard = Keyboard::portal(lease.clone());
        let text = "héllo 日本";
        keyboard.preflight_text(text).await.unwrap();
        assert!(lease.supports_unicode_text());
        assert!(keyboard.text("a\nb").is_err());
        keyboard.send(&keyboard.text(text).unwrap()).unwrap();
        keyboard.finish().await.unwrap();
        let sent: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(log).unwrap()).unwrap();
        assert_eq!(sent, serde_json::json!({"op":"text_utf8","text":text}));
    }

    #[test]
    fn missing_virtual_keyboard_keeps_the_recovery_message() {
        use wayland_client::globals::BindError;
        for cause in [BindError::NotPresent, BindError::UnsupportedVersion] {
            let error = Keyboard::manager_error(cause).context("Virtual keyboard unavailable");
            assert!(error.downcast_ref::<BindError>().is_some());
            assert_eq!(
                crate::speech::error_reply(&error),
                format!(
                    "Error: {}",
                    crate::safe_message::SafeMessage::VIRTUAL_KEYBOARD
                )
            );
        }
    }

    #[test]
    fn virtual_keyboard_maps_unicode_and_shortcuts_to_xkb_codes() {
        fn inspect(prepared: PreparedKeys, expected_keys: &[u32], expected_mask: u32) -> String {
            let PreparedKeys::Wlr {
                file,
                len,
                keys,
                mask,
            } = prepared
            else {
                panic!("expected XKB keymap")
            };
            assert_eq!(keys, expected_keys);
            assert_eq!(mask, expected_mask);
            assert_eq!(file.metadata().unwrap().len(), u64::from(len));
            let mut bytes = vec![0; len as usize];
            file.read_exact_at(&mut bytes, 0).unwrap();
            assert_eq!(bytes.pop(), Some(0));
            String::from_utf8(bytes).unwrap()
        }
        let map = inspect(Keyboard::wlr_text("é日🦀").unwrap(), &[1, 2, 3], 0);
        assert!(map.contains("<K0>=9;<K1>=10;<K2>=11;"));
        for (i, symbol) in ["U00E9", "U65E5", "U1F980"].iter().enumerate() {
            assert!(map.contains(&format!("key <K{i}> {{ [ {symbol} ] }};")));
        }
        assert!(Keyboard::wlr_text(&"a".repeat(248)).is_err());
        let (symbol, mask) = combo_symbol("Ctrl+Shift+z").unwrap();
        let map = inspect(
            Keyboard::keymap(&[symbol.into()], vec![1], mask).unwrap(),
            &[1],
            5,
        );
        assert!(map.contains("key <K0> { [ z ] };"));
    }

    #[test]
    fn frame_wipes_every_byte_before_deallocation() {
        let mut bytes: Vec<_> = (0..=255).collect();
        zeroize_bytes(&mut bytes);
        assert_eq!(bytes, [0; 256]);
        drop(Frame {
            size: (1, 1),
            rgb: vec![255; 3],
            started: Instant::now(),
        });
    }

    #[test]
    fn keyboard_symbols_and_modifiers() {
        assert_eq!(combo_symbol("Ctrl+Shift+z").unwrap(), ("z", 5));
        assert_eq!(combo_symbol("Shift+Tab").unwrap(), ("ISO_Left_Tab", 1));
        assert_eq!(combo_symbol("Alt+Left").unwrap(), ("Left", 8));
        assert!(combo_symbol("Ctrl+]").is_err());
    }

    #[test]
    fn jpeg_compresses_and_crops_unannotated_pixels() {
        let mut seed = 1u32;
        let frame = Frame {
            size: (320, 200),
            rgb: (0..320 * 200 * 3)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 24) as u8
                })
                .collect(),
            started: Instant::now(),
        };
        let annotated = frame.annotated_jpeg(Some([500, 500]), 75).unwrap();
        assert!(annotated.starts_with(&[0xff, 0xd8]) && annotated.ends_with(&[0xff, 0xd9]));
        assert!(annotated.len() < frame.annotated_png(Some([500, 500])).unwrap().len() / 2);
        assert_eq!(
            frame.crop_jpeg([0, 0, 999, 999], 75).unwrap(),
            jpeg(&frame.rgb, frame.size, 75).unwrap()
        );
        let expected: Vec<_> = frame
            .rgb
            .as_chunks::<{ 320 * 3 }>()
            .0
            .iter()
            .skip(100)
            .flat_map(|row| row[160 * 3..].iter().copied())
            .collect();
        assert_eq!(
            frame.crop_jpeg([500, 500, 999, 999], 75).unwrap(),
            jpeg(&expected, (160, 100), 75).unwrap()
        );
        assert!(frame.crop_jpeg([0, 0, 1000, 0], 75).is_err());
        assert!(frame.crop_jpeg([10, 0, 9, 999], 75).is_err());
    }

    #[tokio::test]
    async fn change_wait_observes_latest_frame_and_timeout() {
        let make = |rgb| {
            Arc::new(Frame {
                size: (2, 1),
                rgb,
                started: Instant::now(),
            })
        };
        let baseline = make(vec![0; 6]);
        let (tx, frames) = watch::channel(Some(Ok(baseline.clone())));
        let mut stream = Stream {
            frames,
            source: Source::Wlr(std::os::unix::net::UnixStream::pair().unwrap().0),
        };
        assert!(Arc::ptr_eq(&stream.latest().unwrap(), &baseline));
        let next = make(vec![17, 0, 0, 0, 0, 0]);
        let update = async {
            tokio::task::yield_now().await;
            tx.send_replace(Some(Ok(next.clone())));
        };
        let (result, _) = tokio::join!(
            stream.wait_for_change(&baseline, 0.5, Duration::from_secs(1)),
            update
        );
        let (frame, changed) = result.unwrap();
        assert!(changed && Arc::ptr_eq(&frame, &next));
        let (frame, changed) = stream
            .wait_for_change(&baseline, 0.6, Duration::from_millis(5))
            .await
            .unwrap();
        assert!(!changed && Arc::ptr_eq(&frame, &next));
        tx.send_replace(Some(Err(Failure::new(anyhow::anyhow!("Disconnected")))));
        assert!(
            stream
                .wait_for_change(&baseline, 0.5, Duration::ZERO)
                .await
                .is_err()
        );
    }

    #[test]
    fn fractional_box_preserves_thin_lines_and_orientation() {
        let raw = [
            0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0,
        ];
        assert_eq!(
            downscale(&raw, 3, 2, 2, 2, true),
            [0, 0, 255, 0, 0, 255, 85, 0, 0, 85, 0, 0]
        );
        assert_eq!(downscale(&raw, 3, 2, 1, 1, false), [43, 0, 128]);
        assert_eq!(&downscale(&raw, 3, 2, 3, 2, true)[..3], &[0, 0, 255]);
        assert_eq!(scaled_size(3840, 2160), (1280, 720));
        assert_eq!(scaled_size(1440, 2560), (450, 800));
        assert_eq!(scaled_size(1, 8192), (1, 800));
        assert_eq!(scaled_size(8192, 1), (1280, 1));
        assert_eq!(scaled_size(320, 240), (320, 240));
    }

    #[test]
    fn annotations_are_confined_to_model_png() {
        let frame = Frame {
            size: (1280, 800),
            rgb: vec![128; 1280 * 800 * 3],
            started: Instant::now(),
        };
        for point in [None, Some([500, 500]), Some([999, 999]), Some([0, 0])] {
            let png = frame.annotated_png(point).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(png))
                .read_info()
                .unwrap();
            let mut data = vec![0; frame.rgb.len()];
            let info = reader.next_frame(&mut data).unwrap();
            assert_eq!((info.width, info.height), frame.size);
            let pixel = |x: usize, y: usize| &data[(y * 1280 + x) * 3..][..3];
            assert_ne!(pixel(128, 2), [128; 3]);
            assert_ne!(pixel(2, 80), [128; 3]);
            assert_ne!(pixel(128, 80), [128; 3]);
            assert_eq!(pixel(150, 90), [128; 3]);
            if let Some([x, y]) = point {
                assert_eq!(
                    pixel(
                        ((2 * x + 1) * 1280 / 2000) as usize,
                        ((2 * y + 1) * 800 / 2000) as usize
                    ),
                    [255, 32, 24]
                );
            }
            if point == Some([500, 500]) {
                assert_eq!(pixel(649, 400), [255, 32, 24]);
                assert_eq!(pixel(647, 400), [255, 192, 32]);
            }
            assert!(frame.rgb.iter().all(|v| *v == 128));
        }
    }
}
