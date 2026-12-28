//! A portal remote has its own core and loop. Without RT_PROCESS all callbacks
//! run serially on this loop, so no borrowed SPA data ever crosses threads.
use crate::{
    dmabuf::{self, EglDmaBufImporter, PixelFormat},
    frame_slot::{FrameSlot, monotonic_now_ns},
    portal_dbus::{PortalStreamInfo, matches_pipewire_serial},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{CStr, CString, c_char},
    os::fd::{IntoRawFd, OwnedFd},
    ptr::{null, null_mut},
    sync::Arc,
};
use tokio::sync::oneshot;
use wisp_audio::{pipewire_dl::*, spa::*};

struct Capture {
    api: &'static PipeWireApi,
    stream: Handle,
    target: PortalStreamInfo,
    slot: Arc<FrameSlot>,
    format: Option<(VideoFormatInfo, u64)>,
    egl: Option<EglDmaBufImporter>,
    failure: Option<oneshot::Sender<String>>,
}

impl Capture {
    fn fail(&mut self, reason: impl ToString) {
        self.format = None;
        self.slot.invalidate();
        if let Some(tx) = self.failure.take() {
            let _ = tx.send(reason.to_string());
        }
    }

    unsafe fn negotiate(&mut self, param: *const SpaPod) -> Result<Option<PodBuilder>> {
        let generation = self.slot.invalidate();
        self.format = None;
        if param.is_null() || self.failure.is_none() {
            return Ok(None);
        }
        // SAFETY: the format POD is borrowed for the duration of param_changed.
        let info = unsafe { PodReader::from_ptr(param)? }.video_format()?;
        ensure!(
            info.width <= 8192 && info.height <= 8192,
            "oversized video format"
        );
        self.format = Some((info, generation));
        let stride = info.width * 4;
        Ok(Some(PodBuilder::buffers(
            4,
            stride * info.height,
            stride,
            16,
        )))
    }

    unsafe fn consume(&mut self, buffer: *mut SpaBuffer) -> Result<()> {
        let Some((info, generation)) = self.format else {
            return Ok(());
        };
        let arrived = monotonic_now_ns();
        // SAFETY: the producer relinquishes this buffer until queue_buffer.
        let buffer = unsafe { buffer.as_ref() }.context("missing SPA buffer")?;
        ensure!(buffer.n_datas == 1, "expected one packed video plane");
        let data = unsafe { buffer.datas.as_ref() }.context("missing video plane")?;
        let chunk = unsafe { data.chunk.as_ref() }.context("missing video chunk")?;
        ensure!(chunk.flags & 3 == 0, "corrupt or empty video chunk");
        if chunk.size == 0 && data.type_ != SPA_DATA_DMA_BUF {
            // Metadata-only update, e.g. cursor motion.
            return Ok(());
        }
        let (w, h) = (info.width, info.height);
        let format = match info.format {
            SpaVideoFormat::BGRx => PixelFormat::Bgrx,
            SpaVideoFormat::BGRA => PixelFormat::Bgra,
            SpaVideoFormat::RGBx => PixelFormat::Rgbx,
            SpaVideoFormat::RGBA => PixelFormat::Rgba,
        };
        let stride = match chunk.stride {
            0 => w * 4,
            n => u32::try_from(n).context("negative video stride")?,
        };
        let offset = if data.maxsize == 0 {
            chunk.offset
        } else {
            chunk.offset % data.maxsize
        };
        let end = u64::from(offset) + u64::from(chunk.size);
        let available = end.min(u64::from(data.maxsize));
        let file_offset = data
            .mapoffset
            .checked_add(offset)
            .context("video offset overflow")?;
        let map_len = usize::try_from(u64::from(data.mapoffset) + available)?;
        let pixels = match data.type_ {
            SPA_DATA_MEM_PTR => {
                ensure!(
                    !data.data.is_null() && available <= isize::MAX as u64,
                    "invalid video pointer"
                );
                // SAFETY: MemPtr provides maxsize bytes, bounded above by the valid chunk.
                let bytes =
                    unsafe { std::slice::from_raw_parts(data.data.cast(), available as usize) };
                dmabuf::pack_to_bgrx(bytes, w, h, stride, offset, format)?
            }
            SPA_DATA_MEM_FD => dmabuf::read_memfd(
                data.fd.try_into()?,
                map_len,
                w,
                h,
                stride,
                file_offset,
                format,
            )?,
            SPA_DATA_DMA_BUF if dmabuf::is_linear_modifier(info.modifier) => {
                // Some DMA-BUF producers omit the size. The mapper also verifies
                // the actual file extent before touching any pixels.
                let bound = if data.maxsize == 0 {
                    usize::MAX
                } else {
                    usize::try_from(u64::from(data.mapoffset) + u64::from(data.maxsize))?
                };
                dmabuf::read_dmabuf_linear(
                    data.fd.try_into()?,
                    bound,
                    w,
                    h,
                    stride,
                    file_offset,
                    format,
                )?
            }
            SPA_DATA_DMA_BUF => {
                if self.egl.is_none() {
                    self.egl = Some(
                        EglDmaBufImporter::new().context("tiled DMA-BUF requires EGL import")?,
                    );
                }
                self.egl
                    .as_ref()
                    .unwrap()
                    .read(
                        data.fd.try_into()?,
                        (w, h),
                        stride,
                        file_offset,
                        format,
                        info.modifier.context("missing modifier")?,
                    )
                    .context("cannot import tiled DMA-BUF with EGL")?
            }
            _ => bail!("unsupported video memory type"),
        };
        self.slot.publish(generation, w, h, pixels, arrived)?;
        Ok(())
    }
}

