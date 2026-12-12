use crate::error::error::BallError;
use crate::platform::common::{is_absent, uninspectable, ExposedLink, PlatformManager};
use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

pub struct LinuxManager;

impl PlatformManager for LinuxManager {
    fn get_install_dir() -> Result<PathBuf, BallError> {
        let home = env::var("HOME").map_err(|_| {
            BallError::FileIoErr(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "HOME environment variable not set",
            ))
        })?;
        let mut path = PathBuf::from(home);
        path.push(".local");
        path.push("bin");
        Ok(path)
    }

    fn get_config_dir() -> Result<PathBuf, BallError> {
        let home = env::var("HOME").map_err(|_| {
            BallError::FileIoErr(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "HOME environment variable not set",
            ))
        })?;
        let mut path = PathBuf::from(home);
        path.push(".baller");
        Ok(path)
    }

    fn link_path(install_dir: &Path, executable_name: &str) -> PathBuf {
        install_dir.join(executable_name)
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

        remove_link(&target)?;

        symlink(source, &target).map_err(BallError::FileIoErr)?;
        Ok(())
    }

    /// Owned only when the entry is a symlink whose target is exactly
    /// `bin_path`, the text baller wrote into it (#51). Compared as written,
    /// not resolved, so a dangling link (its tree already pruned or swept)
    /// and a relative cargo-project link are still recognised. A regular
    /// file, a directory or a symlink to anything else is the user's.
    fn probe_link(
        install_dir: &Path,
        executable_name: &str,
        bin_path: &Path,
        _trusted_dir: &Path,
    ) -> ExposedLink {
        let link = Self::link_path(install_dir, executable_name);
        let metadata = match fs::symlink_metadata(&link) {
            Ok(metadata) => metadata,
            // A recorded directory that is gone, or has become a file
            Err(e) if is_absent(&e) => return ExposedLink::Absent,
            Err(e) => return uninspectable(link, &e),
        };
        if !metadata.file_type().is_symlink() {
            return ExposedLink::Foreign(link);
        }
        match fs::read_link(&link) {
            Ok(target) if target == bin_path => ExposedLink::Owned(link),
            Ok(_) => ExposedLink::Foreign(link),
            Err(e) => uninspectable(link, &e),
        }
    }
}

