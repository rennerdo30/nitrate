# Changelog

## 1.0.1

- **Updates show up sooner:** Nitrate looks for a new version at the start if the last look is over 4 hours old, instead of 24. A failed check is tried again after 15 minutes instead of a day. A found update shows its notice at every start until it is installed; before, closing Nitrate hid it for up to a day.
- **Check for updates yourself:** Ctrl+Shift+U (Cmd+Shift+U on macOS) looks right away when no update is showing, and says so when there is none. When one is showing, the same keys install it, as before. Nothing installs by itself.
- **Window size after fullscreen (Windows):** a maximised window that went to fullscreen and back now returns to its old size when restored, not to the size of the screen.
- Updated `serde_json` to 1.0.157 (RUSTSEC-2026-0649; Nitrate does not use the affected feature).

## 1.0.0

The first stable release. Windows 10 and 11 are the main platform; playback on macOS and Linux is newer and less tested.

- **Own title bar on Windows:** the video now reaches the top edge of the window, with minimise, maximise and close buttons in the style of Windows 11 drawn over it. They show and hide with the other controls. Snap layouts, dragging to a screen edge, double click to maximise, the right-click menu, the shadow and rounded corners stay the system's own.

## 0.1.0-beta.4

- **Playback on macOS and Linux (new, little tested):** video with hardware decoding and the same controls as Windows, through mpv's OpenGL render API. They need an installed libmpv (`brew install mpv`, or the distribution's package). On macOS, files opened from Finder work, and Cmd works in place of Ctrl. Linux builds and passes its tests, but has not been tried on a real desktop yet; there is no Linux download.
- **Faster start:** on the Windows test PC, a 1080p video shows its first frame 147 ms after launch instead of 428 ms (medians of 9 runs). The file is opened as soon as the player core is up, while the window, the graphics device and the fonts still load; before, each waited for the one before it. Compiled video shaders are kept between runs (at most 256 files). On Windows, only the hardware decoding bridge that is used gets loaded. While a file opens, the window no longer flashes "Drop a video here".
- libmpv builds without scripting support work.
- `--smoke` measures `first_frame_ms` from the start of the program to the first presented video frame, and prints each startup step.

## 0.1.0-beta.3

- **The display stays awake during video playback (#7):** while a video is playing, Nitrate asks the system to keep the screen on, so it does not dim, start the screensaver, or turn off. Pausing, reaching the end, playing audio only (including cover art or still images), or quitting releases that request. Windows, macOS and Linux each use the platform's own inhibit on a background worker thread.
- **macOS packaging and bundle self-update:** added Apple Silicon `.app`, `.dmg`, `.pkg` and `.zip` packaging with CI installer verification and in-bundle update support.
- **Updated bundled Windows `libmpv-2.dll`:** updated the pinned LGPL build to `2026-12-19-af46702b05` (mpv `af46702b05`, client API 2.7 with D3D11 render API).

## 0.1.0-beta.2

- **Remember and resume playback position per file (#6):** Nitrate saves each file's playback position in `positions.json` on a background worker thread (atomically, persisting across app and Windows restarts), resumes automatically when reopened, and clears the saved position when playback finishes. Toggle it from the settings button or `Ctrl+,` (stored in `settings.json`), or bypass for one launch with `--no-resume`.
- **On crates.io as 0.1.0-beta.1:** the app crate is `nitrate-player` (the program is still `nitrate`). All four crates carry metadata, their own README and licence, and exact sibling versions. CI checks that they package and build from their packaged files alone, and a manual `publish-crate` workflow uploads them. The exe icon moved to `crates/nitrate-app/nitrate.ico`.
- **Website** at nitrate.renner.dev (`website/`, deployed by hand through the Website Pages workflow) and a README with screenshots, install and usage.
- `--start SECS` starts playback at a position, `--pause` opens a file paused, and `--hover F` points a `--snapshot` at the timeline.
- `scripts/screenshots.ps1` retakes the screenshots from the real player with Nitrate's own demo footage (`scripts/demo-footage.py`).

## 0.1.0-beta.1

The first beta: a fast media player for Windows, built on libmpv. macOS and Linux follow.

- Repository setup: Cargo workspace, CI on Windows, macOS and Linux, Windows setup and release drafts, logo.
- `nitrate-mpv` finds and loads libmpv at runtime and checks its client API version (`nitrate --mpv-info`).
- **Windows MVP player:** mpv renders through its D3D11 render API into Nitrate's own swap chain, with d3d11va hardware decoding on the same device (WARP when there is no GPU). Controls drawn by Nitrate: timeline with hover time, play/pause, time, mute, volume, fullscreen, title; they hide while playing. Open by command line, drag and drop or Ctrl+O; keyboard shortcuts.
- `--smoke` and `--snapshot` for offscreen checks; `scripts\run.bat` builds, fetches the pinned libmpv once and starts Nitrate.
- **Windows setup:** ships libmpv-2.dll with its LGPL notice and licence; registers Nitrate per user for 21 video and audio types ("Open with" and Default apps), with a finish-page shortcut to make it the default player. Uninstall removes only Nitrate's own entries. The exe has the Nitrate icon.
- **Updates:** an installed release build checks GitHub releases once a day in the background; when one is found, a notice appears and Ctrl+Shift+U downloads it, checks it against SHA256SUMS.txt, closes Nitrate and lets the setup install and restart it. Never automatically, never in the middle of playback without asking. `NITRATE_NO_UPDATE` turns checks off, `NITRATE_UPDATE_CHANNEL=stable|beta` picks the channel.