// SAFETY for the callbacks below: the boxed Capture and listener storage live
// through stream destruction. Never retain a mutable borrow across a PW call
// that could dispatch another callback synchronously.
unsafe extern "C" fn param_changed(data: Handle, id: u32, param: *const SpaPod) {
    if id != SPA_PARAM_FORMAT {
        return;
    }
    unsafe {
        let state = &mut *data.cast::<Capture>();
        match state.negotiate(param) {
            Ok(Some(buffers)) => {
                let mut pod = buffers.as_ptr();
                if (state.api.pw_stream_update_params)(state.stream, &mut pod, 1) < 0 {
                    (*data.cast::<Capture>()).fail("PipeWire rejected video buffers");
                }
            }
            Err(e) => state.fail(e),
            Ok(None) => {}
        }
    }
}

unsafe extern "C" fn process(data: Handle) {
    unsafe {
        let state = data.cast::<Capture>();
        let (api, stream) = ((*state).api, (*state).stream);
        let buf = (api.pw_stream_dequeue_buffer)(stream);
        if buf.is_null() {
            return;
        }
        // Access only the 0.3.48 prefix. No early returns while dequeued.
        let result = (*state).consume((*buf).buffer);
        let queued = (api.pw_stream_queue_buffer)(stream, buf);
        if let Err(e) = result {
            (*state).fail(format!("{e:#}"));
        } else if queued < 0 {
            (*state).fail("cannot return PipeWire video buffer");
        }
    }
}

unsafe extern "C" fn state_changed(data: Handle, old: i32, new: i32, _: *const c_char) {
    let state = unsafe { &mut *data.cast::<Capture>() };
    if new == PW_STREAM_STATE_ERROR || new == PW_STREAM_STATE_UNCONNECTED {
        state.fail("PipeWire video stream disconnected");
    } else if old == PW_STREAM_STATE_STREAMING && new == PW_STREAM_STATE_PAUSED {
        let generation = state.slot.invalidate();
        if let Some((_, current)) = &mut state.format {
            *current = generation;
        }
    }
}

unsafe extern "C" fn core_error(data: Handle, id: u32, _: i32, _: i32, _: *const c_char) {
    if id == 0 {
        unsafe { (*data.cast::<Capture>()).fail("PipeWire remote disconnected") };
    }
}

unsafe extern "C" fn global(
    data: Handle,
    id: u32,
    _: u32,
    _: *const c_char,
    _: u32,
    props: *const SpaDict,
) {
    let state = unsafe { &mut *data.cast::<Capture>() };
    if id != state.target.node_id || state.target.pipewire_serial.is_none() {
        return;
    }
    // Registry strings and the dictionary are borrowed only during this event.
    if let Some(dict) = unsafe { props.as_ref() }
        && !dict.items.is_null()
    {
        for i in 0..dict.n_items {
            let item = unsafe { &*dict.items.add(i as usize) };
            if !item.key.is_null() && unsafe { CStr::from_ptr(item.key) } == c"object.serial" {
                let actual = (!item.value.is_null())
                    .then(|| unsafe { CStr::from_ptr(item.value) })
                    .and_then(|v| v.to_str().ok()?.parse().ok());
                if !matches_pipewire_serial(state.target.pipewire_serial, actual) {
                    state.fail("PipeWire node serial differs from portal grant");
                }
                return;
            }
        }
    }
}

unsafe extern "C" fn removed(data: Handle, id: u32) {
    let state = unsafe { &mut *data.cast::<Capture>() };
    if id == state.target.node_id {
        state.fail("portal video node removed");
    }
}

#[derive(Default)]
struct Listeners {
    stream: SpaHook,
    core: SpaHook,
    registry: SpaHook,
    stream_events: PwStreamEvents,
    core_events: PwCoreEvents,
    registry_events: PwRegistryEvents,
}

pub(crate) struct PipeWireVideoStream {
    api: &'static PipeWireApi,
    thread: Handle,
    running: bool,
    context: Handle,
    core: Handle,
    registry: Handle,
    stream: Handle,
    listeners: Box<Listeners>,
    capture: Box<Capture>,
}

