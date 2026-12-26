//! In-app updates. The check runs on a worker at the start, if the last one is
//! some hours old or an update is waiting, and whenever the user asks for it;
//! installing downloads the platform update package,
//! verifies it against the release's SHA256SUMS.txt and starts the handoff
//! process, then Nitrate closes so the updater can replace it and relaunch.
//! Nothing here runs on the UI thread.

use nitrate_update::{Candidate, Channel, Version};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::SystemTime;

/// Whether this copy was installed in a self-updatable location
/// (`%LOCALAPPDATA%\Programs\nitrate` on Windows; `/Applications/Nitrate.app`
/// or `~/Applications/Nitrate.app` on macOS). Portable copies and development
/// builds only report updates.
pub fn installed() -> bool {
    nitrate_update::is_installed_copy()
}

/// Update policy. Until Nitrate has a settings file: `NITRATE_NO_UPDATE`
/// turns checks off and `NITRATE_UPDATE_CHANNEL=stable|beta` picks the channel
/// (default: beta for prerelease builds, stable otherwise).
pub struct Policy {
    pub enabled: bool,
    pub channel: Option<String>,
    /// Check for updates now: ignores the last check's time and says why when
    /// updates are off.
    pub force: bool,
}

pub enum Outcome {
    Found(Candidate),
    UpToDate,
    Skipped,
    /// Updates are off for this copy; the reason, for an explicit check.
    Off(String),
}

/// Runs the check if it is due. Called on a worker.
fn check(policy: &Policy) -> Result<Outcome, String> {
    let off = if cfg!(debug_assertions) {
        Some("This is a development build; updates are off. Release builds check by themselves.")
    } else if !policy.enabled || std::env::var_os("NITRATE_NO_UPDATE").is_some() {
        Some("Updates are off (NITRATE_NO_UPDATE is set).")
    } else {
        None
    };
    if let Some(why) = off {
        return Ok(if policy.force { Outcome::Off(why.into()) } else { Outcome::Skipped });
    }
    let current = Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    let Some(dir) = crate::storage::data_dir() else { return Ok(Outcome::Skipped) };
    let stamp = dir.join("update-check");
    if !policy.force && !nitrate_update::due(&stamp, SystemTime::now()) {
        return Ok(Outcome::Skipped);
    }
    let channel = Channel::from_setting(policy.channel.as_deref(), &current);
    let result = nitrate_update::check(&current, channel);
    if let Err(e) = nitrate_update::record_check(&stamp, &result, SystemTime::now()) {
        eprintln!("nitrate: could not record the update check: {e}");
    }
    Ok(match result.map_err(|e| e.to_string())? {
        Some(c) => Outcome::Found(c),
        None => Outcome::UpToDate,
    })
}

/// Starts the check on a named worker; `done` receives the result. A
/// panic is reported as an error, never taken down with the app.
pub fn spawn_check(policy: Policy, done: impl FnOnce(Result<Outcome, String>) + Send + 'static) {
    let _ = std::thread::Builder::new().name("nitrate-update-check".into()).spawn(move || {
        let r =
            catch_unwind(AssertUnwindSafe(|| check(&policy))).unwrap_or_else(|_| Err("update check crashed".into()));
        done(r);
    });
}

/// Downloads, verifies and starts the update handoff. Called on a worker. On
/// `Ok` the caller closes Nitrate; the updater waits for it, installs and
/// starts it again.
fn install(c: &Candidate) -> Result<(), String> {
    if !installed() {
        return Err(nitrate_update::not_installed_message());
    }
    let payload = nitrate_update::download_verified(c).map_err(|e| e.to_string())?;
    nitrate_update::launch_setup(&payload, &c.version).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn spawn_install(c: Candidate, done: impl FnOnce(Result<(), String>) + Send + 'static) {
    let _ = std::thread::Builder::new().name("nitrate-update-install".into()).spawn(move || {
        let r = catch_unwind(AssertUnwindSafe(|| install(&c))).unwrap_or_else(|_| Err("update crashed".into()));
        done(r);
    });
}

/// What the status bar says about an available update.
pub fn notice(version: &Version) -> String {
    if installed() {
        #[cfg(target_os = "macos")]
        {
            format!("Nitrate {version} is available · Cmd+Shift+U to install")
        }
        #[cfg(not(target_os = "macos"))]
        {
            format!("Nitrate {version} is available · Ctrl+Shift+U to install")
        }
    } else {
        format!("Nitrate {version} is available · {}", nitrate_update::RELEASE_PAGE)
    }
}
