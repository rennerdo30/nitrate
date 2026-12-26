//! The player window: input, mpv events and the controls. The UI thread never
//! waits for mpv: it sends async commands and reads events with a zero
//! timeout (AGENTS.md rule 1). Video frames never pass through here.
//!
//! Startup runs in parallel ([`run`]): fonts, saved positions, the graphics
//! device and libmpv load on workers while this thread starts the window
//! system. The file is opened as soon as the player core exists, usually
//! before there is a window.

use crate::Options;
use crate::awake::{self, Tracks, WakeController, WakeInput};
use crate::storage::{self, PositionAction, PositionDisk, Settings};
#[cfg(windows)]
use crate::titlebar;
#[cfg(any(windows, target_os = "macos"))]
use crate::update;
use crate::video::{MpvSlot, Presenter, Started};
use nitrate_mpv::{EndReason, Event, Format, Libmpv, Mpv, Value};
use nitrate_ui::{Fonts, Layout, State, Target, View};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
#[cfg(any(windows, target_os = "macos"))]
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Fullscreen, Window, WindowAttributes, WindowId};

const HIDE_AFTER: Duration = Duration::from_millis(2500);
/// How long the answer to a check for updates stays.
#[cfg(any(windows, target_os = "macos"))]
const NOTICE_TIME: Duration = Duration::from_secs(6);
const DOUBLE_CLICK: Duration = Duration::from_millis(300);
/// `open_seq` of the file on the command line.
const FIRST_SEQ: u64 = 1;
/// How long the first file waits for its saved position. The lookup started
/// earlier, so it is normally there already; a slow disk or network share
/// answers later, through the event loop.
const FIRST_LOOKUP_WAIT: Duration = Duration::from_millis(20);
/// Far outside any screen: agent runs never show (AGENTS.md).
#[cfg(any(windows, target_os = "macos"))]
const OFFSCREEN: PhysicalPosition<i32> = PhysicalPosition::new(-20000, -20000);

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "mov", "webm", "avi", "wmv", "flv", "ts", "m2ts", "mts", "mpg", "mpeg", "ogv", "3gp", "mp3",
    "flac", "m4a", "ogg", "opus", "wav",
];

enum UserEvent {
    MpvWakeup,
    StoreLoaded(Settings),
    FontsLoaded(Box<Fonts>),
    VideoOutput(Result<Started, String>),
    OpenReady(Prepared),
    #[cfg(target_os = "linux")]
    FilePicked(String),
    #[cfg(target_os = "macos")]
    OpenedFromFinder,
    #[cfg(windows)]
    TitleBar(titlebar::Pointer),
    #[cfg(any(windows, target_os = "macos"))]
    UpdateChecked(Result<update::Outcome, String>),
    #[cfg(any(windows, target_os = "macos"))]
    UpdateStarted(Result<(), String>),
}

/// Takes events from workers, also before the event loop exists: starting the
/// window system is slow, and nothing else should wait for it.
#[derive(Clone)]
struct Outbox(Arc<Mutex<Route>>);

enum Route {
    Queue(Vec<UserEvent>),
    Loop(EventLoopProxy<UserEvent>),
}

impl Outbox {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Route::Queue(Vec::new()))))
    }

    fn send(&self, event: UserEvent) {
        match &mut *self.0.lock().unwrap_or_else(|p| p.into_inner()) {
            Route::Queue(events) => events.push(event),
            Route::Loop(proxy) => {
                let _ = proxy.send_event(event);
            }
        }
    }

    /// Delivers what is queued and everything after it to the event loop.
    fn connect(&self, proxy: EventLoopProxy<UserEvent>) {
        let mut route = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Route::Queue(events) = &mut *route {
            for event in events.drain(..) {
                let _ = proxy.send_event(event);
            }
        }
        *route = Route::Loop(proxy);
    }
}

/// What the storage worker knows about a file that is about to open.
#[derive(Clone)]
struct Prepared {
    seq: u64,
    path: String,
    key: Option<String>,
    resume_pos: Option<f64>,
}

// Observed property ids.
const P_TIME: u64 = 1;
const P_DURATION: u64 = 2;
const P_PAUSE: u64 = 3;
const P_VOLUME: u64 = 4;
const P_MUTE: u64 = 5;
const P_TITLE: u64 = 6;
const P_IDLE: u64 = 7;
const P_HWDEC: u64 = 8;
const P_EOF_REACHED: u64 = 9;
const P_VID: u64 = 10;
const P_VIDEO_IMAGE: u64 = 11;
const P_VIDEO_ALBUMART: u64 = 12;

enum StoreCmd {
    /// Answers with an event, and first on `early` if somebody waits there.
    PrepareOpen {
        seq: u64,
        path: String,
        early: Option<mpsc::Sender<Prepared>>,
    },
    PruneShaderCache(PathBuf),
    SavePosition {
        key: String,
        position: f64,
    },
    ClearPosition {
        key: String,
    },
    SaveSettings(Settings),
    Shutdown,
}

/// Runs all settings and playback-position disk I/O off the UI thread.
struct StoreWorker {
    tx: mpsc::Sender<StoreCmd>,
    thread: Option<JoinHandle<()>>,
}

