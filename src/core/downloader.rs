use std::fs::{self, File};
use std::io::{self, copy, Read, Write};
use std::path::{Path, PathBuf};

use indicatif::{ProgressBar, ProgressStyle};

use crate::core::package::{Package, PackageSource, Platform};
use crate::error::error::BallError;
use crate::http::HttpClient;
use crate::utils::{fs as util_fs, security};

pub struct Downloader {
    cache_dir: PathBuf,
    http_client: HttpClient,
}

#[derive(Debug, Clone)]
pub struct DownloadedPackage {
    pub archive_path: PathBuf,
    pub extract_dir: PathBuf,
    pub binary_path: Option<PathBuf>,
}

impl Downloader {
    pub fn new(cache_dir: PathBuf, http_client: HttpClient) -> Self {
        Self {
            cache_dir,
            http_client,
        }
    }

    pub fn download_and_extract(
        &self,
        pkg: &Package,
        show_progress: bool,
    ) -> Result<DownloadedPackage, BallError> {
        // System packages don't have download URLs
        if pkg.download_url.is_none() {
            if matches!(pkg.source, PackageSource::System { .. }) {
                return Err(BallError::PackageManagerError(format!(
                    "'{}' is a system package — use native package manager",
                    pkg.name
                )));
            }
            if matches!(pkg.source, PackageSource::Cargo { .. }) {
                return Err(BallError::PackageManagerError(format!(
                    "'{}' is a cargo package — use cargo install",
                    pkg.name
                )));
            }
            return Err(BallError::NetworkError(format!(
                "no download URL for package '{}'",
                pkg.name
            )));
        }

        let url = pkg.download_url.as_ref().ok_or_else(|| {
            BallError::NetworkError(format!("no download URL for package '{}'", pkg.name))
        })?;

        let archive_path = self.cached_download(url, show_progress)?;

        if let Some(ref expected_hash) = pkg.sha256 {
            let algorithm = pkg.hash_algorithm.as_deref().unwrap_or("SHA256");

            if algorithm.eq_ignore_ascii_case("SHA512") || algorithm.eq_ignore_ascii_case("SHA-512")
            {
                use base64::Engine;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(expected_hash)
                    .map_err(|e| BallError::HashMismatch(format!("invalid base64 hash: {}", e)))?;
                let hex_hash = hex::encode(decoded);
                security::verify_checksum_with_algorithm(&archive_path, &hex_hash, "SHA512")?;
            } else {
                security::verify_checksum(&archive_path, expected_hash)?;
            }
        }

        let extract_dir = self.cache_dir.join(format!("{}-{}", pkg.name, pkg.version));
        if extract_dir.exists() {
            fs::remove_dir_all(&extract_dir).map_err(BallError::FileIoErr)?;
        }
        fs::create_dir_all(&extract_dir).map_err(BallError::FileIoErr)?;

        self.extract_archive(&archive_path, &extract_dir)?;

        // Layers above trust metadata; this checks the bytes, so it holds for
        // every source and every command that installs through here. `None`
        // is left to the caller's `no_binary_error`.
        let binary_path = match util_fs::find_binary_in_dir(&extract_dir, &pkg.name) {
            Some(candidate) => match judge_binary(&candidate, Platform::host())? {
                BinaryVerdict::Runnable => Some(candidate),
                BinaryVerdict::Empty => {
                    tracing::debug!(
                        "{}: binary candidate {} is empty, so there is nothing to run",
                        pkg.name,
                        candidate.display()
                    );
                    None
                }
                BinaryVerdict::Foreign(format) => {
                    return Err(self.platform_mismatch_error(
                        pkg,
                        &extract_dir,
                        &archive_path,
                        &candidate,
                        format,
                    ))
                }
            },
            None => None,
        };

        Ok(DownloadedPackage {
            archive_path,
            extract_dir,
            binary_path,
        })
    }

    pub fn download_archive(
        &self,
        url: &str,
        dest: &Path,
        show_progress: bool,
    ) -> Result<(), BallError> {
        if show_progress {
            self.download_with_progress(url, dest)
        } else {
            let mut file = File::create(dest).map_err(BallError::FileIoErr)?;
            self.http_client.download_to(url, &mut file)?;
            Ok(())
        }
    }

