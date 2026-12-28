//! All callbacks run on the thread loop (no RT_PROCESS). Stop and join that
//! loop before touching callback state or destroying any registered objects.
use super::{AudioSourceInfo, Chunks, START_TIMEOUT, Sender, pipewire_dl::*, spa::PodBuilder};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char},
    ptr::{null, null_mut},
    sync::mpsc,
    task::Poll,
};
use tokio::sync::oneshot;

enum Mode {
    Discover {
        seq: i32,
        sources: Vec<AudioSourceInfo>,
    },
    Capture(Sender),
    Playback {
        chunks: Chunks,
        bytes: usize,
        flushing: bool,
    },
    Closed,
}
struct State {
    api: &'static PipeWireApi,
    stream: Handle,
    ready: Option<mpsc::Sender<Result<()>>>,
    drained: Option<oneshot::Sender<()>>,
    mode: Mode,
}
impl State {
    fn ready(&mut self) {
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Ok(()));
        }
    }
    fn fail(&mut self, reason: &str) {
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Err(anyhow::anyhow!("{reason}")));
        }
        self.mode = Mode::Closed;
        self.drained.take();
    }
}

#[derive(Default)]
struct Listeners {
    core_hook: SpaHook,
    core: PwCoreEvents,
    registry_hook: SpaHook,
    registry: PwRegistryEvents,
    stream_hook: SpaHook,
    stream: PwStreamEvents,
}
pub(super) struct Session {
    api: &'static PipeWireApi,
    thread: Handle,
    started: bool,
    context: Handle,
    core: Handle,
    registry: Handle,
    stream: Handle,
    listeners: Box<Listeners>,
    state: *mut State,
    drained: oneshot::Receiver<()>,
}
// SAFETY: handles and listener storage have stable addresses. After start,
// only the loop accesses them until stop joins it. The async side only polls
// the independent oneshot receiver. Ownership transfers exclusively.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: reverse construction order, including partial setup failures.
        unsafe {
            if self.started {
                (self.api.pw_thread_loop_stop)(self.thread);
            }
            if !self.stream.is_null() {
                (self.api.pw_stream_disconnect)(self.stream);
                (self.api.pw_stream_destroy)(self.stream);
            }
            if !self.registry.is_null() {
                (self.api.pw_proxy_destroy)(self.registry);
            }
            if !self.core.is_null() {
                (self.api.pw_core_disconnect)(self.core);
            }
            if !self.context.is_null() {
                (self.api.pw_context_destroy)(self.context);
            }
            (self.api.pw_thread_loop_destroy)(self.thread);
            drop(Box::from_raw(self.state));
        }
    }
}
impl Session {
    fn open(mode: Mode, source: Option<&str>, rate: u32, frames: u32) -> Result<Self> {
        let api = api()?;
        let (ready, rx) = mpsc::channel();
        let (tx, drained) = oneshot::channel();
        let discovery = matches!(mode, Mode::Discover { .. });
        let input = matches!(mode, Mode::Capture(_));
        // SAFETY: construction is single-threaded. All callbacks refer only
        // to the separate boxed state, which outlives context destruction.
        unsafe {
            let thread = (api.pw_thread_loop_new)(c"wisp-audio".as_ptr(), null());
            ensure!(!thread.is_null(), "cannot create PipeWire loop");
            let state = Box::into_raw(Box::new(State {
                api,
                stream: null_mut(),
                ready: Some(ready),
                drained: Some(tx),
                mode,
            }));
            let mut s = Self {
                api,
                thread,
                started: false,
                context: null_mut(),
                core: null_mut(),
                registry: null_mut(),
                stream: null_mut(),
                listeners: Box::default(),
                state,
                drained,
            };
            s.context = (api.pw_context_new)((api.pw_thread_loop_get_loop)(thread), null_mut(), 0);
            ensure!(!s.context.is_null(), "cannot create PipeWire context");
            s.core = (api.pw_context_connect)(s.context, null_mut(), 0);
            ensure!(!s.core.is_null(), "cannot connect to PipeWire");
            let l = &mut *s.listeners;
            l.core.version = PW_VERSION_CORE_EVENTS;
            l.core.done = Some(done);
            l.core.error = Some(error);
            ensure!(
                pw_core_add_listener(
                    s.core,
                    &raw mut l.core_hook,
                    &raw const l.core,
                    state.cast()
                ) >= 0,
                "cannot listen to core"
            );
            if discovery {
                s.registry = pw_core_get_registry(s.core, PW_VERSION_REGISTRY, 0);
                ensure!(!s.registry.is_null(), "cannot open registry");
                l.registry.version = PW_VERSION_REGISTRY_EVENTS;
                l.registry.global = Some(global);
                ensure!(
                    pw_registry_add_listener(
                        s.registry,
                        &raw mut l.registry_hook,
                        &raw const l.registry,
                        state.cast()
                    ) >= 0,
                    "cannot listen to registry"
                );
                let sequence = pw_core_sync(s.core, 0, 0);
                ensure!(sequence >= 0, "cannot sync registry");
                if let Mode::Discover { seq, .. } = &mut (*state).mode {
                    *seq = sequence;
                }
            } else {
                let props = properties(api, source, input, rate, frames)?;
                s.stream = (api.pw_stream_new)(s.core, c"Wisp".as_ptr(), props);
                ensure!(!s.stream.is_null(), "cannot create audio stream");
                (*state).stream = s.stream;
                l.stream.version = PW_VERSION_STREAM_EVENTS;
                l.stream.state_changed = Some(state_changed);
                l.stream.process = Some(process);
                l.stream.drained = Some(on_drained);
                (api.pw_stream_add_listener)(
                    s.stream,
                    &raw mut l.stream_hook,
                    &raw const l.stream,
                    state.cast(),
                );
                let pod = PodBuilder::audio_format(rate);
                let direction = if input {
                    PW_DIRECTION_INPUT
                } else {
                    PW_DIRECTION_OUTPUT
                };
                let flags = PW_STREAM_FLAG_AUTOCONNECT
                    | PW_STREAM_FLAG_MAP_BUFFERS
                    | PW_STREAM_FLAG_DONT_RECONNECT;
                ensure!(
                    (api.pw_stream_connect)(
                        s.stream,
                        direction,
                        PW_ID_ANY,
                        flags,
                        &mut pod.as_ptr(),
                        1
                    ) >= 0,
                    "cannot connect audio stream"
                );
            }
            ensure!(
                (api.pw_thread_loop_start)(thread) >= 0,
                "cannot start PipeWire loop"
            );
            s.started = true;
            rx.recv_timeout(START_TIMEOUT)
                .context("PipeWire startup timed out")??;
            Ok(s)
        }
    }
    pub(super) async fn drain(&mut self) -> Result<()> {
        (&mut self.drained)
            .await
            .context("PipeWire disconnected before drain")
    }
}

