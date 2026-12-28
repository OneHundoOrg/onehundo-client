//! In-app updates for the AppImage build: look up the latest release on onehundo.org, download it,
//! check it, and replace the AppImage file in place. The running process keeps its old file (an
//! AppImage holds it open), so nothing changes under a game being tracked; the new version starts
//! with the next launch or "Restart now".
//!
//! What an update is trusted on: the release feed's address is fixed in the app and HTTPS only, and
//! the file must match the feed's size and SHA-256, be an AppImage, be newer than this version, and
//! report that version when run. With a release key in the bundled keyring the release must also be
//! signed by it (`release_signature.rs`); an empty keyring would leave it to HTTPS and the checksum.

use crate::core::autostart::running_appimage;
use crate::core::config::{default_config_dir, write_secret_file};
#[cfg(unix)]
use crate::core::types::sha256_hex;
use crate::packs::signature::TrustedKeyring;
use crate::ui::desktop::release_signature::{bundled_release_keys, verify_release};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DOWNLOADS_URL: &str = "https://onehundo.org/downloads";
const FEED_URL: &str = "https://onehundo.org/downloads/latest.json";
const MAX_FEED_BYTES: u64 = 64 * 1024;
const MAX_RELEASE_BYTES: u64 = 100 * 1024 * 1024;
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// What the player chose, in `<config_dir>/updates.json`. Its own file: the daemon owns
/// `config.json` and may rewrite it at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    pub auto_check: bool,
    pub auto_install: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_install: false,
        }
    }
}

impl UpdateSettings {
    fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("updates.json")
    }

    pub fn load(config_dir: &Path) -> Self {
        fs::read_to_string(Self::path(config_dir))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::create_dir_all(config_dir)
            .and_then(|()| write_secret_file(&Self::path(config_dir), json.as_bytes()))
            .map_err(|e| format!("Could not save update settings: {}", e))
    }
}

/// The latest release, as `/downloads/latest.json` describes it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default)]
    pub filename: String,
    /// The release key and its signature (`release_signature.rs`), when the release is signed.
    #[serde(default)]
    pub key_id: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Checking,
    Installing,
}

/// What the window and tray show.
#[derive(Debug, Clone)]
pub struct UpdateStatus {
    pub settings: UpdateSettings,
    pub activity: Activity,
    /// Found, newer, and not installed yet.
    pub available: Option<Release>,
    /// Installed on disk; runs after a restart.
    pub installed: Option<String>,
    pub error: Option<String>,
    pub checked: bool,
}

#[derive(Clone)]
pub struct Updater {
    config_dir: PathBuf,
    feed_url: String,
    current: String,
    /// The AppImage to replace; `None` when not running from one (built from source).
    target: Option<PathBuf>,
    release_keys: TrustedKeyring,
    status: Arc<Mutex<UpdateStatus>>,
}

impl Updater {
    pub fn for_this_app() -> Self {
        // Only a loopback address can stand in for onehundo.org, for testing a packaged build.
        let feed_url = std::env::var("ONEHUNDO_UPDATE_FEED")
            .ok()
            .filter(|u| is_loopback_http(u))
            .unwrap_or_else(|| FEED_URL.to_string());
        Self::new(
            default_config_dir(),
            feed_url,
            env!("CARGO_PKG_VERSION"),
            running_appimage(),
        )
    }

    pub fn new(config_dir: PathBuf, feed_url: String, current: &str, target: Option<PathBuf>) -> Self {
        let status = UpdateStatus {
            settings: UpdateSettings::load(&config_dir),
            activity: Activity::Idle,
            available: None,
            installed: None,
            error: None,
            checked: false,
        };
        Self {
            config_dir,
            feed_url,
            current: current.to_string(),
            target,
            release_keys: bundled_release_keys(),
            status: Arc::new(Mutex::new(status)),
        }
    }

    /// Other release keys than the bundled ones, for tests.
    pub fn with_release_keys(mut self, keys: TrustedKeyring) -> Self {
        self.release_keys = keys;
        self
    }

    pub fn current_version(&self) -> &str {
        &self.current
    }

    pub fn can_install(&self) -> bool {
        self.target.is_some()
    }

    pub fn status(&self) -> UpdateStatus {
        self.lock().clone()
    }