    fn download_with_progress(&self, url: &str, dest: &Path) -> Result<(), BallError> {
        let resp = self.http_client.get_response(url)?;

        let total_size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        let pb = match total_size {
            Some(size) => {
                let pb = ProgressBar::new(size);
                pb.set_style(
                    ProgressStyle::default_bar()
                        .template("{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
                        .map_err(|e| {
                            BallError::NetworkError(format!("progress bar template: {}", e))
                        })?
                        .progress_chars("=> "),
                );
                pb
            }
            None => {
                let pb = ProgressBar::new_spinner();
                pb.set_style(
                    ProgressStyle::default_spinner()
                        .template("{spinner} {msg} {bytes}")
                        .map_err(|e| BallError::NetworkError(format!("spinner template: {}", e)))?,
                );
                pb
            }
        };

        pb.set_message(format!(
            "Downloading {}",
            dest.file_name().unwrap_or_default().to_string_lossy()
        ));

        let mut file = File::create(dest).map_err(BallError::FileIoErr)?;
        let mut source = resp.take(total_size.unwrap_or(u64::MAX));
        let mut buf = [0; 8192];
        let mut downloaded: u64 = 0;

        loop {
            let n = source
                .read(&mut buf)
                .map_err(|e| BallError::NetworkError(format!("download read error: {}", e)))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(BallError::FileIoErr)?;
            downloaded += n as u64;
            pb.set_position(downloaded);
        }

        pb.finish_with_message(format!(
            "Downloaded {}",
            dest.file_name().unwrap_or_default().to_string_lossy()
        ));
        Ok(())
    }

    fn cached_download(&self, url: &str, show_progress: bool) -> Result<PathBuf, BallError> {
        fs::create_dir_all(&self.cache_dir).map_err(BallError::FileIoErr)?;

        let filename = util_fs::sanitize_filename(url);
        let dest = self.cache_dir.join(&filename);

        if dest.exists() {
            return Ok(dest);
        }

        self.download_archive(url, &dest, show_progress)?;
        Ok(dest)
    }

    pub fn extract_archive(&self, archive_path: &Path, dest: &Path) -> Result<(), BallError> {
        let filename = archive_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");

        if filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
            extract_tar_gz(archive_path, dest)?;
        } else if filename.ends_with(".tar.bz2") || filename.ends_with(".tbz2") {
            extract_tar_bz2(archive_path, dest)?;
        } else if filename.ends_with(".tar.xz") || filename.ends_with(".txz") {
            extract_tar_xz(archive_path, dest)?;
        } else if filename.ends_with(".tar") {
            extract_tar(archive_path, dest)?;
        } else if filename.ends_with(".zip") || filename.ends_with(".nupkg") {
            extract_zip(archive_path, dest)?;
        } else if filename.ends_with(".gz") {
            extract_gz_single(archive_path, dest)?;
        } else {
            // Fallback: try zip extraction for archives without a recognized extension
            // (e.g., Chocolatey nupkg files cached from API URLs)
            extract_zip(archive_path, dest).map_err(|e| {
                BallError::ExtractionFailed(format!(
                    "unsupported archive format ({}): {}",
                    filename, e
                ))
            })?;
        }

        Ok(())
    }

    /// Wipe the whole cache, including the extracted `<name>-<version>` trees
    /// that installed binaries are linked against.
    pub fn cleanup_all(&self) -> Result<(), BallError> {
        if self.cache_dir.exists() {
            fs::remove_dir_all(&self.cache_dir).map_err(BallError::FileIoErr)?;
        }
        fs::create_dir_all(&self.cache_dir).map_err(BallError::FileIoErr)?;
        Ok(())
    }

