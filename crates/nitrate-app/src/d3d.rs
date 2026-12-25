//! The Windows video path: a D3D11 device and a flip-model swap chain on the
//! window, mpv rendering each frame into the back buffer through its D3D11
//! render API, and the UI layers composited on top (ADR 0001).

use crate::video::{Snapshot, Started, Startup};
use nitrate_mpv::RenderContext;
use nitrate_ui::Layer;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};
use winit::event_loop::ActiveEventLoop;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes};

/// The window the render thread draws into.
pub struct WindowTarget {
    hwnd: isize,
    size: (u32, u32),
}

/// The UI thread's side: creates the window.
pub struct Surface;

impl Surface {
    pub fn new() -> Result<(Self, ()), String> {
        Ok((Self, ()))
    }

    pub fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> Result<(Window, WindowTarget), String> {
        let window = event_loop.create_window(attrs).map_err(|e| e.to_string())?;
        let hwnd = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => return Err("no Win32 window handle".into()),
        };
        let size = window.inner_size();
        Ok((window, WindowTarget { hwnd, size: (size.width, size.height) }))
    }

    /// The render thread resizes the swap chain by itself.
    pub fn resized(&self) {}
}

struct GpuLayer {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

pub struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    target: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
    size: (u32, u32),
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    constants: ID3D11Buffer,
    layers: Vec<GpuLayer>,
    // Declared last: dropped after the D3D objects it renders with are done.
    render: RenderContext,
}

const SHADER: &str = r#"
cbuffer Rect : register(b0) { float4 rect; };
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    float2 t = float2(id & 1, id >> 1);
    V o;
    o.pos = float4(lerp(rect.x, rect.z, t.x), lerp(rect.y, rect.w, t.y), 0, 1);
    o.uv = t;
    return o;
}
Texture2D tex : register(t0);
SamplerState smp : register(s0);
float4 ps(V i) : SV_Target { return tex.Sample(smp, i.uv); }
"#;

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let mut blob = None;
    let mut errors = None;
    // SAFETY: the source pointer and length describe SHADER; outputs are
    // written to local options.
    let result = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("nitrate-overlay"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let detail = errors
            .map(|b: ID3DBlob| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    b.GetBufferPointer() as *const u8,
                    b.GetBufferSize(),
                ))
                .into_owned()
            })
            .unwrap_or_default();
        return Err(format!("shader compile failed: {e} {detail}"));
    }
    let blob = blob.ok_or("shader compile returned no code")?;
    // SAFETY: the blob owns this many bytes.
    Ok(unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()) }.to_vec())
}

/// Compiles the overlay shaders: (vertex, pixel).
fn compile_overlay() -> Result<(Vec<u8>, Vec<u8>), String> {
    Ok((compile(s!("vs"), s!("vs_4_0"))?, compile(s!("ps"), s!("ps_4_0"))?))
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext, bool), String> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
    // Hardware with video support first (needed for d3d11va decoding), then
    // hardware without it, then WARP (remote sessions without a GPU).
    let attempts = [
        (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, false),
        (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, false),
        (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT, true),
    ];
    let mut last = String::new();
    for (driver, flags, software) in attempts {
        let mut device = None;
        let mut context = None;
        // SAFETY: out pointers are valid locals.
        let r = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match (r, device, context) {
            (Ok(()), Some(d), Some(c)) => return Ok((d, c, software)),
            (Err(e), _, _) => last = e.to_string(),
            _ => last = "no device returned".into(),
        }
    }
    Err(format!("no Direct3D 11 device: {last}"))
}