fn properties(
    api: &PipeWireApi,
    source: Option<&str>,
    input: bool,
    rate: u32,
    frames: u32,
) -> Result<Handle> {
    let latency = CString::new(format!("{frames}/{rate}"))?;
    let target = source.map(CString::new).transpose()?;
    let category = if input { c"Capture" } else { c"Playback" };
    unsafe {
        let props = (api.pw_properties_new)(
            c"media.type".as_ptr(),
            c"Audio".as_ptr(),
            c"media.category".as_ptr(),
            category.as_ptr(),
            c"media.role".as_ptr(),
            c"Communication".as_ptr(),
            c"node.latency".as_ptr(),
            latency.as_ptr(),
            null::<c_char>(),
        );
        ensure!(!props.is_null(), "cannot allocate PipeWire properties");
        if let Some(name) = target {
            // node.target is used by older session managers.
            for (key, value) in [
                (c"target.object", name.as_c_str()),
                (c"node.target", name.as_c_str()),
                (c"node.dont-fallback", c"true"),
            ] {
                if (api.pw_properties_set)(props, key.as_ptr(), value.as_ptr()) < 0 {
                    (api.pw_properties_free)(props);
                    anyhow::bail!("cannot set microphone target");
                }
            }
        }
        Ok(props)
    }
}

pub(super) fn list_sources() -> Result<Vec<AudioSourceInfo>> {
    let mut s = Session::open(
        Mode::Discover {
            seq: -1,
            sources: vec![],
        },
        None,
        0,
        0,
    )?;
    unsafe {
        (s.api.pw_thread_loop_stop)(s.thread);
        s.started = false;
        let Mode::Discover { sources, .. } = &mut (*s.state).mode else {
            anyhow::bail!("registry disconnected")
        };
        Ok(std::mem::take(sources))
    }
}
pub(super) fn capture(source: Option<&str>, rate: u32, frames: u32, tx: Sender) -> Result<Session> {
    Session::open(Mode::Capture(tx), source, rate, frames)
}
pub(super) fn playback(rate: u32, frames: u32, chunks: Chunks) -> Result<Session> {
    Session::open(
        Mode::Playback {
            chunks,
            bytes: frames as usize * 2,
            flushing: false,
        },
        None,
        rate,
        frames,
    )
}

