//! The render thread: it owns the graphics device and mpv's render context,
//! draws each video frame with the UI layers on top, and presents it. The UI
//! thread only sends requests (ADR 0001).
//!
//! The graphics API is the platform's: Direct3D 11 on Windows (`d3d`), OpenGL
//! on macOS and Linux (`gl`). Both provide the same two types:
//! - `Surface`: the UI thread's side, which creates the window;
//! - `Renderer`: the render thread's side.
//!
//! Startup overlaps as much as it can. The thread begins with the graphics
//! device before libmpv is loaded and before a window exists, and picks both
//! up when they arrive ([`Startup`]).

#[cfg(windows)]
use crate::d3d::{Renderer, Surface, WindowTarget};
#[cfg(not(windows))]
use crate::gl::{Renderer, Surface, WindowTarget};
use nitrate_mpv::{LoadGate, Mpv};
use nitrate_ui::Layer;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

type SnapshotReply = mpsc::Sender<Result<(), String>>;

/// A request to write the next frame to a PNG.
pub struct Snapshot {
    path: PathBuf,
    reply: SnapshotReply,
}

impl Snapshot {
    /// Writes `rgba` (top row first) and reports the result to the caller.
    pub fn finish(self, image: Result<(u32, u32, Vec<u8>), String>) {
        let _ = self.reply.send(image.and_then(|(w, h, rgba)| write_png(&self.path, w, h, &rgba)));
    }
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())
}

#[derive(Default)]
struct Requests {
    mpv: Option<(Mpv, LoadGate)>,
    window: Option<WindowTarget>,
    mpv_update: bool,
    size: Option<(u32, u32)>,
    layers: Option<Arc<Vec<Layer>>>,
    snapshot: Option<Snapshot>,
    quit: bool,
    /// The thread has ended: whatever is sent now is dropped, above all a
    /// load gate, which would hold the file forever.
    closed: bool,
}

impl Requests {
    fn pending(&self) -> bool {
        self.mpv_update || self.size.is_some() || self.layers.is_some() || self.snapshot.is_some()
    }
}