/// Whether anything occupies `path`, a dangling symlink included.
///
/// `Path::exists` follows symlinks, so it reports a link whose target is gone
/// — after `update` prunes an old extract dir, or `sweep --all` — as absent.
/// Replacing or removing a managed link has to see it anyway (#38).
fn occupied(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Remove the managed link at `target`, live or dangling; absent is fine
fn remove_link(target: &Path) -> Result<(), BallError> {
    if occupied(target) {
        fs::remove_file(target).map_err(BallError::FileIoErr)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = env::temp_dir().join(format!(
            "baller_test_linux_links_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_dangling_link_counts_as_occupied() {
        let dir = test_dir("occupied");
        let link = dir.join("tool");
        symlink(dir.join("gone"), &link).unwrap();

        assert!(!link.exists(), "precondition: exists() follows the link");
        assert!(occupied(&link));
        assert!(!occupied(&dir.join("nothing-here")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_create_symlink_in_replaces_a_dangling_link() {
        let dir = test_dir("replace_dangling");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        symlink(dir.join("pruned-1.0.0/tool"), bin.join("tool")).unwrap();

        let source = dir.join("tool-2.0.0");
        fs::write(&source, b"v2").unwrap();

        // Was `File exists (os error 17)`
        LinuxManager::create_symlink_in(&bin, &source, "tool").unwrap();
        assert_eq!(fs::read_link(bin.join("tool")).unwrap(), source);
        assert_eq!(fs::read(bin.join("tool")).unwrap(), b"v2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_create_symlink_in_replaces_a_live_link_and_creates_missing_dir() {
        let dir = test_dir("replace_live");
        let bin = dir.join("bin");
        let old = dir.join("old");
        let new = dir.join("new");
        fs::write(&old, b"old").unwrap();
        fs::write(&new, b"new").unwrap();

        LinuxManager::create_symlink_in(&bin, &old, "tool").unwrap();
        LinuxManager::create_symlink_in(&bin, &new, "tool").unwrap();
        assert_eq!(fs::read_link(bin.join("tool")).unwrap(), new);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_link_removes_dangling_and_live_links() {
        let dir = test_dir("remove");
        let dangling = dir.join("dangling");
        symlink(dir.join("gone"), &dangling).unwrap();
        let target = dir.join("target");
        fs::write(&target, b"x").unwrap();
        let live = dir.join("live");
        symlink(&target, &live).unwrap();

        // Was silently left behind while eject reported success
        remove_link(&dangling).unwrap();
        assert!(!occupied(&dangling));
        remove_link(&live).unwrap();
        assert!(!occupied(&live));
        assert!(
            target.exists(),
            "only the link is removed, never its target"
        );
        remove_link(&dir.join("absent")).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Probe `tool` in `bin`, with a scratch directory standing in for the
    /// trusted default: Linux ignores it, and no test may look at the real one.
    fn probe(dir: &Path, bin: &Path, bin_path: &Path) -> ExposedLink {
        LinuxManager::probe_link(bin, "tool", bin_path, &dir.join("trusted"))
    }

    #[test]
    fn test_probe_link_finds_nothing_where_nothing_is() {
        let dir = test_dir("probe_absent");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();

        assert_eq!(probe(&dir, &bin, &dir.join("tool")), ExposedLink::Absent);
        // The recorded directory itself is gone
        assert_eq!(
            probe(&dir, &dir.join("gone"), &dir.join("tool")),
            ExposedLink::Absent
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_owns_its_link_live_or_dangling() {
        let dir = test_dir("probe_owned");
        let bin = dir.join("bin");
        let binary = dir.join("tree").join("tool");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, b"v1").unwrap();
        LinuxManager::create_symlink_in(&bin, &binary, "tool").unwrap();

        assert_eq!(
            probe(&dir, &bin, &binary),
            ExposedLink::Owned(bin.join("tool"))
        );

        // Its tree pruned or swept: the link dangles but is still baller's
        fs::remove_dir_all(binary.parent().unwrap()).unwrap();
        assert_eq!(
            probe(&dir, &bin, &binary),
            ExposedLink::Owned(bin.join("tool"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_owns_a_relative_link_by_its_text() {
        let dir = test_dir("probe_relative");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let relative = Path::new("proj/target/release/tool");
        symlink(relative, bin.join("tool")).unwrap();

        assert_eq!(
            probe(&dir, &bin, relative),
            ExposedLink::Owned(bin.join("tool"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_leaves_everything_else_foreign() {
        let dir = test_dir("probe_foreign");
        let binary = dir.join("tree").join("tool");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, b"v1").unwrap();

        // The user's own script at the package's name
        let file_bin = dir.join("file-bin");
        fs::create_dir_all(&file_bin).unwrap();
        fs::write(file_bin.join("tool"), b"#!/bin/sh\n").unwrap();
        assert_eq!(
            probe(&dir, &file_bin, &binary),
            ExposedLink::Foreign(file_bin.join("tool"))
        );

        // A directory at the package's name
        let dir_bin = dir.join("dir-bin");
        fs::create_dir_all(dir_bin.join("tool")).unwrap();
        assert_eq!(
            probe(&dir, &dir_bin, &binary),
            ExposedLink::Foreign(dir_bin.join("tool"))
        );

        // A symlink to something else, even another binary of the same name
        let other_bin = dir.join("other-bin");
        fs::create_dir_all(&other_bin).unwrap();
        symlink(dir.join("elsewhere").join("tool"), other_bin.join("tool")).unwrap();
        assert_eq!(
            probe(&dir, &other_bin, &binary),
            ExposedLink::Foreign(other_bin.join("tool"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_in_a_directory_that_became_a_file_is_absent() {
        let dir = test_dir("probe_not_a_dir");
        let not_a_dir = dir.join("bin");
        fs::write(&not_a_dir, b"a file where the link directory was").unwrap();

        assert_eq!(
            probe(&dir, &not_a_dir, &dir.join("tool")),
            ExposedLink::Absent
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_link_that_cannot_be_inspected_is_foreign() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_dir("probe_unreadable");
        let bin = dir.join("bin");
        let binary = dir.join("tool-binary");
        fs::write(&binary, b"v1").unwrap();
        LinuxManager::create_symlink_in(&bin, &binary, "tool").unwrap();
        // No search permission: the entry cannot even be looked up
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = fs::symlink_metadata(bin.join("tool")).is_ok();

        let probed = probe(&dir, &bin, &binary);

        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        if privileged {
            return; // root ignores directory permissions
        }
        assert_eq!(probed, ExposedLink::Foreign(bin.join("tool")));
    }
}