impl Renderer {
    /// Brings up the device, mpv's render context and the swap chain, in the
    /// order their inputs arrive. `None`: the app quit meanwhile.
    pub fn start(_: (), startup: &Startup) -> Result<Option<(Self, Started)>, String> {
        // Neither needs libmpv or a window, and neither needs the other.
        let (device, shaders) = std::thread::scope(|scope| {
            let shaders = scope.spawn(compile_overlay);
            (create_device(), shaders.join().unwrap_or_else(|_| Err("shader compiler crashed".into())))
        });
        let ((device, context, software), (vs_code, ps_code)) = (device?, shaders?);
        let e = |e: windows::core::Error| e.to_string();

        let Some((mpv, gate)) = startup.mpv() else { return Ok(None) };
        // SAFETY: a valid device, created without the single-threaded flag.
        let mut render = unsafe { RenderContext::new_d3d11(&mpv, device.as_raw()) }.map_err(|e| e.to_string())?;
        render.set_update_callback(startup.on_mpv_update());
        // mpv can create decoders and its video output now, window or not.
        drop(gate);

        // SAFETY: COM calls on valid interfaces with valid descriptors.
        unsafe {
            let dxgi: IDXGIDevice = device.cast().map_err(e)?;
            let adapter = dxgi.GetAdapter().map_err(e)?;
            let desc = adapter.GetDesc().map_err(e)?;
            let name = String::from_utf16_lossy(&desc.Description);
            let adapter_name = name.trim_end_matches('\0').to_owned();
            let mut vs = None;
            device.CreateVertexShader(&vs_code, None, Some(&mut vs)).map_err(e)?;
            let mut ps = None;
            device.CreatePixelShader(&ps_code, None, Some(&mut ps)).map_err(e)?;
            let mut sampler = None;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                ..Default::default()
            };
            device.CreateSamplerState(&sd, Some(&mut sampler)).map_err(e)?;
            // Layers are premultiplied: ONE, INV_SRC_ALPHA.
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&bd, Some(&mut blend)).map_err(e)?;
            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut constants = None;
            device.CreateBuffer(&cbd, None, Some(&mut constants)).map_err(e)?;

