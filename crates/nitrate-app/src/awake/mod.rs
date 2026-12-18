//! Keeps the display awake while a video is playing.
//!
//! The decision ([`display_should_stay_awake`]) is pure. Taking and releasing
//! the platform inhibit happens on one worker thread, so the UI thread only
//! sends a message and never waits on the system (AGENTS.md rule 1). The
//! worker blocks on that message otherwise: a paused player does not wake it.
//!
//! The inhibit is held only while a real video is playing. It is released
//! when playback is paused, the file ends, the player goes idle, the current
//! track is audio or a still image, or the worker exits with the process.
//! Dropping the guard is what releases it, including after a panic on the
//! worker (AGENTS.md rule 8).

#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    pub(super) struct Guard;
    pub(super) fn acquire() -> Result<Guard, String> {
        Err("this platform cannot keep the display awake".into())
    }
}

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

/// What the player knows when it decides whether the display must stay on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WakeInput {
    /// A file is loaded, the player is not idle, and playback has not ended.
    pub(crate) playing: bool,
    /// libmpv's pause flag.
    pub(crate) paused: bool,
    /// A moving picture is selected. Still images and cover art are not video.
    pub(crate) real_video: bool,
}

/// `true` while the screen should stay on.
pub(crate) fn display_should_stay_awake(input: WakeInput) -> bool {
    input.playing && !input.paused && input.real_video
}

/// A loaded file that is still in playback, not idle and not finished.
pub(crate) fn playback_is_active(has_file: bool, file_loaded: bool, ended: bool) -> bool {
    has_file && file_loaded && !ended
}

/// The selected video track, as reported by libmpv.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Tracks {
    /// `vid`. Zero means no video track is selected.
    pub(crate) vid: i64,
    /// `current-tracks/video/image`: a still picture rather than a video.
    pub(crate) still_image: bool,
    /// `current-tracks/video/albumart`: cover art attached to an audio file.
    pub(crate) album_art: bool,
}

impl Tracks {
    /// A track that should keep the display on. Cover art must not.
    pub(crate) fn is_real_video(self) -> bool {
        self.vid > 0 && !self.still_image && !self.album_art
    }
}

enum Cmd {
    Want(bool),
    Shutdown,
}

/// Owns the platform inhibit on a background thread.
pub(crate) struct WakeController {
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl WakeController {
    /// Starts the worker. The display is free to sleep until [`Self::set`]
    /// is called with `true`.
    pub(crate) fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("nitrate-awake".into()).spawn(move || {
            if catch_unwind(AssertUnwindSafe(|| worker(rx))).is_err() {
                eprintln!("nitrate: display wake thread crashed");
            }
        });
        match thread {
            Ok(thread) => Self { tx: Some(tx), thread: Some(thread) },
            Err(error) => {
                eprintln!("nitrate: could not keep the display awake: {error}");
                Self { tx: None, thread: None }
            }
        }
    }

    /// Asks the worker to hold (`true`) or release (`false`) the inhibit.
    /// Returns immediately. The caller should skip a call that does not
    /// change the last request, so playback does not wake this thread.
    pub(crate) fn set(&self, on: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Want(on));
        }
    }
}

impl Drop for WakeController {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Cmd::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker(rx: Receiver<Cmd>) {
    // Dropped on every exit path, including Shutdown, which releases the
    // inhibit before the thread ends.
    let mut guard: Option<platform::Guard> = None;
    let mut logged = false;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Shutdown => break,
            Cmd::Want(false) => guard = None,
            Cmd::Want(true) => {
                if guard.is_none() {
                    match platform::acquire() {
                        Ok(next) => guard = Some(next),
                        Err(error) => {
                            if !logged {
                                logged = true;
                                eprintln!("nitrate: could not keep the display awake: {error}");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_display_awake_only_while_video_plays() {
        let playing = WakeInput { playing: true, paused: false, real_video: true };
        assert!(display_should_stay_awake(playing));
        let held_off = [
            WakeInput { playing: false, ..playing },
            WakeInput { paused: true, ..playing },
            WakeInput { real_video: false, ..playing },
        ];
        for input in held_off {
            assert!(!display_should_stay_awake(input), "{input:?}");
        }
    }

    #[test]
    fn active_playback_requires_a_loaded_file_that_has_not_ended() {
        assert!(playback_is_active(true, true, false));
        assert!(!playback_is_active(false, true, false), "idle");
        assert!(!playback_is_active(true, false, false), "not loaded yet");
        assert!(!playback_is_active(true, true, true), "end of file");
    }

    #[test]
    fn still_images_and_missing_video_do_not_count_as_video() {
        assert!(Tracks { vid: 1, ..Tracks::default() }.is_real_video());
        assert!(Tracks { vid: 2, still_image: false, album_art: false }.is_real_video());
        assert!(!Tracks { vid: 0, ..Tracks::default() }.is_real_video());
        assert!(!Tracks { vid: -1, ..Tracks::default() }.is_real_video());
        assert!(!Tracks { vid: 1, still_image: true, album_art: false }.is_real_video());
        assert!(!Tracks { vid: 1, still_image: false, album_art: true }.is_real_video());
    }

    #[test]
    fn controller_starts_stops_and_releases() {
        let wake = WakeController::spawn();
        wake.set(true);
        wake.set(false);
        wake.set(true);
        drop(wake);
    }
}