    /// Downloaded archives sitting at the top level of the cache directory.
    ///
    /// Extracted packages live in subdirectories, so listing plain files here
    /// yields exactly the re-downloadable archives.
    pub fn archive_paths(&self) -> Vec<PathBuf> {
        let mut archives = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    archives.push(path);
                }
            }
        }
        archives.sort();
        archives
    }

    /// Delete cached archives while preserving extracted package directories.
    ///
    /// Returns the number of archives removed and the bytes reclaimed.
    pub fn cleanup_archives(&self) -> Result<(u64, u64), BallError> {
        let mut removed = 0u64;
        let mut freed = 0u64;

        for archive in self.archive_paths() {
            let size = archive.metadata().map(|m| m.len()).unwrap_or(0);
            fs::remove_file(&archive).map_err(BallError::FileIoErr)?;
            removed += 1;
            freed += size;
        }

        Ok((removed, freed))
    }

    /// Remove the cached archive a package was downloaded from.
    ///
    /// Returns whether an archive was actually present.
    pub fn remove_archive(&self, download_url: &str) -> Result<bool, BallError> {
        let archive = self
            .cache_dir
            .join(util_fs::sanitize_filename(download_url));
        if !archive.is_file() {
            return Ok(false);
        }

        fs::remove_file(&archive).map_err(BallError::FileIoErr)?;
        Ok(true)
    }

    /// Remove a known extract directory. Missing is a no-op.
    ///
    /// Only ever a directory: a path that is a file fails rather than being
    /// silently deleted, since an extract tree is always a directory.
    pub fn remove_extract_dir(&self, dir: &Path) -> Result<(), BallError> {
        // An archive's own directory modes survive extraction (tar applies
        // them), so a tree can hold read-only directories that stop
        // `remove_dir_all` partway — after it has already deleted files. Make
        // the tree's directories writable and finish the job instead.
        let removed = match fs::remove_dir_all(dir) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && make_dirs_writable(dir) => {
                fs::remove_dir_all(dir)
            }
            other => other,
        };
        match removed {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(BallError::FileIoErr(io::Error::new(
                e.kind(),
                format!(
                    "could not remove extract directory {}: {}",
                    dir.display(),
                    e
                ),
            ))),
        }
    }

    /// Remove the extract tree a roster row recorded, but only when it lives
    /// under this downloader's cache. Empty (System/Cargo) and out-of-cache
    /// paths are left alone; a missing path is a no-op.
    ///
    /// This is the one place roster-driven cleanup deletes a tree, so the
    /// `<name>-<version>` convention is never rebuilt to guess at one (#63).
    ///
    /// The tree is first moved aside to a sibling name (see `detach`), the
    /// one step that happens completely or not at all. An `Err` therefore
    /// means nothing was deleted, so a caller can fail or roll back with the
    /// package intact. Once detached, a failure to delete what was moved aside
    /// is only a warning naming the leftover: the recorded path is already
    /// gone, and failing then would strand a half-deleted install. The one
    /// exception is a filesystem that cannot rename the directory at all
    /// (overlayfs on a lower layer): the tree is deleted in place, as before
    /// detaching existed, and an `Err` there may follow a partial deletion.
    pub fn remove_install_path(&self, install_path: &str) -> Result<(), BallError> {
        if install_path.is_empty() {
            return Ok(());
        }
        let path = Path::new(install_path);
        // Checked before the cache test: a path that is already gone has
        // nothing to remove, and canonicalizing it could not succeed anyway.
        // Only a definite "not there" counts: a path that cannot even be
        // inspected is an error, not a tree that was already cleaned up.
        match path.try_exists() {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(e) => {
                return Err(BallError::FileIoErr(io::Error::new(
                    e.kind(),
                    format!(
                        "could not inspect recorded install path {}: {}",
                        path.display(),
                        e
                    ),
                )))
            }
        }
        if !self.is_inside_cache(path) {
            tracing::warn!(
                "recorded install path {} is outside the cache; leaving it in place",
                path.display()
            );
            return Ok(());
        }
        let detached = detach(path, |from, to| fs::rename(from, to))?;
        finish_removal(path, detached, |dir| self.remove_extract_dir(dir))
    }

    /// Whether `path`, symlinks resolved, lies strictly below the cache
    /// directory.
    ///
    /// Both sides are canonicalized, so a Windows `\\?\C:\…` form on one side
    /// still compares against the same form on the other, and `..` or a
    /// symlinked directory cannot lead out of the cache. The cache directory
    /// itself is not "inside" it: removing it would take every package's tree
    /// and every cached archive. A side that cannot be canonicalized fails
    /// closed — nothing is removed on a path that cannot be verified.
    fn is_inside_cache(&self, path: &Path) -> bool {
        match (fs::canonicalize(&self.cache_dir), fs::canonicalize(path)) {
            (Ok(cache), Ok(target)) => target != cache && target.starts_with(&cache),
            _ => false,
        }
    }

    /// The error for an extraction that produced no executable, with the cache
    /// cleaned out first.
    ///
    /// An extracted tree with no binary cannot be installed, so linking it,
    /// recording it or reporting success would all be lies — every command that
    /// extracts an archive routes that case through here. The extract directory
    /// and the cached archive are both removed so a retry re-downloads instead
    /// of reusing a package that produced nothing runnable; cleanup failures are
    /// reported at `--verbose` and never mask the real error.
    pub fn no_binary_error(&self, pkg: &Package, downloaded: &DownloadedPackage) -> BallError {
        let err = BallError::NoBinaryFound {
            package: pkg.name.clone(),
            version: pkg.version.clone(),
            dir: downloaded.extract_dir.to_string_lossy().to_string(),
            archive: Some(downloaded.archive_path.to_string_lossy().to_string()),
        };

        self.purge_download(pkg, downloaded);
        err
    }

    /// Remove an extracted tree and the archive it came from.
    ///
    /// The cleanup half of [`Downloader::no_binary_error`], shared with
    /// Referee's artifact scan: both mean "this download must not be installed
    /// and must not be reused", so a retry re-downloads instead of finding the
    /// rejected archive still in the cache. Cleanup failures are reported at
    /// `--verbose` and never mask the reason the download was rejected.
    pub fn purge_download(&self, pkg: &Package, downloaded: &DownloadedPackage) {
        if let Err(cleanup_err) = self.remove_extract_dir(&downloaded.extract_dir) {
            tracing::debug!(
                "{}: could not remove extract dir {}: {}",
                pkg.name,
                downloaded.extract_dir.display(),
                cleanup_err
            );
        }

        if let Some(url) = pkg.download_url.as_deref() {
            if let Err(cleanup_err) = self.remove_archive(url) {
                tracing::debug!(
                    "{}: could not remove cached archive for {}: {}",
                    pkg.name,
                    url,
                    cleanup_err
                );
            }
        }
    }

    /// The error for an extracted binary built for another platform, with the
    /// extract directory removed first.
    ///
    /// Unlike [`Downloader::no_binary_error`] the cached archive is kept: it
    /// downloaded intact and is exactly what the source serves, so fetching it
    /// again would only reproduce the mismatch. Cleanup failures are reported
    /// at `--verbose` and never mask the real error.
    fn platform_mismatch_error(
        &self,
        pkg: &Package,
        extract_dir: &Path,
        archive_path: &Path,
        binary: &Path,
        format: BinaryFormat,
    ) -> BallError {
        let err = BallError::PlatformMismatch {
            package: pkg.name.clone(),
            version: pkg.version.clone(),
            format: format.describe().to_string(),
            binary: binary.to_string_lossy().to_string(),
            archive: Some(archive_path.to_string_lossy().to_string()),
        };

        if let Err(cleanup_err) = self.remove_extract_dir(extract_dir) {
            tracing::debug!(
                "{}: could not remove extract dir {}: {}",
                pkg.name,
                extract_dir.display(),
                cleanup_err
            );
        }

        err
    }
}

/// Where `detach` left a tree that is to be deleted.
#[derive(Debug, PartialEq)]
enum Detached {
    /// Moved aside to this hidden sibling; the recorded path is gone.
    Aside(PathBuf),
    /// Still at the recorded path: the filesystem cannot rename it.
    InPlace,
}

