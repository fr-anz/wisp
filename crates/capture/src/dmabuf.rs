//! Single-plane 32-bit video buffers. Call only while the PipeWire buffer
//! is dequeued and the producer has relinquished access to the backing store.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    ptr,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
}

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// An absent or implicit modifier permits a CPU mapping attempt. Explicit
/// tiled layouts must never be interpreted as scanlines.
pub fn is_linear_modifier(modifier: Option<u64>) -> bool {
    matches!(
        modifier,
        None | Some(DRM_FORMAT_MOD_LINEAR | DRM_FORMAT_MOD_INVALID)
    )
}

fn dimensions(width: u32, height: u32) -> Result<usize> {
    ensure!(
        (1..=8192).contains(&width) && (1..=8192).contains(&height),
        "invalid frame dimensions"
    );
    Ok((width * height * 4) as usize)
}
fn span(width: u32, height: u32, stride: u32, offset: u32) -> Result<usize> {
    dimensions(width, height)?;
    ensure!(stride >= width * 4, "short video stride");
    // Height is bounded above, so even a u32::MAX pitch fits this sum.
    Ok(usize::try_from(
        offset as u64 + (height - 1) as u64 * stride as u64 + (width * 4) as u64,
    )?)
}
fn swap_rb(bytes: &mut [u8]) {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}
pub fn pack_to_bgrx(
    src: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    format: PixelFormat,
) -> Result<Vec<u8>> {
    let end = span(width, height, stride, offset)?;
    ensure!(end <= src.len(), "truncated video buffer");
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for row in src[offset as usize..end].chunks(stride as usize) {
        out.extend_from_slice(&row[..(width * 4) as usize]);
    }
    if matches!(format, PixelFormat::Rgbx | PixelFormat::Rgba) {
        swap_rb(&mut out);
    }
    Ok(out)
}

struct Mapping {
    file: File,
    base: *mut libc::c_void,
    len: usize,
}
impl Mapping {
    fn new(fd: RawFd, len: usize) -> Result<Self> {
        ensure!(
            len > 0 && len <= isize::MAX as usize,
            "invalid mapping length"
        );
        // SAFETY: duplicate the caller's fd so metadata and mmap use the same file.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: F_DUPFD_CLOEXEC returned a new descriptor owned by this scope.
        let file = unsafe { File::from_raw_fd(dup) };
        ensure!(
            len as u64 <= file.metadata()?.len(),
            "mapping exceeds backing file"
        );
        // SAFETY: the file and range were checked, and the kernel picks the address.
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("map video buffer");
        }
        let map = Self { file, base, len };
        ensure!(!base.is_null(), "null video mapping");
        Ok(map)
    }
    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is live and read-only for this dequeued buffer.
        unsafe { std::slice::from_raw_parts(self.base.cast(), self.len) }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner of this exact mmap range.
        unsafe {
            libc::munmap(self.base, self.len);
        }
    }
}

pub fn read_memfd(
    fd: RawFd,
    map_size: usize,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    format: PixelFormat,
) -> Result<Vec<u8>> {
    let len = span(width, height, stride, offset)?;
    ensure!(len <= map_size, "video range exceeds map size");
    let map = Mapping::new(fd, len)?;
    pack_to_bgrx(map.bytes(), width, height, stride, offset, format)
}

struct CpuRead(RawFd);
impl CpuRead {
    fn sync(fd: RawFd, flags: u64) -> io::Result<()> {
        loop {
            // SAFETY: DMA_BUF_IOCTL_SYNC is _IOW('b', 0, struct dma_buf_sync)
            // whose sole field is a u64. The kernel copies it during this call.
            if unsafe { libc::ioctl(fd, 0x40086200, &flags) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                return Err(err);
            }
        }
    }
    fn begin(fd: RawFd) -> Result<Self> {
        Self::sync(fd, 1).context("DMA-BUF start CPU read")?;
        Ok(Self(fd))
    }
}
impl Drop for CpuRead {
    fn drop(&mut self) {
        let _ = Self::sync(self.0, 1 | 4);
    }
}

