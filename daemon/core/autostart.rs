use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Returns the standard autostart entry path:
/// - Linux/Unix: `~/.config/autostart/onehundo.desktop`
/// - Windows: sentinel path representing `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OneHundo`
pub fn default_autostart_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        return PathBuf::from(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OneHundo");
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg.trim())
                    .join("autostart")
                    .join("onehundo.desktop");
            }
        }
        if let Ok(home) = env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home.trim())
                    .join(".config")
                    .join("autostart")
                    .join("onehundo.desktop");
            }
        }
        PathBuf::from("/tmp/onehundo-autostart.desktop")
    }
}

/// The AppImage file this process runs from, if any. `$APPIMAGE` alone is not enough: it is
/// inherited by anything started from another AppImage (a terminal, an IDE), and would then name
/// that app. It counts only when our own executable sits inside the `$APPDIR` that goes with it.
pub fn running_appimage() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let appimage = env::var_os("APPIMAGE")?;
    let appdir = env::var_os("APPDIR")?;
    appimage_owning(&exe, Path::new(&appimage), Path::new(&appdir))
}

fn appimage_owning(exe: &Path, appimage: &Path, appdir: &Path) -> Option<PathBuf> {
    if appimage.as_os_str().is_empty() || appdir.as_os_str().is_empty() {
        return None;
    }
    let exe = fs::canonicalize(exe).ok()?;
    let appdir = fs::canonicalize(appdir).ok()?;
    let inside = appdir.parent().is_some() && exe.starts_with(&appdir);
    (inside && appimage.is_file()).then(|| appimage.to_path_buf())
}

/// Resolves the stable launch executable: the AppImage file when running from one, so autostart
/// does not reference a temporary `/tmp/.mount_*` path, otherwise `current_exe()`.
pub fn preferred_launch_executable() -> PathBuf {
    running_appimage()
        .or_else(|| env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("onehundo-desktop"))
}

pub fn is_autostart_enabled(path: &Path) -> bool {
    #[cfg(windows)]
    {
        if is_windows_run_key_path(path) {
            return win_autostart::is_enabled();
        }
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let mut hidden = false;
    let mut x_gnome_enabled = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("Hidden=") {
            hidden = val.trim().eq_ignore_ascii_case("true");
        } else if let Some(val) = trimmed.strip_prefix("X-GNOME-Autostart-enabled=") {
            x_gnome_enabled = val.trim().eq_ignore_ascii_case("true");
        }
    }
    !hidden && x_gnome_enabled
}

fn quote_desktop_exec_arg(path: &Path) -> String {
    let raw = path.display().to_string();
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped)
}

pub fn render_autostart_desktop_entry(exec_path: &Path, minimized: bool) -> String {
    let mut exec = quote_desktop_exec_arg(exec_path);
    if minimized {
        exec.push_str(" --minimized");
    }
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=OneHundo\n\
         GenericName=Achievement Tracker\n\
         Comment=Automatic achievement tracking across emulators, ports, and launchers\n\
         Exec={}\n\
         Icon=onehundo\n\
         Terminal=false\n\
         Categories=Game;Utility;\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exec
    )
}

pub fn set_autostart_enabled(
    path: &Path,
    enabled: bool,
    exec_path: &Path,
    minimized: bool,
) -> Result<bool, String> {
    #[cfg(windows)]
    {
        if is_windows_run_key_path(path) {
            return win_autostart::set_enabled(enabled, exec_path, minimized);
        }
    }
    if !enabled {
        if path.exists() {
            fs::remove_file(path).map_err(|e| {
                format!("failed removing autostart entry '{}': {}", path.display(), e)
            })?;
        }
        return Ok(false);
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed creating autostart directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
    }
    let contents = render_autostart_desktop_entry(exec_path, minimized);
    fs::write(path, contents)
        .map_err(|e| format!("failed writing autostart entry '{}': {}", path.display(), e))?;
    Ok(true)
}

