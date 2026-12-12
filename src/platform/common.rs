use crate::error::error::BallError;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// What sits where a package's binary was exposed, and whether baller made it.
///
/// Only an `Owned` entry is ever removed. Anything else at a package's link
/// path — a user's own script, a symlink pointing elsewhere, a directory —
/// is someone else's, however much its name looks like the package's (#51).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExposedLink {
    /// Nothing there, or nothing baller linked for this package.
    Absent,
    /// The entry baller made for this package.
    Owned(PathBuf),
    /// An entry baller cannot show it made; left in place.
    Foreign(PathBuf),
}

pub trait PlatformManager {
    /// Gets the global installation directory for placing binaries.
    fn get_install_dir() -> Result<PathBuf, BallError>;

    /// Gets the global configuration directory for baller settings.
    fn get_config_dir() -> Result<PathBuf, BallError>;

    /// Gets the path to the SQLite local database.
    #[allow(dead_code)]
    fn get_db_path() -> Result<PathBuf, BallError> {
        let mut path = Self::get_config_dir()?;
        path.push("db");
        path.push("baller.db");
        Ok(path)
    }

    /// The path `executable_name` is exposed at inside `install_dir`.
    fn link_path(install_dir: &Path, executable_name: &str) -> PathBuf;

    /// Exposes a package binary inside a specific directory.
    fn create_symlink_in(
        install_dir: &Path,
        source: &Path,
        executable_name: &str,
    ) -> Result<(), BallError>;

    /// What sits at `executable_name`'s link path in `install_dir`, judged
    /// against `bin_path`, the binary the roster says baller linked there.
    ///
    /// `trusted_dir` is baller's own default link directory. It is passed in
    /// rather than read from the environment so a test can name a scratch
    /// directory and never look at the real one.
    ///
    /// Never an error: a link path that cannot be inspected is `Foreign`, so a
    /// broken link directory cannot make a package impossible to eject or fail
    /// every later orphan sweep. It is left in place with a warning instead.
    fn probe_link(
        install_dir: &Path,
        executable_name: &str,
        bin_path: &Path,
        trusted_dir: &Path,
    ) -> ExposedLink;
}

/// Remove `link` if baller made it; leave anything else in place with a warning.
///
/// An `Owned` link that is already gone is fine: there is nothing left to
/// remove. Any other failure to remove it is an error, so a caller that
/// removes the link before the roster row keeps the row to retry with.
pub fn release_link(name: &str, link: &ExposedLink) -> Result<(), BallError> {
    match link {
        ExposedLink::Absent => Ok(()),
        ExposedLink::Owned(path) => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(BallError::FileIoErr(io::Error::new(
                e.kind(),
                format!("could not remove link {}: {}", path.display(), e),
            ))),
        },
        ExposedLink::Foreign(path) => {
            tracing::warn!(
                "{} is not the link baller made for {}; leaving it in place",
                path.display(),
                name
            );
            Ok(())
        }
    }
}

/// Whether a failed look at a link path means nothing can be there: the path
/// is missing, or the recorded directory has since become a file.
pub(crate) fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// A link path that cannot be inspected (permission denied, say) is left
/// alone like any foreign entry; the reason is kept for `--verbose`.
pub(crate) fn uninspectable(link: PathBuf, e: &io::Error) -> ExposedLink {
    tracing::debug!("could not inspect {}: {}", link.display(), e);
    ExposedLink::Foreign(link)
}

/// A link directory as the roster records it: canonical, so `roster` shows
/// where links really are and later "same directory" decisions never depend
/// on how a path was spelled. Called after the directory has been created.
///
/// Windows' canonical form is a verbatim path (`\\?\C:\…`). A plain drive
/// path is recorded without that prefix, as it is typed and as `roster` and
/// `links_left` show it, when it resolves to the very same directory (std
/// adds the prefix back where a long path needs it); anything else keeps it.
pub fn recorded_dir(dir: &Path) -> Result<PathBuf, BallError> {
    let canonical = fs::canonicalize(dir).map_err(|e| {
        BallError::FileIoErr(io::Error::new(
            e.kind(),
            format!("could not resolve link directory {}: {}", dir.display(), e),
        ))
    })?;
    #[cfg(target_os = "windows")]
    {
        if let Some(plain) = canonical.to_str().and_then(without_verbatim_drive_prefix) {
            let plain = PathBuf::from(plain);
            if fs::canonicalize(&plain).is_ok_and(|again| again == canonical) {
                return Ok(plain);
            }
        }
    }
    Ok(canonical)
}

/// `path` without its `\\?\` prefix when what follows is a drive path
/// (`C:\…`); `None` for anything else, UNC and device paths included.
// Only Windows records such paths; kept portable so it is tested everywhere.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn without_verbatim_drive_prefix(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    match rest.as_bytes() {
        [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic() => Some(rest),
        _ => None,
    }
}

