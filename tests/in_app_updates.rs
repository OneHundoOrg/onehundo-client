//! In-app updates, end to end over loopback HTTP: a release feed, a download, and an AppImage on
//! disk that is replaced only by a file that checks out.

mod common;

use common::temp_test_dir;
use onehundo_client::core::types::sha256_hex;
use onehundo_client::ui::desktop::updater::{UpdateSettings, Updater};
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

    fn updater(&self, dir: &Path, target: Option<PathBuf>) -> Updater {
        Updater::new(dir.join("config"), format!("{}/latest.json", self.base), "0.1.9", target)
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
