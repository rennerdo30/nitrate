# 0001: Video and UI rendering path

Status: **decided for Windows** (2026-11-14, MVP). macOS and Linux: OpenGL implemented (2026-12-25), spike gates still open.

## Problem

Nitrate draws its controls on top of mpv's video in one window, must be at least as fast as plain mpv, and must work over remote desktop.

## Facts

1. **libmpv's render API has a Direct3D 11 backend.** mpv's `render.h` lists D3D11 (`MPV_RENDER_API_TYPE_D3D11`, `render_d3d11.h`, params 21 and 22), OpenGL and software. Checked in the headers and source of mpv `fe753a7824` (2026-11-13). mpv renders a frame into an `ID3D11Texture2D` we own, on our device; d3d11va decodes on the same device.
2. **Remote desktop.** In Windows RDP sessions OpenGL is often a slow software fallback and Vulkan usually missing; D3D11 keeps working, on the GPU or on WARP.
3. **Window embedding (`--wid`)** puts mpv in a child window our controls cannot draw over, and does not exist on Wayland.

## Decision (Windows)

- One window (winit). A render thread owns a D3D11 device (hardware with video support, then hardware, then WARP) and a flip-model swap chain (`FLIP_DISCARD`, 2 buffers, `B8G8R8A8_UNORM`).
- mpv renders each frame straight into the back buffer (`mpv_render_context_render` with `MPV_RENDER_PARAM_D3D11_FBO`). Hardware decoding: `hwdec=auto-safe` (d3d11va on our device, zero-copy).
- The controls are CPU-drawn (tiny-skia, fontdue) into small premultiplied RGBA layers, uploaded only when they change, and composited over the video with one textured quad each.
- The render thread wakes only on: an mpv frame, a layer change, a resize, a snapshot. Paused and idle: no presents.

**Measured** (owner PC, AMD Radeon RX 9070 XT, 1080p30 H.264, release build, `--smoke 8`): d3d11va active, 0 dropped and 0 delayed frames, presents equal to video frames plus layer changes, 3 presents in 3 s idle.

## macOS and Linux: OpenGL

- mpv renders into the window's framebuffer through its OpenGL render API; the same layers are drawn on top. The render thread and its wake-up rules are shared with Windows (`video.rs`).
- macOS: an `NSOpenGLContext` on winit's view, used directly. A context crate that dispatches to the main thread would deadlock when the main thread waits for the render thread. Swap interval 0: the window server composites whole frames.
- Linux: EGL, or GLX as the fallback on X11. Swap interval 1 on X11, 0 on Wayland, where a waiting swap blocks while the window is hidden.

**Measured** on macOS (Apple M6, macOS 27.2, libmpv 0.36 LGPL test build, release build, offscreen, muted): VideoToolbox active; 1080p30 H.264 without drops; 4K60 HEVC mostly without drops, but 15 and 4 in two of nine runs of up to 19 s, so gate 5 is **not** passed yet; paused: 0 CPU time over 2.5 s. **Linux has only been compiled, never run.**

## Startup

`vo=libmpv` fails without a render context, so the file used to be opened last. Now everything starts at once, and a hook (`on_preloaded`) holds mpv after it has opened the file and before it creates decoders and the video output, until the render context exists.

First video frame on the machine above, median of 9 runs from the start of `main`: 1080p H.264 138 ms (MP4) and 148 ms (MKV), 4K HEVC 140 ms.

**Windows** (Ryzen 9 9950X3D2, Radeon RX 9070 XT driver 32.0.32031.5009, Windows 11 26300, local session, offscreen, muted, other work running on the PC). Process creation to the return of the first video present, median (range), builds interleaved:

| | 1080p30 H.264, 9 runs | 4K60 HEVC 10-bit, 9 runs | H.264, empty shader cache, 7 runs |
|---|---|---|---|
| 0.1.0-beta.3 | 428 ms (392-560) | 458 ms (423-1218) | 384 ms (353-502) |
| Everything starts at once | 339 ms (307-381) | 364 ms (346-1684) | 304 ms (294-407) |
| and the two fixes below | 147 ms (127-197) | 152 ms (136-218, 8 runs) | 244 ms (233-358) |

- mpv's render API loads every hardware decoding interop unless `gpu-hwdec-interop` names one. The Direct3D 9 one took 67 ms and is never used here, so Windows names `d3d11va`.
- mpv does not create missing parent folders of `gpu-shader-cache-dir` on Windows and drops the shaders silently. Nitrate creates the folder. Without cached shaders the shader compiler starts up on every launch, about 90 ms before the first present.

## Open

- Metal on macOS and Vulkan on Linux, if the render API gets them.
- Spike gates still to record (docs/SPEC.md §4): 4K60 HDR, RDP with and without GPU, CPU/GPU against plain mpv.

## UI toolkit

Rust dependencies must be permissively licensed (AGENTS.md), so toolkits under GPL or a royalty-free/commercial split are out. The controls are drawn by `nitrate-ui` (tiny-skia BSD-3-Clause, fontdue MIT/Apache/Zlib), as ffwd and Kwil draw their own UIs.