    pub fn set_settings(&self, settings: UpdateSettings) -> Result<(), String> {
        settings.save(&self.config_dir)?;
        self.lock().settings = settings;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, UpdateStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the one slot for work; false when a check or install is already running.
    fn begin(&self, activity: Activity) -> bool {
        let mut s = self.lock();
        if s.activity != Activity::Idle {
            return false;
        }
        s.activity = activity;
        s.error = None;
        true
    }

    fn end<T>(&self, result: &Result<T, String>) {
        let mut s = self.lock();
        s.activity = Activity::Idle;
        s.error = result.as_ref().err().cloned();
    }

    /// Looks for a version newer than this one (or than the one already installed on disk).
    pub fn check(&self) -> Result<Option<Release>, String> {
        if !self.begin(Activity::Checking) {
            return Err("OneHundo is already checking for or installing an update.".to_string());
        }
        let result = fetch_latest(&self.feed_url).and_then(|release| {
            let have = self.lock().installed.clone().unwrap_or_else(|| self.current.clone());
            match (parse_version(&release.version), parse_version(&have)) {
                // Only a release that would be offered has to be signed.
                (Some(new), Some(old)) if new > old => {
                    verify_release(&release, &self.release_keys).map(|()| Some(release))
                }
                (Some(_), Some(_)) => Ok(None),
                _ => Err("The update information could not be read.".to_string()),
            }
        });
        if let Ok(found) = &result {
            let mut s = self.lock();
            s.available = found.clone();
            s.checked = true;
        }
        self.end(&result);
        result
    }

    /// Downloads, checks and puts `release` in the AppImage's place.
    pub fn install(&self, release: &Release) -> Result<(), String> {
        if !self.begin(Activity::Installing) {
            return Err("OneHundo is already checking for or installing an update.".to_string());
        }
        let result = match &self.target {
            // Checked again at the point of use: an install never trusts a Release it was handed.
            Some(target) => verify_release(release, &self.release_keys)
                .and_then(|()| install_over(target, release, &self.feed_url)),
            None => Err(format!(
                "This copy of OneHundo is not an AppImage. Get the new version at {}.",
                DOWNLOADS_URL
            )),
        };
        if result.is_ok() {
            let mut s = self.lock();
            s.available = None;
            s.installed = Some(release.version.clone());
        }
        self.end(&result);
        result
    }

    pub fn check_in_background(&self, changed: impl Fn() + Send + 'static) {
        let updater = self.clone();
        thread::spawn(move || {
            let _ = updater.check();
            changed();
        });
    }

    pub fn install_in_background(&self, changed: impl Fn() + Send + 'static) {
        let Some(release) = self.status().available else {
            return;
        };
        let updater = self.clone();
        thread::spawn(move || {
            let _ = updater.install(&release);
            changed();
        });
    }

    /// The automatic loop: looks shortly after start and then every six hours, as the settings
    /// allow, until `stop`. It runs apart from the window, which draws nothing while hidden.
    pub fn run_automatic(&self, stop: &AtomicBool, changed: impl Fn()) {
        let mut next = Instant::now() + FIRST_CHECK_AFTER;
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(250));
            if Instant::now() < next {
                continue;
            }
            let s = self.status();
            if !s.settings.auto_check || s.activity != Activity::Idle {
                continue;
            }
            let outcome = self.automatic_step();
            changed();
            next = Instant::now() + if outcome.is_ok() { CHECK_EVERY } else { RETRY_AFTER };
        }
    }

    /// One automatic round. A check that fails leaves no message (being offline is not news); an
    /// install that fails does, in the Updates card.
    pub fn automatic_step(&self) -> Result<(), String> {
        let found = match self.check() {
            Ok(found) => found,
            Err(e) => {
                self.lock().error = None;
                return Err(e);
            }
        };
        match found {
            Some(release) if self.can_install() && self.status().settings.auto_install => self.install(&release),
            _ => Ok(()),
        }
    }

    /// Starts the installed version. Call it last, once this instance has let go of its lock.
    pub fn relaunch(&self) -> Result<(), String> {
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| "This copy of OneHundo is not an AppImage.".to_string())?;
        let mut cmd = Command::new(target);
        outside_appimage(&mut cmd).stdin(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("Could not start the new version: {}", e))
    }
}

/// Drops this AppImage's own environment, so the next one sets up its own (packs dir, mount, PATH).
fn outside_appimage(cmd: &mut Command) -> &mut Command {
    if let (Some(appdir), Some(path)) = (std::env::var_os("APPDIR"), std::env::var_os("PATH")) {
        let kept = std::env::split_paths(&path).filter(|p| !p.starts_with(&appdir));
        if let Ok(joined) = std::env::join_paths(kept) {
            cmd.env("PATH", joined);
        }
        let packs = std::env::var_os("ONEHUNDO_PACKS_DIR").map(PathBuf::from);
        if packs.is_some_and(|p| p.starts_with(&appdir)) {
            cmd.env_remove("ONEHUNDO_PACKS_DIR");
        }
    }
    cmd.env_remove("APPDIR")
        .env_remove("APPIMAGE")
        .env_remove("ARGV0")
        .env_remove("OWD")
}