impl StoreWorker {
    fn spawn(outbox: Outbox) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let settings_path = storage::settings_path();
        let positions_path = storage::positions_path();
        let handle = std::thread::Builder::new().name("nitrate-store".into()).spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                let mut settings = settings_path.as_deref().map(Settings::load).unwrap_or_default();
                let mut positions = positions_path.map(PositionDisk::load);
                outbox.send(UserEvent::StoreLoaded(settings));
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        StoreCmd::PrepareOpen { seq, path, early } => {
                            let key = storage::normalize_key(&path);
                            let resume_pos = if settings.resume_playback {
                                key.as_deref().and_then(|k| positions.as_mut().and_then(|d| d.get(k)))
                            } else {
                                None
                            };
                            let prepared = Prepared { seq, path, key, resume_pos };
                            if let Some(early) = early {
                                let _ = early.send(prepared.clone());
                            }
                            outbox.send(UserEvent::OpenReady(prepared));
                        }
                        StoreCmd::PruneShaderCache(dir) => {
                            if let Err(e) = storage::prune_files(&dir, storage::MAX_SHADER_FILES) {
                                eprintln!("nitrate: could not trim the shader cache: {e}");
                            }
                        }
                        StoreCmd::SavePosition { key, position } => {
                            if let Some(disk) = positions.as_mut()
                                && let Err(e) = disk.save_position(key, position, storage::unix_now())
                            {
                                eprintln!("nitrate: could not save playback position: {e}");
                            }
                        }
                        StoreCmd::ClearPosition { key } => {
                            if let Some(disk) = positions.as_mut()
                                && let Err(e) = disk.clear_position(&key)
                            {
                                eprintln!("nitrate: could not clear playback position: {e}");
                            }
                        }
                        StoreCmd::SaveSettings(next) => {
                            settings = next;
                            if let Some(path) = settings_path.as_deref()
                                && let Err(e) = settings.save(path)
                            {
                                eprintln!("nitrate: could not save settings: {e}");
                            }
                        }
                        StoreCmd::Shutdown => break,
                    }
                }
            }));
            if result.is_err() {
                eprintln!("nitrate: storage worker crashed");
            }
        });
        match handle {
            Ok(thread) => Some(Self { tx, thread: Some(thread) }),
            Err(e) => {
                eprintln!("nitrate: could not start storage worker: {e}");
                None
            }
        }
    }

    fn prepare_open(&self, seq: u64, path: String, early: Option<mpsc::Sender<Prepared>>) -> Result<(), String> {
        self.tx.send(StoreCmd::PrepareOpen { seq, path, early }).map_err(|_| "storage worker stopped".into())
    }

    fn prune_shader_cache(&self, dir: PathBuf) {
        let _ = self.tx.send(StoreCmd::PruneShaderCache(dir));
    }

    fn save_position(&self, key: String, position: f64) {
        let _ = self.tx.send(StoreCmd::SavePosition { key, position });
    }

    fn clear_position(&self, key: String) {
        let _ = self.tx.send(StoreCmd::ClearPosition { key });
    }

    fn save_settings(&self, settings: Settings) {
        let _ = self.tx.send(StoreCmd::SaveSettings(settings));
    }

    fn shutdown(mut self) {
        let _ = self.tx.send(StoreCmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct CurrentFile {
    key: Option<String>,
    loaded: bool,
    position_seen: bool,
    eof_reached: bool,
    last_saved_pos: Option<f64>,
    last_saved_at: Instant,
}

struct App {
    options: Options,
    mpv: Mpv,
    window: Option<Window>,
    presenter: Option<Presenter>,
    started: Option<Started>,
    state: State,
    fonts: Fonts,
    last_view: Option<View>,
    last_activity: Instant,
    pending_click: Option<Instant>,
    modifiers: ModifiersState,
    hwdec: String,
    marks: Marks,
    shader_cache: Option<PathBuf>,
    smoke_until: Option<Instant>,
    finished: bool,
    outbox: Outbox,
    #[cfg(any(windows, target_os = "macos"))]
    update: Option<nitrate_update::Candidate>,
    #[cfg(any(windows, target_os = "macos"))]
    update_work: UpdateWork,
    /// When the notice goes away by itself; it stays if not set.
    notice_until: Option<Instant>,
    /// The maximised window's state from before fullscreen.
    #[cfg(windows)]
    before_fullscreen: Option<titlebar::Placement>,
    store: Option<StoreWorker>,
    saved_settings: Settings,
    no_resume_override: bool,
    initial_start: Option<f64>,
    pending_start: Option<f64>,
    open_seq: u64,
    /// The last `open_seq` that was sent to mpv.
    loaded_seq: u64,
    current_file: Option<CurrentFile>,
    tracks: Tracks,
    wake: WakeController,
    display_awake: bool,
    /// The pointer is in the title bar, where winit does not see it (Windows).
    over_title_bar: bool,
}

/// What the update worker is doing. One job at a time.
#[cfg(any(windows, target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateWork {
    Idle,
    /// `asked`: the user wants to hear the result, also when there is none.
    Checking {
        asked: bool,
    },
    Installing,
}

impl Drop for App {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// Launch to each startup step, for smoke runs.
struct Marks {
    launched: Instant,
    core: Option<Duration>,
    load_sent: Option<Duration>,
    window: Option<Duration>,
    output: Option<Duration>,
    file_loaded: Option<Duration>,
    playing: Option<Duration>,
}

impl Marks {
    fn new(launched: Instant) -> Self {
        Self { launched, core: None, load_sent: None, window: None, output: None, file_loaded: None, playing: None }
    }

    /// Records the first time a step is reached.
    fn set(&mut self, step: fn(&mut Self) -> &mut Option<Duration>) {
        let now = self.launched.elapsed();
        step(self).get_or_insert(now);
    }
}

fn millis(d: Option<Duration>) -> String {
    d.map_or_else(|| "none".into(), |d| d.as_millis().to_string())
}

/// Loads libmpv and starts the player core.
fn start_core(options: &Options, shader_cache: Option<&str>) -> Result<Mpv, String> {
    let lib = Arc::new(Libmpv::load().map_err(|e| {
        let hint = if cfg!(target_os = "macos") {
            "\n\nInstall it with: brew install mpv"
        } else if cfg!(target_os = "linux") {
            "\n\nInstall your distribution's libmpv package (libmpv2, mpv-libs or mpv)."
        } else {
            ""
        };
        format!("{e}{hint}")
    })?);
    let mpv = Mpv::create(lib).map_err(|e| e.to_string())?;
    let opts: &[(&str, &str)] = &[
        ("vo", "libmpv"),
        ("hwdec", "auto-safe"),
        ("keep-open", "yes"),
        ("idle", "yes"),
        ("input-default-bindings", "no"),
        ("input-vo-keyboard", "no"),
        ("osc", "no"),
        ("osd-level", "0"),
        ("terminal", "no"),
        ("config", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("audio-client-name", "Nitrate"),
    ];
    for (k, v) in opts {
        match mpv.set_option(k, v) {
            // Builds without scripting have no `osc` or `ytdl` to turn off.
            Err(e) if *v == "no" && e.is_unknown_option() => {}
            r => r.map_err(|e| format!("mpv option {k}={v}: {e}"))?,
        }
    }
    // The render API loads every hardware decoding interop unless one is named.
    // Only this one is used here, and a Direct3D 9 one takes longer to load
    // than all the rest of the render context.
    #[cfg(windows)]
    if let Err(e) = mpv.set_option("gpu-hwdec-interop", "d3d11va") {
        eprintln!("nitrate: loading every hwdec interop: {e}");
    }
    // Without a config folder mpv has no shader cache and compiles its shaders
    // again on every launch, which delays the first frame.
    if let Some(dir) = shader_cache {
        // mpv does not create missing parent folders on Windows, and then
        // drops the shaders without a word.
        let set = std::fs::create_dir_all(dir)
            .map_err(|e| format!("{dir}: {e}"))
            .and_then(|()| mpv.set_option("gpu-shader-cache-dir", dir).map_err(|e| e.to_string()));
        if let Err(e) = set {
            eprintln!("nitrate: no shader cache: {e}");
        }
    }
    if options.mute {
        mpv.set_option("mute", "yes").map_err(|e| e.to_string())?;
    }
    if options.pause {
        mpv.set_option("pause", "yes").map_err(|e| e.to_string())?;
    }
    mpv.initialize().map_err(|e| e.to_string())?;
    for (id, name, format) in [
        (P_TIME, "time-pos", Format::Double),
        (P_DURATION, "duration", Format::Double),
        (P_PAUSE, "pause", Format::Flag),
        (P_VOLUME, "volume", Format::Double),
        (P_MUTE, "mute", Format::Flag),
        (P_TITLE, "media-title", Format::String),
        (P_IDLE, "idle-active", Format::Flag),
        (P_HWDEC, "hwdec-current", Format::String),
        (P_EOF_REACHED, "eof-reached", Format::Flag),
        (P_VID, "vid", Format::Int64),
    ] {
        mpv.observe(id, name, format).map_err(|e| e.to_string())?;
    }
    // Older libmpv builds may deliver Value::None for the still-image flags,
    // which falls back to treating any selected video track as video.
    for (id, name) in
        [(P_VIDEO_IMAGE, "current-tracks/video/image"), (P_VIDEO_ALBUMART, "current-tracks/video/albumart")]
    {
        if let Err(error) = mpv.observe(id, name, Format::Flag) {
            eprintln!("nitrate: not observing {name}: {error}");
        }
    }
    Ok(mpv)
}

fn build_event_loop(offscreen: bool) -> Result<EventLoop<UserEvent>, String> {
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    if offscreen {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        // No Dock icon, and the active app keeps the focus.
        builder.with_activation_policy(ActivationPolicy::Accessory).with_activate_ignoring_other_apps(false);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = offscreen;
    builder.build().map_err(|e| e.to_string())
}

fn load_fonts(outbox: Outbox) {
    let worker = std::thread::Builder::new().name("nitrate-fonts".into()).spawn(move || {
        // Without fonts the controls still work, just without text.
        let fonts = catch_unwind(Fonts::system).unwrap_or_else(|_| Fonts::none());
        outbox.send(UserEvent::FontsLoaded(Box::new(fonts)));
    });
    if let Err(e) = worker {
        eprintln!("nitrate: could not load fonts: {e}");
    }
}

/// The player core, and the file it is opening already.
struct Core {
    mpv: Mpv,
    /// The first file as sent to mpv, with its start position.
    opened: Option<(Prepared, Option<f64>)>,
    marks: Marks,
}

/// What the core worker needs to open the first file by itself.
struct FirstFile {
    file: Prepared,
    /// Delivers the storage worker's answer; `None` without storage.
    lookup: Option<mpsc::Receiver<Prepared>>,
}

/// Starts the player core, hands it to the render thread and opens the first
/// file. Runs on a worker.
fn boot_core(
    options: &Options,
    shader_cache: Option<PathBuf>,
    first: Option<FirstFile>,
    render: Option<MpvSlot>,
    outbox: Outbox,
    mut marks: Marks,
) -> Result<Core, String> {
    let mpv = start_core(options, shader_cache.as_deref().and_then(|p| p.to_str()))?;
    marks.set(|m| &mut m.core);
    mpv.set_wakeup_callback(move || outbox.send(UserEvent::MpvWakeup));
    if let Some(render) = render {
        // mpv may open the file at once, but must not create its video output
        // before the render thread has set up the render context.
        let gate = mpv.hold_loading().map_err(|e| e.to_string())?;
        render.set(mpv.clone(), gate);
    }
    let mut opened = None;
    if let Some(FirstFile { file, lookup }) = first {
        // After a timeout the same answer arrives as an event.
        let file = match lookup {
            Some(rx) => rx.recv_timeout(FIRST_LOOKUP_WAIT).ok(),
            None => Some(file),
        };
        if let Some(file) = file {
            let start = options.start.or(file.resume_pos.filter(|_| !options.no_resume));
            send_loadfile(&mpv, &file.path, start);
            marks.set(|m| &mut m.load_sent);
            opened = Some((file, start));
        }
    }
    Ok(Core { mpv, opened, marks })
}

fn send_command(mpv: &Mpv, args: &[&str]) {
    if let Err(e) = mpv.command(args) {
        eprintln!("nitrate: mpv {args:?}: {e}");
    }
}

fn send_loadfile(mpv: &Mpv, path: &str, start: Option<f64>) {
    match start {
        Some(secs) => send_command(mpv, &["set", "start", &format!("{secs:.3}")]),
        None => send_command(mpv, &["set", "start", "none"]),
    }
    send_command(mpv, &["loadfile", path, "replace"]);
}

/// Everything that is under way before the window system calls back.
struct Boot {
    options: Options,
    outbox: Outbox,
    presenter: Result<Presenter, String>,
    store: Option<StoreWorker>,
    shader_cache: Option<PathBuf>,
    core: JoinHandle<Result<Core, String>>,
    smoke_until: Option<Instant>,
}

impl Boot {
    fn start(options: Options, launched: Instant) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        crate::warmup::start();
        let outbox = Outbox::new();
        load_fonts(outbox.clone());
        // Smoke/snapshot runs stay isolated from user data unless explicitly
        // pointed at a data directory via NITRATE_DATA_DIR.
        let use_store = options.smoke.is_none() || std::env::var_os("NITRATE_DATA_DIR").is_some();
        let store = if use_store { StoreWorker::spawn(outbox.clone()) } else { None };
        let shader_cache = if use_store { storage::shader_cache_dir() } else { None };
        let first = options.file.clone().map(|path| {
            let (tx, rx) = mpsc::channel();
            let asked = store.as_ref().is_some_and(|s| s.prepare_open(FIRST_SEQ, path.clone(), Some(tx)).is_ok());
            FirstFile {
                file: Prepared { seq: FIRST_SEQ, path, key: None, resume_pos: None },
                lookup: asked.then_some(rx),
            }
        });
        let output = outbox.clone();
        let presenter = Presenter::start(launched, move |r| output.send(UserEvent::VideoOutput(r)));
        let core = {
            let (options, shader_cache, outbox) = (options.clone(), shader_cache.clone(), outbox.clone());
            let render = presenter.as_ref().ok().map(Presenter::mpv_slot);
            let marks = Marks::new(launched);
            std::thread::Builder::new()
                .name("nitrate-core".into())
                .spawn(move || boot_core(&options, shader_cache, first, render, outbox, marks))
                .map_err(|e| e.to_string())?
        };
        let smoke_until = options.smoke.map(|s| Instant::now() + Duration::from_secs_f64(s));
        Ok(Self { options, outbox, presenter, store, shader_cache, core, smoke_until })
    }

    /// Waits for the core, which has been starting all along.
    fn finish(self) -> Result<App, String> {
        let Core { mpv, opened, marks } =
            self.core.join().unwrap_or_else(|_| Err("the player core crashed while starting".into()))?;
        let (presenter, message) = match self.presenter {
            Ok(presenter) => (Some(presenter), None),
            Err(e) => (None, Some(video_output_failed(&e))),
        };
        let options = self.options;
        let has_first = options.file.is_some();
        let mut app = App {
            initial_start: options.start.filter(|_| !has_first),
            pending_start: options.start.filter(|_| has_first),
            no_resume_override: options.no_resume,
            state: State {
                remote: is_remote_session(),
                paused: options.pause,
                opening: has_first,
                resume_playback: !options.no_resume,
                message,
                ..State::default()
            },
            options,
            mpv,
            window: None,
            presenter,
            started: None,
            fonts: Fonts::none(),
            last_view: None,
            last_activity: Instant::now(),
            pending_click: None,
            modifiers: ModifiersState::empty(),
            hwdec: String::new(),
            marks,
            shader_cache: self.shader_cache,
            smoke_until: self.smoke_until,
            finished: false,
            outbox: self.outbox,
            #[cfg(any(windows, target_os = "macos"))]
            update: None,
            #[cfg(any(windows, target_os = "macos"))]
            update_work: UpdateWork::Idle,
            notice_until: None,
            #[cfg(windows)]
            before_fullscreen: None,
            store: self.store,
            saved_settings: Settings::default(),
            open_seq: if has_first { FIRST_SEQ } else { 0 },
            loaded_seq: 0,
            current_file: None,
            tracks: Tracks::default(),
            wake: WakeController::spawn(),
            display_awake: false,
            over_title_bar: false,
        };
        if let Some((file, start)) = opened {
            app.pending_start = None;
            app.loaded_seq = file.seq;
            app.file_sent(file.key, start);
        }
        Ok(app)
    }
}

/// The event loop's handler: boots first, then forwards to the [`App`].
struct Shell {
    boot: Option<Boot>,
    app: Option<App>,
    error: Option<String>,
}

impl Shell {
    fn finish_boot(&mut self) {
        if let Some(boot) = self.boot.take() {
            match boot.finish() {
                Ok(app) => self.app = Some(app),
                Err(e) => self.error = Some(e),
            }
        }
    }

    /// The window comes first; the core is usually ready by then.
    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        // Finder's file, if there is one, before anything that takes time.
        #[cfg(target_os = "macos")]
        if let Some(file) = crate::open_files::take() {
            self.finish_boot();
            if let Some(app) = &mut self.app {
                app.open_first(&file);
            }
        }
        let (presenter, offscreen) = match (&mut self.boot, &mut self.app) {
            (Some(boot), _) => (boot.presenter.as_mut().ok(), boot.smoke_until.is_some()),
            (None, Some(app)) => (app.presenter.as_mut(), app.smoke_until.is_some()),
            (None, None) => return Ok(()), // the core failed; `error` says why
        };
        let attrs = window_attributes(offscreen);
        let window = match presenter {
            Some(presenter) => presenter.create_window(event_loop, attrs)?,
            #[cfg(windows)]
            None => titlebar::create_window(event_loop, attrs)?,
            #[cfg(not(windows))]
            None => event_loop.create_window(attrs).map_err(|e| e.to_string())?,
        };
        self.finish_boot();
        if let Some(app) = &mut self.app {
            app.window_created(window);
        }
        Ok(())
    }
}

impl ApplicationHandler<UserEvent> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.app.is_none()
            && let Err(e) = self.start(event_loop)
        {
            self.error = Some(e);
        }
        if self.error.is_some() {
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        if let Some(app) = &mut self.app {
            app.user_event(event_loop, event);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(app) = &mut self.app {
            app.window_event(event_loop, id, event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(app) = &mut self.app {
            app.about_to_wait(event_loop);
        }
    }

    /// Also the way out when macOS ends the app (Cmd+Q), where `run_app` does
    /// not return.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(app) = &mut self.app {
            app.shut_down();
        }
    }
}

/// Runs the player. `launched` is when the process entered `main`.
pub fn run(options: Options, launched: Instant) -> Result<(), String> {
    let offscreen = options.smoke.is_some();
    let boot = Boot::start(options, launched)?;
    let event_loop = build_event_loop(offscreen)?;
    #[cfg(target_os = "macos")]
    {
        let outbox = boot.outbox.clone();
        if let Err(e) = crate::open_files::listen(move || outbox.send(UserEvent::OpenedFromFinder)) {
            eprintln!("nitrate: files opened from Finder are ignored: {e}");
        }
    }
    #[cfg(windows)]
    {
        let outbox = boot.outbox.clone();
        titlebar::listen(move |pointer| outbox.send(UserEvent::TitleBar(pointer)));
    }
    boot.outbox.connect(event_loop.create_proxy());
    let mut shell = Shell { boot: Some(boot), app: None, error: None };
    event_loop.run_app(&mut shell).map_err(|e| e.to_string())?;
    shell.error.take().map_or(Ok(()), Err)
}

fn video_output_failed(error: &str) -> String {
    format!("Video output failed: {error}")
}

/// Whether this session's picture travels over a network.
#[cfg(windows)]
fn is_remote_session() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
    // SAFETY: plain query.
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

/// Whether this session's picture travels over a network. macOS screen
/// sharing mirrors the local session and cannot be told apart from it.
#[cfg(not(windows))]
fn is_remote_session() -> bool {
    cfg!(target_os = "linux") && ["XRDP_SESSION", "VNCDESKTOP"].iter().any(|name| std::env::var_os(name).is_some())
}

/// The platform's extras for the player window.
fn window_attributes(offscreen: bool) -> WindowAttributes {
    let attrs = Window::default_attributes()
        .with_title("Nitrate")
        .with_inner_size(LogicalSize::new(1280.0, 720.0))
        .with_min_inner_size(LogicalSize::new(480.0, 270.0));
    #[cfg(windows)]
    let attrs = {
        use winit::platform::windows::WindowAttributesExtWindows;
        // The frame and the system menu match the player, which is always dark.
        let attrs = attrs.with_theme(Some(winit::window::Theme::Dark));
        let icon = winit::window::Icon::from_rgba(nitrate_ui::mark_rgba(64), 64, 64).ok();
        let attrs = attrs.with_window_icon(icon.clone()).with_taskbar_icon(icon);
        if offscreen { attrs.with_position(OFFSCREEN).with_skip_taskbar(true).with_active(false) } else { attrs }
    };
    // macOS moves a window with a title bar back onto the screen.
    #[cfg(target_os = "macos")]
    let attrs =
        if offscreen { attrs.with_position(OFFSCREEN).with_decorations(false).with_active(false) } else { attrs };
    // Never mapped: the presenter draws into a texture instead.
    #[cfg(target_os = "linux")]
    let attrs = attrs.with_visible(!offscreen);
    attrs
}

impl App {
    fn layout(&self) -> Option<Layout> {
        let w = self.window.as_ref()?;
        let size = w.inner_size();
        Some(Layout::new(size.width, size.height, w.scale_factor() as f32))
    }

    fn command(&self, args: &[&str]) {
        send_command(&self.mpv, args);
    }

    fn open(&mut self, path: &str) {
        self.request_open(path, None);
    }

    /// Opens a file while the app is still starting: there is no window to
    /// keep responsive yet, so it may wait briefly for the saved position.
    #[cfg(target_os = "macos")]
    fn open_first(&mut self, path: &str) {
        let (tx, rx) = mpsc::channel();
        self.request_open(path, Some(tx));
        // After a timeout the same answer arrives as an event.
        if let Ok(prepared) = rx.recv_timeout(FIRST_LOOKUP_WAIT) {
            self.open_prepared(prepared);
        }
    }

    fn request_open(&mut self, path: &str, early: Option<mpsc::Sender<Prepared>>) {
        self.flush_current_position(true);
        self.state.message = None;
        self.state.opening = true;
        self.open_seq = self.open_seq.wrapping_add(1);
        self.pending_start = self.initial_start.take();
        if let Some(store) = &self.store
            && store.prepare_open(self.open_seq, path.to_owned(), early).is_ok()
        {
            return;
        }
        let start = self.pending_start.take();
        self.start_loadfile(path, None, start);
    }

    /// Opens a file the storage worker has looked up, once per request.
    fn open_prepared(&mut self, prepared: Prepared) {
        if prepared.seq != self.open_seq || prepared.seq == self.loaded_seq {
            return;
        }
        self.loaded_seq = prepared.seq;
        let explicit = self.pending_start.take();
        let start = explicit.or(prepared.resume_pos.filter(|_| self.state.resume_playback));
        self.start_loadfile(&prepared.path, prepared.key, start);
    }

    fn start_loadfile(&mut self, path: &str, key: Option<String>, start: Option<f64>) {
        send_loadfile(&self.mpv, path, start);
        self.marks.set(|m| &mut m.load_sent);
        self.file_sent(key, start);
    }

    /// Tracks a file that mpv was just told to load.
    fn file_sent(&mut self, key: Option<String>, start: Option<f64>) {
        self.state.message = None;
        self.state.position = start.unwrap_or(0.0);
        self.state.duration = 0.0;
        self.current_file = Some(CurrentFile {
            key,
            loaded: false,
            position_seen: false,
            eof_reached: false,
            last_saved_pos: start,
            last_saved_at: Instant::now(),
        });
        self.sync_display_wake();
    }

    /// Hold the display awake only while a real video is playing. The worker
    /// does the system call; this only sends when the answer changes.
    fn sync_display_wake(&mut self) {
        let (file_loaded, ended) = match &self.current_file {
            Some(file) => (file.loaded, file.eof_reached),
            None => (false, false),
        };
        let on = awake::display_should_stay_awake(WakeInput {
            playing: awake::playback_is_active(self.state.has_file, file_loaded, ended),
            paused: self.state.paused,
            real_video: self.tracks.is_real_video(),
        });
        if on != self.display_awake {
            self.display_awake = on;
            self.wake.set(on);
        }
    }

    fn flush_current_position(&mut self, force: bool) {
        if !self.state.resume_playback {
            return;
        }
        let Some(store) = &self.store else { return };
        let Some(cur) = &mut self.current_file else { return };
        if !cur.loaded || !cur.position_seen {
            return;
        }
        let Some(key) = cur.key.clone() else { return };
        match storage::classify_position(self.state.position, self.state.duration, cur.eof_reached) {
            PositionAction::Clear => {
                if force || cur.last_saved_pos.is_some() {
                    store.clear_position(key);
                    cur.last_saved_pos = None;
                    cur.last_saved_at = Instant::now();
                }
            }
            PositionAction::Save(pos) => {
                if force || cur.last_saved_pos.is_none_or(|p| (pos - p).abs() >= 1.0) {
                    store.save_position(key, pos);
                    cur.last_saved_pos = Some(pos);
                    cur.last_saved_at = Instant::now();
                }
            }
        }
    }

    fn toggle_resume_playback(&mut self) {
        self.no_resume_override = false;
        self.state.resume_playback = !self.state.resume_playback;
        self.saved_settings.resume_playback = self.state.resume_playback;
        if let Some(store) = &self.store {
            store.save_settings(self.saved_settings);
        }
        if self.state.resume_playback {
            self.flush_current_position(true);
        }
    }

    fn shutdown_store(&mut self) {
        self.flush_current_position(true);
        if let Some(store) = self.store.take() {
            store.shutdown();
        }
    }

    /// Saves the state and stops the render thread while its window exists.
    fn shut_down(&mut self) {
        self.shutdown_store();
        self.presenter = None;
    }

    /// The system's own modal dialog; it keeps the window alive meanwhile.
    #[cfg(not(target_os = "linux"))]
    fn open_dialog(&mut self) {
        if let Some(path) = pick_file() {
            self.open(&path);
        }
    }

    /// The desktop portal answers over D-Bus, so a worker waits for it.
    #[cfg(target_os = "linux")]
    fn open_dialog(&mut self) {
        let outbox = self.outbox.clone();
        let worker = std::thread::Builder::new().name("nitrate-open".into()).spawn(move || {
            if let Ok(Some(path)) = catch_unwind(pick_file) {
                outbox.send(UserEvent::FilePicked(path));
            }
        });
        if let Err(e) = worker {
            eprintln!("nitrate: no file dialog: {e}");
        }
    }

    /// Shows a notice with the controls, for a while or until the next one.
    #[cfg(any(windows, target_os = "macos"))]
    fn notify(&mut self, text: String, stays: bool) {
        self.state.notice = Some(text);
        self.notice_until = (!stays).then(|| Instant::now() + NOTICE_TIME);
    }

    /// Ctrl+Shift+U: installs the update that was found, or looks for one.
    #[cfg(any(windows, target_os = "macos"))]
    fn update_requested(&mut self) {
        match self.update_work {
            UpdateWork::Installing => {}
            UpdateWork::Checking { .. } => {
                self.update_work = UpdateWork::Checking { asked: true };
                self.notify("Checking for updates…".into(), true);
            }
            UpdateWork::Idle => match self.update.clone() {
                Some(c) => self.install_update(c),
                None => self.check_for_updates(true),
            },
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn check_for_updates(&mut self, asked: bool) {
        self.update_work = UpdateWork::Checking { asked };
        if asked {
            self.notify("Checking for updates…".into(), true);
        }
        let policy = update::Policy {
            enabled: std::env::var_os("NITRATE_NO_UPDATE").is_none(),
            channel: std::env::var("NITRATE_UPDATE_CHANNEL").ok(),
            force: asked,
        };
        let outbox = self.outbox.clone();
        update::spawn_check(policy, move |r| {
            outbox.send(UserEvent::UpdateChecked(r));
        });
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn update_checked(&mut self, result: Result<update::Outcome, String>) {
        let asked = self.update_work == UpdateWork::Checking { asked: true };
        self.update_work = UpdateWork::Idle;
        if asked {
            self.activity(); // the answer shows with the controls
        }
        match result {
            Ok(update::Outcome::Found(c)) => {
                self.notify(update::notice(&c.version), true);
                self.update = Some(c);
            }
            // Asked while the check at the start found that none was due.
            Ok(update::Outcome::Skipped) if asked => self.check_for_updates(true),
            Ok(update::Outcome::Skipped) => {}
            Ok(update::Outcome::UpToDate) if asked => {
                self.notify(format!("Nitrate {} is up to date", env!("CARGO_PKG_VERSION")), false);
            }
            Ok(update::Outcome::UpToDate) => {}
            Ok(update::Outcome::Off(why)) => self.notify(why, false),
            Err(e) => {
                eprintln!("nitrate: update check failed: {e}");
                if asked {
                    self.notify("Could not check for updates. Try again later.".into(), false);
                }
            }
        }
    }

    /// Downloads and verifies the update on a worker, then starts the setup
    /// and closes. Only ever on an explicit request.
    #[cfg(any(windows, target_os = "macos"))]
    fn install_update(&mut self, c: nitrate_update::Candidate) {
        self.update_work = UpdateWork::Installing;
        self.notify(format!("Downloading Nitrate {}…", c.version), true);
        let outbox = self.outbox.clone();
        update::spawn_install(c, move |r| {
            outbox.send(UserEvent::UpdateStarted(r));
        });
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(w) = &self.window {
            let full = w.fullscreen().is_some();
            #[cfg(windows)]
            if !full {
                self.before_fullscreen = titlebar::maximized_placement(w);
            }
            w.set_fullscreen(if full { None } else { Some(Fullscreen::Borderless(None)) });
            #[cfg(windows)]
            if full && let Some(placement) = self.before_fullscreen.take() {
                titlebar::restore_placement(w, &placement);
            }
            self.state.fullscreen = !full;
        }
    }

    fn seek_fraction(&self, f: f64, exact: bool) {
        if self.state.duration > 0.0 {
            let t = format!("{:.3}", f * self.state.duration);
            self.command(&["seek", &t, if exact { "absolute+exact" } else { "absolute+keyframes" }]);
        }
    }

    fn set_volume(&mut self, v: f64) {
        let v = v.clamp(0.0, 130.0);
        self.state.volume = v; // shown at once; mpv confirms through the property
        self.command(&["set", "volume", &format!("{v:.0}")]);
        if self.state.muted && v > 0.0 {
            self.command(&["set", "mute", "no"]);
        }
    }

    fn activity(&mut self) {
        self.last_activity = Instant::now();
    }

    fn drain_mpv(&mut self, event_loop: &ActiveEventLoop) {
        while let Some(event) = self.mpv.wait_event(0.0) {
            match event {
                Event::Shutdown => {
                    self.shutdown_store();
                    event_loop.exit();
                }
                Event::FileLoaded => {
                    self.marks.set(|m| &mut m.file_loaded);
                    self.state.has_file = true;
                    self.state.opening = false;
                    self.state.message = None;
                    if let Some(cur) = &mut self.current_file {
                        cur.loaded = true;
                    }
                    self.activity();
                }
                Event::PlaybackRestart if self.marks.playing.is_none() && self.state.has_file => {
                    self.marks.set(|m| &mut m.playing);
                    // Startup is over; now there is time to tidy up.
                    if let (Some(store), Some(dir)) = (&self.store, self.shader_cache.clone()) {
                        store.prune_shader_cache(dir);
                    }
                }
                Event::EndFile { reason: EndReason::Eof, .. } => {
                    if let Some(cur) = &mut self.current_file
                        && cur.loaded
                    {
                        cur.eof_reached = true;
                    }
                    self.flush_current_position(true);
                }
                Event::EndFile { reason: EndReason::Error, error } => {
                    self.current_file = None;
                    self.state.opening = false;
                    let why = error.map(|e| e.message).unwrap_or_else(|| "unknown error".into());
                    self.state.message = Some(format!("Can't play this file: {why}"));
                }
                Event::PropertyChange { id, value, .. } => match (id, value) {
                    (P_TIME, Value::Double(t)) => {
                        self.state.position = t;
                        let should_save = if let Some(cur) = &mut self.current_file
                            && cur.loaded
                        {
                            cur.position_seen = true;
                            self.state.dragging.is_none()
                                && (self.state.paused || cur.last_saved_at.elapsed() >= storage::SAVE_INTERVAL)
                        } else {
                            false
                        };
                        if should_save {
                            self.flush_current_position(false);
                        }
                    }
                    (P_TIME, Value::None) => self.state.position = 0.0,
                    (P_DURATION, Value::Double(d)) => self.state.duration = d,
                    (P_DURATION, Value::None) => self.state.duration = 0.0,
                    (P_PAUSE, Value::Flag(p)) => {
                        let was_paused = self.state.paused;
                        self.state.paused = p;
                        self.activity();
                        if p && !was_paused {
                            self.flush_current_position(false);
                        }
                    }
                    (P_VOLUME, Value::Double(v)) => self.state.volume = v,
                    (P_MUTE, Value::Flag(m)) => self.state.muted = m,
                    (P_TITLE, Value::String(t)) => {
                        if let Some(w) = &self.window {
                            w.set_title(
                                if t.is_empty() { "Nitrate".into() } else { format!("{t} - Nitrate") }.as_str(),
                            );
                        }
                        self.state.title = t;
                    }
                    (P_IDLE, Value::Flag(idle)) => {
                        if idle {
                            self.state.has_file = false;
                        }
                    }
                    (P_HWDEC, Value::String(h)) => self.hwdec = h,
                    (P_EOF_REACHED, Value::Flag(eof)) => {
                        let reached_now = if let Some(cur) = &mut self.current_file
                            && cur.loaded
                        {
                            let changed = cur.eof_reached != eof;
                            cur.eof_reached = eof;
                            eof && changed
                        } else {
                            false
                        };
                        if reached_now {
                            self.flush_current_position(true);
                        }
                    }
                    (P_VID, Value::Int64(vid)) => self.tracks.vid = vid,
                    (P_VID, Value::None) => self.tracks.vid = 0,
                    (P_VIDEO_IMAGE, Value::Flag(image)) => self.tracks.still_image = image,
                    (P_VIDEO_IMAGE, Value::None) => self.tracks.still_image = false,
                    (P_VIDEO_ALBUMART, Value::Flag(art)) => self.tracks.album_art = art,
                    (P_VIDEO_ALBUMART, Value::None) => self.tracks.album_art = false,
                    _ => {}
                },
                _ => {}
            }
        }
        self.sync_display_wake();
    }

    fn refresh(&mut self) {
        let Some(layout) = self.layout() else { return };
        let over_controls = self.state.pointer.is_some_and(|(x, y)| {
            layout.over_controls(x, y) || (self.state.settings_open && layout.settings_panel.contains(x, y))
        });
        let visible = !self.state.has_file
            || self.state.paused
            || self.state.dragging.is_some()
            || self.state.settings_open
            || over_controls
            || self.over_title_bar
            || self.last_activity.elapsed() < HIDE_AFTER;
        self.state.controls_visible = visible;
        if let Some(w) = &self.window {
            w.set_cursor_visible(visible || self.state.pointer.is_none());
        }
        let view = View::new(&self.state, layout);
        if self.last_view.as_ref() != Some(&view) {
            let layers = nitrate_ui::paint(&view, &self.fonts);
            if let Some(p) = &self.presenter {
                p.set_layers(Arc::new(layers));
            }
            self.last_view = Some(view);
        }
    }

    fn finish_smoke(&mut self, event_loop: &ActiveEventLoop) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        if let Some(path) = self.options.snapshot.clone() {
            // Show the controls in the shot, and the hover preview if asked.
            self.activity();
            if let (Some(f), Some(layout)) = (self.options.hover, self.layout()) {
                let t = layout.timeline;
                self.state.pointer = Some((t.x + t.w * f as f32, t.y + t.h / 2.0));
            }
            self.refresh();
            if let Some(p) = &self.presenter
                && let Err(e) = p.snapshot(path.into())
            {
                eprintln!("nitrate: snapshot failed: {e}");
            }
        }
        let frames = self.presenter.as_ref().map(|p| p.stats.video_frames.load(Ordering::Relaxed)).unwrap_or(0);
        let presents = self.presenter.as_ref().map(|p| p.stats.presents.load(Ordering::Relaxed)).unwrap_or(0);
        let drops = self.mpv.get_i64("frame-drop-count").unwrap_or(-1);
        let delayed = self.mpv.get_i64("vo-delayed-frame-count").unwrap_or(-1);
        let (adapter, software) = self.started.as_ref().map(|s| (s.adapter.clone(), s.software)).unwrap_or_default();
        println!(
            "smoke: adapter={adapter} software={software} remote={} hwdec={} first_frame_ms={} video_frames={frames} presents={presents} dropped={drops} delayed={delayed} awake={}",
            self.state.remote,
            if self.hwdec.is_empty() { "no" } else { &self.hwdec },
            millis(self.presenter.as_ref().and_then(|p| p.stats.first_video())),
            self.display_awake,
        );
        let m = &self.marks;
        println!(
            "startup_ms: core={} load_sent={} window={} output={} first_present={} file_loaded={} playing={}",
            millis(m.core),
            millis(m.load_sent),
            millis(m.window),
            millis(m.output),
            millis(self.presenter.as_ref().and_then(|p| p.stats.first_present())),
            millis(m.file_loaded),
            millis(m.playing),
        );
        self.shutdown_store();
        event_loop.exit();
    }
}

fn pick_file() -> Option<String> {
    let dialog = rfd::FileDialog::new().add_filter("Media", MEDIA_EXTENSIONS).add_filter("All files", &["*"]);
    dialog.pick_file().map(|path| path.to_string_lossy().into_owned())
}

impl App {
    fn window_created(&mut self, window: Window) {
        #[cfg(windows)]
        if titlebar::is_ours() {
            let inactive = self.smoke_until.is_none() && !window.has_focus();
            self.state.window_buttons =
                Some(nitrate_ui::WindowButtons { maximized: window.is_maximized(), inactive, ..Default::default() });
        }
        self.window = Some(window);
        self.marks.set(|m| &mut m.window);
        #[cfg(any(windows, target_os = "macos"))]
        if self.smoke_until.is_none() {
            self.check_for_updates(false);
        }
        self.refresh();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::MpvWakeup => self.drain_mpv(event_loop),
            UserEvent::StoreLoaded(settings) => {
                self.saved_settings = settings;
                if !self.no_resume_override {
                    self.state.resume_playback = settings.resume_playback;
                }
            }
            UserEvent::FontsLoaded(fonts) => {
                self.fonts = *fonts;
                self.last_view = None; // repaint with text
            }
            UserEvent::VideoOutput(Ok(started)) => {
                self.marks.set(|m| &mut m.output);
                self.started = Some(started);
            }
            UserEvent::VideoOutput(Err(e)) => {
                self.presenter = None;
                self.state.message = Some(video_output_failed(&e));
            }
            UserEvent::OpenReady(prepared) => self.open_prepared(prepared),
            #[cfg(target_os = "linux")]
            UserEvent::FilePicked(path) => self.open(&path),
            #[cfg(target_os = "macos")]
            UserEvent::OpenedFromFinder => {
                if let Some(path) = crate::open_files::take() {
                    self.open(&path);
                }
            }
            #[cfg(windows)]
            UserEvent::TitleBar(pointer) => {
                self.over_title_bar = pointer.over;
                if pointer.over {
                    self.activity();
                }
                if let Some(buttons) = &mut self.state.window_buttons {
                    buttons.hover = pointer.button;
                    buttons.pressed = pointer.pressed;
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            UserEvent::UpdateChecked(result) => self.update_checked(result),
            #[cfg(any(windows, target_os = "macos"))]
            UserEvent::UpdateStarted(result) => match result {
                // The setup waits for Nitrate to close, installs and starts it again.
                Ok(()) => {
                    self.shutdown_store();
                    event_loop.exit();
                }
                Err(e) => {
                    self.update_work = UpdateWork::Idle;
                    self.notify(e, true);
                }
            },
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.shutdown_store();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(p) = &self.presenter {
                    p.resize(size.width, size.height);
                }
                if let (Some(buttons), Some(w)) = (&mut self.state.window_buttons, &self.window) {
                    buttons.maximized = w.is_maximized();
                }
            }
            WindowEvent::Focused(focused) => {
                if let Some(buttons) = &mut self.state.window_buttons {
                    buttons.inactive = !focused;
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = (position.x as f32, position.y as f32);
                self.state.pointer = Some((x, y));
                self.activity();
                if let Some(layout) = self.layout() {
                    match self.state.dragging {
                        Some(Target::Timeline(_)) => {
                            let f = layout.timeline_fraction(x);
                            self.state.dragging = Some(Target::Timeline(f));
                            self.state.position = f * self.state.duration;
                            self.seek_fraction(f, false);
                        }
                        Some(Target::Volume(_)) => {
                            let f = layout.volume_fraction(x);
                            self.state.dragging = Some(Target::Volume(f));
                            self.set_volume(f * 100.0);
                        }
                        _ => {}
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => self.state.pointer = None,
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                self.activity();
                let layout = self.layout();
                if self.state.settings_open {
                    let panel_hit = match (layout, self.state.pointer) {
                        (Some(l), Some((x, y))) => l.hit_panel(x, y),
                        _ => None,
                    };
                    if panel_hit == Some(Target::ResumeToggle) {
                        self.toggle_resume_playback();
                        return;
                    }
                    let over_panel = match (layout, self.state.pointer) {
                        (Some(l), Some((x, y))) => l.settings_panel.contains(x, y),
                        _ => false,
                    };
                    if over_panel {
                        return;
                    }
                    let bar_hit = match (layout, self.state.pointer) {
                        (Some(l), Some((x, y))) if self.state.has_file => l.hit(x, y),
                        _ => None,
                    };
                    self.state.settings_open = false;
                    if bar_hit == Some(Target::Settings) || bar_hit.is_none() {
                        return;
                    }
                }
                let hit = match (layout, self.state.pointer) {
                    (Some(l), Some((x, y))) => l.hit(x, y),
                    _ => None,
                };
                let controls_shown = self.state.controls_visible && self.state.has_file;
                match hit.filter(|_| controls_shown) {
                    Some(Target::PlayPause) => self.command(&["cycle", "pause"]),
                    Some(Target::Timeline(f)) => {
                        self.state.dragging = Some(Target::Timeline(f));
                        self.state.position = f * self.state.duration;
                        self.seek_fraction(f, false);
                    }
                    Some(Target::Volume(f)) => {
                        self.state.dragging = Some(Target::Volume(f));
                        self.set_volume(f * 100.0);
                    }
                    Some(Target::Mute) => self.command(&["cycle", "mute"]),
                    Some(Target::Settings) => self.state.settings_open = !self.state.settings_open,
                    Some(Target::ResumeToggle) => self.toggle_resume_playback(),
                    Some(Target::Fullscreen) => self.toggle_fullscreen(),
                    None => {
                        if self.state.opening {
                            // The file is on its way; a click has nothing to act on yet.
                        } else if !self.state.has_file {
                            self.open_dialog();
                        } else if self.pending_click.take().is_some_and(|t| t.elapsed() < DOUBLE_CLICK) {
                            self.toggle_fullscreen();
                        } else {
                            self.pending_click = Some(Instant::now());
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                if let Some(Target::Timeline(f)) = self.state.dragging.take() {
                    self.seek_fraction(f, true);
                    self.flush_current_position(false);
                }
                self.state.dragging = None;
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => p.y / 40.0,
                };
                self.activity();
                self.set_volume(self.state.volume + steps * 5.0);
            }
            WindowEvent::DroppedFile(path) => self.open(&path.to_string_lossy()),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.activity();
                let ctrl = self.modifiers.control_key() || (cfg!(target_os = "macos") && self.modifiers.super_key());
                let shift = self.modifiers.shift_key();
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Space) => self.command(&["cycle", "pause"]),
                    Key::Named(NamedKey::ArrowLeft) => {
                        self.command(&["seek", if shift { "-1" } else { "-5" }, "relative+exact"])
                    }
                    Key::Named(NamedKey::ArrowRight) => {
                        self.command(&["seek", if shift { "1" } else { "5" }, "relative+exact"])
                    }
                    Key::Named(NamedKey::ArrowUp) => self.set_volume(self.state.volume + 5.0),
                    Key::Named(NamedKey::ArrowDown) => self.set_volume(self.state.volume - 5.0),
                    Key::Named(NamedKey::Escape) if self.state.settings_open => self.state.settings_open = false,
                    Key::Named(NamedKey::Escape) if self.state.fullscreen => self.toggle_fullscreen(),
                    Key::Named(NamedKey::Enter) if self.modifiers.alt_key() => self.toggle_fullscreen(),
                    Key::Character(c) => match (c.to_ascii_lowercase().as_str(), ctrl) {
                        ("o", true) => self.open_dialog(),
                        (",", true) => self.state.settings_open = !self.state.settings_open,
                        #[cfg(any(windows, target_os = "macos"))]
                        // A held key must not go on from looking to installing.
                        ("u", true) if shift && !event.repeat => self.update_requested(),
                        ("f", false) => self.toggle_fullscreen(),
                        ("m", false) => self.command(&["cycle", "mute"]),
                        ("k", false) => self.command(&["cycle", "pause"]),
                        ("j", false) => self.command(&["seek", "-10", "relative+exact"]),
                        ("l", false) => self.command(&["seek", "10", "relative+exact"]),
                        (".", false) => self.command(&["frame-step"]),
                        (",", false) => self.command(&["frame-back-step"]),
                        _ => {}
                    },
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(t) = self.pending_click
            && t.elapsed() >= DOUBLE_CLICK
        {
            self.pending_click = None;
            self.command(&["cycle", "pause"]);
        }
        if self.smoke_until.is_some_and(|t| Instant::now() >= t) {
            self.finish_smoke(event_loop);
            return;
        }
        if self.notice_until.is_some_and(|t| Instant::now() >= t) {
            self.notice_until = None;
            self.state.notice = None;
        }
        self.refresh();
        // Sleep until the next thing we asked for; otherwise wait for events.
        let mut next: Option<Instant> = self.smoke_until;
        let mut consider = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some(t) = self.pending_click {
            consider(t + DOUBLE_CLICK);
        }
        if let Some(t) = self.notice_until {
            consider(t);
        }
        if self.state.controls_visible && self.state.has_file && !self.state.paused && !self.state.settings_open {
            consider(self.last_activity + HIDE_AFTER);
        }
        event_loop.set_control_flow(match next {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outbox_keeps_events_until_there_is_an_event_loop() {
        let outbox = Outbox::new();
        let worker = outbox.clone();
        worker.send(UserEvent::MpvWakeup);
        worker.send(UserEvent::VideoOutput(Err("no device".into())));
        let route = outbox.0.lock().unwrap();
        let Route::Queue(events) = &*route else { panic!("no event loop is connected") };
        assert!(matches!(events[..], [UserEvent::MpvWakeup, UserEvent::VideoOutput(Err(_))]), "in order");
    }

    #[test]
    fn a_startup_mark_keeps_the_first_time() {
        let mut marks = Marks::new(Instant::now());
        marks.set(|m| &mut m.core);
        let first = marks.core;
        assert!(first.is_some());
        std::thread::sleep(Duration::from_millis(2));
        marks.set(|m| &mut m.core);
        assert_eq!(marks.core, first);
        assert_eq!(millis(None), "none");
    }
}
