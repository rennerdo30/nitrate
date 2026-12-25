//! Persistent user settings and per-file playback positions.
//!
//! All file I/O runs on a background worker thread; the UI thread never reads
//! or writes disk directly (AGENTS.md rule 1). Writes go through a sibling
//! temporary file and atomic rename so a power loss or Windows restart never
//! leaves a truncated file. Both memory and file size are strictly bounded
//! (AGENTS.md rule 9), and corrupt or missing files fall back cleanly to
//! defaults without panicking (AGENTS.md rule 8).

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Maximum number of saved video positions kept on disk (LRU eviction).
pub const MAX_ENTRIES: usize = 500;
/// Positions earlier than this are treated as the beginning of the file.
pub const MIN_SAVE_SECS: f64 = 1.0;
/// Positions within this margin of the end are treated as finished.
pub const END_MARGIN_SECS: f64 = 1.0;
/// How often the current position is saved during uninterrupted playback.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(10);

/// Compiled shaders kept on disk; mpv adds files but never removes any.
pub const MAX_SHADER_FILES: usize = 256;

const MAX_SETTINGS_BYTES: u64 = 64 * 1024;
const MAX_STORE_BYTES: u64 = 2 * 1024 * 1024;
const STORE_VERSION: u64 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Per-user local data folder (playback positions, update check stamp).
pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("NITRATE_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    let d = std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("nitrate"));
    #[cfg(target_os = "macos")]
    let d = std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support/nitrate"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let d = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        .map(|p| p.join("nitrate"));
    d
}

/// Per-user configuration folder (settings).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("NITRATE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    let d = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(|p| PathBuf::from(p).join("nitrate"));
    #[cfg(target_os = "macos")]
    let d = std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support/nitrate"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let d = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .map(|p| p.join("nitrate"));
    d
}

pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.json"))
}

pub fn positions_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("positions.json"))
}

/// Where mpv keeps compiled shaders between runs.
pub fn shader_cache_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("shader-cache"))
}

/// Deletes the oldest files in `dir` until at most `max` are left. A missing
/// folder is empty.
pub fn prune_files(dir: &Path, max: usize) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            Some((meta.modified().unwrap_or(UNIX_EPOCH), entry.path()))
        })
        .collect();
    files.sort();
    let surplus = files.len().saturating_sub(max);
    for (_, path) in files.into_iter().take(surplus) {
        fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// User settings persisted in `settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Remember and automatically resume each video's playback position.
    pub resume_playback: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { resume_playback: true }
    }
}

impl Settings {
    pub fn parse(input: &str) -> Self {
        let mut settings = Self::default();
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(input)
            && let Some(resume) = map.get("resume_playback").and_then(Value::as_bool)
        {
            settings.resume_playback = resume;
        }
        settings
    }

    pub fn load(path: &Path) -> Self {
        match read_bounded(path, MAX_SETTINGS_BYTES) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    /// Saves settings atomically while preserving any unknown keys in the file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut map = read_bounded(path, MAX_SETTINGS_BYTES)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        map.insert("resume_playback".into(), Value::Bool(self.resume_playback));
        let mut json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
        json.push('\n');
        write_atomic(path, json.as_bytes())
    }
}

/// What to do with a file's playback position when persisting state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PositionAction {
    Save(f64),
    Clear,
}

/// Decides whether the current position should be saved or cleared.
pub fn classify_position(position: f64, duration: f64, eof_reached: bool) -> PositionAction {
    if eof_reached || !position.is_finite() || position < MIN_SAVE_SECS {
        return PositionAction::Clear;
    }
    if duration.is_finite() && duration > 0.0 && (duration - position) <= END_MARGIN_SECS {
        return PositionAction::Clear;
    }
    PositionAction::Save(position)
}

/// Returns true when `path` looks like a network URL (`scheme://...`).
pub fn is_network_url(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Resolves a local file path into a stable storage key.
///
/// Runs `fs::canonicalize` so callers should invoke this on a worker thread.
/// Returns `None` for empty strings and network URLs.
pub fn normalize_key(path: &str) -> Option<String> {
    if path.is_empty() || is_network_url(path) {
        return None;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        let p = Path::new(path);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().map(|cwd| cwd.join(p)).unwrap_or_else(|_| p.to_path_buf())
        };
        clean_lexical(&abs)
    });
    Some(normalize_path_for_key(&resolved, cfg!(windows)))
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Converts a resolved path into a canonical key string.
///
/// On Windows (`windows_style = true`), strips `\\?\` / `\\?\UNC\` extended
/// prefixes, normalises `/` to `\`, and case-folds so equivalent paths map to
/// the same entry.
fn normalize_path_for_key(path: &Path, windows_style: bool) -> String {
    let raw = path.to_string_lossy();
    if !windows_style {
        return raw.into_owned();
    }
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    stripped.replace('/', r"\").to_lowercase()
}

/// One saved playback position entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionEntry {
    pub position: f64,
    /// Unix timestamp in seconds when the entry was last updated.
    pub updated: u64,
}