unsafe extern "C" fn done(data: Handle, id: u32, sequence: i32) {
    let state = unsafe { &mut *data.cast::<State>() };
    if id == 0 && matches!(state.mode,Mode::Discover{seq,..} if seq==sequence) {
        state.ready();
    }
}
unsafe extern "C" fn error(data: Handle, _id: u32, _seq: i32, _res: i32, msg: *const c_char) {
    let state = unsafe { &mut *data.cast::<State>() };
    if msg.is_null() {
        state.fail("PipeWire error");
    } else {
        state.fail(&unsafe { CStr::from_ptr(msg) }.to_string_lossy());
    }
}
unsafe extern "C" fn state_changed(data: Handle, _old: i32, new: i32, msg: *const c_char) {
    match new {
        PW_STREAM_STATE_STREAMING => unsafe { (*data.cast::<State>()).ready() },
        PW_STREAM_STATE_ERROR | PW_STREAM_STATE_UNCONNECTED => unsafe { error(data, 0, 0, 0, msg) },
        _ => {}
    }
}
unsafe extern "C" fn on_drained(data: Handle) {
    if let Some(tx) = unsafe { (*data.cast::<State>()).drained.take() } {
        let _ = tx.send(());
    }
}

unsafe extern "C" fn global(
    data: Handle,
    _id: u32,
    _permissions: u32,
    kind: *const c_char,
    _version: u32,
    props: *const SpaDict,
) {
    if kind.is_null() || unsafe { CStr::from_ptr(kind) } != c"PipeWire:Interface:Node" {
        return;
    }
    let Some(dict) = (unsafe { props.as_ref() }) else {
        return;
    };
    if dict.items.is_null() {
        return;
    }
    let Mode::Discover { sources, .. } = (unsafe { &mut (*data.cast::<State>()).mode }) else {
        return;
    };
    let items = unsafe { std::slice::from_raw_parts(dict.items, dict.n_items as usize) };
    let get = |key: &CStr| {
        items.iter().find_map(|item| {
            if item.key.is_null()
                || item.value.is_null()
                || unsafe { CStr::from_ptr(item.key) } != key
            {
                return None;
            }
            unsafe { CStr::from_ptr(item.value) }.to_str().ok()
        })
    };
    if let Some(info) = source_info(
        get(c"media.class"),
        get(c"node.name"),
        get(c"node.description"),
    ) {
        sources.push(info);
    }
}
fn source_info(
    class: Option<&str>,
    name: Option<&str>,
    description: Option<&str>,
) -> Option<AudioSourceInfo> {
    if !matches!(class, Some("Audio/Source" | "Audio/Source/Virtual")) {
        return None;
    }
    let name = name?;
    super::validate_source_name(name).ok()?;
    Some(AudioSourceInfo {
        name: name.into(),
        description: description.unwrap_or(name).into(),
    })
}

fn capture_bytes(bytes: &[u8], chunk: &SpaChunk) -> Vec<u8> {
    let n = (chunk.size as usize).min(bytes.len()) & !1;
    if n == 0 || chunk.flags & 3 != 0 {
        return vec![0; n];
    }
    let start = chunk.offset as usize % bytes.len();
    let first = n.min(bytes.len() - start);
    let mut out = Vec::with_capacity(n);
    out.extend_from_slice(&bytes[start..start + first]);
    out.extend_from_slice(&bytes[..n - first]);
    out
}

fn fill(chunks: &mut Chunks, bytes: &mut [u8]) -> (usize, bool) {
    let mut n = 0;
    while n < bytes.len() {
        match chunks.read(None, &mut bytes[n..]) {
            Poll::Ready(0) => return (n, true),
            Poll::Pending => {
                bytes[n..].fill(0);
                return (bytes.len(), false);
            }
            Poll::Ready(count) => n += count,
        }
    }
    (n, false)
}