#[derive(Default)]
struct Shared {
    requests: Mutex<Requests>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut Requests)) {
        let mut r = self.lock();
        if !r.closed {
            f(&mut r);
        }
        self.wake.notify_one();
    }

    /// Waits until `ready` finds something, or `None` when the app quits.
    fn wait<T>(&self, mut ready: impl FnMut(&mut Requests) -> Option<T>) -> Option<T> {
        let mut r = self.lock();
        loop {
            if r.quit {
                return None;
            }
            if let Some(value) = ready(&mut r) {
                return Some(value);
            }
            r = self.wake.wait(r).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// Counters and marks for traces and smoke runs.
pub struct Stats {
    launched: Instant,
    pub presents: AtomicU64,
    pub video_frames: AtomicU64,
    first_present_us: AtomicU64,
    first_video_us: AtomicU64,
}

impl Stats {
    fn new(launched: Instant) -> Self {
        Self {
            launched,
            presents: AtomicU64::new(0),
            video_frames: AtomicU64::new(0),
            first_present_us: AtomicU64::new(0),
            first_video_us: AtomicU64::new(0),
        }
    }

    fn mark(&self, slot: &AtomicU64) {
        if slot.load(Ordering::Relaxed) == 0 {
            slot.store((self.launched.elapsed().as_micros() as u64).max(1), Ordering::Relaxed);
        }
    }

    /// Launch to the first presented picture (usually the controls).
    pub fn first_present(&self) -> Option<Duration> {
        Self::read(&self.first_present_us)
    }

    /// Launch to the first presented video frame.
    pub fn first_video(&self) -> Option<Duration> {
        Self::read(&self.first_video_us)
    }

    fn read(slot: &AtomicU64) -> Option<Duration> {
        Some(slot.load(Ordering::Relaxed)).filter(|us| *us > 0).map(Duration::from_micros)
    }
}

/// What the render thread reports once it is up.
#[derive(Debug, Clone, Default)]
pub struct Started {
    pub adapter: String,
    pub software: bool,
}

/// Hands the renderer what the rest of the app prepares in parallel. Both
/// return `None` when the app quits first.
pub struct Startup {
    shared: Arc<Shared>,
}

impl Startup {
    /// Waits for the player core. The gate holds file loading: drop it once
    /// the mpv render context exists.
    pub fn mpv(&self) -> Option<(Mpv, LoadGate)> {
        self.shared.wait(|r| r.mpv.take())
    }

    pub fn window(&self) -> Option<WindowTarget> {
        self.shared.wait(|r| r.window.take())
    }

    /// The callback for `RenderContext::set_update_callback`.
    pub fn on_mpv_update(&self) -> impl Fn() + Send + Sync + 'static {
        let shared = self.shared.clone();
        move || shared.update(|r| r.mpv_update = true)
    }
}

/// Takes the player core for the render thread.
pub struct MpvSlot {
    shared: Arc<Shared>,
}

impl MpvSlot {
    /// Hands over the core, with file loading held by `gate`.
    pub fn set(self, mpv: Mpv, gate: LoadGate) {
        self.shared.update(|r| r.mpv = Some((mpv, gate)));
    }
}

pub struct Presenter {
    shared: Arc<Shared>,
    surface: Surface,
    thread: Option<JoinHandle<()>>,
    pub stats: Arc<Stats>,
}

impl Presenter {
    /// Starts the render thread and returns at once. `report` runs on that
    /// thread when it can draw, and when it has failed for good.
    pub fn start(launched: Instant, report: impl Fn(Result<Started, String>) + Send + 'static) -> Result<Self, String> {
        let shared = Arc::new(Shared::default());
        let stats = Arc::new(Stats::new(launched));
        let (surface, thread_side) = Surface::new()?;
        let thread = {
            let (shared, stats) = (shared.clone(), stats.clone());
            std::thread::Builder::new()
                .name("nitrate-render".into())
                .spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let startup = Startup { shared: shared.clone() };
                        match Renderer::start(thread_side, &startup) {
                            Ok(Some((renderer, started))) => {
                                report(Ok(started));
                                run(renderer, &shared, &stats)
                            }
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }))
                    .unwrap_or_else(|_| Err("the render thread crashed".into()));
                    let leftover = {
                        let mut r = shared.lock();
                        r.closed = true;
                        std::mem::take(&mut r.mpv)
                    };
                    drop(leftover);
                    if let Err(e) = result {
                        eprintln!("nitrate: video output: {e}");
                        report(Err(e));
                    }
                })
                .map_err(|e| e.to_string())?
        };
        Ok(Self { shared, surface, thread: Some(thread), stats })
    }

    /// Where the core worker hands over the player core.
    pub fn mpv_slot(&self) -> MpvSlot {
        MpvSlot { shared: self.shared.clone() }
    }

    /// Creates the window this presenter draws into.
    pub fn create_window(&mut self, event_loop: &ActiveEventLoop, attrs: WindowAttributes) -> Result<Window, String> {
        let (window, target) = self.surface.create_window(event_loop, attrs)?;
        self.shared.update(|r| r.window = Some(target));
        Ok(window)
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.surface.resized();
        self.shared.update(|r| r.size = Some((width, height)));
    }

    pub fn set_layers(&self, layers: Arc<Vec<Layer>>) {
        self.shared.update(|r| r.layers = Some(layers));
    }

    /// Draws one frame and writes it (video plus controls) to `path` as PNG.
    /// Blocks until written; for `--snapshot` runs, not for normal use.
    pub fn snapshot(&self, path: PathBuf) -> Result<(), String> {
        let (reply, rx) = mpsc::channel();
        self.shared.update(|r| r.snapshot = Some(Snapshot { path, reply }));
        rx.recv_timeout(SNAPSHOT_TIMEOUT).map_err(|_| "no snapshot from the render thread".to_owned())?
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.shared.update(|r| r.quit = true);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Draws on demand: an mpv frame, a layer change, a resize, a snapshot.
/// Paused and idle, it sleeps.
fn run(mut renderer: Renderer, shared: &Shared, stats: &Stats) -> Result<(), String> {
    let mut size = renderer.size();
    let mut first = true;
    loop {
        // The first pass draws whatever is there already without waiting.
        let Some(req) = shared.wait(|r| (std::mem::take(&mut first) || r.pending()).then(|| std::mem::take(&mut *r)))
        else {
            return Ok(());
        };
        let mut draw = stats.presents.load(Ordering::Relaxed) == 0 || req.snapshot.is_some();
        if let Some(new) = req.size
            && new != size
        {
            size = new;
            if size.0 > 0 && size.1 > 0 {
                renderer.resize(size);
            }
            draw = true;
        }
        if let Some(layers) = req.layers {
            renderer.upload(&layers);
            draw = true;
        }
        // A redraw for another reason also shows a frame that just arrived.
        let video = (req.mpv_update || draw) && renderer.video_frame_ready();
        if video {
            stats.video_frames.fetch_add(1, Ordering::Relaxed);
        }
        // Minimised (0 x 0): keep the buffers, draw nothing.
        if (draw || video) && size.0 > 0 && size.1 > 0 {
            renderer.frame(req.snapshot)?;
            stats.presents.fetch_add(1, Ordering::Relaxed);
            stats.mark(&stats.first_present_us);
            if video {
                stats.mark(&stats.first_video_us);
            }
        }
    }
}