/// Bounded in-memory map of normalised file keys to saved playback positions.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PositionStore {
    entries: BTreeMap<String, PositionEntry>,
}

impl PositionStore {
    pub fn parse(input: &str) -> Self {
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(input) else {
            return Self::default();
        };
        let Some(Value::Object(raw_entries)) = root.get("entries") else {
            return Self::default();
        };
        let mut entries = BTreeMap::new();
        for (key, value) in raw_entries {
            if key.is_empty() {
                continue;
            }
            let Some(obj) = value.as_object() else { continue };
            let Some(position) = obj.get("position").and_then(Value::as_f64) else { continue };
            if !position.is_finite() || position < MIN_SAVE_SECS {
                continue;
            }
            let updated = obj.get("updated").and_then(Value::as_u64).unwrap_or(0);
            entries.insert(key.clone(), PositionEntry { position, updated });
        }
        let mut store = Self { entries };
        store.prune(MAX_ENTRIES);
        store
    }

    pub fn to_json(&self) -> Result<String, String> {
        let mut entries = Map::with_capacity(self.entries.len());
        for (key, entry) in &self.entries {
            if !entry.position.is_finite() || entry.position < MIN_SAVE_SECS {
                continue;
            }
            let Some(pos) = serde_json::Number::from_f64(round_ms(entry.position)) else {
                continue;
            };
            let mut obj = Map::with_capacity(2);
            obj.insert("position".into(), Value::Number(pos));
            obj.insert("updated".into(), Value::from(entry.updated));
            entries.insert(key.clone(), Value::Object(obj));
        }
        let mut root = Map::with_capacity(2);
        root.insert("version".into(), Value::from(STORE_VERSION));
        root.insert("entries".into(), Value::Object(entries));
        let mut json = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
        json.push('\n');
        Ok(json)
    }

    pub fn get(&self, key: &str) -> Option<f64> {
        self.entries.get(key).map(|e| e.position).filter(|p| p.is_finite() && *p >= MIN_SAVE_SECS)
    }

    /// Inserts or updates a file's position. Returns `true` if the stored
    /// state changed.
    pub fn set(&mut self, key: String, position: f64, now: u64) -> bool {
        if key.is_empty() || !position.is_finite() || position < MIN_SAVE_SECS {
            return self.remove(&key);
        }
        let position = round_ms(position);
        let unchanged = self.entries.get(&key).is_some_and(|e| (e.position - position).abs() < 0.001);
        if unchanged {
            return false;
        }
        self.entries.insert(key, PositionEntry { position, updated: now });
        self.prune(MAX_ENTRIES);
        true
    }

