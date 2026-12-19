//! Keeps the packs this build ships up to date in the data directory, which is the only place
//! a standalone `onehundod` reads packs from.

use super::manifest::load_pack_from_zip_bytes;
use super::matcher::{pack_version, supersedes, PackRegistry};
use super::signature::PackVerificationStatus;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Copies each bundled `VERIFIED_TRUSTED_KEY` pack (bundled keyring only) to `data_packs` unless a
/// pack with its ID there is newer, or as new and trusted. A bundled `UNSIGNED` pack only replaces an
/// `UNSIGNED` one of an older version: nothing vouches for it, so it is never added and never takes
/// the place of a signed pack. A replaced file stays beside it as `.bak`.
/// Failures are logged, never fatal.
pub fn refresh_data_packs(bundled_dirs: &[PathBuf], data_packs: &Path) {
    for dir in bundled_dirs {
        for path in fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
            if path.extension().is_some_and(|e| e == "onehundo") {
                if let Err(e) = refresh_one(&path, data_packs) {
                    crate::log_line!("[onehundod] Could not refresh pack {}: {}", path.display(), e);
                }
            }
        }
    }
}

fn refresh_one(source: &Path, data_packs: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| e.to_string();
    let bytes = fs::read(source).map_err(err)?;
    let pack = load_pack_from_zip_bytes(&bytes, &source.display().to_string())?;
    let mut installed = PackRegistry::new();
    installed.discover_in_dir(data_packs);
    let held = installed.get(&pack.manifest.pack_id);
    let wanted = match pack.verification.status {
        PackVerificationStatus::VerifiedTrustedKey => held.is_none_or(|held| {
            let same = held.verification.status == pack.verification.status
                && held.manifest.pack_version == pack.manifest.pack_version;
            !same && supersedes(&pack, held)
        }),
        PackVerificationStatus::Unsigned => held.is_some_and(|held| {
            held.verification.status == PackVerificationStatus::Unsigned
                && pack_version(held).is_some_and(|old| pack_version(&pack) > Some(old))
        }),
        _ => false,
    };
    if !wanted {
        return Ok(());
    }
    let target = data_packs.join(source.file_name().ok_or("no file name")?);
    write_pack(&bytes, &pack.manifest.pack_id, &target)
}

