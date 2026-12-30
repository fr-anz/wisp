//! Process-wide PipeWire ABI. Opaque handles are borrowed C pointers. The table
//! and library outlive all streams, including those owned by capture workers.
use anyhow::{Result, anyhow};
use libloading::Library;
use std::{
    ffi::{c_char, c_void},
    ptr::null_mut,
    sync::OnceLock,
};

pub type Handle = *mut c_void;
type Str = *const c_char;
pub type PwDirection = u32;
pub type PwStreamFlags = u32;
pub type PwStreamState = i32;
pub const PW_ID_ANY: u32 = u32::MAX;
pub const PW_DIRECTION_INPUT: PwDirection = 0;
pub const PW_DIRECTION_OUTPUT: PwDirection = 1;
pub const PW_STREAM_FLAG_AUTOCONNECT: PwStreamFlags = 1;
pub const PW_STREAM_FLAG_MAP_BUFFERS: PwStreamFlags = 4;
pub const PW_STREAM_FLAG_DONT_RECONNECT: PwStreamFlags = 128;
pub const PW_STREAM_STATE_ERROR: PwStreamState = -1;
pub const PW_STREAM_STATE_UNCONNECTED: PwStreamState = 0;
pub const PW_STREAM_STATE_CONNECTING: PwStreamState = 1;
pub const PW_STREAM_STATE_PAUSED: PwStreamState = 2;
pub const PW_STREAM_STATE_STREAMING: PwStreamState = 3;
pub const PW_VERSION_STREAM_EVENTS: u32 = 2;
pub const PW_VERSION_REGISTRY: u32 = 3;
// Version 0 omits the newer bound_props tail and works on 0.3.48.
pub const PW_VERSION_CORE_EVENTS: u32 = 0;
pub const PW_VERSION_PROXY_EVENTS: u32 = 0;
pub const PW_VERSION_REGISTRY_EVENTS: u32 = 0;