/// Move the directory at `path` aside to a free sibling name with `rename`
/// (`fs::rename` outside tests).
///
/// A rename within one directory is atomic: it either moves the whole tree
/// or nothing, so until it succeeds nothing has been deleted. It fails —
/// leaving everything in place — when the path is not a directory (an
/// extract tree always is, so a file there is never silently removed), when
/// the directory cannot be written, or on Windows when a file inside is open.
///
/// A filesystem that cannot rename a directory at all reports it as crossing
/// devices (`EXDEV`): overlayfs without `redirect_dir`, Docker's default, does
/// for every directory from a lower image layer, which it can still delete.
/// Retrying cannot help there, so the tree is left `InPlace` for the caller to
/// delete where it is.
fn detach(
    path: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<Detached, BallError> {
    let fail = |kind: io::ErrorKind, detail: &dyn std::fmt::Display| {
        BallError::FileIoErr(io::Error::new(
            kind,
            format!(
                "could not remove extract directory {}: {}",
                path.display(),
                detail
            ),
        ))
    };

    if !path.is_dir() {
        return Err(fail(io::ErrorKind::NotADirectory, &"not a directory"));
    }
    // Normalized as components, so a trailing `/` or `/.` still names the
    // directory itself; a path ending in `..` names no single entry to move.
    let (parent, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, name.to_string_lossy()),
        _ => {
            return Err(fail(
                io::ErrorKind::InvalidInput,
                &"not a plain directory path",
            ))
        }
    };

    let mut attempt = 0u32;
    loop {
        let aside = parent.join(format!(
            ".{}.removing-{}-{}",
            name,
            std::process::id(),
            attempt
        ));
        // A leftover from an earlier interrupted removal keeps its name.
        if fs::symlink_metadata(&aside).is_ok() {
            attempt += 1;
            continue;
        }
        return match rename(&parent.join(name.as_ref()), &aside) {
            Ok(()) => Ok(Detached::Aside(aside)),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                tracing::debug!(
                    "{} cannot be moved aside on this filesystem ({}); deleting it in place",
                    path.display(),
                    e
                );
                Ok(Detached::InPlace)
            }
            Err(e) => Err(fail(e.kind(), &e)),
        };
    }
}

/// Delete what `detach` left of the tree recorded at `path`, with `remove`
/// (`Downloader::remove_extract_dir` outside tests).
///
/// A tree moved aside is deleted on a best-effort basis: the recorded path is
/// already gone, so a failure is a warning naming the leftover, not an error.
/// A tree deleted in place keeps its error, since the recorded path is still
/// there and the caller must not carry on as if it were not.
fn finish_removal(
    path: &Path,
    detached: Detached,
    remove: impl FnOnce(&Path) -> Result<(), BallError>,
) -> Result<(), BallError> {
    match detached {
        Detached::Aside(aside) => {
            if let Err(e) = remove(&aside) {
                tracing::warn!(
                    "{} was moved aside to {} but could not be fully deleted ({}); delete it by hand",
                    path.display(),
                    aside.display(),
                    e
                );
            }
            Ok(())
        }
        Detached::InPlace => remove(path),
    }
}

/// Give the owner full access to `dir` and every directory below it, so a
/// tree extracted with read-only directories can be removed.
///
/// Symlinks are never followed, so nothing outside the tree is touched.
/// Returns whether any permission was changed, i.e. whether a retry can help.
#[cfg(unix)]
fn make_dirs_writable(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => meta,
        _ => return false,
    };
    let mut changed = false;
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700
        && fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700)).is_ok()
    {
        changed = true;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            // `file_type` does not follow symlinks.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                changed |= make_dirs_writable(&entry.path());
            }
        }
    }
    changed
}

/// Directory permissions do not block deletion on Windows.
#[cfg(not(unix))]
fn make_dirs_writable(_dir: &Path) -> bool {
    false
}

/// What a binary candidate's first bytes say it is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryFormat {
    /// `\x7fELF`: a Linux executable
    Elf,
    /// `MZ`: a PE/DOS executable, i.e. Windows
    Pe,
    /// `#!`: an interpreter script, runnable on either host
    Script,
    /// Zero bytes
    Empty,
    /// None of the above, so never a definite binary for either platform
    Unrecognized,
}

impl BinaryFormat {
    /// Classify `path` from its header.
    ///
    /// A read failure is an error, never "unrecognized": otherwise a
    /// permissions problem would pass the check silently.
    pub fn detect(path: &Path) -> Result<Self, BallError> {
        let mut header = Vec::with_capacity(4);
        File::open(path)
            .and_then(|file| file.take(4).read_to_end(&mut header))
            .map_err(BallError::FileIoErr)?;

        Ok(if header.is_empty() {
            BinaryFormat::Empty
        } else if header.starts_with(b"\x7fELF") {
            BinaryFormat::Elf
        } else if header.starts_with(b"MZ") {
            BinaryFormat::Pe
        } else if header.starts_with(b"#!") {
            BinaryFormat::Script
        } else {
            BinaryFormat::Unrecognized
        })
    }

    /// The platform a definite binary format runs on; `None` for the rest
    pub fn native_platform(&self) -> Option<Platform> {
        match self {
            BinaryFormat::Elf => Some(Platform::Linux),
            BinaryFormat::Pe => Some(Platform::Windows),
            BinaryFormat::Script | BinaryFormat::Empty | BinaryFormat::Unrecognized => None,
        }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            BinaryFormat::Elf => "ELF/Linux executable",
            BinaryFormat::Pe => "PE/Windows executable",
            BinaryFormat::Script => "interpreter script",
            BinaryFormat::Empty => "empty file",
            BinaryFormat::Unrecognized => "unrecognized file",
        }
    }
}

/// Whether a binary candidate may be installed on a host
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryVerdict {
    /// Native, a script, or never a definite binary: install it
    Runnable,
    /// Nothing to run; treated as no binary found
    Empty,
    /// A definite binary for another platform: always fatal
    Foreign(BinaryFormat),
}

