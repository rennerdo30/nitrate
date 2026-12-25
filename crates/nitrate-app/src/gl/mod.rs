//! The macOS and Linux video path: mpv renders each frame straight into the
//! window's OpenGL framebuffer, and the UI layers are drawn on top (ADR 0001).
//! Only the context and the window differ per platform; each platform module
//! provides:
//! - `Surface`: the UI thread's side, which creates the window;
//! - `RenderSide`: what the render thread needs before a window exists;
//! - `Context`: the current context, with `lock`, `swap` and `resize`.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

use crate::video::{Snapshot, Started, Startup};
use glow::HasContext;
use nitrate_mpv::{LoadGate, Mpv, NativeDisplay, RenderContext};
use nitrate_ui::Layer;
use platform::Context;
pub use platform::{Surface, WindowTarget};
use std::ffi::{CStr, c_void};

const BYTES_PER_PIXEL: usize = 4;
/// The framebuffer that is the window itself.
const WINDOW_FBO: i32 = 0;

const VERTEX_SHADER: &str = r#"
uniform vec4 rect;
out vec2 uv;
void main() {
    uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4(mix(rect.xy, rect.zw, uv), 0.0, 1.0);
}
"#;

const PIXEL_SHADER: &str = r#"
uniform sampler2D tex;
in vec2 uv;
out vec4 color;
void main() { color = texture(tex, uv); }
"#;

struct GpuLayer {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    texture: glow::Texture,
}

/// A texture that stands in for the window in runs that must not show one.
struct Offscreen {
    framebuffer: glow::Framebuffer,
    texture: glow::Texture,
}

pub struct Renderer {
    // Declared first: mpv frees its GL objects while the context is current.
    render: RenderContext,
    gl: glow::Context,
    program: glow::Program,
    rect: Option<glow::UniformLocation>,
    vertices: glow::VertexArray,
    layers: Vec<GpuLayer>,
    offscreen: Option<Offscreen>,
    size: (u32, u32),
    // Declared last: everything above lives in this context.
    context: Context,
}

/// Creates mpv's render context on the current GL context, then lets mpv
/// create decoders and its video output.
fn attach_mpv(
    startup: &Startup,
    (mpv, gate): (Mpv, LoadGate),
    get_proc: &dyn Fn(&CStr) -> *const c_void,
    display: NativeDisplay,
) -> Result<RenderContext, String> {
    // SAFETY: the callers made the context current on this thread, and it (and
    // the display) outlives the render context, which `Renderer` drops first.
    let mut render = unsafe { RenderContext::new_gl(&mpv, get_proc, display) }.map_err(|e| e.to_string())?;
    render.set_update_callback(startup.on_mpv_update());
    drop(gate);
    Ok(render)
}

fn compile(gl: &glow::Context, kind: u32, source: &str) -> Result<glow::Shader, String> {
    let header = if gl.version().is_embedded { "#version 300 es\nprecision highp float;\n" } else { "#version 150\n" };
    // SAFETY: the context is current on this thread (all GL calls below too).
    unsafe {
        let shader = gl.create_shader(kind)?;
        gl.shader_source(shader, &format!("{header}{source}"));
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            return Err(format!("shader compile failed: {}", gl.get_shader_info_log(shader)));
        }
        Ok(shader)
    }
}