    /// Removes a file's saved position. Returns `true` if an entry existed.
    pub fn remove(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn prune(&mut self, max_entries: usize) {
        if self.entries.len() <= max_entries {
            return;
        }
        let mut by_age: Vec<(u64, String)> = self.entries.iter().map(|(k, v)| (v.updated, k.clone())).collect();
        by_age.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let drop_count = self.entries.len() - max_entries;
        for (_, key) in by_age.into_iter().take(drop_count) {
            self.entries.remove(&key);
        }
    }
}

fn round_ms(secs: f64) -> f64 {
    (secs * 1000.0).round() / 1000.0
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Disk-backed position store that reloads before mutating so multiple Nitrate
/// windows do not overwrite each other's saved positions.
pub struct PositionDisk {
    path: PathBuf,
    store: PositionStore,
    last_stamp: Option<(SystemTime, u64)>,
}

impl PositionDisk {
    pub fn load(path: PathBuf) -> Self {
        let mut disk = Self { path, store: PositionStore::default(), last_stamp: None };
        disk.reload_if_changed();
        disk
    }

    pub fn get(&mut self, key: &str) -> Option<f64> {
        self.reload_if_changed();
        self.store.get(key)
    }

    pub fn save_position(&mut self, key: String, position: f64, now: u64) -> Result<(), String> {
        self.reload_if_changed();
        if self.store.set(key, position, now) {
            self.flush()?;
        }
        Ok(())
    }

    pub fn clear_position(&mut self, key: &str) -> Result<(), String> {
        self.reload_if_changed();
        if self.store.remove(key) {
            self.flush()?;
        }
        Ok(())
    }

    fn reload_if_changed(&mut self) {
        let stamp = file_stamp(&self.path);
        if stamp == self.last_stamp {
            return;
        }
        self.store = match read_bounded(&self.path, MAX_STORE_BYTES) {
            Ok(text) => PositionStore::parse(&text),
            Err(_) => PositionStore::default(),
        };
        self.last_stamp = stamp;
    }

    fn flush(&mut self) -> Result<(), String> {
        let json = self.store.to_json()?;
        write_atomic(&self.path, json.as_bytes())?;
        self.last_stamp = file_stamp(&self.path);
        Ok(())
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

fn read_bounded(path: &Path, limit: u64) -> Result<String, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut text = String::new();
    let mut limited = file.take(limit + 1);
    limited.read_to_string(&mut text).map_err(|e| e.to_string())?;
    if text.len() as u64 > limit {
        return Err(format!("{} exceeds {limit} bytes", path.display()));
    }
    Ok(text)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("nitrate");
    let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut file = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        let _ = file.sync_all();
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename to {}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("nitrate-storage-{name}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn classifies_positions_for_save_and_clear() {
        assert_eq!(classify_position(0.0, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(0.9, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(1.0, 600.0, false), PositionAction::Save(1.0));
        assert_eq!(classify_position(125.5, 600.0, false), PositionAction::Save(125.5));
        assert_eq!(classify_position(598.9, 600.0, false), PositionAction::Save(598.9));
        assert_eq!(classify_position(599.0, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(600.0, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(120.0, 600.0, true), PositionAction::Clear);
        assert_eq!(classify_position(f64::NAN, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(-5.0, 600.0, false), PositionAction::Clear);
        assert_eq!(classify_position(15.0, 0.0, false), PositionAction::Save(15.0));
        assert_eq!(classify_position(15.0, 0.0, true), PositionAction::Clear);
    }

    #[test]
    fn detects_network_urls_without_confusing_local_paths() {
        assert!(is_network_url("https://example.com/video.mp4"));
        assert!(is_network_url("http://localhost:8080/stream"));
        assert!(is_network_url("rtsp://cam.local/live"));
        assert!(!is_network_url(r"C:\Videos\clip.mkv"));
        assert!(!is_network_url(r"\\server\share\clip.mkv"));
        assert!(!is_network_url("/home/user/clip.mkv"));
        assert!(!is_network_url("clip.mkv"));
    }

    #[test]
    fn normalises_windows_and_unix_keys() {
        assert_eq!(normalize_path_for_key(Path::new(r"\\?\E:\Videos\Film.MKV"), true), r"e:\videos\film.mkv");
        assert_eq!(normalize_path_for_key(Path::new(r"\\?\UNC\nas\media\Clip.mp4"), true), r"\\nas\media\clip.mp4");
        assert_eq!(normalize_path_for_key(Path::new("E:/Videos/Film.mkv"), true), r"e:\videos\film.mkv");
        assert_eq!(normalize_path_for_key(Path::new("/home/User/Film.mkv"), false), "/home/User/Film.mkv");
    }

    #[test]
    fn settings_round_trip_and_preserve_unknown_keys() {
        let dir = TempDir::new("settings");
        let path = dir.0.join("settings.json");

        assert_eq!(Settings::load(&path), Settings { resume_playback: true });

        fs::write(&path, r#"{"future_option": 42, "resume_playback": false}"#).expect("seed");
        assert_eq!(Settings::load(&path), Settings { resume_playback: false });

        Settings { resume_playback: true }.save(&path).expect("save");
        assert_eq!(Settings::load(&path), Settings { resume_playback: true });

        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(raw.get("future_option"), Some(&Value::from(42)));
        assert_eq!(raw.get("resume_playback"), Some(&Value::Bool(true)));
    }

    #[test]
    fn settings_recover_from_corrupt_json() {
        let dir = TempDir::new("settings-corrupt");
        let path = dir.0.join("settings.json");
        fs::write(&path, "{not valid json").expect("seed");
        assert_eq!(Settings::load(&path), Settings::default());
    }

    #[test]
    fn position_store_tracks_files_independently_and_clears() {
        let mut store = PositionStore::default();
        assert!(store.set("video-a.mkv".into(), 42.3456, 100));
        assert!(store.set("video-b.mkv".into(), 315.2, 101));
        assert_eq!(store.get("video-a.mkv"), Some(42.346));
        assert_eq!(store.get("video-b.mkv"), Some(315.2));

        let json = store.to_json().expect("serialise");
        let reloaded = PositionStore::parse(&json);
        assert_eq!(reloaded, store);

        assert!(store.remove("video-a.mkv"));
        assert!(!store.remove("video-a.mkv"));
        assert_eq!(store.get("video-a.mkv"), None);
        assert_eq!(store.get("video-b.mkv"), Some(315.2));
    }

    #[test]
    fn position_store_evicts_oldest_entries_at_cap() {
        let mut store = PositionStore::default();
        for i in 0..(MAX_ENTRIES + 25) {
            store.set(format!("video-{i:04}.mkv"), 10.0 + i as f64, 1_000 + i as u64);
        }
        assert_eq!(store.len(), MAX_ENTRIES);
        assert_eq!(store.get("video-0000.mkv"), None, "oldest entry evicted");
        assert_eq!(store.get("video-0024.mkv"), None, "25th oldest entry evicted");
        assert!(store.get("video-0025.mkv").is_some(), "26th entry kept");
        assert!(store.get(&format!("video-{:04}.mkv", MAX_ENTRIES + 24)).is_some());
    }

    #[test]
    fn position_store_ignores_invalid_entries() {
        let raw = r#"{
            "version": 1,
            "entries": {
                "good.mkv": { "position": 90.5, "updated": 10 },
                "too-early.mkv": { "position": 0.2, "updated": 11 },
                "negative.mkv": { "position": -12.0, "updated": 12 },
                "bad-type.mkv": { "position": "oops", "updated": 13 },
                "": { "position": 50.0, "updated": 14 }
            }
        }"#;
        let store = PositionStore::parse(raw);
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("good.mkv"), Some(90.5));
        assert_eq!(PositionStore::parse("corrupt"), PositionStore::default());
    }

    #[test]
    fn position_disk_merges_concurrent_windows() {
        let dir = TempDir::new("disk-merge");
        let path = dir.0.join("positions.json");

        let mut win_a = PositionDisk::load(path.clone());
        let mut win_b = PositionDisk::load(path.clone());

        win_a.save_position("a.mkv".into(), 65.0, 100).expect("save a");
        win_b.save_position("b.mkv".into(), 140.0, 101).expect("save b");

        // Fresh instance after restart sees both videos.
        let mut reopened = PositionDisk::load(path.clone());
        assert_eq!(reopened.get("a.mkv"), Some(65.0));
        assert_eq!(reopened.get("b.mkv"), Some(140.0));

        // Finishing video A clears only A.
        win_a.clear_position("a.mkv").expect("clear a");
        let mut reopened = PositionDisk::load(path);
        assert_eq!(reopened.get("a.mkv"), None);
        assert_eq!(reopened.get("b.mkv"), Some(140.0));
    }

    #[test]
    fn normalize_key_resolves_real_file_consistently() {
        let dir = TempDir::new("norm-key");
        let file = dir.0.join("Sample.mkv");
        fs::write(&file, b"demo").expect("file");

        let k1 = normalize_key(&file.to_string_lossy()).expect("key 1");
        let dot_path = dir.0.join(".").join("Sample.mkv");
        let k2 = normalize_key(&dot_path.to_string_lossy()).expect("key 2");
        assert_eq!(k1, k2);
        assert_eq!(normalize_key("https://example.com/v.mp4"), None);
        assert_eq!(normalize_key(""), None);
    }

    #[test]
    fn pruning_keeps_the_newest_files() {
        let dir = std::env::temp_dir().join(format!("nitrate-prune-{}", std::process::id()));
        prune_files(&dir, 2).expect("a missing folder is empty");
        fs::create_dir_all(dir.join("folder")).unwrap();
        for age in 0..5u64 {
            let file = File::create(dir.join(format!("shader-{age}"))).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age * 60)).unwrap();
        }
        prune_files(&dir, 2).unwrap();
        let mut left: Vec<_> =
            fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["folder", "shader-0", "shader-1"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