pub fn read_dmabuf_linear(
    fd: RawFd,
    map_size: usize,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    format: PixelFormat,
) -> Result<Vec<u8>> {
    let len = span(width, height, stride, offset)?;
    ensure!(len <= map_size, "DMA-BUF range exceeds map size");
    let map = Mapping::new(fd, len)?;
    let _access = CpuRead::begin(map.file.as_raw_fd())?;
    pack_to_bgrx(map.bytes(), width, height, stride, offset, format)
}

pub use egl::EglDmaBufImporter;

mod egl {
    use super::*;
    use libloading::Library;
    use std::ffi::{CStr, c_char, c_void};

    type Handle = *mut c_void;
    const NULL: Handle = ptr::null_mut();
    const NONE: i32 = 0x3038;
    const TEXTURE: u32 = 0x0de1;
    const FRAMEBUFFER: u32 = 0x8d40;
    const COLOR_ATTACHMENT: u32 = 0x8ce0;
    const COMPLETE: u32 = 0x8cd5;
    const RGBA: u32 = 0x1908;
    const UNSIGNED_BYTE: u32 = 0x1401;
    const LINUX_DMA_BUF: u32 = 0x3270;
    const WIDTH: i32 = 0x3057;
    const HEIGHT: i32 = 0x3056;

    // The table owns both DSOs for the entire lifetime of every entry point.
    // Core functions come from the corresponding SONAME, extensions via EGL.
    macro_rules! functions {
        ($($field:ident: $lib:ident.$name:ident ($($arg:ty),*) $(-> $out:ty)?;)*) => {
            struct Api {
                _egl: Library,
                _gles: Library,
                $($field: unsafe extern "C" fn($($arg),*) $(-> $out)?,)*
            }

            impl Api {
                fn load() -> Result<Self> {
                    // SAFETY: trusted system libraries implementing the EGL and GLES2
                    // ABIs. All signatures below follow egl.h, eglext.h and gl2.h.
                    unsafe {
                        let egl = Library::new("libEGL.so.1").context("EGL unavailable")?;
                        let gl = Library::new("libGLESv2.so.2").context("GLES2 unavailable")?;
                        type GetProc = unsafe extern "C" fn(*const c_char) -> Handle;
                        let get = *egl.get::<GetProc>(c"eglGetProcAddress")?;
                        macro_rules! load {
                            (egl, $n:ident, $t:ty) => { *egl.get::<$t>(stringify!($n))? };
                            (gl, $n:ident, $t:ty) => { *gl.get::<$t>(stringify!($n))? };
                            (ext, $n:ident, $t:ty) => {{
                                let p = get(concat!(stringify!($n), "\0").as_ptr().cast());
                                ensure!(!p.is_null(), concat!("missing EGL function ", stringify!($n)));
                                std::mem::transmute::<Handle, $t>(p)
                            }};
                        }
                        Ok(Self {
                            $($field: load!($lib, $name, unsafe extern "C" fn($($arg),*) $(-> $out)?),)*
                            _egl: egl,
                            _gles: gl,
                        })
                    }
                }
            }
        }
    }

