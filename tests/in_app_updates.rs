//! In-app updates, end to end over loopback HTTP: a release feed, a download, and an AppImage on
//! disk that is replaced only by a file that checks out.

mod common;

use common::temp_test_dir;
use ed25519_dalek::{Signer, SigningKey};
use onehundo_client::core::types::sha256_hex;
use onehundo_client::packs::signature::{TrustedKey, TrustedKeyring, PACK_SIGNATURE_DOMAIN};
use onehundo_client::ui::desktop::release_signature::{release_message, RELEASE_FILENAME, RELEASE_SIGNATURE_DOMAIN};
use onehundo_client::ui::desktop::updater::{Release, UpdateSettings, Updater};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const OLD: &[u8] = b"the installed version";

struct Host {
    base: String,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Host {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (served, seen) = (Arc::clone(&files), Arc::clone(&hits));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                seen.lock().unwrap().push(path.clone());
                let found = served.lock().unwrap().get(&path).cloned();
                let (status, body) = match found {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!("HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status, body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { base, files, hits }
    }

    fn put(&self, path: &str, body: &[u8]) {
        self.files.lock().unwrap().insert(path.to_string(), body.to_vec());
    }

    fn release(&self, version: &str, image: &[u8], size: usize, sha: &str) {
        self.put("/new.AppImage", image);
        let feed = format!(
            r#"{{"version":"{version}","filename":"OneHundo-x86_64.AppImage","url":"{}/new.AppImage","size_bytes":{size},"sha256":"{sha}"}}"#,
            self.base
        );
        self.put("/latest.json", feed.as_bytes());
    }

    fn publish(&self, version: &str, image: &[u8]) {
        self.release(version, image, image.len(), &sha256_hex(image));
    }

    /// No release keys unless a test sets its own, whatever the bundled keyring holds.
    fn updater(&self, dir: &Path, target: Option<PathBuf>) -> Updater {
        Updater::new(dir.join("config"), format!("{}/latest.json", self.base), "0.1.9", target)
            .with_release_keys(TrustedKeyring::empty())
    }

    fn downloads(&self) -> usize {
        self.hits.lock().unwrap().iter().filter(|p| *p == "/new.AppImage").count()
    }
}

/// A real executable with the AppImage mark, answering `--version` with `line`.
fn fake_appimage(dir: &Path, name: &str, line: &str, exit: i32) -> Vec<u8> {
    let (src, out) = (dir.join(format!("{name}.c")), dir.join(name));
    fs::write(&src, format!("#include <stdio.h>\nint main(void) {{ puts(\"{line}\"); return {exit}; }}\n")).unwrap();
    let built = Command::new("gcc").arg(&src).arg("-o").arg(&out).status().expect("gcc");
    assert!(built.success());
    let mut bytes = fs::read(&out).unwrap();
    bytes[8..11].copy_from_slice(b"AI\x02");
    bytes
}

fn installed(dir: &Path) -> PathBuf {
    let apps = dir.join("apps");
    fs::create_dir_all(&apps).unwrap();
    let target = apps.join("My OneHundo.AppImage");
    fs::write(&target, OLD).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    target
}

fn files_in(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

#[test]
fn a_newer_release_replaces_the_appimage_in_place() {
    let dir = temp_test_dir("update_ok");
    let host = Host::start();
    let target = installed(&dir);
    // The player launches it through a link; the file moves on, the link stays a link.
    let link = dir.join("onehundo");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    // Left behind by a process that no longer exists.
    fs::write(dir.join("apps/.My OneHundo.AppImage.4294967295.update"), b"partial").unwrap();

    let image = fake_appimage(&dir, "new", "onehundo-desktop v0.1.10", 0);
    host.publish("0.1.10", &image);
    let updater = host.updater(&dir, Some(link.clone()));
    let release = updater.check().unwrap().expect("0.1.10 is newer than 0.1.9");
    assert_eq!(fs::read(&target).unwrap(), OLD, "checking changes nothing");
    assert_eq!(host.downloads(), 0, "checking downloads nothing");

    updater.install(&release).unwrap();
    assert_eq!(fs::read(&target).unwrap(), image);
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(files_in(&dir.join("apps")), 1, "no temporary files stay behind");
    let status = updater.status();
    assert_eq!(status.installed.as_deref(), Some("0.1.10"));
    assert!(status.available.is_none() && status.error.is_none());

    // Not offered again before the restart.
    assert!(updater.check().unwrap().is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_same_or_an_older_release_is_never_offered() {
    let dir = temp_test_dir("update_old");
    let host = Host::start();
    for version in ["0.1.9", "0.1.8", "0.0.99"] {
        host.publish(version, b"x");
        assert!(host.updater(&dir, None).check().unwrap().is_none(), "{version}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn anything_that_does_not_check_out_is_refused_and_changes_nothing() {
    let dir = temp_test_dir("update_bad");
    let good = fake_appimage(&dir, "good", "onehundo-desktop v0.2.0", 0);
    let other = fake_appimage(&dir, "other", "onehundo-desktop v0.1.9", 0);
    let broken = fake_appimage(&dir, "broken", "onehundo-desktop v0.2.0", 1);
    let mut not_appimage = good.clone();
    not_appimage[8..11].fill(0);
    let sha = sha256_hex(&good);

    let cases: [(&str, &[u8], usize, String); 6] = [
        ("checksum", &good, good.len(), "0".repeat(64)),
        ("longer than stated", &good, good.len() - 1, sha.clone()),
        ("shorter than stated", &good, good.len() + 1, sha),
        ("not an AppImage", &not_appimage, not_appimage.len(), sha256_hex(&not_appimage)),
        ("reports another version", &other, other.len(), sha256_hex(&other)),
        ("does not run here", &broken, broken.len(), sha256_hex(&broken)),
    ];
    for (what, image, size, sha) in cases {
        let host = Host::start();
        let target = installed(&dir);
        host.release("0.2.0", image, size, &sha);
        let updater = host.updater(&dir, Some(target.clone()));
        let release = updater.check().unwrap().unwrap();
        assert!(updater.install(&release).is_err(), "{what}");
        assert_eq!(fs::read(&target).unwrap(), OLD, "{what}");
        assert_eq!(files_in(&dir.join("apps")), 1, "{what}");
        let status = updater.status();
        assert!(status.error.is_some() && status.installed.is_none(), "{what}");
        assert!(status.available.is_some(), "{what}: it can be tried again");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_folder_that_cannot_be_written_to_fails_before_downloading() {
    let dir = temp_test_dir("update_ro");
    let host = Host::start();
    let target = installed(&dir);
    host.publish("0.2.0", b"anything");
    let updater = host.updater(&dir, Some(target));
    let release = updater.check().unwrap().unwrap();
    let apps = dir.join("apps");
    fs::set_permissions(&apps, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(apps.join("probe"), b"").is_err() {
        // (root, as in some containers, writes anyway)
        assert!(updater.install(&release).is_err());
        assert_eq!(host.downloads(), 0);
    }
    fs::set_permissions(&apps, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn automatic_rounds_install_only_when_the_player_turned_that_on() {
    let dir = temp_test_dir("update_auto");
    let host = Host::start();
    let target = installed(&dir);
    let image = fake_appimage(&dir, "new", "onehundo-desktop v0.2.0", 0);
    host.publish("0.2.0", &image);

    let updater = host.updater(&dir, Some(target.clone()));
    assert_eq!(updater.status().settings, UpdateSettings { auto_check: true, auto_install: false });
    updater.automatic_step().unwrap();
    assert!(updater.status().available.is_some());
    assert_eq!(fs::read(&target).unwrap(), OLD);

    let on = UpdateSettings { auto_check: true, auto_install: true };
    updater.set_settings(on).unwrap();
    updater.automatic_step().unwrap();
    assert_eq!(fs::read(&target).unwrap(), image);

    // The choice is kept for the next start.
    assert_eq!(host.updater(&dir, Some(target)).status().settings, on);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_automatic_check_that_fails_says_nothing_and_a_build_from_source_installs_nothing() {
    let dir = temp_test_dir("update_quiet");
    let host = Host::start();
    let updater = host.updater(&dir, None);
    assert!(updater.automatic_step().is_err(), "no feed there");
    assert!(updater.status().error.is_none());
    assert!(updater.check().is_err());
    assert!(updater.status().error.is_some(), "the player asked, so the failure is shown");

    updater.set_settings(UpdateSettings { auto_check: true, auto_install: true }).unwrap();
    host.publish("0.2.0", b"anything");
    updater.automatic_step().unwrap();
    assert!(!updater.can_install() && updater.status().available.is_some());
    assert_eq!(host.downloads(), 0);
    let _ = fs::remove_dir_all(&dir);
}

const RELEASE_KEY: &str = "test-release-key";

fn release_keys(seed: u8) -> TrustedKeyring {
    let mut keys = TrustedKeyring::empty();
    keys.add(TrustedKey {
        key_id: RELEASE_KEY.to_string(),
        public_key: SigningKey::from_bytes(&[seed; 32]).verifying_key().to_bytes(),
        publisher: "Test releases".to_string(),
    });
    keys
}

fn unsigned(host: &Host, version: &str, image: &[u8]) -> Release {
    Release {
        version: version.to_string(),
        url: format!("{}/new.AppImage", host.base),
        size_bytes: image.len() as u64,
        sha256: sha256_hex(image),
        filename: RELEASE_FILENAME.to_string(),
        key_id: None,
        signature: None,
    }
}

fn sign(release: &mut Release, seed: u8, message: &[u8]) {
    let signature = SigningKey::from_bytes(&[seed; 32]).sign(message).to_bytes();
    release.key_id = Some(RELEASE_KEY.to_string());
    release.signature = Some(signature.iter().map(|b| format!("{b:02x}")).collect());
}

fn publish_release(host: &Host, r: &Release, image: &[u8]) {
    host.put("/new.AppImage", image);
    let feed = serde_json::json!({
        "version": r.version, "filename": r.filename, "url": r.url, "size_bytes": r.size_bytes,
        "sha256": r.sha256, "key_id": r.key_id, "signature": r.signature,
    });
    host.put("/latest.json", feed.to_string().as_bytes());
}

#[test]
fn with_a_release_key_a_signed_release_installs() {
    let dir = temp_test_dir("update_signed");
    let host = Host::start();
    let target = installed(&dir);
    let image = fake_appimage(&dir, "new", "onehundo-desktop v0.2.0", 0);
    let mut release = unsigned(&host, "0.2.0", &image);
    let message = release_message(&release);
    sign(&mut release, 21, &message);
    publish_release(&host, &release, &image);

    let updater = host.updater(&dir, Some(target.clone())).with_release_keys(release_keys(21));
    let found = updater.check().unwrap().expect("offered");
    updater.install(&found).unwrap();
    assert_eq!(fs::read(&target).unwrap(), image);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn with_a_release_key_anything_not_signed_by_it_is_refused_before_downloading() {
    let dir = temp_test_dir("update_unsigned");
    let image = fake_appimage(&dir, "new", "onehundo-desktop v0.2.0", 0);
    type Change = fn(&mut Release);
    let cases: [(&str, Change); 8] = [
        ("no signature", |_| ()),
        ("no key id", |r| {
            let m = release_message(r);
            sign(r, 21, &m);
            r.key_id = None;
        }),
        ("unknown key id", |r| {
            let m = release_message(r);
            sign(r, 21, &m);
            r.key_id = Some("onehundo-official-2026-12".to_string());
        }),
        ("another key under our id", |r| {
            let m = release_message(r);
            sign(r, 22, &m);
        }),
        ("a pack signature by the same key", |r| {
            let body = release_message(r)[RELEASE_SIGNATURE_DOMAIN.len()..].to_vec();
            sign(r, 21, &[PACK_SIGNATURE_DOMAIN, &body].concat());
        }),
        ("the signature of an older release", |r| {
            let mut old = r.clone();
            old.version = "0.1.5".to_string();
            let m = release_message(&old);
            sign(r, 21, &m);
        }),
        ("another file name", |r| {
            r.filename = "OneHundo-aarch64.AppImage".to_string();
            let m = release_message(r);
            sign(r, 21, &m);
        }),
        ("unreadable signature", |r| {
            let m = release_message(r);
            sign(r, 21, &m);
            r.signature = r.signature.take().map(|s| s.to_uppercase() + "0");
        }),
    ];
    for (what, change) in cases {
        let host = Host::start();
        let target = installed(&dir);
        let mut release = unsigned(&host, "0.2.0", &image);
        change(&mut release);
        publish_release(&host, &release, &image);
        let updater = host.updater(&dir, Some(target.clone())).with_release_keys(release_keys(21));

        assert!(updater.check().unwrap_err().contains("refused"), "{what}");
        assert!(updater.status().available.is_none(), "{what}: never offered");
        assert!(updater.install(&release).is_err(), "{what}: not even when handed over");
        updater.set_settings(UpdateSettings { auto_check: true, auto_install: true }).unwrap();
        assert!(updater.automatic_step().is_err(), "{what}");
        assert_eq!(host.downloads(), 0, "{what}");
        assert_eq!(fs::read(&target).unwrap(), OLD, "{what}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_unsigned_release_that_would_not_be_offered_is_no_error_and_no_key_means_as_before() {
    let dir = temp_test_dir("update_unsigned_old");
    let host = Host::start();
    let current = unsigned(&host, "0.1.9", b"x");
    publish_release(&host, &current, b"x");
    let signed_only = host.updater(&dir, None).with_release_keys(release_keys(21));
    assert!(signed_only.check().unwrap().is_none(), "up to date, as for 0.1.5 reading an unsigned 0.1.4 feed");

    let newer = unsigned(&host, "0.2.0", b"x");
    publish_release(&host, &newer, b"x");
    assert!(signed_only.check().is_err());
    let keyless = host.updater(&dir, None).with_release_keys(TrustedKeyring::empty());
    assert!(keyless.check().unwrap().is_some());
    let _ = fs::remove_dir_all(&dir);
}
