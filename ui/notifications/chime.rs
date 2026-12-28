//! The unlock sound: one short WAV handed to whichever audio player the system has. No audio
//! library is linked, so a system without sound only skips it.

use super::outstanding::Outstanding;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const WAV: &[u8] = include_bytes!("../desktop/assets/unlock_chime.wav");
pub const WAV_FILE: &str = "unlock-chime-v1.wav";

/// PipeWire, then PulseAudio, then ALSA. None gets a notification/event role: Plasma mutes that
/// stream while a fullscreen window holds notifications back, just when the sound matters most.
#[cfg(unix)]
const PLAYERS: [(&str, &[&str]); 3] = [("pw-play", &[]), ("paplay", &[]), ("aplay", &["-q"])];

/// The sound lasts 0.64 s; a player still running after this is stuck on a dead audio service.
const PLAYER_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct Player {
    program: PathBuf,
    args: &'static [&'static str],
}

/// The players found on `path` (a `PATH` value), best first.
#[cfg(unix)]
pub fn find_players(path: Option<&OsStr>) -> Vec<Player> {
    use std::os::unix::fs::PermissionsExt;
    let dirs: Vec<PathBuf> = path.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    PLAYERS
        .iter()
        .filter_map(|&(name, args)| {
            let program = dirs.iter().map(|dir| dir.join(name)).find(|candidate| {
                candidate
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })?;
            Some(Player { program, args })
        })
        .collect()
}

#[cfg(not(unix))]
pub fn find_players(_path: Option<&OsStr>) -> Vec<Player> {
    Vec::new()
}

/// Plays one sound at a time: unlocks that come together chime once.
#[derive(Debug, Default)]
pub struct Chime {
    playing: Arc<AtomicBool>,
}

impl Chime {
    /// Starts the sound on its own thread and returns at once. A failure is only logged.
    pub fn play(&self, players: Vec<Player>, wav: PathBuf, outstanding: &Outstanding) {
        if players.is_empty() || self.playing.swap(true, Ordering::SeqCst) {
            return;
        }
        let done = Reset(Arc::clone(&self.playing));
        let running = outstanding.begin();
        let spawned = thread::Builder::new()
            .name("onehundo-chime".to_string())
            .spawn(move || {
                let _held = (done, running);
                if let Err(err) = play_with_first_working(&players, &wav, PLAYER_TIMEOUT) {
                    crate::log_line!("[onehundo-chime] no sound: {}", err);
                }
            });
        if let Err(e) = spawned {
            crate::log_line!("[onehundo-chime] no thread for the sound: {}", e);
        }
    }
}

struct Reset(Arc<AtomicBool>);

impl Drop for Reset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn play_with_first_working(players: &[Player], wav: &Path, timeout: Duration) -> Result<(), String> {
    let mut failures = Vec::new();
    for player in players {
        match run(player, wav, timeout) {
            Ok(()) => return Ok(()),
            Err(e) => failures.push(format!("{}: {}", player.program.display(), e)),
        }
    }
    Err(failures.join("; "))
}

fn run(player: &Player, wav: &Path, timeout: Duration) -> Result<(), String> {
    let mut child = Command::new(&player.program)
        .args(player.args)
        .arg(wav)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(status.to_string()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer".to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("onehundo-chime-{}-{}", label, std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A stand-in player: no test ever makes a sound.
        #[cfg(unix)]
        fn player(&self, name: &str, script: &str) {
            let path = self.0.join(name);
            fs::write(&path, format!("#!/bin/sh\n{}\n", script)).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn players(&self) -> Vec<Player> {
            find_players(Some(self.0.as_os_str()))
        }

        #[cfg(unix)]
        fn log(&self) -> String {
            fs::read_to_string(self.0.join("log")).unwrap_or_default()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Another test thread's fork can hold a fresh script open for writing for a moment.
    #[cfg(unix)]
    fn play(dir: &TempDir, timeout: Duration) -> Result<(), String> {
        for _ in 0..50 {
            match play_with_first_working(&dir.players(), Path::new("x.wav"), timeout) {
                Err(e) if e.contains("os error 26") => {
                    let _ = fs::remove_file(dir.0.join("log"));
                    thread::sleep(Duration::from_millis(20));
                }
                other => return other,
            }
        }
        panic!("the stand-in player stayed busy");
    }

    #[test]
    fn the_sound_is_short_mono_16_bit_pcm() {
        let word = |at: usize| u32::from_le_bytes(WAV[at..at + 4].try_into().unwrap());
        assert_eq!((&WAV[0..4], &WAV[8..16]), (b"RIFF".as_slice(), b"WAVEfmt ".as_slice()));
        assert_eq!(WAV[20..24], [1, 0, 1, 0], "PCM, one channel");
        let bytes_per_second = word(28);
        let data = WAV.len() as u32 - 44;
        assert_eq!(word(40), data);
        assert!(data * 1000 / bytes_per_second < 800, "shorter than 0.8 s");
        assert!((15_000..=30_720).contains(&WAV.len()), "{} bytes", WAV.len());
    }

    #[test]
    fn without_a_player_nothing_is_started_and_nothing_blocks() {
        let empty = TempDir::new("none");
        assert!(empty.players().is_empty());
        assert!(find_players(None).is_empty());
        fs::write(empty.0.join("pw-play"), "not executable").unwrap();
        assert!(empty.players().is_empty());

        let (chime, outstanding) = (Chime::default(), Outstanding::default());
        let started = Instant::now();
        chime.play(Vec::new(), PathBuf::from("x.wav"), &outstanding);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(!chime.playing.load(Ordering::SeqCst), "the next unlock can still chime");
        assert!(outstanding.settle(Duration::ZERO));
    }

    #[cfg(unix)]
    #[test]
    fn players_are_tried_in_order_until_one_works() {
        let dir = TempDir::new("order");
        let log = dir.0.join("log");
        dir.player("pw-play", &format!("echo pw-play >> {}; exit 1", log.display()));
        dir.player("paplay", &format!("echo paplay \"$@\" >> {}", log.display()));
        dir.player("aplay", &format!("echo aplay >> {}", log.display()));
        play(&dir, Duration::from_secs(10)).unwrap();
        assert_eq!(dir.log(), "pw-play\npaplay x.wav\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_or_stuck_player_is_an_error_and_is_stopped() {
        let dir = TempDir::new("fail");
        dir.player("aplay", "exit 1");
        assert!(play(&dir, Duration::from_secs(10)).is_err());
        dir.player("aplay", "exec sleep 30");
        let started = Instant::now();
        assert!(play(&dir, Duration::from_millis(100)).unwrap_err().contains("no answer"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn playing_never_holds_the_caller_and_unlocks_together_chime_once() {
        let dir = TempDir::new("once");
        dir.player("pw-play", "exec sleep 1");
        play(&dir, Duration::from_secs(10)).unwrap(); // past the moment the script may be busy
        let (chime, outstanding) = (Chime::default(), Outstanding::default());
        let started = Instant::now();
        for _ in 0..3 {
            chime.play(dir.players(), PathBuf::from("x.wav"), &outstanding);
        }
        assert!(started.elapsed() < Duration::from_millis(800), "returned before the sound ended");
        assert_eq!(outstanding.count(), 1);
        assert!(outstanding.settle(Duration::from_secs(10)));
        assert!(!chime.playing.load(Ordering::SeqCst), "the next unlock chimes again");
    }
}
