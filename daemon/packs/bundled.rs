//! Keeps the signed packs this build ships up to date in the data directory, which is the only place
//! a standalone `onehundod` reads packs from.

use super::manifest::load_pack_from_zip_bytes;
use super::matcher::{supersedes, PackRegistry};
use super::signature::PackVerificationStatus;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Copies each bundled `VERIFIED_TRUSTED_KEY` pack (bundled keyring only) to `data_packs` unless a
/// pack with its ID there is newer, or as new and trusted. A replaced file stays beside it as `.bak`.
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
    if pack.verification.status != PackVerificationStatus::VerifiedTrustedKey {
        return Ok(());
    }
    let mut installed = PackRegistry::new();
    installed.discover_in_dir(data_packs);
    if let Some(held) = installed.get(&pack.manifest.pack_id) {
        let same = held.verification.status == pack.verification.status
            && held.manifest.pack_version == pack.manifest.pack_version;
        if same || !supersedes(&pack, held) {
            return Ok(());
        }
    }
    let target = data_packs.join(source.file_name().ok_or("no file name")?);
    if let Ok(old) = fs::read(&target) {
        match load_pack_from_zip_bytes(&old, "installed") {
            Ok(other) if other.manifest.pack_id != pack.manifest.pack_id => {
                return Err(format!("{} holds another pack", target.display()));
            }
            _ => {
                fs::copy(&target, target.with_extension("onehundo.bak")).map_err(err)?;
            }
        }
    }
    fs::create_dir_all(data_packs).map_err(err)?;
    let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
    let written = fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all()))
        .and_then(|()| fs::rename(&tmp, &target));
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

    /// The shipped pack's manifest, unsigned and with another version, as a stored ZIP of its own.
    fn unsigned(version: &str) -> Vec<u8> {
        let shipped = load_pack_from_zip_bytes(&fs::read(shipped()).unwrap(), FILE).unwrap();
        let manifest = serde_json::json!({
            "manifest_version": "0.1.0",
            "pack_id": ID,
            "pack_version": version,
            "canonical_game_id": shipped.manifest.canonical_game_id,
            "title": shipped.manifest.title,
            "matchers": [{"matcher_type": "executable", "value": "bbport", "os": "linux"}],
            "profiles": {"semantic": {"enabled": true, "producer_ids": ["bbport"]}},
            "achievements": [{
                "canonical_achievement_id": "a01", "title": "A", "description": "A.", "points": 10,
                "supported_modes": ["STANDARD"], "minimum_trust_tier": "LOCAL"
            }]
        })
        .to_string()
        .into_bytes();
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
        ("0.7.2".to_string(), PackVerificationStatus::VerifiedTrustedKey)
    }

    #[test]
    fn the_bundled_signed_pack_beats_an_older_unsigned_one_in_the_data_folder() {
        let dirs = Dirs::new();
        // As old, as new under no signature, and not a version at all.
        for version in ["0.7.0", "0.7.2", "junk"] {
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
        for (file, version) in [(FILE, "0.8.0"), ("mine.onehundo", "0.7.10"), (FILE, "0.8.0-beta.1")] {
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
