use crate::error::error::BallError;
use crate::platform::common::{
    is_absent, same_contents, same_dir, uninspectable, ExposedLink, PlatformManager,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub struct WindowsManager;

impl PlatformManager for WindowsManager {
    fn get_install_dir() -> Result<PathBuf, BallError> {
        let local_app_data = env::var("LOCALAPPDATA").map_err(|_| {
            BallError::FileIoErr(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "LOCALAPPDATA environment variable not set",
            ))
        })?;
        let mut path = PathBuf::from(local_app_data);
        path.push("baller");
        path.push("bin");
        Ok(path)
    }

    fn get_config_dir() -> Result<PathBuf, BallError> {
        let local_app_data = env::var("LOCALAPPDATA").map_err(|_| {
            BallError::FileIoErr(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "LOCALAPPDATA environment variable not set",
            ))
        })?;
        let mut path = PathBuf::from(local_app_data);
        path.push("baller");
        Ok(path)
    }

    /// On Windows, executables should generally end with .exe
    fn link_path(install_dir: &Path, executable_name: &str) -> PathBuf {
        if executable_name.ends_with(".exe") {
            install_dir.join(executable_name)
        } else {
            install_dir.join(format!("{}.exe", executable_name))
        }
    }

    fn create_symlink_in(
        install_dir: &std::path::Path,
        source: &std::path::Path,
        executable_name: &str,
    ) -> Result<(), BallError> {
        if !install_dir.exists() {
            fs::create_dir_all(install_dir).map_err(BallError::FileIoErr)?;
        }

        let target = Self::link_path(install_dir, executable_name);

        if target.exists() {
            fs::remove_file(&target).map_err(BallError::FileIoErr)?;
        }

        // Use an actual local file copy instead of symlink_file here,
        // because symlinks on Windows require Developer Mode or Admin rights.
        fs::copy(source, &target).map_err(BallError::FileIoErr)?;
        Ok(())
    }

    /// A copy carries no record of where it came from, so ownership is
    /// decided by where it sits and what it holds (#51). Everything in
    /// `trusted_dir`, baller's own `%LOCALAPPDATA%\baller\bin`, is baller's:
    /// nothing else writes there. Anywhere else the copy must be
    /// byte-identical to `bin_path`, which is why callers probe before the
    /// recorded tree (and with it the binary) is deleted. A copy that differs
    /// — the binary rebuilt since, or a different program — or that cannot be
    /// compared is the user's. Directories and symlinks are never baller's.
    fn probe_link(
        install_dir: &Path,
        executable_name: &str,
        bin_path: &Path,
        trusted_dir: &Path,
    ) -> ExposedLink {
        let link = Self::link_path(install_dir, executable_name);
        let metadata = match fs::symlink_metadata(&link) {
            Ok(metadata) => metadata,
            // A recorded directory that is gone, or has become a file
            Err(e) if is_absent(&e) => return ExposedLink::Absent,
            Err(e) => return uninspectable(link, &e),
        };
        if !metadata.is_file() {
            return ExposedLink::Foreign(link);
        }
        if same_dir(install_dir, trusted_dir) {
            return ExposedLink::Owned(link);
        }
        match same_contents(&link, bin_path) {
            Ok(true) => ExposedLink::Owned(link),
            Ok(false) => ExposedLink::Foreign(link),
            Err(e) => uninspectable(link, &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "baller_test_windows_links_{}_{}_{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A scratch stand-in for baller's own directory: no test may look at
    /// the real `%LOCALAPPDATA%\baller\bin`.
    fn trusted(dir: &Path) -> PathBuf {
        let trusted = dir.join("trusted");
        fs::create_dir_all(&trusted).unwrap();
        trusted
    }

    #[test]
    fn test_link_path_adds_exe_once() {
        let dir = Path::new(r"C:\bin");
        assert_eq!(WindowsManager::link_path(dir, "tool"), dir.join("tool.exe"));
        assert_eq!(
            WindowsManager::link_path(dir, "tool.exe"),
            dir.join("tool.exe")
        );
    }

    #[test]
    fn test_probe_link_trusts_its_own_directory() {
        let dir = test_dir("probe_trusted");
        let trusted = trusted(&dir);
        fs::write(trusted.join("tool.exe"), b"whatever is there").unwrap();

        // Owned without comparing bytes: the recorded binary is not even there
        assert_eq!(
            WindowsManager::probe_link(&trusted, "tool", &dir.join("gone.exe"), &trusted),
            ExposedLink::Owned(trusted.join("tool.exe"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_owns_an_identical_copy_elsewhere() {
        let dir = test_dir("probe_identical");
        let trusted = trusted(&dir);
        let binary = dir.join("tree").join("tool.exe");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, b"MZ binary-v1").unwrap();
        let custom = dir.join("custom");
        WindowsManager::create_symlink_in(&custom, &binary, "tool").unwrap();

        assert_eq!(
            WindowsManager::probe_link(&custom, "tool", &binary, &trusted),
            ExposedLink::Owned(custom.join("tool.exe"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_leaves_a_different_or_unmatched_copy_foreign() {
        let dir = test_dir("probe_different");
        let trusted = trusted(&dir);
        let binary = dir.join("tree").join("tool.exe");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, b"MZ binary-v1").unwrap();
        let custom = dir.join("custom");
        fs::create_dir_all(&custom).unwrap();
        fs::write(custom.join("tool.exe"), b"MZ users-own").unwrap();

        assert_eq!(
            WindowsManager::probe_link(&custom, "tool", &binary, &trusted),
            ExposedLink::Foreign(custom.join("tool.exe"))
        );
        // The recorded binary is gone, so nothing shows the copy is baller's
        assert_eq!(
            WindowsManager::probe_link(&custom, "tool", &dir.join("gone.exe"), &trusted),
            ExposedLink::Foreign(custom.join("tool.exe"))
        );
        // A directory at the link path
        fs::remove_file(custom.join("tool.exe")).unwrap();
        fs::create_dir_all(custom.join("tool.exe")).unwrap();
        assert_eq!(
            WindowsManager::probe_link(&custom, "tool", &binary, &trusted),
            ExposedLink::Foreign(custom.join("tool.exe"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_finds_nothing_where_nothing_is() {
        let dir = test_dir("probe_absent");
        let trusted = trusted(&dir);
        let custom = dir.join("custom");
        fs::create_dir_all(&custom).unwrap();
        let binary = dir.join("tool.exe");

        assert_eq!(
            WindowsManager::probe_link(&custom, "tool", &binary, &trusted),
            ExposedLink::Absent
        );
        assert_eq!(
            WindowsManager::probe_link(&dir.join("gone"), "tool", &binary, &trusted),
            ExposedLink::Absent
        );
        // The recorded directory has become a file
        let not_a_dir = dir.join("not-a-dir");
        fs::write(&not_a_dir, b"x").unwrap();
        assert_eq!(
            WindowsManager::probe_link(&not_a_dir, "tool", &binary, &trusted),
            ExposedLink::Absent
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_that_cannot_be_inspected_is_foreign() {
        let dir = test_dir("probe_uninspectable");
        let trusted = trusted(&dir);

        // A name Windows refuses to look up at all
        let probed = WindowsManager::probe_link(&dir, "bad?name", &dir.join("x.exe"), &trusted);
        assert_eq!(probed, ExposedLink::Foreign(dir.join("bad?name.exe")));
        let _ = fs::remove_dir_all(&dir);
    }
}