    functions! {
        platform: ext.eglGetPlatformDisplayEXT(u32, Handle, *const i32) -> Handle;
        initialize: egl.eglInitialize(Handle, *mut i32, *mut i32) -> u32;
        query: egl.eglQueryString(Handle, i32) -> *const c_char;
        choose: egl.eglChooseConfig(Handle, *const i32, *mut Handle, i32, *mut i32) -> u32;
        bind_api: egl.eglBindAPI(u32) -> u32;
        context: egl.eglCreateContext(Handle, Handle, Handle, *const i32) -> Handle;
        surface: egl.eglCreatePbufferSurface(Handle, Handle, *const i32) -> Handle;
        current: egl.eglMakeCurrent(Handle, Handle, Handle, Handle) -> u32;
        destroy_surface: egl.eglDestroySurface(Handle, Handle) -> u32;
        destroy_context: egl.eglDestroyContext(Handle, Handle) -> u32;
        terminate: egl.eglTerminate(Handle) -> u32;
        image: ext.eglCreateImageKHR(Handle, Handle, u32, Handle, *const i32) -> Handle;
        destroy_image: ext.eglDestroyImageKHR(Handle, Handle) -> u32;
        target: ext.glEGLImageTargetTexture2DOES(u32, Handle);
        gen_texture: gl.glGenTextures(i32, *mut u32);
        bind_texture: gl.glBindTexture(u32, u32);
        delete_texture: gl.glDeleteTextures(i32, *const u32);
        gen_fbo: gl.glGenFramebuffers(i32, *mut u32);
        bind_fbo: gl.glBindFramebuffer(u32, u32);
        attach: gl.glFramebufferTexture2D(u32, u32, u32, u32, i32);
        status: gl.glCheckFramebufferStatus(u32) -> u32;
        delete_fbo: gl.glDeleteFramebuffers(i32, *const u32);
        read: gl.glReadPixels(i32, i32, i32, i32, u32, u32, Handle);
        error: gl.glGetError() -> u32;
        string: gl.glGetString(u32) -> *const c_char;
    }

    /// Use on a dedicated worker thread without another current EGL context.
    /// A failed import requires renegotiation to a CPU-readable buffer.
    pub struct EglDmaBufImporter {
        api: Api,
        display: Handle,
        context: Handle,
        surface: Handle,
    }
    impl Drop for EglDmaBufImporter {
        fn drop(&mut self) {
            // SAFETY: the display was initialized and each non-null object was
            // created on that display. This also covers partial initialization.
            unsafe {
                if !self.surface.is_null() {
                    (self.api.destroy_surface)(self.display, self.surface);
                }
                if !self.context.is_null() {
                    (self.api.destroy_context)(self.display, self.context);
                }
                (self.api.terminate)(self.display);
            }
        }
    }

