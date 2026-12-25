//! OpenGL on macOS: an `NSOpenGLContext` on winit's view.
//!
//! The context needs no window, so the render thread sets up mpv while the
//! window is still being created. AppKit wants the view attached and updated
//! on the main thread; the CGL lock keeps that apart from drawing.
#![allow(deprecated)] // Apple deprecated OpenGL; it is the API libmpv renders with here.

use super::attach_mpv;
use crate::video::Startup;
use nitrate_mpv::{NativeDisplay, RenderContext};
use objc2::rc::{Retained, autoreleasepool};
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSOpenGLContext, NSOpenGLPFAAccelerated, NSOpenGLPFAAllowOfflineRenderers, NSOpenGLPFAColorSize,
    NSOpenGLPFADoubleBuffer, NSOpenGLPFAOpenGLProfile, NSOpenGLPixelFormat, NSOpenGLPixelFormatAttribute,
    NSOpenGLProfileVersion3_2Core, NSView,
};
use std::ffi::{CStr, c_int, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, mpsc};
use winit::event_loop::ActiveEventLoop;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes};

const OPENGL_FRAMEWORK: &str = "/System/Library/Frameworks/OpenGL.framework/OpenGL";
const COLOR_BITS: NSOpenGLPixelFormatAttribute = 24;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLLockContext(context: *mut c_void) -> c_int;
    fn CGLUnlockContext(context: *mut c_void) -> c_int;
}

struct Shared {
    context: Retained<NSOpenGLContext>,
    cgl: *mut c_void,
}

// SAFETY: NSOpenGLContext may be used from any thread as long as only one uses
// it at a time (Apple, "OpenGL Programming Guide", concurrency). Every use
// after setup holds the CGL lock.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn lock(&self) -> Lock<'_> {
        // SAFETY: `cgl` belongs to `context`, which lives as long as `self`.
        // The lock is recursive.
        unsafe { CGLLockContext(self.cgl) };
        Lock(self)
    }
}

/// Holds the context against the other thread.
pub struct Lock<'a>(&'a Shared);

impl Drop for Lock<'_> {
    fn drop(&mut self) {
        // SAFETY: locked by this thread in `Shared::lock`.
        unsafe { CGLUnlockContext(self.0.cgl) };
    }
}

/// Where the render thread draws: the window's size in pixels.
pub struct WindowTarget {
    size: (u32, u32),
}

/// The UI (main) thread's side. The render thread creates the context, so it
/// can start before AppKit does.
pub struct Surface {
    created: mpsc::Receiver<Arc<Shared>>,
    shared: Option<Arc<Shared>>,
    main_thread: MainThreadMarker,
}

pub struct RenderSide {
    created: mpsc::Sender<Arc<Shared>>,
}

pub struct Ready {
    pub context: Context,
    pub render: RenderContext,
    pub gl: glow::Context,
    pub size: (u32, u32),
    pub offscreen: bool,
}

impl Surface {
    pub fn new() -> Result<(Self, RenderSide), String> {
        let main_thread = MainThreadMarker::new().ok_or("not on the main thread")?;
        let (tx, rx) = mpsc::channel();
        Ok((Self { created: rx, shared: None, main_thread }, RenderSide { created: tx }))
    }

    pub fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> Result<(Window, WindowTarget), String> {
        let window = event_loop.create_window(attrs).map_err(|e| e.to_string())?;
        let view = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::AppKit(h)) => h.ns_view,
            _ => return Err("no AppKit window handle".into()),
        };
        // SAFETY: winit's view, alive as long as `window`; this is the main
        // thread, where winit runs.
        let view: &NSView = unsafe { view.cast().as_ref() };
        // Full resolution on Retina displays. The layer comes first because a
        // later change of the view's backing would detach the context.
        view.setWantsBestResolutionOpenGLSurface(true);
        view.setWantsLayer(true);
        // No context: the render thread has failed and reports why.
        self.shared = self.created.recv().ok();
        if let Some(shared) = &self.shared {
            let _lock = shared.lock();
            shared.context.setView(Some(view), self.main_thread);
            shared.context.update(self.main_thread);
        }
        let size = window.inner_size();
        Ok((window, WindowTarget { size: (size.width, size.height) }))
    }

    /// The window changed size: the context has to follow, on this thread.
    pub fn resized(&self) {
        if let Some(shared) = &self.shared {
            let _lock = shared.lock();
            shared.context.update(self.main_thread);
        }
    }
}