/// `X.Y.Z`, digits only, so versions compare as numbers (0.1.10 is newer than 0.1.9).
pub fn parse_version(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split('.').map(|p| {
        let digits = !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| p.parse::<u32>().ok()).flatten()
    });
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn is_loopback_http(url: &str) -> bool {
    let host = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.split('/').next());
    host.is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads the feed strictly: an odd value is refused, never repaired.
pub fn parse_release(raw: &str, feed_url: &str) -> Result<Release, String> {
    let bad = |what: &str| format!("The update information could not be read ({}).", what);
    let release: Release = serde_json::from_str(raw).map_err(|_| bad("not the expected format"))?;
    if parse_version(&release.version).is_none() {
        return Err(bad("version"));
    }
    if release.size_bytes == 0 || release.size_bytes > MAX_RELEASE_BYTES {
        return Err(bad("size"));
    }
    let sha_ok = release.sha256.len() == 64
        && release
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !sha_ok {
        return Err(bad("checksum"));
    }
    let clean = !release
        .url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\');
    let allowed = release.url.starts_with("https://")
        || (is_loopback_http(feed_url) && is_loopback_http(&release.url));
    if !clean || !allowed {
        return Err(bad("address"));
    }
    Ok(release)
}

fn fetch_latest(feed_url: &str) -> Result<Release, String> {
    let body = fetch(feed_url, MAX_FEED_BYTES, Duration::from_secs(30))
        .map_err(|e| format!("Could not check for updates: {}", e))?;
    parse_release(&String::from_utf8_lossy(&body), feed_url)
}

/// GETs `url` with the system's curl (as sync does), never reading past `limit` bytes. `-q` ignores
/// `~/.curlrc`, so a stray `insecure` there can't turn certificate checks off.
fn fetch(url: &str, limit: u64, max_time: Duration) -> Result<Vec<u8>, String> {
    let protocols = if is_loopback_http(url) { "=http" } else { "=https" };
    let mut child = outside_appimage(&mut Command::new("curl"))
        .args(["-q", "--silent", "--show-error", "--fail", "--globoff"])
        .args(["--location", "--max-redirs", "3"])
        .args(["--proto", protocols, "--proto-redir", protocols])
        .args(["--connect-timeout", "15", "--max-time"])
        .arg(max_time.as_secs().to_string())
        .args(["--speed-limit", "512", "--speed-time", "60"])
        .args(["--max-filesize", &limit.to_string()])
        .args(["--user-agent", concat!("onehundo-desktop/", env!("CARGO_PKG_VERSION"))])
        .args(["--url", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl could not be started ({})", e))?;
    let mut body = Vec::new();
    let read = match child.stdout.take() {
        Some(out) => out.take(limit + 1).read_to_end(&mut body).map_err(|e| e.to_string()),
        None => Err("no output from curl".to_string()),
    };
    if read.is_err() || body.len() as u64 > limit {
        let _ = child.kill();
        let _ = child.wait();
        read?;
        return Err("the download is larger than expected".to_string());
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(detail.trim().to_string());
    }
    Ok(body)
}

/// Removes the half-made download on every way out but a finished install.
#[cfg(unix)]
struct TempFile(PathBuf);

#[cfg(unix)]
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Quitting mid-download leaves its partial file behind; the next install removes it, unless the
/// process that made it is still running.
#[cfg(unix)]
fn clear_abandoned_downloads(dir: &Path, name: &str) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name();
        let pid = file
            .to_str()
            .and_then(|f| f.strip_prefix(&format!(".{}.", name)))
            .and_then(|f| f.strip_suffix(".update"))
            .and_then(|pid| pid.parse::<u32>().ok());
        if pid.is_some_and(|pid| !Path::new("/proc").join(pid.to_string()).exists()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn install_over(target: &Path, release: &Release, feed_url: &str) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let at = |what: &str, e: std::io::Error| format!("Could not install the update: {} ({}).", what, e);

    // The file itself, not a link to it, and beside it, so the swap is one atomic rename.
    let target = fs::canonicalize(target).map_err(|e| at("the AppImage file was not found", e))?;
    let meta = fs::metadata(&target).map_err(|e| at("the AppImage file could not be read", e))?;
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return Err("Could not install the update: the AppImage has no folder.".to_string());
    };
    clear_abandoned_downloads(dir, &name.to_string_lossy());
    let temp = TempFile(dir.join(format!(".{}.{}.update", name.to_string_lossy(), std::process::id())));
    let _ = fs::remove_file(&temp.0);
    // Made before the download: a folder we can't write to is found out at once, not 8 MB later.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&temp.0)
        .map_err(|e| at("its folder can't be written to", e))?;

    let bytes = fetch(&release.url, release.size_bytes, Duration::from_secs(30 * 60))
        .map_err(|e| format!("Could not download the update: {}", e))?;
    verify_bytes(&bytes, release, feed_url)?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| at("the file could not be written", e))?;
    drop(file);

    let reported = reported_version(&temp.0)?;
    if reported != format!("onehundo-desktop v{}", release.version) {
        return Err("Could not install the update: the new version does not run on this computer.".to_string());
    }
    fs::set_permissions(&temp.0, fs::Permissions::from_mode((meta.permissions().mode() & 0o777) | 0o100))
        .and_then(|()| fs::rename(&temp.0, &target))
        .map_err(|e| at("the AppImage could not be replaced", e))?;
    // Best effort: the rename is already done, this only makes it durable sooner.
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

#[cfg(not(unix))]
fn install_over(_target: &Path, _release: &Release, _feed_url: &str) -> Result<(), String> {
    Err("In-app updates are currently supported only on Linux AppImage builds.".to_string())
}

#[cfg(unix)]
fn verify_bytes(bytes: &[u8], release: &Release, feed_url: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("The downloaded update was refused: {}. Nothing was changed.", why));
    // Re-checked at the point of use: an install never trusts a Release it was merely handed.
    if !release.url.starts_with("https://") && !is_loopback_http(feed_url) {
        return refuse("its address is not secure");
    }
    if bytes.len() as u64 != release.size_bytes {
        return refuse("its size is wrong");
    }
    if sha256_hex(bytes) != release.sha256 {
        return refuse("its checksum is wrong");
    }
    // ELF, with the AppImage type 2 mark.
    if !bytes.starts_with(b"\x7fELF") || bytes.get(8..11) != Some(b"AI\x02".as_slice()) {
        return refuse("it is not an AppImage");
    }
    Ok(())
}

