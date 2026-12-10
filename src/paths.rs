//! Where iph keeps its files.

use std::path::PathBuf;

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Sockets, logs and the operation record. `IPH_STATE_DIR` overrides it (tests).
/// `~/Library/Application Support/iph` on macOS, `%LOCALAPPDATA%\iph` on Windows.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("IPH_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData/Local"))
            .join("iph");
    }
    home().join("Library/Application Support/iph")
}

/// `config.toml` and personal scripts. `IPH_CONFIG_DIR` overrides it (tests).
/// `~/.config/iph` on macOS, `%APPDATA%\iph` on Windows.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("IPH_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        return std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData/Roaming"))
            .join("iph");
    }
    home().join(".config/iph")
}

/// Developer disk images fetched when no Xcode copy is around.
pub fn ddi_cache() -> PathBuf {
    state_dir().join("ddi")
}

pub fn socket(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.sock"))
}

/// The input and recording sessions whose media streams may still run on
/// the phone.
pub fn media_session(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.media"))
}

/// How many touchscreens the phone has: more than one on a phone with two
/// displays.
pub fn touchscreens(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.touchscreens"))
}

/// The RemotePairing record `iph connect` creates for reaching the phone
/// where lockdown refuses connections, such as over a VPN.
pub fn remote_pairing_record(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.rppair"))
}

pub fn daemon_pid(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.pid"))
}

pub fn daemon_log(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.log"))
}

/// The Focus `iph dnd on` replaced with Do Not Disturb on this phone, for `off`.
pub fn dnd_record(udid: &str) -> PathBuf {
    state_dir().join(format!("{udid}.dnd.json"))
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn personal_scripts() -> PathBuf {
    config_dir().join("scripts")
}

/// Create a directory only the user can enter. On Windows the folders under
/// the user's profile are private already.
pub fn ensure_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Open options for a file only the user can read (0600 on macOS).
pub fn private_file() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Replace private state without exposing a partially written record.
pub(crate) fn write_private_atomic(
    state: &std::path::Path,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    ensure_private_dir(state)?;
    let temporary = state.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = private_file()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, state.join(name))
    })();
    if result.is_err()
        && let Err(error) = std::fs::remove_file(&temporary)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "cannot remove temporary state file");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_record_replacement_is_private_and_failed_commit_leaves_no_temporary_file() {
        let state = std::env::temp_dir().join(format!("iph-record-{}", uuid::Uuid::new_v4()));
        write_private_atomic(&state, "TEST.rppair", b"old record").unwrap();
        write_private_atomic(&state, "TEST.rppair", b"new record").unwrap();
        assert_eq!(
            std::fs::read(state.join("TEST.rppair")).unwrap(),
            b"new record"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(state.join("TEST.rppair"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let blocked = state.join("BLOCKED.rppair");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep"), "existing").unwrap();
        assert!(write_private_atomic(&state, "BLOCKED.rppair", b"replacement").is_err());
        assert_eq!(
            std::fs::read_to_string(blocked.join("keep")).unwrap(),
            "existing"
        );
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 2);
        std::fs::remove_dir_all(state).unwrap();
    }
}