/// Judge a binary candidate for `host`.
///
/// Strict with one carve-out: a definite foreign binary is fatal, but a file
/// that was never a binary candidate passes. `find_executables` is a mode-bit
/// check on unix, so it legitimately returns `.ball` wrapper scripts and
/// other script-based packages; demanding ELF would break them.
fn judge_binary(path: &Path, host: Platform) -> Result<BinaryVerdict, BallError> {
    let format = BinaryFormat::detect(path)?;
    Ok(match format.native_platform() {
        Some(native) if native != host => BinaryVerdict::Foreign(format),
        _ if format == BinaryFormat::Empty => BinaryVerdict::Empty,
        _ => BinaryVerdict::Runnable,
    })
}

fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(dest)
        .map_err(|e| BallError::ExtractionFailed(format!("tar.gz extraction: {}", e)))
}

fn extract_tar_bz2(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let decoder = bzip2::read::BzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(dest)
        .map_err(|e| BallError::ExtractionFailed(format!("tar.bz2 extraction: {}", e)))
}

fn extract_tar_xz(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let decoder = xz2::read::XzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(dest)
        .map_err(|e| BallError::ExtractionFailed(format!("tar.xz extraction: {}", e)))
}

fn extract_tar(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let mut archive = tar::Archive::new(file);
    archive
        .unpack(dest)
        .map_err(|e| BallError::ExtractionFailed(format!("tar extraction: {}", e)))
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| BallError::ExtractionFailed(format!("zip open: {}", e)))?;

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| BallError::ExtractionFailed(format!("zip entry {}: {}", i, e)))?;
        let entry_path = entry.mangled_name();
        let full_path = dest.join(&entry_path);

        if entry.is_dir() {
            fs::create_dir_all(&full_path).map_err(BallError::FileIoErr)?;
        } else {
            if let Some(parent) = full_path.parent() {
                fs::create_dir_all(parent).map_err(BallError::FileIoErr)?;
            }
            let mut outfile = File::create(&full_path).map_err(BallError::FileIoErr)?;
            io::copy(&mut entry, &mut outfile).map_err(BallError::FileIoErr)?;
        }
    }

    Ok(())
}