    struct Import<'a> {
        owner: &'a EglDmaBufImporter,
        image: Handle,
        texture: u32,
        fbo: u32,
    }
    impl Drop for Import<'_> {
        fn drop(&mut self) {
            let api = &self.owner.api;
            // SAFETY: the owning context remains current until this guard exits.
            // GLES ignores zero names on early failures.
            unsafe {
                (api.delete_fbo)(1, &self.fbo);
                (api.delete_texture)(1, &self.texture);
                if !self.image.is_null() {
                    (api.destroy_image)(self.owner.display, self.image);
                }
                (api.current)(self.owner.display, NULL, NULL, NULL);
            }
        }
    }

    fn fourcc(format: PixelFormat) -> i32 {
        // DRM fourcc names describe register order on little-endian Linux.
        i32::from_le_bytes(*match format {
            PixelFormat::Bgrx => b"XR24",
            PixelFormat::Bgra => b"AR24",
            PixelFormat::Rgbx => b"XB24",
            PixelFormat::Rgba => b"AB24",
        })
    }

    fn attributes(
        fd: RawFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        format: PixelFormat,
        modifier: u64,
    ) -> Result<[i32; 17]> {
        dimensions(width, height)?;
        ensure!(fd >= 0 && stride >= width * 4, "invalid DMA-BUF plane");
        Ok([
            WIDTH,
            width as i32,
            HEIGHT,
            height as i32,
            0x3271,
            fourcc(format), // EGL_LINUX_DRM_FOURCC_EXT
            0x3272,
            fd,
            0x3273,
            offset.try_into()?,
            0x3274,
            stride.try_into()?,
            0x3443,
            modifier as i32,
            0x3444,
            (modifier >> 32) as i32,
            NONE,
        ])
    }

    impl EglDmaBufImporter {
        pub fn new() -> Result<Self> {
            let api = Api::load()?;
            // SAFETY: surfaceless Mesa takes a null native display and no
            // attributes. Output pointers below refer to live stack storage.
            unsafe {
                let display = (api.platform)(0x31dd, NULL, ptr::null());
                ensure!(
                    !display.is_null()
                        && (api.initialize)(display, ptr::null_mut(), ptr::null_mut()) != 0,
                    "surfaceless EGL display unavailable"
                );
                let mut owner = Self {
                    api,
                    display,
                    context: NULL,
                    surface: NULL,
                };
                let api = &owner.api;
                let ext = (api.query)(display, 0x3055);
                ensure!(!ext.is_null(), "EGL extension query failed");
                let extensions = CStr::from_ptr(ext).to_str()?;
                for required in [
                    "EGL_EXT_image_dma_buf_import",
                    "EGL_EXT_image_dma_buf_import_modifiers",
                ] {
                    ensure!(
                        extensions.split_ascii_whitespace().any(|s| s == required),
                        "missing {required}"
                    );
                }
                ensure!((api.bind_api)(0x30a0) != 0, "EGL cannot bind GLES");
                // EGL_SURFACE_TYPE=PBUFFER_BIT, EGL_RENDERABLE_TYPE=OPENGL_ES2_BIT.
                let attrs = [0x3033, 1, 0x3040, 4, NONE];
                let mut config = NULL;
                let mut count = 0;
                ensure!(
                    (api.choose)(display, attrs.as_ptr(), &mut config, 1, &mut count) != 0
                        && count == 1,
                    "no EGL GLES2 pbuffer config"
                );
                owner.context = (api.context)(display, config, NULL, [0x3098, 2, NONE].as_ptr());
                ensure!(!owner.context.is_null(), "GLES2 context creation failed");
                owner.surface =
                    (api.surface)(display, config, [WIDTH, 1, HEIGHT, 1, NONE].as_ptr());
                ensure!(!owner.surface.is_null(), "EGL pbuffer creation failed");
                Ok(owner)
            }
        }

        /// Read one explicit-modifier, single-plane DMA-BUF. The descriptor
        /// remains owned by the queued buffer's producer.
        pub fn read(
            &self,
            fd: RawFd,
            size: (u32, u32),
            stride: u32,
            offset: u32,
            format: PixelFormat,
            modifier: u64,
        ) -> Result<Vec<u8>> {
            let (width, height) = size;
            let attrs = attributes(fd, width, height, stride, offset, format, modifier)?;
            let api = &self.api;
            // SAFETY: all handles belong to this importer, the attributes are
            // terminated, and the output covers width*height RGBA bytes with
            // default pack alignment. No GL objects escape the current context.
            unsafe {
                ensure!(
                    (api.current)(self.display, self.surface, self.surface, self.context) != 0,
                    "cannot activate EGL context"
                );
                let mut guard = Import {
                    owner: self,
                    image: NULL,
                    texture: 0,
                    fbo: 0,
                };
                let ext = (api.string)(0x1f03);
                ensure!(
                    !ext.is_null()
                        && CStr::from_ptr(ext)
                            .to_str()?
                            .split_ascii_whitespace()
                            .any(|s| s == "GL_OES_EGL_image"),
                    "missing GL_OES_EGL_image"
                );
                guard.image = (api.image)(self.display, NULL, LINUX_DMA_BUF, NULL, attrs.as_ptr());
                ensure!(
                    !guard.image.is_null(),
                    "EGL rejected DMA-BUF format or modifier"
                );
                (api.gen_texture)(1, &mut guard.texture);
                (api.bind_texture)(TEXTURE, guard.texture);
                (api.target)(TEXTURE, guard.image);
                (api.gen_fbo)(1, &mut guard.fbo);
                (api.bind_fbo)(FRAMEBUFFER, guard.fbo);
                (api.attach)(FRAMEBUFFER, COLOR_ATTACHMENT, TEXTURE, guard.texture, 0);
                ensure!(
                    (api.error)() == 0 && guard.fbo != 0 && (api.status)(FRAMEBUFFER) == COMPLETE,
                    "DMA-BUF is not GLES2 framebuffer readable"
                );
                let mut pixels = vec![0; dimensions(width, height)?];
                (api.read)(
                    0,
                    0,
                    width as i32,
                    height as i32,
                    RGBA,
                    UNSIGNED_BYTE,
                    pixels.as_mut_ptr().cast(),
                );
                if (api.error)() != 0 {
                    crate::frame_slot::wipe(&mut pixels);
                    anyhow::bail!("GLES2 DMA-BUF pixel read failed");
                }
                swap_rb(&mut pixels);
                Ok(pixels)
            }
        }
    }

    #[test]
    fn plane_attributes_preserve_modifier_bits() {
        let attrs = attributes(8, 2, 1, 16, 7, PixelFormat::Rgbx, 0xabcd_ef01_9876_5432).unwrap();
        assert_eq!(attrs[5].to_le_bytes(), *b"XB24");
        assert_eq!((attrs[7], attrs[9], attrs[11]), (8, 7, 16));
        assert_eq!(
            (attrs[13] as u32, attrs[15] as u32),
            (0x98765432, 0xabcdef01)
        );
        assert!(attributes(8, 2, 1, 16, u32::MAX, PixelFormat::Bgra, 0).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const PADDED: &[u8] = &[
        99, 99, 1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16,
    ];
    #[test]
    fn skips_offset_padding_and_preserves_fourth_channel() {
        for format in [PixelFormat::Bgrx, PixelFormat::Bgra] {
            assert_eq!(
                pack_to_bgrx(PADDED, 2, 2, 11, 2, format).unwrap(),
                (1..=16).collect::<Vec<_>>()
            );
        }
        for format in [PixelFormat::Rgbx, PixelFormat::Rgba] {
            assert_eq!(
                pack_to_bgrx(PADDED, 2, 2, 11, 2, format).unwrap(),
                [3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12, 15, 14, 13, 16]
            );
        }
    }
    #[test]
    fn bounds_checked_before_allocation() {
        for (w, h, stride, offset) in [
            (0, 1, 4, 0),
            (1, 0, 4, 0),
            (8193, 1, 32772, 0),
            (1, 8193, 4, 0),
            (2, 2, 7, 0),
            (2, 2, 11, 3),
            (1, 8192, u32::MAX, u32::MAX),
            (u32::MAX, u32::MAX, 0, 0),
        ] {
            assert!(pack_to_bgrx(PADDED, w, h, stride, offset, PixelFormat::Bgrx).is_err());
        }
        assert!(pack_to_bgrx(&[0; 4], 1, 1, u32::MAX, 0, PixelFormat::Bgrx).is_ok());
    }
    #[test]
    fn real_memfd_and_rejected_dma_sync() {
        // SAFETY: NUL-terminated name, no ownership transfer except on success.
        let fd = unsafe { libc::memfd_create(c"wisp-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: memfd_create returned an owned fd.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(PADDED).unwrap();
        let format = PixelFormat::Rgba;
        assert_eq!(
            read_memfd(fd, PADDED.len(), 2, 2, 11, 2, format).unwrap(),
            pack_to_bgrx(PADDED, 2, 2, 11, 2, format).unwrap()
        );
        assert!(read_memfd(fd, 20, 2, 2, 11, 2, format).is_err());
        assert!(read_memfd(fd, 22, 2, 2, 11, 3, format).is_err());
        assert!(read_memfd(-1, 21, 2, 2, 11, 2, format).is_err());
        assert!(read_dmabuf_linear(fd, 21, 2, 2, 11, 2, format).is_err());
        assert_eq!(file.metadata().unwrap().len(), 21);
    }
    #[test]
    fn modifiers() {
        for modifier in [None, Some(0), Some(DRM_FORMAT_MOD_INVALID)] {
            assert!(is_linear_modifier(modifier));
        }
        for modifier in [1, 0x0100_0000_0000_0001, u64::MAX] {
            assert!(!is_linear_modifier(Some(modifier)));
        }
    }
}
