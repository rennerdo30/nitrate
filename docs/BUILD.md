# Building Nitrate

```sh
cargo build --release
cargo run -- --mpv-info      # which libmpv Nitrate finds
```

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.100.0); `rustup` installs it automatically.

**libmpv** is loaded at runtime, so building needs no mpv headers or libraries. On Windows, `scripts\run.bat [FILE]` builds Nitrate, puts `libmpv-2.dll` next to `nitrate.exe` and starts it. The DLL comes from `NITRATE_LIBMPV` if set, otherwise from the pinned LGPL build that `scripts\fetch-libmpv.ps1` downloads once (checksum-verified) to `E:/Development/_cache/tools/libmpv/`. It needs mpv with the D3D11 render API (mpv `fe753a7824`, 2026-11-13, or newer). On macOS, `nitrate-mpv` searches `Contents/MacOS`, `Contents/Frameworks`, `/opt/homebrew/lib`, `/usr/local/lib`, and the system dynamic loader paths (e.g. `brew install mpv`). On Linux, install the distribution's libmpv package.

**Agent and CI checks without a window on screen:**
- `nitrate --mute --smoke 8 FILE` plays offscreen for 8 s and prints adapter, hwdec, frames, presents and dropped frames. `first_frame_ms` is the time from the start of `main` to the first presented video frame, and `startup_ms` breaks it down. (Up to 0.1.0-beta.3 the clock started after libmpv and the fonts had loaded, so older numbers look lower than they were.)
- `nitrate --mute --snapshot shot.png [FILE]` saves the composited frame (video plus controls).

## Fastest iteration

| Setting | Where | Why |
|---|---|---|
| `[profile.dev] debug = "line-tables-only"` | `Cargo.toml` | Faster codegen and linking, a smaller target folder |
| `[profile.dev.package."*"] opt-level = 2, debug = false` | `Cargo.toml` | Dependencies run fast in dev and build once (then come from sccache) |
| Incremental stays on for workspace crates | default | sccache passes these through uncached; incremental is the fast path for them |
| `rustc-wrapper` = shared sccache | `.cargo/config.toml` (local) | Dependencies compile once per machine, shared across worktrees and projects |
| `linker = "rust-lld.exe"` (Windows) | `.cargo/config.toml` (local) | Several times faster linking than `link.exe` |
| `target-dir` outside the repository | `.cargo/config.toml` (local) | One build folder per project, outside the source tree |
| `jobs = 8` | `.cargo/config.toml` (local) | Leaves headroom on a shared PC |
| `[profile.release] lto = "thin", codegen-units = 1` | `Cargo.toml` | Fast, small release binaries; unwinding stays on so worker panics are caught |

`.cargo/config.toml` is machine-local and gitignored. Copy `.cargo/config.example.toml` and adjust its paths. Without it, a plain `cargo build` works too.

## CI

GitHub-hosted runners (Windows, macOS, Linux) run `cargo fmt --check`, `clippy -D warnings`, the tests and a release build, with sccache backed by the GitHub Actions cache. Windows and macOS jobs build the installers (`scripts/package.ps1`, `scripts/package-macos.py`) and run lifecycle verification (`scripts/test-installer.ps1`, `scripts/test-macos-installer.py`). `cargo-deny` enforces the permissive licence list in `deny.toml`.

**Windows note:** release builds use the GUI subsystem, so a shell does not wait for them and their output is not shown. From a terminal, use the debug build or `Start-Process -Wait -RedirectStandardOutput`.