/// Writes a checked pack archive to `target` atomically, keeping a replaced copy of the same pack
/// as `.bak`; refuses a `target` that holds another pack.
pub(super) fn write_pack(bytes: &[u8], pack_id: &str, target: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| e.to_string();
    if let Ok(old) = fs::read(target) {
        match load_pack_from_zip_bytes(&old, "installed") {
            Ok(other) if other.manifest.pack_id != pack_id => {
                return Err(format!("{} holds another pack", target.display()));
            }
            _ => {
                fs::copy(target, target.with_extension("onehundo.bak")).map_err(err)?;
            }
        }
    }
    fs::create_dir_all(target.parent().ok_or("no parent directory")?).map_err(err)?;
    let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
    let written = fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| fs::rename(&tmp, target));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const ID: &str = "sony.bloodborne.bbport.pc";
    const FILE: &str = "sony.bloodborne.bbport.onehundo";
    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// `<tmp>/bundled` with the shipped signed pack and an empty `<tmp>/data`; removed on drop.
    struct Dirs(PathBuf);

    impl Dirs {
        fn new() -> Self {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("onehundo_test_bundled_{}_{}", std::process::id(), n));
            fs::create_dir_all(root.join("bundled")).unwrap();
            fs::create_dir_all(root.join("data")).unwrap();
            fs::copy(shipped(), root.join("bundled").join(FILE)).unwrap();
            Dirs(root)
        }
        fn bundled(&self) -> PathBuf {
            self.0.join("bundled")
        }
        fn data(&self) -> PathBuf {
            self.0.join("data")
        }
        fn refresh(&self) {
            refresh_data_packs(&[self.bundled()], &self.data());
        }
        fn data_bytes(&self) -> Vec<u8> {
            fs::read(self.data().join(FILE)).unwrap()
        }
        /// What each reading order of the two directories resolves the pack to.
        fn resolved(&self) -> [(String, PackVerificationStatus); 2] {
            [[self.bundled(), self.data()], [self.data(), self.bundled()]].map(|order| {
                let mut reg = PackRegistry::new();
                for dir in &order {
                    reg.discover_in_dir(dir);
                }
                let pack = reg.get(ID).unwrap();
                (pack.manifest.pack_version.clone().unwrap(), pack.verification.status)
            })
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn shipped() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packs").join(FILE)
    }

    /// A repo archive in `packs/` or, for the unbundled starters (jak2, jak3), `packs-drafts/`.
    fn repo_pack(file: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let bundled = root.join("packs").join(file);
        if bundled.exists() { bundled } else { root.join("packs-drafts").join(file) }
    }

    fn unsigned(version: &str) -> Vec<u8> {
        unsigned_as(&shipped(), Some(version))
    }

    /// A shipped pack's ID and title, unsigned and with another version, as a stored ZIP of its own.
    fn unsigned_as(shipped: &Path, version: Option<&str>) -> Vec<u8> {
        let shipped = load_pack_from_zip_bytes(&fs::read(shipped).unwrap(), FILE).unwrap();
        let mut manifest = serde_json::json!({
            "manifest_version": "0.1.0",
            "pack_id": shipped.manifest.pack_id,
            "canonical_game_id": shipped.manifest.canonical_game_id,
            "title": shipped.manifest.title,
            "matchers": [{"matcher_type": "executable", "value": "bbport", "os": "linux"}],
            "profiles": {"semantic": {"enabled": true, "producer_ids": ["bbport"]}},
            "achievements": [{
                "canonical_achievement_id": "a01", "title": "A", "description": "A.", "points": 10,
                "supported_modes": ["STANDARD"], "minimum_trust_tier": "LOCAL"
            }]
        });
        if let Some(version) = version {
            manifest["pack_version"] = version.into();
        }
        let manifest = manifest.to_string().into_bytes();
        let (name, crc) = (b"manifest.json", crate::packs::deflate::crc32(&manifest));
        let size = (manifest.len() as u32).to_le_bytes();
        // Shared by the local and the central header: version, flags, method, time, date, CRC, sizes, names.
        let mut common = vec![20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0];
        common.extend(crc.to_le_bytes());
        common.extend([size, size].concat());
        common.extend([name.len() as u8, 0, 0, 0]);
        let mut zip = [b"PK\x03\x04".as_slice(), &common, name, &manifest].concat();
        let offset = zip.len() as u32;
        zip.extend([b"PK\x01\x02\x14\x03".as_slice(), &common, &[0; 6], &(0o100644u32 << 16).to_le_bytes(), &[0; 4], name].concat());
        let length = zip.len() as u32 - offset;
        zip.extend([b"PK\x05\x06\0\0\0\0\x01\0\x01\0".as_slice(), &length.to_le_bytes(), &offset.to_le_bytes(), &[0; 2]].concat());
        let pack = load_pack_from_zip_bytes(&zip, "unsigned").unwrap();
        assert_eq!(pack.verification.status, PackVerificationStatus::Unsigned);
        zip
    }

    fn trusted() -> (String, PackVerificationStatus) {
        ("0.8.0".to_string(), PackVerificationStatus::VerifiedTrustedKey)
    }

    #[test]
    fn the_bundled_signed_pack_beats_an_older_unsigned_one_in_the_data_folder() {
        let dirs = Dirs::new();
        // As old, as new under no signature, and not a version at all.
        for version in ["0.7.2", "0.8.0", "junk"] {
            let old = unsigned(version);
            fs::write(dirs.data().join(FILE), &old).unwrap();
            assert_eq!(dirs.resolved(), [trusted(), trusted()], "{version}");
            dirs.refresh();
            assert_eq!(dirs.data_bytes(), fs::read(shipped()).unwrap(), "{version}");
            assert_eq!(fs::read(dirs.data().join(format!("{FILE}.bak"))).unwrap(), old, "{version}");
            // A standalone daemon reads the data folder alone.
            let mut alone = PackRegistry::new();
            assert_eq!(alone.discover_in_dir(&dirs.data()), 1);
            assert_eq!(alone.get(ID).unwrap().verification.status, trusted().1);
        }
    }

    #[test]
    fn a_newer_pack_of_the_players_own_is_not_clobbered() {
        for (file, version) in [(FILE, "0.9.0"), ("mine.onehundo", "0.8.10"), (FILE, "0.9.0-beta.1")] {
            let dirs = Dirs::new();
            let mine = unsigned(version);
            fs::write(dirs.data().join(file), &mine).unwrap();
            dirs.refresh();
            assert_eq!(fs::read(dirs.data().join(file)).unwrap(), mine, "{version}");
            assert_eq!(fs::read_dir(dirs.data()).unwrap().count(), 1, "{version}: nothing beside it");
            let own = (version.to_string(), PackVerificationStatus::Unsigned);
            assert_eq!(dirs.resolved(), [own.clone(), own], "{version}");
        }
    }

    #[test]
    fn a_missing_pack_is_copied_once_and_other_files_are_left_alone() {
        let dirs = Dirs::new();
        fs::write(dirs.bundled().join("unsigned.onehundo"), unsigned("9.0.0")).unwrap();
        dirs.refresh();
        dirs.refresh();
        assert_eq!(dirs.data_bytes(), fs::read(shipped()).unwrap());
        assert_eq!(fs::read_dir(dirs.data()).unwrap().count(), 1, "no unsigned copy, .bak or .tmp");

        // The same name with another pack in it is someone else's file.
        let other = shipped().with_file_name("sony.bloodborne.forks.onehundo");
        fs::copy(&other, dirs.data().join(FILE)).unwrap();
        dirs.refresh();
        assert_eq!(dirs.data_bytes(), fs::read(other).unwrap());
    }

    /// `dirs` with the shipped unsigned OpenGOAL packs bundled as well; their file names.
    const JAKS: [&str; 3] = ["opengoal.jak1.onehundo", "opengoal.jak2.onehundo", "opengoal.jak3.onehundo"];

    fn dirs_with_jaks() -> Dirs {
        let dirs = Dirs::new();
        for file in JAKS {
            fs::copy(repo_pack(file), dirs.bundled().join(file)).unwrap();
        }
        dirs
    }

    #[test]
    fn newer_bundled_unsigned_packs_beat_and_replace_older_unsigned_copies() {
        let dirs = dirs_with_jaks();
        let mut old = Vec::new();
        for file in JAKS {
            // Number by number: 0.0.10 is newer than 0.0.9 but older than what is shipped.
            old.push(unsigned_as(&repo_pack(file), Some("0.0.10")));
            fs::write(dirs.data().join(file), old.last().unwrap()).unwrap();
        }
        for order in [[dirs.bundled(), dirs.data()], [dirs.data(), dirs.bundled()]] {
            let mut reg = PackRegistry::new();
            order.iter().for_each(|dir| assert!(reg.discover_in_dir(dir) >= 3));
            for (id, version) in [("jak1", "0.3.0"), ("jak2", "0.1.1"), ("jak3", "0.1.1")] {
                let pack = reg.get(&format!("opengoal.{id}.starter")).unwrap();
                assert_eq!(pack.manifest.pack_version.as_deref(), Some(version), "{id}");
            }
        }
        dirs.refresh();
        dirs.refresh();
        for (file, old) in JAKS.iter().zip(&old) {
            let now = fs::read(dirs.data().join(file)).unwrap();
            assert_eq!(now, fs::read(repo_pack(file)).unwrap(), "{file}");
            assert_eq!(&fs::read(dirs.data().join(format!("{file}.bak"))).unwrap(), old, "{file}");
        }
    }

    #[test]
    fn an_unsigned_copy_that_is_not_older_is_kept() {
        let jak1 = shipped().with_file_name(JAKS[0]);
        // Newer, the same version with the player's changes, and no version to compare.
        for version in [Some("0.10.0"), Some("0.3.0"), Some("0.3.0-mine"), Some("junk"), None] {
            let dirs = dirs_with_jaks();
            let mine = unsigned_as(&jak1, version);
            fs::write(dirs.data().join("mine.onehundo"), &mine).unwrap();
            dirs.refresh();
            assert_eq!(fs::read(dirs.data().join("mine.onehundo")).unwrap(), mine, "{version:?}");
            assert!(!dirs.data().join(JAKS[0]).exists(), "{version:?}");
            let mut reg = PackRegistry::new();
            reg.discover_in_dir(&dirs.bundled());
            reg.discover_in_dir(&dirs.data());
            let pack = reg.get("opengoal.jak1.starter").unwrap();
            assert_eq!(pack.manifest.pack_version.as_deref(), version, "{version:?}");
        }
    }

    #[test]
    fn an_unsigned_bundled_pack_is_never_added_and_never_replaces_a_signed_one() {
        let dirs = dirs_with_jaks();
        dirs.refresh();
        assert_eq!(fs::read_dir(dirs.data()).unwrap().count(), 1, "only the signed pack is added");

        // A newer unsigned build of the signed pack does not replace it in the data folder.
        fs::write(dirs.bundled().join(FILE), unsigned("9.0.0")).unwrap();
        dirs.refresh();
        assert_eq!(dirs.data_bytes(), fs::read(shipped()).unwrap());
        assert_eq!(fs::read_dir(dirs.data()).unwrap().count(), 1);

        // Nor does one replace a pack signed with someone else's key, or one whose signature is broken.
        let status = |bytes: &[u8]| load_pack_from_zip_bytes(bytes, "x").unwrap().verification.status;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../onehundo-protocol/conformance/fixtures/packs/signed");
        let signed_by_others = fs::read_dir(fixture)
            .unwrap()
            .flatten()
            .filter_map(|e| fs::read(e.path()).ok())
            .filter(|b| load_pack_from_zip_bytes(b, "x").is_ok())
            .find(|b| !matches!(status(b), PackVerificationStatus::Unsigned | PackVerificationStatus::VerifiedTrustedKey))
            .expect("a fixture signed with another key");
        let theirs = dirs.data().join("theirs.onehundo");
        fs::write(&theirs, &signed_by_others).unwrap();
        fs::write(dirs.bundled().join("theirs.onehundo"), unsigned_as(&theirs, Some("99.0.0"))).unwrap();
        dirs.refresh();
        assert_eq!(fs::read(&theirs).unwrap(), signed_by_others);
    }

    #[test]
    fn a_pack_named_explicitly_still_wins() {
        let dirs = Dirs::new();
        let old = dirs.data().join(FILE);
        fs::write(&old, unsigned("0.7.0")).unwrap();
        let mut reg = PackRegistry::new();
        reg.discover_in_dir(&dirs.bundled());
        reg.load_pack_file(&old).unwrap();
        assert_eq!(reg.get(ID).unwrap().manifest.pack_version.as_deref(), Some("0.7.0"));
    }
}