impl PipeWireVideoStream {
    pub fn start(
        fd: OwnedFd,
        target: PortalStreamInfo,
        slot: Arc<FrameSlot>,
        failure: oneshot::Sender<String>,
    ) -> Result<Self> {
        let api = api()?;
        // SAFETY: build everything before starting the loop. Each successful
        // allocation is immediately owned by the partial-construction guard.
        unsafe {
            let thread = (api.pw_thread_loop_new)(c"wisp-video".as_ptr(), null());
            ensure!(!thread.is_null(), "cannot create PipeWire loop");
            let mut s = Self {
                api,
                thread,
                running: false,
                context: null_mut(),
                core: null_mut(),
                registry: null_mut(),
                stream: null_mut(),
                listeners: Box::default(),
                capture: Box::new(Capture {
                    api,
                    stream: null_mut(),
                    target,
                    slot,
                    format: None,
                    egl: None,
                    failure: Some(failure),
                }),
            };
            s.context = (api.pw_context_new)((api.pw_thread_loop_get_loop)(thread), null_mut(), 0);
            ensure!(!s.context.is_null(), "cannot create PipeWire context");
            // connect_fd consumes the socket even on error.
            s.core = (api.pw_context_connect_fd)(s.context, fd.into_raw_fd(), null_mut(), 0);
            ensure!(
                !s.core.is_null(),
                "cannot connect to portal PipeWire remote"
            );
            let data = (&raw mut *s.capture).cast();
            let l = &mut *s.listeners;
            l.core_events.version = PW_VERSION_CORE_EVENTS;
            l.core_events.error = Some(core_error);
            ensure!(
                pw_core_add_listener(s.core, &mut l.core, &l.core_events, data) >= 0,
                "cannot observe PipeWire core"
            );
            s.registry = pw_core_get_registry(s.core, PW_VERSION_REGISTRY, 0);
            ensure!(!s.registry.is_null(), "cannot get PipeWire registry");
            l.registry_events.version = PW_VERSION_REGISTRY_EVENTS;
            l.registry_events.global = Some(global);
            l.registry_events.global_remove = Some(removed);
            ensure!(
                pw_registry_add_listener(s.registry, &mut l.registry, &l.registry_events, data)
                    >= 0,
                "cannot observe PipeWire registry"
            );

            let serial = target
                .pipewire_serial
                .map(|n| CString::new(n.to_string()))
                .transpose()?;
            let props = (api.pw_properties_new)(
                c"media.type".as_ptr(),
                c"Video".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                c"Screen".as_ptr(),
                null::<c_char>(),
            );
            ensure!(!props.is_null(), "cannot create video properties");
            let id = if let Some(serial) = serial {
                if (api.pw_properties_set)(props, c"target.object".as_ptr(), serial.as_ptr()) < 0 {
                    (api.pw_properties_free)(props);
                    bail!("cannot select PipeWire serial");
                }
                PW_ID_ANY
            } else {
                target.node_id
            };
            s.stream = (api.pw_stream_new)(s.core, c"Wisp Screen".as_ptr(), props);
            ensure!(!s.stream.is_null(), "cannot create PipeWire stream");
            (*data.cast::<Capture>()).stream = s.stream;
            l.stream_events.version = PW_VERSION_STREAM_EVENTS;
            l.stream_events.param_changed = Some(param_changed);
            l.stream_events.process = Some(process);
            l.stream_events.state_changed = Some(state_changed);
            (api.pw_stream_add_listener)(s.stream, &mut l.stream, &l.stream_events, data);
            let linear = PodBuilder::video_format(Some(dmabuf::DRM_FORMAT_MOD_LINEAR));
            let plain = PodBuilder::video_format(None);
            let mut params = [linear.as_ptr(), plain.as_ptr()];
            ensure!(
                (api.pw_stream_connect)(
                    s.stream,
                    PW_DIRECTION_INPUT,
                    id,
                    PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_DONT_RECONNECT,
                    params.as_mut_ptr(),
                    params.len() as u32
                ) >= 0,
                "cannot connect PipeWire video stream"
            );
            ensure!(
                (api.pw_thread_loop_start)(thread) >= 0,
                "cannot start video loop"
            );
            s.running = true;
            Ok(s)
        }
    }
}

impl Drop for PipeWireVideoStream {
    fn drop(&mut self) {
        // SAFETY: join the callback thread before accessing or freeing its
        // resources. Listener storage stays live through synchronous teardown.
        unsafe {
            let api = self.api;
            if self.running {
                (api.pw_thread_loop_stop)(self.thread);
            }
            if !self.stream.is_null() {
                (api.pw_stream_disconnect)(self.stream);
                (api.pw_stream_destroy)(self.stream);
            }
            if !self.registry.is_null() {
                (api.pw_proxy_destroy)(self.registry);
            }
            if !self.core.is_null() {
                (api.pw_core_disconnect)(self.core);
            }
            if !self.context.is_null() {
                (api.pw_context_destroy)(self.context);
            }
            (api.pw_thread_loop_destroy)(self.thread);
        }
    }
}