// SAFETY: the dequeued buffer belongs exclusively to this callback until
// queue_buffer. Use raw field projections for the 0.3.48 pw_buffer prefix.
unsafe fn transfer(state: &mut State, pw: *mut PwBuffer) -> Result<bool> {
    let spa = unsafe { (*pw).buffer.as_ref() }.context("missing SPA buffer")?;
    ensure!(spa.n_datas > 0, "missing audio plane");
    let plane = unsafe { spa.datas.as_ref() }.context("missing audio data")?;
    let chunk = unsafe { plane.chunk.as_mut() }.context("missing audio chunk")?;
    let max = plane.maxsize as usize;
    ensure!(!plane.data.is_null() && max >= 2, "unmapped audio data");
    match &mut state.mode {
        Mode::Capture(tx) => {
            let bytes = unsafe { std::slice::from_raw_parts(plane.data.cast(), max) };
            let sample = capture_bytes(bytes, chunk);
            if !sample.is_empty() {
                let _ = tx.try_send(sample);
            }
        }
        Mode::Playback {
            chunks,
            bytes,
            flushing,
        } => {
            let n = max.min(*bytes) & !1;
            let dst = unsafe { std::slice::from_raw_parts_mut(plane.data.cast(), n) };
            let (written, end) = if *flushing {
                (0, false)
            } else {
                fill(chunks, dst)
            };
            *chunk = SpaChunk {
                offset: 0,
                size: written as u32,
                stride: 2,
                flags: 0,
            };
            unsafe {
                (*pw).size = (written / 2) as u64;
            }
            *flushing |= end;
            return Ok(end);
        }
        _ => {}
    }
    Ok(false)
}
unsafe extern "C" fn process(data: Handle) {
    unsafe {
        let state = data.cast::<State>();
        let (api, stream) = ((*state).api, (*state).stream);
        let buffer = (api.pw_stream_dequeue_buffer)(stream);
        if buffer.is_null() {
            return;
        }
        let result = transfer(&mut *state, buffer);
        let queued = (api.pw_stream_queue_buffer)(stream, buffer);
        if queued < 0 || result.is_err() {
            (*state).fail("PipeWire buffer failure");
        } else if matches!(result, Ok(true)) && (api.pw_stream_flush)(stream, true) < 0 {
            (*state).fail("PipeWire drain failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_requires_source_class_and_stable_name() {
        for class in ["Audio/Source", "Audio/Source/Virtual"] {
            let info = source_info(Some(class), Some("mic.usb"), Some("USB microphone")).unwrap();
            assert_eq!(info.description, "USB microphone");
            assert_eq!(info.name, "mic.usb");
            assert!(source_info(Some(class), Some("9"), None).is_none());
            assert!(source_info(Some(class), None, None).is_none());
        }
        for class in [
            None,
            Some("Audio/Sink"),
            Some("Stream/Input/Audio"),
            Some("Video/Source"),
        ] {
            assert!(source_info(class, Some("mic"), None).is_none());
        }
    }
    #[test]
    fn capture_respects_wrapped_offsets_and_empty_chunks() {
        let bytes = [1, 2, 3, 4, 5, 6];
        let mut chunk = SpaChunk {
            offset: 10,
            size: 5,
            ..Default::default()
        };
        assert_eq!(capture_bytes(&bytes, &chunk), [5, 6, 1, 2]);
        chunk.size = u32::MAX;
        assert_eq!(capture_bytes(&bytes, &chunk), [5, 6, 1, 2, 3, 4]);
        for flags in [1, 2] {
            chunk.flags = flags;
            assert_eq!(capture_bytes(&bytes, &chunk), [0; 6]);
        }
        assert!(capture_bytes(&[], &chunk).is_empty());
    }
    #[test]
    fn playback_distinguishes_underflow_from_drain() {
        let (tx, mut chunks) = Chunks::channel();
        let mut out = [255; 6];
        assert_eq!(fill(&mut chunks, &mut out), (6, false));
        assert_eq!(out, [0; 6]);
        tx.try_send(vec![1, 2]).unwrap();
        tx.try_send(vec![3, 4, 5, 6, 7, 8]).unwrap();
        drop(tx);
        assert_eq!(fill(&mut chunks, &mut out), (6, false));
        assert_eq!(out, [1, 2, 3, 4, 5, 6]);
        assert_eq!(fill(&mut chunks, &mut out), (2, true));
        assert_eq!(&out[..2], &[7, 8]);
    }
}