/// Whether `a` and `b` are the same directory, symlinks and `..` resolved.
///
/// A side that cannot be resolved is not the same: `sub/../bin` and `bin`
/// differ as text, and a text comparison once removed a link baller had just
/// made in the very directory it was "moving" it out of.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether two files hold the same bytes: lengths first, then 64 KiB chunks.
///
/// A side that cannot be read is an error, never "different" or "same", so
/// the caller decides what an unreadable file means.
// Only Windows' probe compares bytes (its links are copies); kept portable so
// the comparison itself is tested on every host.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    let (meta_a, meta_b) = (fs::metadata(a)?, fs::metadata(b)?);
    if meta_a.len() != meta_b.len() {
        return Ok(false);
    }

    let (mut file_a, mut file_b) = (fs::File::open(a)?, fs::File::open(b)?);
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    loop {
        let read = file_a.read(&mut buf_a)?;
        if read == 0 {
            return Ok(true);
        }
        file_b.read_exact(&mut buf_b[..read])?;
        if buf_a[..read] != buf_b[..read] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "baller_test_common_links_{}_{}_{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_same_contents_compares_bytes_not_names() {
        let dir = test_dir("same_contents");
        let a = dir.join("a");
        let b = dir.join("b");
        let c = dir.join("c");
        let d = dir.join("d");
        fs::write(&a, b"binary-v1").unwrap();
        fs::write(&b, b"binary-v1").unwrap();
        // Same length, one byte different
        fs::write(&c, b"binary-v2").unwrap();
        fs::write(&d, b"binary-v1-longer").unwrap();

        assert!(same_contents(&a, &b).unwrap());
        assert!(!same_contents(&a, &c).unwrap());
        assert!(!same_contents(&a, &d).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_same_contents_spans_chunk_boundaries() {
        let dir = test_dir("same_contents_chunks");
        let big: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        let mut late_change = big.clone();
        *late_change.last_mut().unwrap() ^= 0xff;
        fs::write(dir.join("a"), &big).unwrap();
        fs::write(dir.join("b"), &big).unwrap();
        fs::write(dir.join("c"), &late_change).unwrap();
        fs::write(dir.join("empty1"), b"").unwrap();
        fs::write(dir.join("empty2"), b"").unwrap();

        assert!(same_contents(&dir.join("a"), &dir.join("b")).unwrap());
        // The difference sits in the last of four chunks
        assert!(!same_contents(&dir.join("a"), &dir.join("c")).unwrap());
        assert!(same_contents(&dir.join("empty1"), &dir.join("empty2")).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_same_contents_of_a_missing_file_is_an_error() {
        let dir = test_dir("same_contents_missing");
        fs::write(dir.join("a"), b"x").unwrap();

        assert!(same_contents(&dir.join("a"), &dir.join("gone")).is_err());
        assert!(same_contents(&dir.join("gone"), &dir.join("a")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_release_link_removes_only_an_owned_link() {
        let dir = test_dir("release");
        let owned = dir.join("owned");
        let foreign = dir.join("foreign");
        fs::write(&owned, b"baller's").unwrap();
        fs::write(&foreign, b"the user's").unwrap();

        release_link("tool", &ExposedLink::Owned(owned.clone())).unwrap();
        assert!(fs::symlink_metadata(&owned).is_err());

        release_link("tool", &ExposedLink::Foreign(foreign.clone())).unwrap();
        assert_eq!(fs::read(&foreign).unwrap(), b"the user's");

        release_link("tool", &ExposedLink::Absent).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_release_link_of_an_owned_link_already_gone_is_fine() {
        let dir = test_dir("release_gone");
        release_link("tool", &ExposedLink::Owned(dir.join("gone"))).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_release_link_reports_a_link_it_could_not_remove() {
        let dir = test_dir("release_fail");
        // A non-empty directory cannot be removed as a file on any platform
        let stuck = dir.join("stuck");
        fs::create_dir_all(stuck.join("inside")).unwrap();

        let err = release_link("tool", &ExposedLink::Owned(stuck.clone()))
            .expect_err("a link that cannot be removed is an error");
        assert!(err.to_string().contains("could not remove link"), "{}", err);
        assert!(stuck.join("inside").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_same_dir_resolves_dot_dot_and_refuses_what_it_cannot_resolve() {
        let dir = test_dir("same_dir");
        let bin = dir.join("bin");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let spelled = dir.join("sub").join("..").join("bin");

        assert!(same_dir(&bin, &spelled));
        assert!(!same_dir(&bin, &dir.join("sub")));
        // Two spellings of a missing directory are not "the same" directory
        assert!(!same_dir(&dir.join("gone"), &dir.join("gone")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recorded_dir_is_canonical() {
        let dir = test_dir("recorded");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();

        let recorded = recorded_dir(&dir.join("sub").join("..").join("bin")).unwrap();
        assert!(recorded.is_absolute());
        assert!(!recorded
            .components()
            .any(|c| c == std::path::Component::ParentDir));
        assert_eq!(
            fs::canonicalize(&recorded).unwrap(),
            fs::canonicalize(dir.join("bin")).unwrap()
        );
        #[cfg(target_os = "windows")]
        assert!(
            !recorded.to_string_lossy().starts_with(r"\\?\"),
            "a drive path is recorded plain: {}",
            recorded.display()
        );
        #[cfg(not(target_os = "windows"))]
        assert_eq!(recorded, fs::canonicalize(dir.join("bin")).unwrap());
        assert!(recorded_dir(&dir.join("gone")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_without_verbatim_drive_prefix_strips_only_drive_paths() {
        assert_eq!(
            without_verbatim_drive_prefix(r"\\?\C:\Users\me\bin"),
            Some(r"C:\Users\me\bin")
        );
        assert_eq!(without_verbatim_drive_prefix(r"\\?\z:\"), Some(r"z:\"));
        // UNC shares, devices, relative or already plain paths keep their form
        assert_eq!(without_verbatim_drive_prefix(r"\\?\UNC\server\share"), None);
        assert_eq!(without_verbatim_drive_prefix(r"\\?\Volume{1234}\bin"), None);
        assert_eq!(without_verbatim_drive_prefix(r"\\?\C:"), None);
        assert_eq!(without_verbatim_drive_prefix(r"C:\Users\me\bin"), None);
        assert_eq!(without_verbatim_drive_prefix("/home/me/bin"), None);
    }
}