            let Some(WindowTarget { hwnd, size }) = startup.window() else { return Ok(None) };
            let hwnd = HWND(hwnd as *mut _);
            let factory: IDXGIFactory2 = adapter.GetParent().map_err(e)?;
            let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0.max(1),
                Height: size.1.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
                Stereo: false.into(),
            };
            let swap_chain = factory.CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None).map_err(e)?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            let renderer = Self {
                device,
                context,
                swap_chain,
                target: None,
                size,
                vs: vs.ok_or("no vertex shader")?,
                ps: ps.ok_or("no pixel shader")?,
                sampler: sampler.ok_or("no sampler")?,
                blend: blend.ok_or("no blend state")?,
                constants: constants.ok_or("no constant buffer")?,
                layers: Vec::new(),
                render,
            };
            Ok(Some((renderer, Started { adapter: adapter_name, software })))
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Whether mpv has a new frame to draw.
    pub fn video_frame_ready(&mut self) -> bool {
        RenderContext::frame_ready(self.render.update())
    }

    pub fn resize(&mut self, size: (u32, u32)) {
        self.target = None;
        self.size = size;
        // SAFETY: no outstanding references to the buffers (target dropped).
        let r =
            unsafe { self.swap_chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)) };
        if let Err(e) = r {
            eprintln!("nitrate: ResizeBuffers failed: {e}");
        }
    }

    pub fn upload(&mut self, layers: &[Layer]) {
        let old = std::mem::take(&mut self.layers);
        let mut reuse = old.into_iter();
        for l in layers {
            if l.width == 0 || l.height == 0 {
                continue;
            }
            let existing = reuse.next().filter(|g| g.width == l.width && g.height == l.height);
            let gpu = match existing {
                Some(mut g) => {
                    g.x = l.x;
                    g.y = l.y;
                    g
                }
                None => match self.create_layer(l) {
                    Ok(g) => g,
                    Err(e) => {
                        eprintln!("nitrate: overlay texture failed: {e}");
                        continue;
                    }
                },
            };
            // SAFETY: the texture is width x height RGBA8; the data has that size.
            unsafe {
                self.context.UpdateSubresource(&gpu.texture, 0, None, l.rgba.as_ptr().cast(), l.width * 4, 0);
            }
            self.layers.push(gpu);
        }
    }

    fn create_layer(&self, l: &Layer) -> windows::core::Result<GpuLayer> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: l.width,
            Height: l.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        let mut view = None;
        // SAFETY: valid descriptors and out pointers.
        unsafe {
            self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(windows::core::Error::empty)?;
            self.device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            Ok(GpuLayer {
                x: l.x,
                y: l.y,
                width: l.width,
                height: l.height,
                texture,
                view: view.ok_or_else(windows::core::Error::empty)?,
            })
        }
    }

    /// Reads the back buffer as RGBA through a CPU-readable copy.
    fn read_back(&self, tex: &ID3D11Texture2D) -> Result<(u32, u32, Vec<u8>), String> {
        let e = |e: windows::core::Error| e.to_string();
        // SAFETY: a staging copy of a texture on this device, mapped for read
        // and unmapped before returning.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut staging)).map_err(e)?;
            let staging = staging.ok_or("no staging texture")?;
            self.context.CopyResource(&staging, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(e)?;
            let mut pixels = Vec::with_capacity((desc.Width * desc.Height * 4) as usize);
            for y in 0..desc.Height as usize {
                let row = std::slice::from_raw_parts(
                    (m.pData as *const u8).add(y * m.RowPitch as usize),
                    desc.Width as usize * 4,
                );
                for px in row.as_chunks::<4>().0 {
                    pixels.extend_from_slice(&[px[2], px[1], px[0], 255]); // BGRA -> RGBA
                }
            }
            self.context.Unmap(&staging, 0);
            Ok((desc.Width, desc.Height, pixels))
        }
    }

    /// Draws the current video frame and the layers, and presents them.
    pub fn frame(&mut self, snapshot: Option<Snapshot>) -> Result<(), String> {
        let e = |e: windows::core::Error| e.to_string();
        // SAFETY: COM calls on interfaces owned by this thread.
        unsafe {
            if self.target.is_none() {
                let tex: ID3D11Texture2D = self.swap_chain.GetBuffer(0).map_err(e)?;
                let mut rtv = None;
                self.device.CreateRenderTargetView(&tex, None, Some(&mut rtv)).map_err(e)?;
                self.target = Some((tex, rtv.ok_or("no render target view")?));
            }
            let Some((tex, rtv)) = self.target.clone() else { return Ok(()) };
            self.render.render_d3d11(tex.as_raw()).map_err(|e| e.to_string())?;

            // mpv leaves its own state on the context: set everything we use.
            let ctx = &self.context;
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            let (w, h) = (self.size.0 as f32, self.size.1 as f32);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w,
                Height: h,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.RSSetState(None);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.OMSetDepthStencilState(None, 0);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            for l in &self.layers {
                let x0 = l.x as f32 / w * 2.0 - 1.0;
                let x1 = (l.x as f32 + l.width as f32) / w * 2.0 - 1.0;
                let y0 = 1.0 - l.y as f32 / h * 2.0;
                let y1 = 1.0 - (l.y as f32 + l.height as f32) / h * 2.0;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&self.constants, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).map_err(e)?;
                std::ptr::copy_nonoverlapping([x0, y0, x1, y1].as_ptr(), mapped.pData.cast::<f32>(), 4);
                ctx.Unmap(&self.constants, 0);
                ctx.PSSetShaderResources(0, Some(&[Some(l.view.clone())]));
                ctx.Draw(4, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            if let Some(snapshot) = snapshot {
                snapshot.finish(self.read_back(&tex));
            }
            self.swap_chain.Present(1, DXGI_PRESENT(0)).ok().map_err(e)?;
            self.render.report_swap();
        }
        Ok(())
    }
}