fn extract_gz_single(archive: &Path, dest: &Path) -> Result<(), BallError> {
    let file = File::open(archive).map_err(BallError::FileIoErr)?;
    let mut decoder = flate2::read::GzDecoder::new(file);

    let out_name = archive.file_stem().unwrap_or_default();
    let out_path = dest.join(out_name);

    let mut outfile = File::create(&out_path).map_err(BallError::FileIoErr)?;
    copy(&mut decoder, &mut outfile).map_err(BallError::FileIoErr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The first bytes of a real x86_64 ELF executable
    const ELF: &[u8] = b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00";
    /// The first bytes of a real PE executable's DOS header
    const PE: &[u8] = b"MZ\x90\x00\x03\x00\x00\x00\x04\x00\x00\x00\xff\xff\x00\x00\xb8\x00";

    fn test_dir(tag: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("baller_test_downloader_{}_{}", tag, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(dir: &Path, name: &str, contents: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    fn native() -> &'static [u8] {
        match Platform::host() {
            Platform::Linux => ELF,
            Platform::Windows => PE,
        }
    }

    fn foreign() -> &'static [u8] {
        match Platform::host() {
            Platform::Linux => PE,
            Platform::Windows => ELF,
        }
    }

    #[test]
    fn test_detect_classifies_headers() {
        let dir = test_dir("detect");
        let cases: [(&str, &[u8], BinaryFormat); 6] = [
            ("elf", ELF, BinaryFormat::Elf),
            ("pe", PE, BinaryFormat::Pe),
            ("script", b"#!/bin/sh\necho hi\n", BinaryFormat::Script),
            ("empty", b"", BinaryFormat::Empty),
            ("text", b"binary contents", BinaryFormat::Unrecognized),
            ("short", b"M", BinaryFormat::Unrecognized),
        ];
        for (name, contents, expected) in cases {
            let path = write_file(&dir, name, contents);
            assert_eq!(BinaryFormat::detect(&path).unwrap(), expected, "{}", name);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unreadable_candidate_is_an_io_error_not_a_pass() {
        let dir = test_dir("unreadable");

        let missing = dir.join("missing");
        assert!(matches!(
            BinaryFormat::detect(&missing),
            Err(BallError::FileIoErr(_))
        ));
        assert!(judge_binary(&missing, Platform::host()).is_err());

        // A directory opens on unix but cannot be read as a file
        let subdir = dir.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        assert!(matches!(
            BinaryFormat::detect(&subdir),
            Err(BallError::FileIoErr(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_judge_binary_on_both_hosts() {
        let dir = test_dir("judge");
        let elf = write_file(&dir, "elf", ELF);
        let pe = write_file(&dir, "pe", PE);
        let script = write_file(&dir, "script", b"#!/usr/bin/env bash\n");
        let text = write_file(&dir, "text", b"binary contents");
        let empty = write_file(&dir, "empty", b"");

        let linux = Platform::Linux;
        let windows = Platform::Windows;
        assert_eq!(judge_binary(&elf, linux).unwrap(), BinaryVerdict::Runnable);
        assert_eq!(
            judge_binary(&elf, windows).unwrap(),
            BinaryVerdict::Foreign(BinaryFormat::Elf)
        );
        assert_eq!(
            judge_binary(&pe, linux).unwrap(),
            BinaryVerdict::Foreign(BinaryFormat::Pe)
        );
        assert_eq!(judge_binary(&pe, windows).unwrap(), BinaryVerdict::Runnable);
        for host in [linux, windows] {
            assert_eq!(
                judge_binary(&script, host).unwrap(),
                BinaryVerdict::Runnable
            );
            assert_eq!(judge_binary(&text, host).unwrap(), BinaryVerdict::Runnable);
            assert_eq!(judge_binary(&empty, host).unwrap(), BinaryVerdict::Empty);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Seed the cache with a zip holding `entry`, so `download_and_extract`
    /// runs end to end without touching the network.
    fn seeded(tag: &str, entry: &str, contents: &[u8]) -> (PathBuf, Downloader, Package) {
        let dir = test_dir(tag);
        let cache_dir = dir.join("cache");
        fs::create_dir_all(&cache_dir).unwrap();

        let url = format!("https://example.test/{}.zip", tag);
        let archive = cache_dir.join(util_fs::sanitize_filename(&url));
        let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
        zip.start_file(entry, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(contents).unwrap();
        zip.finish().unwrap();

        let mut pkg = Package::new("tool", "1.0.0");
        pkg.download_url = Some(url);

        let downloader = Downloader::new(cache_dir, HttpClient::new().unwrap());
        (dir, downloader, pkg)
    }

    #[test]
    fn test_download_and_extract_accepts_a_native_binary() {
        let (dir, downloader, pkg) = seeded("native", "tool", native());
        let downloaded = downloader.download_and_extract(&pkg, false).unwrap();
        assert_eq!(
            downloaded.binary_path,
            Some(downloaded.extract_dir.join("tool"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_download_and_extract_accepts_a_script_package() {
        // zip extraction leaves no exec bit; the exact-name probe still finds it
        let (dir, downloader, pkg) = seeded("script", "tool", b"#!/bin/sh\nexec true\n");
        let downloaded = downloader.download_and_extract(&pkg, false).unwrap();
        assert!(downloaded.binary_path.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_download_and_extract_reports_an_empty_binary_as_none() {
        let (dir, downloader, pkg) = seeded("empty", "tool", b"");
        let downloaded = downloader.download_and_extract(&pkg, false).unwrap();
        assert_eq!(downloaded.binary_path, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_download_and_extract_rejects_a_foreign_binary_and_keeps_the_archive() {
        let (dir, downloader, pkg) = seeded("foreign", "tool", foreign());
        let archive = downloader.cache_dir.join(util_fs::sanitize_filename(
            pkg.download_url.as_deref().unwrap(),
        ));
        let extract_dir = downloader.cache_dir.join("tool-1.0.0");

        match downloader.download_and_extract(&pkg, false) {
            Err(BallError::PlatformMismatch {
                package,
                version,
                format,
                binary,
                archive: reported,
            }) => {
                assert_eq!(package, "tool");
                assert_eq!(version, "1.0.0");
                assert!(format.contains("executable"));
                assert!(binary.ends_with("tool"));
                assert_eq!(reported.as_deref(), archive.to_str());
            }
            other => panic!("expected PlatformMismatch, got {:?}", other),
        }

        assert!(!extract_dir.exists(), "extract dir must be removed");
        assert!(archive.is_file(), "cached archive must survive");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A downloader over `<test dir>/cache`, with the test dir to clean up.
    fn cache_downloader(tag: &str) -> (PathBuf, PathBuf, Downloader) {
        let dir = test_dir(tag);
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let downloader = Downloader::new(cache.clone(), HttpClient::new().unwrap());
        (dir, cache, downloader)
    }

    /// A directory at `path` holding one marker file.
    fn tree(path: &Path) -> PathBuf {
        fs::create_dir_all(path.join("bin")).unwrap();
        write_file(&path.join("bin"), "tool", b"marker");
        path.to_path_buf()
    }

    #[test]
    fn test_remove_extract_dir_removes_an_existing_tree() {
        let (dir, cache, downloader) = cache_downloader("rm_tree");
        let target = tree(&cache.join("tool-1.0.0"));

        downloader.remove_extract_dir(&target).unwrap();

        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_extract_dir_of_a_missing_dir_is_a_no_op() {
        let (dir, cache, downloader) = cache_downloader("rm_missing");

        downloader
            .remove_extract_dir(&cache.join("never-extracted"))
            .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_extract_dir_refuses_a_file() {
        let (dir, cache, downloader) = cache_downloader("rm_file");
        let file = write_file(&cache, "not-a-dir", b"keep me");

        let err = downloader.remove_extract_dir(&file).unwrap_err();

        match err {
            BallError::FileIoErr(e) => {
                assert!(e.to_string().contains("could not remove extract directory"))
            }
            other => panic!("expected FileIoErr, got {:?}", other),
        }
        assert!(file.is_file(), "a file must not be silently removed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_removes_a_tree_under_the_cache() {
        let (dir, cache, downloader) = cache_downloader("install_under");
        // Not the `<name>-<version>` convention: the recorded path is used as is.
        let recorded = tree(&cache.join("custom-tree"));
        let conventional = tree(&cache.join("tool-1.0.0"));

        downloader
            .remove_install_path(&recorded.to_string_lossy())
            .unwrap();

        assert!(!recorded.exists());
        assert!(conventional.exists(), "only the recorded tree is removed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_leaves_a_tree_outside_the_cache() {
        let (dir, _cache, downloader) = cache_downloader("install_outside");
        // A sibling of the cache, not inside it.
        let outside = tree(&dir.join("elsewhere"));

        downloader
            .remove_install_path(&outside.to_string_lossy())
            .unwrap();

        assert!(outside.join("bin").join("tool").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_does_not_match_a_cache_name_prefix() {
        let (dir, _cache, downloader) = cache_downloader("install_prefix");
        // `<dir>/cache-other` shares the cache's name as a string prefix but
        // is not under it: the check is by path component, not by string.
        let lookalike = tree(&dir.join("cache-other"));

        downloader
            .remove_install_path(&lookalike.to_string_lossy())
            .unwrap();

        assert!(lookalike.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_of_an_empty_path_does_nothing() {
        let (dir, cache, downloader) = cache_downloader("install_empty");
        let conventional = tree(&cache.join("tool-1.0.0"));

        downloader.remove_install_path("").unwrap();

        assert!(conventional.exists());
        assert!(cache.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_of_a_missing_path_under_the_cache_is_a_no_op() {
        let (dir, cache, downloader) = cache_downloader("install_missing");

        downloader
            .remove_install_path(&cache.join("gone").to_string_lossy())
            .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_fails_on_a_file_under_the_cache() {
        let (dir, cache, downloader) = cache_downloader("install_file");
        let file = write_file(&cache, "not-a-dir", b"keep me");

        assert!(downloader
            .remove_install_path(&file.to_string_lossy())
            .is_err());
        assert!(file.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every entry of `dir` whose name marks a tree moved aside for removal.
    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".removing-"))
            .collect()
    }

    #[test]
    fn test_remove_install_path_leaves_nothing_aside_after_success() {
        let (dir, cache, downloader) = cache_downloader("install_no_leftover");
        let recorded = tree(&cache.join("custom-tree"));

        downloader
            .remove_install_path(&recorded.to_string_lossy())
            .unwrap();

        assert!(!recorded.exists());
        assert!(leftovers(&cache).is_empty(), "{:?}", leftovers(&cache));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_steps_around_an_old_leftover() {
        let (dir, cache, downloader) = cache_downloader("install_old_leftover");
        let recorded = tree(&cache.join("tool-1.0.0"));
        // An earlier run of this same process id was interrupted mid-delete.
        let stale = tree(&cache.join(format!(".tool-1.0.0.removing-{}-0", std::process::id())));

        downloader
            .remove_install_path(&recorded.to_string_lossy())
            .unwrap();

        assert!(!recorded.exists());
        assert!(stale.exists(), "someone else's leftover is not touched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_that_cannot_detach_deletes_nothing() {
        let (dir, cache, downloader) = cache_downloader("install_no_detach");
        let parent = cache.join("nest");
        let recorded = tree(&parent.join("tool-1.0.0"));

        // Make the move aside fail: a read-only parent on Unix, an open file
        // inside the tree on Windows.
        #[cfg(unix)]
        let guard = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
            // Root ignores directory permissions; there is nothing to test.
            let probe = parent.join("probe");
            let privileged = fs::create_dir(&probe).is_ok();
            let _ = fs::remove_dir(&probe);
            privileged
        };
        #[cfg(windows)]
        let guard = {
            use std::os::windows::fs::OpenOptionsExt;
            let hold = |file: &Path| {
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(file)
                    .unwrap()
            };
            // Windows refuses to rename a directory with a file open inside
            // it; Wine does not, and then there is nothing to test.
            let probe = tree(&cache.join("probe"));
            let probe_held = hold(&probe.join("bin").join("tool"));
            let unblocked = fs::rename(&probe, cache.join("probe-moved")).is_ok();
            drop(probe_held);
            (unblocked, hold(&recorded.join("bin").join("tool")))
        };

        let result = downloader.remove_install_path(&recorded.to_string_lossy());

        #[cfg(unix)]
        let privileged = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            guard
        };
        #[cfg(windows)]
        let privileged = {
            let (privileged, held) = guard;
            drop(held);
            privileged
        };

        if !privileged {
            assert!(
                matches!(result, Err(BallError::FileIoErr(_))),
                "{:?}",
                result
            );
            assert!(
                recorded.join("bin").join("tool").is_file(),
                "nothing may be deleted when the tree cannot be moved aside"
            );
            assert!(leftovers(&parent).is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A remover that deletes nothing and reports `kind`, recording the path
    /// it was handed.
    fn failing_remover(
        kind: io::ErrorKind,
        seen: &std::cell::RefCell<Option<PathBuf>>,
    ) -> impl FnOnce(&Path) -> Result<(), BallError> + '_ {
        move |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Err(BallError::FileIoErr(io::Error::new(kind, "injected")))
        }
    }

    #[test]
    fn test_detach_moves_the_tree_aside() {
        let dir = test_dir("detach_aside");
        let recorded = tree(&dir.join("tool-1.0.0"));

        let detached = detach(&recorded, |from, to| fs::rename(from, to)).unwrap();

        let Detached::Aside(aside) = detached else {
            panic!("{:?}", detached)
        };
        assert!(!recorded.exists());
        assert!(aside.join("bin").join("tool").is_file());
        assert_eq!(aside.parent(), recorded.parent());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_detach_on_a_filesystem_that_cannot_rename_leaves_the_tree_in_place() {
        let dir = test_dir("detach_exdev");
        let recorded = tree(&dir.join("tool-1.0.0"));

        // What overlayfs reports for a directory from a lower layer.
        let detached = detach(&recorded, |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .unwrap();

        assert_eq!(detached, Detached::InPlace);
        assert!(recorded.join("bin").join("tool").is_file());
        assert!(leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_detach_failure_other_than_crossing_devices_is_an_error() {
        let dir = test_dir("detach_denied");
        let recorded = tree(&dir.join("tool-1.0.0"));

        let result = detach(&recorded, |_, _| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });

        match result {
            Err(BallError::FileIoErr(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
                assert!(e.to_string().contains("could not remove extract directory"));
            }
            other => panic!("{:?}", other),
        }
        assert!(recorded.join("bin").join("tool").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finish_removal_of_a_detached_tree_only_warns_when_deletion_fails() {
        let dir = test_dir("finish_aside_fails");
        let recorded = dir.join("tool-1.0.0");
        let aside = tree(&dir.join(".tool-1.0.0.removing-1-0"));
        let seen = std::cell::RefCell::new(None);

        let result = finish_removal(
            &recorded,
            Detached::Aside(aside.clone()),
            failing_remover(io::ErrorKind::PermissionDenied, &seen),
        );

        assert!(result.is_ok(), "{:?}", result);
        assert_eq!(seen.borrow().as_deref(), Some(aside.as_path()));
        assert!(aside.exists(), "the leftover stays for the user to delete");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finish_removal_in_place_keeps_the_deletion_error() {
        let dir = test_dir("finish_in_place_fails");
        let recorded = tree(&dir.join("tool-1.0.0"));
        let seen = std::cell::RefCell::new(None);

        let result = finish_removal(
            &recorded,
            Detached::InPlace,
            failing_remover(io::ErrorKind::PermissionDenied, &seen),
        );

        assert!(
            matches!(result, Err(BallError::FileIoErr(_))),
            "{:?}",
            result
        );
        assert_eq!(seen.borrow().as_deref(), Some(recorded.as_path()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finish_removal_in_place_deletes_the_recorded_tree() {
        let (dir, cache, downloader) = cache_downloader("finish_in_place");
        let recorded = tree(&cache.join("tool-1.0.0"));

        finish_removal(&recorded, Detached::InPlace, |path| {
            downloader.remove_extract_dir(path)
        })
        .unwrap();

        assert!(!recorded.exists());
        assert!(leftovers(&cache).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_never_removes_the_cache_itself() {
        let (dir, cache, downloader) = cache_downloader("install_cache_root");
        let package = tree(&cache.join("tool-1.0.0"));
        let archive = write_file(&cache, "archive.tar.gz", b"archive");

        // The cache root, spelled three ways: none of them is a package tree.
        for spelling in [
            cache.clone(),
            cache.join("."),
            cache.join("tool-1.0.0").join(".."),
        ] {
            downloader
                .remove_install_path(&spelling.to_string_lossy())
                .unwrap();
            assert!(package.exists(), "{} wiped the cache", spelling.display());
            assert!(archive.is_file(), "{} wiped the cache", spelling.display());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_install_path_does_not_escape_the_cache_through_dot_dot() {
        let (dir, cache, downloader) = cache_downloader("install_dotdot");
        let outside = tree(&dir.join("elsewhere"));
        fs::create_dir_all(cache.join("tool-1.0.0")).unwrap();
        // Starts with the cache as written, resolves outside it.
        let sneaky = cache
            .join("tool-1.0.0")
            .join("..")
            .join("..")
            .join("elsewhere");

        downloader
            .remove_install_path(&sneaky.to_string_lossy())
            .unwrap();

        assert!(outside.join("bin").join("tool").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_extract_dir_clears_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache, downloader) = cache_downloader("rm_readonly");
        // What extracting an archive with 0555 directories leaves behind.
        let target = tree(&cache.join("tool-1.0.0"));
        let docs = target.join("share").join("doc");
        fs::create_dir_all(&docs).unwrap();
        write_file(&docs, "README", b"docs");
        fs::set_permissions(&docs, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(target.join("share"), fs::Permissions::from_mode(0o555)).unwrap();

        downloader.remove_extract_dir(&target).unwrap();

        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_install_path_reports_a_path_it_cannot_inspect() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache, downloader) = cache_downloader("install_uninspectable");
        let locked = cache.join("locked");
        let inner = tree(&locked.join("tool-1.0.0"));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        // Privileged runs (root in a container) can still look inside, so
        // there is nothing to report there.
        let privileged = fs::read_dir(&locked).is_ok();
        let result = downloader.remove_install_path(&inner.to_string_lossy());

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if !privileged {
            assert!(
                matches!(result, Err(BallError::FileIoErr(_))),
                "an uninspectable path must not read as already removed: {:?}",
                result
            );
            assert!(inner.join("bin").join("tool").is_file());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_install_path_resolves_symlinks_before_the_cache_check() {
        let (dir, cache, downloader) = cache_downloader("install_symlink");
        // A link inside the cache pointing out of it must not let a delete
        // escape the cache. A recorded path *through* the link is the case
        // canonicalization exists for: compared as written it starts with the
        // cache, and `remove_dir_all` would follow the linked directory.
        let outside = tree(&dir.join("elsewhere"));
        let link = cache.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        downloader
            .remove_install_path(&link.join("bin").to_string_lossy())
            .unwrap();
        assert!(outside.join("bin").join("tool").is_file());

        // The link itself resolves outside the cache too, so it is kept.
        downloader
            .remove_install_path(&link.to_string_lossy())
            .unwrap();
        assert!(
            fs::symlink_metadata(&link).is_ok(),
            "the link is left alone"
        );
        assert!(outside.join("bin").join("tool").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