/// Runs the new file's `--version`: one that can't start here (a libc too old, no FUSE) is never
/// put in place of one that can.
#[cfg(unix)]
fn reported_version(path: &Path) -> Result<String, String> {
    let failed = |e: String| format!("Could not install the update: the new version does not run on this computer ({}).", e);
    let mut attempts = 0;
    let mut child = loop {
        let spawned = outside_appimage(&mut Command::new(path))
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => break child,
            // Another thread's fork may still hold the file open for writing for a moment.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(failed(e.to_string())),
        }
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(failed(status.to_string())),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed("no answer".to_string()));
            }
        }
    }
    let mut out = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(4096).read_to_string(&mut out);
    }
    Ok(out.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = "https://onehundo.org/downloads/latest.json";

    fn feed(version: &str, url: &str, size: u64, sha: &str) -> String {
        format!(r#"{{"version":"{version}","filename":"x","url":"{url}","size_bytes":{size},"sha256":"{sha}"}}"#)
    }

    #[test]
    fn versions_compare_as_numbers_and_odd_ones_are_refused() {
        assert!(parse_version("0.1.10") > parse_version("0.1.9"));
        assert!(parse_version("1.0.0") > parse_version("0.99.99"));
        for odd in ["", "1", "1.2", "1.2.3.4", "v1.2.3", "1.2.3-rc1", "1.2.+3", "1..3", " 1.2.3"] {
            assert_eq!(parse_version(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn feed_is_read_strictly() {
        let sha = "a".repeat(64);
        let url = "https://onehundo.org/assets/downloads/OneHundo-x86_64.AppImage?v=aaaaaaaaaaaa";
        assert!(parse_release(&feed("0.1.4", url, 9, &sha), FEED).is_ok());
        for raw in [
            feed("0.1", url, 9, &sha),
            feed("0.1.4", url, 0, &sha),
            feed("0.1.4", url, MAX_RELEASE_BYTES + 1, &sha),
            feed("0.1.4", url, 9, &"A".repeat(64)),
            feed("0.1.4", url, 9, "abc"),
            feed("0.1.4", "http://onehundo.org/a.AppImage", 9, &sha),
            feed("0.1.4", "http://127.0.0.1:80/a.AppImage", 9, &sha),
            feed("0.1.4", "file:///etc/passwd", 9, &sha),
            feed("0.1.4", "https://onehundo.org/a b", 9, &sha),
            "<html></html>".to_string(),
        ] {
            assert!(parse_release(&raw, FEED).is_err(), "{raw}");
        }
    }

    #[test]
    fn only_loopback_http_stands_in_for_the_feed() {
        assert!(is_loopback_http("http://127.0.0.1:8080/latest.json"));
        for url in ["http://127.0.0.1.evil.example:80/", "http://127.0.0.1:80@evil.example/", "http://localhost:80/", "https://evil.example/", "http://127.0.0.1:/"] {
            assert!(!is_loopback_http(url), "{url}");
        }
    }
}