type Notify = Option<unsafe extern "C" fn(Handle)>;
type IdEvent = Option<unsafe extern "C" fn(Handle, u32)>;
type BufferEvent = Option<unsafe extern "C" fn(Handle, *mut PwBuffer)>;
#[repr(C)]
#[derive(Default)]
pub struct SpaList {
    pub next: *mut SpaList,
    pub prev: *mut SpaList,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaCallbacks {
    pub funcs: *const c_void,
    pub data: Handle,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaInterface {
    pub type_: Str,
    pub version: u32,
    pub cb: SpaCallbacks,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaHook {
    pub link: SpaList,
    pub cb: SpaCallbacks,
    pub removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    pub priv_: Handle,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaDict {
    pub flags: u32,
    pub n_items: u32,
    pub items: *const SpaDictItem,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaDictItem {
    pub key: Str,
    pub value: Str,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaPod {
    pub size: u32,
    pub type_: u32,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaBuffer {
    pub n_metas: u32,
    pub n_datas: u32,
    pub metas: *mut SpaMeta,
    pub datas: *mut SpaData,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaData {
    pub type_: u32,
    pub flags: u32,
    pub fd: i64,
    pub mapoffset: u32,
    pub maxsize: u32,
    pub data: Handle,
    pub chunk: *mut SpaChunk,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaChunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaMeta {
    pub type_: u32,
    pub size: u32,
    pub data: Handle,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaMetaHeader {
    pub flags: u32,
    pub offset: u32,
    pub pts: i64,
    pub dts_offset: i64,
    pub seq: u64,
}
#[repr(C)]
#[derive(Default)]
pub struct SpaMetaVideoCrop {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}
/// Current PipeWire layout. PipeWire 0.3.48 ends at `size`. Use raw
/// field projections for this prefix. Only access `requested` and `time`
/// or form a full reference when the local library provides those fields.
#[repr(C)]
#[derive(Default)]
pub struct PwBuffer {
    pub buffer: *mut SpaBuffer,
    pub user_data: Handle,
    pub size: u64,
    pub requested: u64,
    pub time: u64,
}
#[repr(C)]
#[derive(Default)]
pub struct PwStreamEvents {
    pub version: u32,
    pub destroy: Notify,
    pub state_changed: Option<unsafe extern "C" fn(Handle, PwStreamState, PwStreamState, Str)>,
    pub control_info: Option<unsafe extern "C" fn(Handle, u32, *const c_void)>,
    pub io_changed: Option<unsafe extern "C" fn(Handle, u32, Handle, u32)>,
    pub param_changed: Option<unsafe extern "C" fn(Handle, u32, *const SpaPod)>,
    pub add_buffer: BufferEvent,
    pub remove_buffer: BufferEvent,
    pub process: Notify,
    pub drained: Notify,
    pub command: Option<unsafe extern "C" fn(Handle, *const c_void)>,
    pub trigger_done: Notify,
}
#[repr(C)]
#[derive(Default)]
pub struct PwCoreEvents {
    pub version: u32,
    pub info: Option<unsafe extern "C" fn(Handle, *const c_void)>,
    pub done: Option<unsafe extern "C" fn(Handle, u32, i32)>,
    pub ping: Option<unsafe extern "C" fn(Handle, u32, i32)>,
    pub error: Option<unsafe extern "C" fn(Handle, u32, i32, i32, Str)>,
    pub remove_id: IdEvent,
    pub bound_id: Option<unsafe extern "C" fn(Handle, u32, u32)>,
    pub add_mem: Option<unsafe extern "C" fn(Handle, u32, u32, i32, u32)>,
    pub remove_mem: IdEvent,
    pub bound_props: Option<unsafe extern "C" fn(Handle, u32, u32, *const SpaDict)>,
}
#[repr(C)]
#[derive(Default)]
pub struct PwRegistryEvents {
    pub version: u32,
    pub global: Option<unsafe extern "C" fn(Handle, u32, u32, Str, u32, *const SpaDict)>,
    pub global_remove: IdEvent,
}
#[repr(C)]
#[derive(Default)]
pub struct PwProxyEvents {
    pub version: u32,
    pub destroy: Notify,
    pub bound: IdEvent,
    pub removed: Notify,
    pub done: Option<unsafe extern "C" fn(Handle, i32)>,
    pub error: Option<unsafe extern "C" fn(Handle, i32, i32, Str)>,
    pub bound_props: Option<unsafe extern "C" fn(Handle, u32, *const SpaDict)>,
}

// Only the method table prefixes used by the inline C helpers.
#[repr(C)]
struct CoreMethods {
    version: u32,
    add_listener: unsafe extern "C" fn(Handle, *mut SpaHook, *const PwCoreEvents, Handle) -> i32,
    hello: unsafe extern "C" fn(Handle, u32) -> i32,
    sync: unsafe extern "C" fn(Handle, u32, i32) -> i32,
    pong: unsafe extern "C" fn(Handle, u32, i32) -> i32,
    error: unsafe extern "C" fn(Handle, u32, i32, i32, Str) -> i32,
    get_registry: unsafe extern "C" fn(Handle, u32, usize) -> Handle,
}
#[repr(C)]
struct RegistryMethods {
    version: u32,
    add_listener:
        unsafe extern "C" fn(Handle, *mut SpaHook, *const PwRegistryEvents, Handle) -> i32,
}

macro_rules! dispatch {
    ($name:ident,$table:ident,$method:ident,($($arg:ident:$ty:ty),*) -> $ret:ty) => {
        /// # Safety
        /// Pass a live PipeWire interface of the indicated type and valid C arguments.
        /// Hooks, callback data and event tables must outlive their registration.
        pub unsafe fn $name(object:Handle,$($arg:$ty),*) -> $ret {
            unsafe {
                let cb=&(*object.cast::<SpaInterface>()).cb;
                ((*cb.funcs.cast::<$table>()).$method)(cb.data,$($arg),*)
            }
        }
    }
}
dispatch!(pw_core_add_listener,CoreMethods,add_listener,(hook:*mut SpaHook,events:*const PwCoreEvents,data:Handle)->i32);
dispatch!(pw_core_sync,CoreMethods,sync,(id:u32,seq:i32)->i32);
dispatch!(pw_core_get_registry,CoreMethods,get_registry,(version:u32,size:usize)->Handle);
dispatch!(pw_registry_add_listener,RegistryMethods,add_listener,(hook:*mut SpaHook,events:*const PwRegistryEvents,data:Handle)->i32);

const SONAME: &str = "libpipewire-0.3.so.0";
macro_rules! symbols {
    ($($name:ident: ($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub struct PipeWireApi {
            $(pub $name:unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            pub pw_properties_new:unsafe extern "C" fn(Str,...)->Handle,
            _library:Library,
        }
        impl PipeWireApi {
            fn load()->Result<Self>{
                // SAFETY: only resolve the stable C ABI, retaining the library.
                unsafe {
                    let lib=Library::new(SONAME)?;
                    let table=Self{
                        $($name:*lib.get(concat!(stringify!($name),"\0").as_bytes())?,)*
                        pw_properties_new:*lib.get(b"pw_properties_new\0")?,
                        _library:lib,
                    };
                    (table.pw_init)(null_mut(),null_mut());
                    Ok(table)
                }
            }
        }
    }
}
symbols! {
    pw_init: (*mut i32, *mut *mut *mut c_char);
    pw_thread_loop_new: (Str, *const SpaDict) -> Handle;
    pw_thread_loop_destroy: (Handle);
    pw_thread_loop_start: (Handle) -> i32;
    pw_thread_loop_stop: (Handle);
    pw_thread_loop_lock: (Handle);
    pw_thread_loop_unlock: (Handle);
    pw_thread_loop_wait: (Handle);
    pw_thread_loop_signal: (Handle, bool);
    pw_thread_loop_get_loop: (Handle) -> Handle;
    pw_context_new: (Handle, Handle, usize) -> Handle;
    pw_context_destroy: (Handle);
    pw_context_connect: (Handle, Handle, usize) -> Handle;
    pw_context_connect_fd: (Handle, i32, Handle, usize) -> Handle;
    pw_core_disconnect: (Handle) -> i32;
    pw_properties_free: (Handle);
    pw_properties_set: (Handle, Str, Str) -> i32;
    pw_stream_new: (Handle, Str, Handle) -> Handle;
    pw_stream_new_simple: (Handle, Str, Handle, *const PwStreamEvents, Handle) -> Handle;
    pw_stream_destroy: (Handle);
    pw_stream_add_listener: (Handle, *mut SpaHook, *const PwStreamEvents, Handle);
    pw_stream_connect: (Handle, PwDirection, u32, PwStreamFlags, *mut *const SpaPod, u32) -> i32;
    pw_stream_disconnect: (Handle) -> i32;
    pw_stream_dequeue_buffer: (Handle) -> *mut PwBuffer;
    pw_stream_queue_buffer: (Handle, *mut PwBuffer) -> i32;
    pw_stream_update_params: (Handle, *mut *const SpaPod, u32) -> i32;
    pw_stream_get_state: (Handle, *mut Str) -> PwStreamState;
    pw_stream_flush: (Handle, bool) -> i32;
    pw_proxy_add_listener: (Handle, *mut SpaHook, *const PwProxyEvents, Handle);
    pw_proxy_destroy: (Handle);
}
pub fn api() -> Result<&'static PipeWireApi> {
    static API: OnceLock<Result<PipeWireApi, String>> = OnceLock::new();
    API.get_or_init(|| PipeWireApi::load().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_installed_library() {
        if let Ok(_library) = unsafe { Library::new(SONAME) } {
            assert!(std::ptr::eq(api().unwrap(), api().unwrap()));
        }
    }
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn header_layouts() {
        use std::mem::{align_of, offset_of, size_of};
        macro_rules! check {($t:ty,$size:expr,$align:expr,$($field:ident=$off:expr),+) => {
            assert_eq!((size_of::<$t>(),align_of::<$t>()),($size,$align),stringify!($t));
            $(assert_eq!(offset_of!($t,$field),$off,stringify!($field));)+
        }}
        check!(SpaList, 16, 8, prev = 8);
        check!(SpaCallbacks, 16, 8, data = 8);
        check!(SpaInterface, 32, 8, cb = 16);
        check!(SpaHook, 48, 8, cb = 16, removed = 32, priv_ = 40);
        check!(SpaDict, 16, 8, items = 8);
        check!(SpaDictItem, 16, 8, value = 8);
        check!(SpaPod, 8, 4, type_ = 4);
        check!(SpaBuffer, 24, 8, metas = 8, datas = 16);
        check!(
            SpaData,
            40,
            8,
            fd = 8,
            mapoffset = 16,
            maxsize = 20,
            data = 24,
            chunk = 32
        );
        check!(SpaChunk, 16, 4, stride = 8, flags = 12);
        check!(SpaMeta, 16, 8, data = 8);
        check!(SpaMetaHeader, 32, 8, pts = 8, dts_offset = 16, seq = 24);
        check!(SpaMetaVideoCrop, 16, 4, width = 8, height = 12);
        check!(PwBuffer, 40, 8, size = 16, requested = 24, time = 32);
        check!(
            PwStreamEvents,
            96,
            8,
            state_changed = 16,
            param_changed = 40,
            process = 64,
            drained = 72,
            trigger_done = 88
        );
        check!(PwCoreEvents, 80, 8, done = 16, error = 32, bound_props = 72);
        check!(PwRegistryEvents, 24, 8, global = 8, global_remove = 16);
        check!(PwProxyEvents, 56, 8, bound_props = 48);
        check!(
            CoreMethods,
            56,
            8,
            add_listener = 8,
            sync = 24,
            get_registry = 48
        );
        check!(RegistryMethods, 16, 8, add_listener = 8);
    }
}
