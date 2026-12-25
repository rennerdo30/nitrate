//! OpenGL on Linux: EGL on Wayland and X11, GLX as the fallback on X11.
//!
//! The window needs a GL configuration on X11, so the UI thread picks one and
//! creates the window; the render thread creates the context and the surface.

use super::attach_mpv;
use crate::video::Startup;
use glutin::config::{Config, ConfigTemplateBuilder};
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::{Display, DisplayApiPreference};
use glutin::platform::x11::X11GlConfigExt;
use glutin::prelude::*;
use glutin::surface::{GlSurface, Surface as WindowGlSurface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use nitrate_mpv::{NativeDisplay, RenderContext};
use std::num::NonZeroU32;
use winit::event_loop::ActiveEventLoop;
use winit::platform::x11::{WindowAttributesExtX11, register_xlib_error_hook};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes};

const COLOR_BITS: u8 = 8;

/// The window to draw into and the GL configuration it was created for.
pub struct WindowTarget {
    display: Display,
    config: Config,
    raw_display: RawDisplayHandle,
    raw_window: RawWindowHandle,
    size: (u32, u32),
    offscreen: bool,
}

// SAFETY: the raw handles name the display connection and the window. Xlib is
// in threaded mode (winit calls XInitThreads) and libwayland is thread-safe;
// the app drops the render thread before the window and the event loop.
unsafe impl Send for WindowTarget {}

/// The UI thread's side: creates the window.
pub struct Surface;

pub struct RenderSide;

pub struct Ready {
    pub context: Context,
    pub render: RenderContext,
    pub gl: glow::Context,
    pub size: (u32, u32),
    pub offscreen: bool,
}

impl Surface {
    pub fn new() -> Result<(Self, RenderSide), String> {
        Ok((Self, RenderSide))
    }

    /// A window that is not visible is drawn into a texture instead: showing
    /// a buffer is what makes a Wayland window appear.
    pub fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> Result<(Window, WindowTarget), String> {
        let raw_display = event_loop.display_handle().map_err(|e| e.to_string())?.as_raw();
        let preference = DisplayApiPreference::EglThenGlx(Box::new(register_xlib_error_hook));
        // SAFETY: the event loop's display outlives the render thread.
        let display =
            unsafe { Display::new(raw_display, preference) }.map_err(|e| format!("no OpenGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new().with_alpha_size(0).build();
        // SAFETY: a valid display and template.
        let configs: Vec<Config> =
            unsafe { display.find_configs(template) }.map_err(|e| format!("no OpenGL configuration: {e}"))?.collect();
        let eight_bit = |c: &&Config| {
            c.color_buffer_type()
                == Some(glutin::config::ColorBufferType::Rgb {
                    r_size: COLOR_BITS,
                    g_size: COLOR_BITS,
                    b_size: COLOR_BITS,
                })
        };
        let config = configs.iter().find(eight_bit).or(configs.first()).ok_or("no OpenGL configuration")?.clone();
        let offscreen = !attrs.visible;
        let attrs = match config.x11_visual() {
            Some(visual) => attrs.with_x11_visual(visual.visual_id() as _),
            None => attrs,
        };
        let window = event_loop.create_window(attrs).map_err(|e| e.to_string())?;
        let raw_window = window.window_handle().map_err(|e| e.to_string())?.as_raw();
        let size = window.inner_size();
        let size = (size.width, size.height);
        Ok((window, WindowTarget { display, config, raw_display, raw_window, size, offscreen }))
    }

    /// The render thread resizes the surface by itself.
    pub fn resized(&self) {}
}

/// Nothing to hold: only the render thread uses the context.
pub struct Lock;

pub struct Context {
    surface: WindowGlSurface<WindowSurface>,
    context: PossiblyCurrentContext,
}

fn at_least_one(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap_or(NonZeroU32::MIN)
}

impl RenderSide {
    pub fn start(self, startup: &Startup) -> Result<Option<Ready>, String> {
        let Some(target) = startup.window() else { return Ok(None) };
        let WindowTarget { display, config, raw_display, raw_window, size, offscreen } = target;
        let desktop = ContextAttributesBuilder::new().build(Some(raw_window));
        let embedded = ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(None)).build(Some(raw_window));
        let (width, height) = (at_least_one(size.0), at_least_one(size.1));
        let attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(raw_window, width, height);
        // SAFETY: the window belongs to this display and outlives this thread.
        let (context, surface) = unsafe {
            let context = display
                .create_context(&config, &desktop)
                .or_else(|_| display.create_context(&config, &embedded))
                .map_err(|e| format!("no OpenGL context: {e}"))?;
            let surface =
                display.create_window_surface(&config, &attributes).map_err(|e| format!("no OpenGL surface: {e}"))?;
            (context, surface)
        };
        let context = context.make_current(&surface).map_err(|e| e.to_string())?;
        // Wayland composites whole frames, and a swap that waits there blocks
        // for as long as the window is hidden. X11 may tear without it.
        let interval = match raw_display {
            RawDisplayHandle::Wayland(_) => SwapInterval::DontWait,
            _ => SwapInterval::Wait(NonZeroU32::MIN),
        };
        if let Err(e) = surface.set_swap_interval(&context, interval) {
            eprintln!("nitrate: swap interval: {e}");
        }
        // SAFETY: the context is current and the display finds its functions.
        let gl = unsafe { glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name)) };
        let native = match raw_display {
            RawDisplayHandle::Xlib(h) => h.display.map_or(NativeDisplay::None, |d| NativeDisplay::X11(d.as_ptr())),
            RawDisplayHandle::Wayland(h) => NativeDisplay::Wayland(h.display.as_ptr()),
            _ => NativeDisplay::None,
        };
        let context = Context { surface, context };

        let Some(mpv) = startup.mpv() else { return Ok(None) };
        let render = attach_mpv(startup, mpv, &|name| display.get_proc_address(name), native)?;
        Ok(Some(Ready { context, render, gl, size, offscreen }))
    }
}

impl Context {
    pub fn lock(&self) -> Lock {
        Lock
    }

    pub fn swap(&self) -> Result<(), String> {
        self.surface.swap_buffers(&self.context).map_err(|e| format!("swap failed: {e}"))
    }

    pub fn resize(&self, size: (u32, u32)) {
        self.surface.resize(&self.context, at_least_one(size.0), at_least_one(size.1));
    }
}