#[cfg(windows)]
fn is_windows_run_key_path(path: &Path) -> bool {
    path.to_string_lossy().starts_with(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run")
}

#[cfg(windows)]
mod win_autostart {
    use std::path::Path;
    use std::ptr;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "OneHundo";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn is_enabled() -> bool {
        let key_w = wide(RUN_KEY);
        let val_w = wide(VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_w.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) };
        if rc != ERROR_SUCCESS {
            return false;
        }
        let mut val_type: u32 = 0;
        let mut size: u32 = 0;
        let q = unsafe {
            RegQueryValueExW(hkey, val_w.as_ptr(), ptr::null(), &mut val_type, ptr::null_mut(), &mut size)
        };
        unsafe {
            RegCloseKey(hkey);
        }
        q == ERROR_SUCCESS && val_type == REG_SZ && size > 0
    }

    pub fn set_enabled(enabled: bool, exec_path: &Path, minimized: bool) -> Result<bool, String> {
        let key_w = wide(RUN_KEY);
        let val_w = wide(VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_w.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed with error {}", rc));
        }
        let res = if !enabled {
            let d = unsafe { RegDeleteValueW(hkey, val_w.as_ptr()) };
            // Missing value is already disabled (ERROR_FILE_NOT_FOUND == 2).
            if d == ERROR_SUCCESS || d == 2 {
                Ok(false)
            } else {
                Err(format!("RegDeleteValueW failed with error {}", d))
            }
        } else {
            let mut cmd = format!("\"{}\"", exec_path.display());
            if minimized {
                cmd.push_str(" --minimized");
            }
            let cmd_w = wide(&cmd);
            let bytes_len = (cmd_w.len() * std::mem::size_of::<u16>()) as u32;
            let s = unsafe {
                RegSetValueExW(
                    hkey,
                    val_w.as_ptr(),
                    0,
                    REG_SZ,
                    cmd_w.as_ptr() as *const u8,
                    bytes_len,
                )
            };
            if s == ERROR_SUCCESS {
                Ok(true)
            } else {
                Err(format!("RegSetValueExW failed with error {}", s))
            }
        };
        unsafe {
            RegCloseKey(hkey);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn appimage_counts_only_when_our_executable_is_inside_its_appdir() {
        let dir = env::temp_dir().join(format!("onehundo-appimage-test-{}", std::process::id()));
        let appdir = dir.join("mount");
        fs::create_dir_all(appdir.join("usr/bin")).unwrap();
        let exe = appdir.join("usr/bin/onehundo-desktop");
        let outside = dir.join("onehundo-desktop");
        let image = dir.join("Other.AppImage");
        for f in [&exe, &outside, &image] {
            fs::write(f, b"x").unwrap();
        }
        assert_eq!(appimage_owning(&exe, &image, &appdir), Some(image.clone()));
        // Started from another AppImage's terminal: that app's $APPIMAGE is never ours.
        assert_eq!(appimage_owning(&outside, &image, &appdir), None);
        assert_eq!(appimage_owning(&exe, &image, Path::new("/")), None);
        assert_eq!(appimage_owning(&exe, &image, Path::new("")), None);
        assert_eq!(appimage_owning(&exe, &dir.join("gone"), &appdir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autostart_enable_disable_and_quoting() {
        let dir = env::temp_dir().join(format!(
            "onehundo-autostart-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let desktop_path = dir.join("autostart").join("onehundo.desktop");
        assert!(!is_autostart_enabled(&desktop_path));

        let appimage_path = PathBuf::from("/home/player/My Apps/OneHundo-x86_64.AppImage");
        let enabled = set_autostart_enabled(&desktop_path, true, &appimage_path, true)
            .expect("enable autostart");
        assert!(enabled);
        assert!(is_autostart_enabled(&desktop_path));

        let raw = fs::read_to_string(&desktop_path).unwrap();
        assert!(raw.contains("Exec=\"/home/player/My Apps/OneHundo-x86_64.AppImage\" --minimized"));
        assert!(raw.contains("X-GNOME-Autostart-enabled=true"));

        let disabled = set_autostart_enabled(&desktop_path, false, &appimage_path, true)
            .expect("disable autostart");
        assert!(!disabled);
        assert!(!is_autostart_enabled(&desktop_path));
        assert!(!desktop_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