fn create_context() -> Result<Shared, String> {
    let attributes: [NSOpenGLPixelFormatAttribute; 8] = [
        NSOpenGLPFAOpenGLProfile,
        NSOpenGLProfileVersion3_2Core,
        NSOpenGLPFAAccelerated,
        NSOpenGLPFADoubleBuffer,
        NSOpenGLPFAAllowOfflineRenderers,
        NSOpenGLPFAColorSize,
        COLOR_BITS,
        0,
    ];
    // SAFETY: a zero-terminated attribute list.
    let format = unsafe {
        NSOpenGLPixelFormat::initWithAttributes(NSOpenGLPixelFormat::alloc(), NonNull::from(&attributes).cast())
    }
    .ok_or("no OpenGL pixel format")?;
    let context = NSOpenGLContext::initWithFormat_shareContext(NSOpenGLContext::alloc(), &format, None)
        .ok_or("no OpenGL context")?;
    // SAFETY: a plain getter. objc2 hides it behind the bindings of the whole
    // OpenGL framework, which nothing else here needs.
    let cgl: *mut CglContext = unsafe { objc2::msg_send![&*context, CGLContextObj] };
    // The default swap interval, 0, stays: the window server composites whole
    // frames, so nothing tears, and a swap that waited for the display would
    // hold the CGL lock against the main thread.
    Ok(Shared { context, cgl: cgl.cast() })
}

/// `_CGLContextObject`, for the Objective-C type encoding.
#[repr(C)]
struct CglContext {
    _private: [u8; 0],
}

// SAFETY: the encoding AppKit declares for `CGLContextObj`.
unsafe impl objc2::encode::RefEncode for CglContext {
    const ENCODING_REF: objc2::encode::Encoding =
        objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("_CGLContextObject", &[]));
}

pub struct Context {
    shared: Arc<Shared>,
}

impl RenderSide {
    pub fn start(self, startup: &Startup) -> Result<Option<Ready>, String> {
        let shared = Arc::new(create_context()?);
        let _ = self.created.send(shared.clone());
        // SAFETY: a system framework that this program links anyway.
        let library = unsafe { libloading::Library::new(OPENGL_FRAMEWORK) }.map_err(|e| e.to_string())?;
        let get_proc = |name: &CStr| -> *const c_void {
            // SAFETY: only the address is taken here.
            unsafe { library.get::<*const c_void>(name.to_bytes_with_nul()) }.map_or(std::ptr::null(), |s| *s)
        };
        let lock = shared.lock();
        shared.context.makeCurrentContext();
        // SAFETY: the context is current and `get_proc` finds its functions.
        let gl = unsafe { glow::Context::from_loader_function_cstr(get_proc) };
        drop(lock);

        let Some(mpv) = startup.mpv() else { return Ok(None) };
        let render = {
            let _lock = shared.lock();
            attach_mpv(startup, mpv, &get_proc, NativeDisplay::None)?
        };
        let Some(WindowTarget { size }) = startup.window() else { return Ok(None) };
        Ok(Some(Ready { context: Context { shared }, render, gl, size, offscreen: false }))
    }
}

impl Context {
    pub fn lock(&self) -> Lock<'_> {
        self.shared.lock()
    }

    pub fn swap(&self) -> Result<(), String> {
        autoreleasepool(|_| self.shared.context.flushBuffer());
        Ok(())
    }

    /// The main thread already updated the context (`Surface::resized`).
    pub fn resize(&self, _: (u32, u32)) {}
}