fn link(gl: &glow::Context) -> Result<glow::Program, String> {
    let shaders = [compile(gl, glow::VERTEX_SHADER, VERTEX_SHADER)?, compile(gl, glow::FRAGMENT_SHADER, PIXEL_SHADER)?];
    // SAFETY: as in `compile`.
    unsafe {
        let program = gl.create_program()?;
        for shader in shaders {
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        for shader in shaders {
            gl.detach_shader(program, shader);
            gl.delete_shader(shader);
        }
        if !gl.get_program_link_status(program) {
            return Err(format!("shader link failed: {}", gl.get_program_info_log(program)));
        }
        Ok(program)
    }
}

impl Renderer {
    /// Brings up the context, mpv's render context and the window, in the
    /// order their inputs arrive. `None`: the app quit meanwhile.
    pub fn start(side: platform::RenderSide, startup: &Startup) -> Result<Option<(Self, Started)>, String> {
        let Some(ready) = side.start(startup)? else { return Ok(None) };
        let platform::Ready { context, render, gl, size, offscreen } = ready;
        let (program, rect, vertices, adapter) = {
            let _lock = context.lock();
            let program = link(&gl)?;
            // SAFETY: as in `compile`.
            unsafe {
                let rect = gl.get_uniform_location(program, "rect");
                (program, rect, gl.create_vertex_array()?, gl.get_parameter_string(glow::RENDERER))
            }
        };
        let software = ["llvmpipe", "softpipe", "Software"].iter().any(|name| adapter.contains(name));
        let mut renderer =
            Self { render, gl, program, rect, vertices, layers: Vec::new(), offscreen: None, size, context };
        if offscreen {
            renderer.create_offscreen()?;
        }
        Ok(Some((renderer, Started { adapter, software })))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Whether mpv has a new frame to draw.
    pub fn video_frame_ready(&mut self) -> bool {
        RenderContext::frame_ready(self.render.update())
    }

    pub fn resize(&mut self, size: (u32, u32)) {
        self.size = size;
        self.context.resize(size);
        if self.offscreen.is_some()
            && let Err(e) = self.create_offscreen()
        {
            eprintln!("nitrate: offscreen target failed: {e}");
        }
    }

    fn create_offscreen(&mut self) -> Result<(), String> {
        let gl = &self.gl;
        let (w, h) = (self.size.0.max(1) as i32, self.size.1.max(1) as i32);
        // SAFETY: as in `compile`; no pixel data is passed.
        unsafe {
            if let Some(old) = self.offscreen.take() {
                gl.delete_framebuffer(old.framebuffer);
                gl.delete_texture(old.texture);
            }
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            let (format, kind) = (glow::RGBA, glow::UNSIGNED_BYTE);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                format,
                kind,
                glow::PixelUnpackData::Slice(None),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
            let framebuffer = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.offscreen = Some(Offscreen { framebuffer, texture });
        }
        Ok(())
    }

    pub fn upload(&mut self, layers: &[Layer]) {
        let _lock = self.context.lock();
        let gl = &self.gl;
        let mut reuse = std::mem::take(&mut self.layers).into_iter();
        // SAFETY: as in `compile`; each layer holds width x height RGBA8.
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, BYTES_PER_PIXEL as i32);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            for l in layers {
                if l.width == 0
                    || l.height == 0
                    || l.rgba.len() < l.width as usize * l.height as usize * BYTES_PER_PIXEL
                {
                    continue;
                }
                let (w, h) = (l.width as i32, l.height as i32);
                let (format, kind) = (glow::RGBA, glow::UNSIGNED_BYTE);
                let pixels = glow::PixelUnpackData::Slice(Some(&l.rgba));
                let old = reuse.next();
                let same = old.as_ref().is_some_and(|g| g.width == l.width && g.height == l.height);
                let texture = match old.map(|g| Ok(g.texture)).unwrap_or_else(|| gl.create_texture()) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("nitrate: overlay texture failed: {e}");
                        continue;
                    }
                };
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                if same {
                    gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, h, format, kind, pixels);
                } else {
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w, h, 0, format, kind, pixels);
                    for (name, value) in [
                        (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                        (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    ] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
                    }
                }
                self.layers.push(GpuLayer { x: l.x, y: l.y, width: l.width, height: l.height, texture });
            }
            for unused in reuse {
                gl.delete_texture(unused.texture);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Reads the drawn frame as RGBA, top row first.
    fn read_back(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let (w, h) = self.size;
        let row = w as usize * BYTES_PER_PIXEL;
        let mut pixels = vec![0u8; row * h as usize];
        // SAFETY: as in `compile`; the buffer holds width x height RGBA8.
        unsafe {
            self.gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, BYTES_PER_PIXEL as i32);
            let target = glow::PixelPackData::Slice(Some(&mut pixels));
            self.gl.read_pixels(0, 0, w as i32, h as i32, glow::RGBA, glow::UNSIGNED_BYTE, target);
            let error = self.gl.get_error();
            if error != glow::NO_ERROR {
                return Err(format!("reading the frame failed: GL error {error:#x}"));
            }
        }
        let mut rgba = Vec::with_capacity(pixels.len());
        for line in pixels.chunks_exact(row).rev() {
            rgba.extend_from_slice(line);
        }
        for px in rgba.as_chunks_mut::<BYTES_PER_PIXEL>().0 {
            px[3] = u8::MAX; // the window is opaque
        }
        Ok((w, h, rgba))
    }

    /// Draws the current video frame and the layers, and presents them.
    pub fn frame(&mut self, snapshot: Option<Snapshot>) -> Result<(), String> {
        let _lock = self.context.lock();
        let (w, h) = self.size;
        let framebuffer = self.offscreen.as_ref().map(|o| o.framebuffer);
        let fbo = framebuffer.map_or(WINDOW_FBO, |f| f.0.get() as i32);
        // SAFETY: the context is current and the framebuffer has this size.
        unsafe { self.render.render_gl(fbo, w, h) }.map_err(|e| e.to_string())?;

        let gl = &self.gl;
        // SAFETY: as in `compile`. mpv leaves its own state on the context:
        // set everything we use, and hand back the defaults it expects.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, framebuffer);
            gl.viewport(0, 0, w as i32, h as i32);
            for state in [glow::SCISSOR_TEST, glow::DEPTH_TEST, glow::STENCIL_TEST, glow::CULL_FACE] {
                gl.disable(state);
            }
            gl.color_mask(true, true, true, true);
            // Layers are premultiplied.
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vertices));
            gl.active_texture(glow::TEXTURE0);
            let (wf, hf) = (w as f32, h as f32);
            for l in &self.layers {
                let x0 = l.x as f32 / wf * 2.0 - 1.0;
                let x1 = (l.x as f32 + l.width as f32) / wf * 2.0 - 1.0;
                let y0 = 1.0 - l.y as f32 / hf * 2.0;
                let y1 = 1.0 - (l.y as f32 + l.height as f32) / hf * 2.0;
                gl.uniform_4_f32(self.rect.as_ref(), x0, y0, x1, y1);
                gl.bind_texture(glow::TEXTURE_2D, Some(l.texture));
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.disable(glow::BLEND);
        }
        if let Some(snapshot) = snapshot {
            snapshot.finish(self.read_back());
        }
        if self.offscreen.is_none() {
            self.context.swap()?;
        } else {
            // SAFETY: as in `compile`.
            unsafe { gl.flush() };
        }
        self.render.report_swap();
        Ok(())
    }
}
