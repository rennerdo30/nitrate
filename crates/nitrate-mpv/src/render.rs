//! mpv's render API: mpv draws each video frame into a target the application
//! owns, on the application's own graphics device. Two backends: Direct3D 11
//! (`render_d3d11.h`, Windows) and OpenGL (`render_gl.h`, macOS and Linux).

use crate::client::{self, Error, Mpv};
use crate::ffi;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::Arc;

type Callback = Box<dyn Fn() + Send + Sync>;

/// A render context. Use it from one thread at a time (the render thread).
pub struct RenderContext {
    mpv: Arc<client::Inner>,
    ctx: *mut ffi::RenderContext,
    update: Option<Box<Callback>>,
}

// SAFETY: render.h allows the mpv_render_* functions on any thread as long as
// only one runs at a time; `&mut self` on every call enforces that.
unsafe impl Send for RenderContext {}

unsafe extern "C" fn update_trampoline(data: *mut c_void) {
    // SAFETY: `data` is the boxed callback owned by the RenderContext, which
    // unregisters it before dropping it.
    let callback = unsafe { &*(data as *const Callback) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
}

/// The window system connection mpv needs for zero-copy VA-API decoding.
#[derive(Debug, Clone, Copy)]
pub enum NativeDisplay {
    None,
    /// An Xlib `Display*`.
    X11(*mut c_void),
    /// A `wl_display*`.
    Wayland(*mut c_void),
}

type GetProc<'a> = &'a dyn Fn(&CStr) -> *const c_void;

unsafe extern "C" fn get_proc_trampoline(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: `ctx` points at the `GetProc` that `new_gl` keeps alive for the
    // whole call, and libmpv passes a NUL-terminated name.
    let (get, name) = unsafe { (&*(ctx as *const GetProc<'_>), CStr::from_ptr(name)) };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| get(name))).unwrap_or(std::ptr::null()).cast_mut()
}

impl RenderContext {
    /// Creates an OpenGL render context on the context current on this thread.
    ///
    /// # Safety
    /// An OpenGL context must be current, `get_proc` must return its function
    /// pointers, and `display` must stay valid as long as the result. Every
    /// later call, and the drop, needs the same context current.
    pub unsafe fn new_gl(mpv: &Mpv, get_proc: GetProc<'_>, display: NativeDisplay) -> Result<Self, Error> {
        // mpv only calls this while the render context is created.
        let mut init = ffi::OpenGlInitParams {
            get_proc_address: get_proc_trampoline,
            get_proc_address_ctx: (&raw const get_proc).cast_mut().cast(),
        };
        let (display_kind, display_ptr) = match display {
            NativeDisplay::X11(d) => (ffi::RENDER_PARAM_X11_DISPLAY, d),
            NativeDisplay::Wayland(d) => (ffi::RENDER_PARAM_WL_DISPLAY, d),
            NativeDisplay::None => (ffi::RENDER_PARAM_INVALID, std::ptr::null_mut()),
        };
        let mut params = [
            ffi::RenderParam { kind: ffi::RENDER_PARAM_API_TYPE, data: c"opengl".as_ptr().cast_mut().cast() },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_OPENGL_INIT_PARAMS, data: (&raw mut init).cast() },
            ffi::RenderParam { kind: display_kind, data: display_ptr },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        // SAFETY: params are valid for the call; the caller guarantees the context.
        unsafe { Self::create(mpv, &mut params) }
    }

    /// # Safety
    /// `params` must be a terminated list that is valid for one of the APIs.
    unsafe fn create(mpv: &Mpv, params: &mut [ffi::RenderParam]) -> Result<Self, Error> {
        let lib = &mpv.inner.lib;
        let mut ctx = std::ptr::null_mut();
        // SAFETY: guaranteed by the caller.
        let code = unsafe { (lib.api.render_context_create)(&mut ctx, mpv.inner.handle, params.as_mut_ptr()) };
        if code < 0 || ctx.is_null() {
            return Err(client::error(lib, code));
        }
        Ok(Self { mpv: mpv.inner.clone(), ctx, update: None })
    }

    /// Creates a D3D11 render context on `device` (an `ID3D11Device*`).
    ///
    /// # Safety
    /// `device` must be a valid `ID3D11Device` created without
    /// `D3D11_CREATE_DEVICE_SINGLETHREADED` (needed for d3d11va decoding).
    pub unsafe fn new_d3d11(mpv: &Mpv, device: *mut c_void) -> Result<Self, Error> {
        let mut init = ffi::D3d11InitParams { device };
        let api_type = c"d3d11";
        let mut params = [
            ffi::RenderParam { kind: ffi::RENDER_PARAM_API_TYPE, data: api_type.as_ptr().cast_mut().cast() },
            ffi::RenderParam {
                kind: ffi::RENDER_PARAM_D3D11_INIT_PARAMS,
                data: (&mut init as *mut ffi::D3d11InitParams).cast(),
            },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        // SAFETY: params are valid for the call; libmpv references the device.
        unsafe { Self::create(mpv, &mut params) }
    }

    /// Calls `callback` (on an mpv thread) when a new frame may be ready or a
    /// redraw is needed. It must only signal the render thread.
    pub fn set_update_callback(&mut self, callback: impl Fn() + Send + Sync + 'static) {
        let boxed: Box<Callback> = Box::new(Box::new(callback));
        let data = (&*boxed as *const Callback).cast_mut().cast::<c_void>();
        // SAFETY: valid context; the box is stored below and outlives the
        // registration.
        unsafe { (self.mpv.lib.api.render_context_set_update_callback)(self.ctx, Some(update_trampoline), data) };
        self.update = Some(boxed);
    }

    /// Returns the update flags; `frame_ready()` tells whether to render.
    pub fn update(&mut self) -> u64 {
        // SAFETY: valid context.
        unsafe { (self.mpv.lib.api.render_context_update)(self.ctx) }
    }

    pub fn frame_ready(flags: u64) -> bool {
        flags & ffi::RENDER_UPDATE_FRAME != 0
    }

    /// Renders the current video frame into `texture` (an `ID3D11Texture2D*`
    /// with `D3D11_BIND_RENDER_TARGET`, on the context's device).
    ///
    /// # Safety
    /// `texture` must be a valid texture as described above. mpv changes the
    /// immediate context's state; the caller sets its own state afterwards.
    pub unsafe fn render_d3d11(&mut self, texture: *mut c_void) -> Result<(), Error> {
        let mut fbo = ffi::D3d11Fbo { tex: texture };
        let mut params = [
            ffi::RenderParam { kind: ffi::RENDER_PARAM_D3D11_FBO, data: (&mut fbo as *mut ffi::D3d11Fbo).cast() },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        // SAFETY: valid context and params.
        let code = unsafe { (self.mpv.lib.api.render_context_render)(self.ctx, params.as_mut_ptr()) };
        if code < 0 { Err(client::error(&self.mpv.lib, code)) } else { Ok(()) }
    }

    /// Renders the current video frame into OpenGL framebuffer `fbo` (0: the
    /// window), whose first row is the bottom one.
    ///
    /// # Safety
    /// The context from `new_gl` must be current and `fbo` complete. mpv
    /// changes the GL state; the caller sets its own afterwards.
    pub unsafe fn render_gl(&mut self, fbo: i32, width: u32, height: u32) -> Result<(), Error> {
        let mut target = ffi::OpenGlFbo { fbo, w: width as c_int, h: height as c_int, internal_format: 0 };
        let mut flip: c_int = 1;
        let mut params = [
            ffi::RenderParam { kind: ffi::RENDER_PARAM_OPENGL_FBO, data: (&raw mut target).cast() },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_FLIP_Y, data: (&raw mut flip).cast() },
            ffi::RenderParam { kind: ffi::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        // SAFETY: valid context and params.
        let code = unsafe { (self.mpv.lib.api.render_context_render)(self.ctx, params.as_mut_ptr()) };
        if code < 0 { Err(client::error(&self.mpv.lib, code)) } else { Ok(()) }
    }

    /// Tells mpv a frame was presented (for its frame timing).
    pub fn report_swap(&mut self) {
        // SAFETY: valid context.
        unsafe { (self.mpv.lib.api.render_context_report_swap)(self.ctx) }
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        // SAFETY: unregister the callback before freeing its box, then free the
        // context while the mpv handle (kept alive by `self.mpv`) still exists.
        unsafe {
            (self.mpv.lib.api.render_context_set_update_callback)(self.ctx, None, std::ptr::null_mut());
            (self.mpv.lib.api.render_context_free)(self.ctx);
        }
        self.update = None;
    }
}
