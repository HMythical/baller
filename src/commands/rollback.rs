//! Undoing a partly applied install (#59).
//!
//! `draft`, `substitute` and `update` apply a plan as a sequence of separate,
//! persisted steps — extract, link, record — with no transaction around them.
//! A [`Session`] notes each step as it is taken, so a failure partway through
//! can unwind everything the run did, newest first, before the original error
//! is returned.
//!
//! A package the run found already installed is restored, never removed: a
//! `draft --force` reinstall, a dependency `substitute` re-fetched and the root
//! of an `update` were all working before the run touched them. Its roster row
//! and dependency rows go back as they were and its link points at its old
//! binary again; only a package new to this run is unlinked, taken off the
//! roster and purged from the cache.
//!
//! Links follow the roster (#51): a package already installed is relinked in
//! the directory its row records, a new one in the default link directory,
//! and rollback puts a previous link back where its row says it was.
//!
//! Rollback is best-effort: a step that cannot be undone is logged at
//! `--verbose` and the unwind carries on, so a cleanup failure never masks the
//! error that caused it. What baller did not do itself — a system package
//! manager's or `cargo install`'s work, or whatever a hook ran — is not undone.

use std::path::{Path, PathBuf};

use colored::Colorize;

use crate::context::AppContext;
use crate::core::db::{DbManager, InstalledPackage};
use crate::core::downloader::{DownloadedPackage, Downloader};
use crate::core::package::{Package, PackageSource};
use crate::error::error::BallError;
use crate::platform::common::{release_link, same_dir, ExposedLink, PlatformManager};

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

/// The packages one run has changed, and how far it got with each.
pub(crate) struct Session {
    entries: Vec<Entry>,
    /// Where a package with no recorded link directory is linked, and where
    /// a legacy row's link is assumed to be: [`AppContext::default_link_dir`],
    /// or a scratch directory in unit tests, which must never touch the real
    /// one. Kept as the reason when it could not be resolved, since a run that
    /// links nothing (a system package) does not need it.
    default_link_dir: Result<PathBuf, String>,
}

/// Everything the run has done to one package so far.
struct Entry {
    package: Package,
    /// Its roster state before this run, if it was already installed.
    previous: Option<Previous>,
    downloaded: Option<DownloadedPackage>,
    /// The directory this run linked its binary into.
    linked: Option<PathBuf>,
    recorded: bool,
}

/// A roster row as it stood before the run overwrote it.
struct Previous {
    row: InstalledPackage,
    /// `(name, version)` rows from `package_dependencies`, which an insert
    /// rewrites along with the package row.
    dependencies: Vec<(String, String)>,
}

impl Session {
    /// A session for one run of a command, linking by `ctx`'s default.
    pub(crate) fn new(ctx: &AppContext) -> Self {
        Self {
            entries: Vec::new(),
            default_link_dir: ctx.default_link_dir().map_err(|e| e.to_string()),
        }
    }

    /// A session whose default link directory is `dir`.
    #[cfg(test)]
    fn with_default_link_dir(dir: &Path) -> Self {
        Self {
            entries: Vec::new(),
            default_link_dir: Ok(dir.to_path_buf()),
        }
    }

    fn default_link_dir(&self) -> Result<&Path, BallError> {
        self.default_link_dir.as_deref().map_err(|reason| {
            BallError::FileIoErr(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                reason.clone(),
            ))
        })
    }

    /// Start tracking `pkg`, before the first step that changes anything for it.
    ///
    /// Snapshots its roster row so rollback can put back a package that was
    /// already installed. A roster that cannot be read is an error: without
    /// the snapshot, rollback could not tell a reinstall from a fresh install
    /// and would remove a package the user already had.
    pub(crate) fn begin(&mut self, db: &DbManager, pkg: &Package) -> Result<(), BallError> {
        let previous = match db.get_package(&pkg.name) {
            Ok(row) => Some(Previous {
                dependencies: db.get_dependencies(&pkg.name)?,
                row,
            }),
            Err(BallError::PackageNotFound(_)) => None,
            Err(e) => return Err(e),
        };

        self.entries.push(Entry {
            package: pkg.clone(),
            previous,
            downloaded: None,
            linked: None,
            recorded: false,
        });
        Ok(())
    }

    /// Where the current package is to be linked: where its roster row says
    /// it already is (a reinstall or an update stays put), else the default
    /// link directory — the one case that needs the default.
    pub(crate) fn link_dir(&self) -> Result<PathBuf, BallError> {
        match self.current_link_dir() {
            Some(dir) => Ok(dir),
            None => self.default_link_dir().map(Path::to_path_buf),
        }
    }

    /// Where the current package is to be linked: where its roster row says
    /// it already is, else `fallback`.
    pub(crate) fn link_dir_or(&self, fallback: &Path) -> PathBuf {
        self.current_link_dir()
            .unwrap_or_else(|| fallback.to_path_buf())
    }

    /// Where the current package's roster row says it is linked, if known.
    fn current_link_dir(&self) -> Option<PathBuf> {
        let previous = self.entries.last()?.previous.as_ref()?;
        row_link_dir(&previous.row, self.default_link_dir().ok())
    }

    /// The current package's archive was fetched and extracted.
    pub(crate) fn downloaded(&mut self, downloaded: &DownloadedPackage) {
        if let Some(entry) = self.entries.last_mut() {
            entry.downloaded = Some(downloaded.clone());
        }
    }

    /// The current package's binary was linked into `dir`.
    pub(crate) fn linked(&mut self, dir: &Path) {
        if let Some(entry) = self.entries.last_mut() {
            entry.linked = Some(dir.to_path_buf());
        }
    }

    /// The current package was written to the roster.
    pub(crate) fn recorded(&mut self) {
        if let Some(entry) = self.entries.last_mut() {
            entry.recorded = true;
        }
    }

    /// The packages this run put on the roster, in install order.
    pub(crate) fn installed(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| entry.recorded)
            .map(|entry| entry.package.name.clone())
            .collect()
    }

    /// Undo every step this run took, newest package first.
    pub(crate) fn rollback(&self, ctx: &AppContext) {
        self.unwind(&ctx.db, &ctx.downloader);
    }

    fn unwind(&self, db: &DbManager, downloader: &Downloader) {
        let touched: Vec<&Entry> = self
            .entries
            .iter()
            .rev()
            .filter(|entry| entry.downloaded.is_some() || entry.linked.is_some() || entry.recorded)
            .collect();

        if touched.is_empty() {
            return;
        }

        let default_dir = self.default_link_dir().ok();
        for entry in &touched {
            entry.undo(db, downloader, default_dir);
        }

        tracing::warn!(
            "{} undid this run's changes to {}",
            "Rolled back".yellow(),
            touched
                .iter()
                .rev()
                .map(|entry| entry.package.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

impl Entry {
    fn undo(&self, db: &DbManager, downloader: &Downloader, default_dir: Option<&Path>) {
        let name = &self.package.name;
        tracing::debug!(
            "rolling back {} v{} ({})",
            name,
            self.package.version,
            if self.previous.is_some() {
                "restoring the previous install"
            } else {
                "removing it"
            }
        );

        // The link first: it is what the user runs, and the binary it is put
        // back to lives in the previous install's tree. A run deletes that
        // tree only in `update`'s final prune, after everything else is
        // committed, and a prune that fails has deleted nothing of it.
        if let Some(dir) = &self.linked {
            if let Err(e) = self.undo_link(dir, default_dir) {
                tracing::debug!("{}: could not restore its link: {}", name, e);
            }
        }

        if self.recorded {
            let result = match &self.previous {
                Some(previous) => previous.restore(db),
                None => match db.remove_package(name) {
                    Err(BallError::PackageNotFound(_)) => Ok(()),
                    other => other,
                },
            };
            if let Err(e) = result {
                tracing::debug!("{}: could not restore its roster entry: {}", name, e);
            }

            if self.previous.is_none() {
                if let Some(tool) = native_installer(&self.package.source) {
                    tracing::warn!(
                        "{} {} was installed by {} and stays installed; baller only removed its roster entry",
                        "Note".yellow(),
                        name.cyan(),
                        tool.cyan()
                    );
                }
            }
        }

        if let Some(downloaded) = &self.downloaded {
            // A same-version reinstall extracted over the very tree the
            // restored row points at, so that tree is the install and stays.
            let in_use = self.previous.as_ref().is_some_and(|previous| {
                Path::new(&previous.row.install_path) == downloaded.extract_dir
            });
            if !in_use {
                downloader.purge_download(&self.package, downloaded);
            }
        }
    }

    /// Take back the link this run made in `dir`, and put the previous
    /// install's link back in the directory its row records.
    ///
    /// The link in `dir` is released without probing: this run made it, so it
    /// is baller's by construction. When the previous link lived in the same
    /// directory, relinking replaces it in one step instead.
    fn undo_link(&self, dir: &Path, default_dir: Option<&Path>) -> Result<(), BallError> {
        let name = &self.package.name;
        let this_run = ExposedLink::Owned(ActiveManager::link_path(dir, name));
        let previous = self.previous.as_ref().and_then(|previous| {
            let bin = previous.row.bin_path.as_deref()?;
            let previous_dir = row_link_dir(&previous.row, default_dir)?;
            Some((previous_dir, bin))
        });

        match previous {
            Some((previous_dir, bin)) => {
                if !same_dir(&previous_dir, dir) {
                    release_link(name, &this_run)?;
                }
                ActiveManager::create_symlink_in(&previous_dir, Path::new(bin), name)
            }
            None => release_link(name, &this_run),
        }
    }
}

impl Previous {
    /// Write the roster row and its dependency rows back as they were.
    ///
    /// `installed_at` is the one column that does not survive: the upsert
    /// stamps it with the time of the restore.
    fn restore(&self, db: &DbManager) -> Result<(), BallError> {
        let mut pkg = self.row.to_package();
        // `insert_package` rewrites the dependency rows from this list, in the
        // `name>=version` form it parses.
        pkg.dependencies = Some(
            self.dependencies
                .iter()
                .map(|(dep, version)| format!("{}>={}", dep, version))
                .collect(),
        );
        db.insert_package(
            &pkg,
            &self.row.install_path,
            self.row.bin_path.as_deref(),
            self.row.link_dir.as_deref().map(Path::new),
            self.row.manifest_path.as_deref(),
            self.row.user_installed,
        )
    }
}

/// Where `row` is linked, as far as it can be known: the directory it
/// records, or the default one for a legacy row — unknown when the default
/// could not be resolved. `linked_dir` reads the default only for a legacy
/// row, so a recorded directory needs none.
fn row_link_dir(row: &InstalledPackage, default_dir: Option<&Path>) -> Option<PathBuf> {
    match default_dir {
        Some(default_dir) => row.linked_dir(default_dir),
        None if row.link_dir.is_some() => row.linked_dir(Path::new("")),
        None => None,
    }
}

/// The tool that installed a package outside baller's cache, if any
fn native_installer(source: &PackageSource) -> Option<String> {
    match source {
        PackageSource::System { manager } => Some(manager.clone()),
        PackageSource::Cargo { .. } => Some("cargo".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpClient;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A directory no other test shares, with a database and a cache in it
    fn scratch(tag: &str) -> (PathBuf, DbManager, Downloader) {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir()
            .join("baller_rollback_tests")
            .join(format!(
                "{}_{}_{}",
                std::process::id(),
                tag,
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        let db = DbManager::init_at_path(&dir.join("baller.db")).unwrap();
        let downloader = Downloader::new(dir.join("cache"), HttpClient::new().unwrap());
        (dir, db, downloader)
    }

    fn package(name: &str, version: &str, deps: &[&str]) -> Package {
        let mut pkg = Package::new(name, version);
        pkg.download_url = Some(format!("https://example.test/{}-{}.tar.gz", name, version));
        pkg.dependencies = Some(deps.iter().map(|dep| dep.to_string()).collect());
        pkg
    }

    /// Lay down `pkg`'s cached archive and extract dir, as a download would
    fn fake_download(dir: &Path, pkg: &Package) -> DownloadedPackage {
        let cache = dir.join("cache");
        let extract_dir = cache.join(format!("{}-{}", pkg.name, pkg.version));
        fs::create_dir_all(&extract_dir).unwrap();
        fs::write(
            extract_dir.join(&pkg.name),
            format!("#!/bin/sh\necho {} {}\n", pkg.name, pkg.version),
        )
        .unwrap();
        let archive_path = cache.join(crate::utils::fs::sanitize_filename(
            pkg.download_url.as_deref().unwrap(),
        ));
        fs::write(&archive_path, "archive").unwrap();
        DownloadedPackage {
            archive_path,
            binary_path: Some(extract_dir.join(&pkg.name)),
            extract_dir,
        }
    }

    fn record(db: &DbManager, pkg: &Package, downloaded: &DownloadedPackage, root: bool) {
        record_linked(db, pkg, downloaded, root, None);
    }

    /// Record `pkg` as linked into `link_dir`; `None` is a legacy row.
    fn record_linked(
        db: &DbManager,
        pkg: &Package,
        downloaded: &DownloadedPackage,
        root: bool,
        link_dir: Option<&Path>,
    ) {
        db.insert_package(
            pkg,
            &downloaded.extract_dir.to_string_lossy(),
            Some(&downloaded.binary_path.as_ref().unwrap().to_string_lossy()),
            link_dir,
            None,
            root,
        )
        .unwrap();
    }

    /// The scratch stand-in for the default link directory: unit tests share
    /// one process, and so one `HOME`, and must never touch the real one.
    fn default_dir(dir: &Path) -> PathBuf {
        dir.join("default-bin")
    }

    /// Link `pkg`'s binary into `link_dir` the way an install does, and
    /// note it in `session`.
    fn link(session: &mut Session, link_dir: &Path, downloaded: &DownloadedPackage, name: &str) {
        ActiveManager::create_symlink_in(link_dir, downloaded.binary_path.as_ref().unwrap(), name)
            .unwrap();
        session.linked(link_dir);
    }

    /// Whether anything is at `name`'s link path in `dir`, a dangling link included.
    fn linked_in(dir: &Path, name: &str) -> bool {
        fs::symlink_metadata(ActiveManager::link_path(dir, name)).is_ok()
    }

    /// The binary bytes exposed as `name` in `dir`.
    fn exposed_in(dir: &Path, name: &str) -> Option<String> {
        fs::read_to_string(ActiveManager::link_path(dir, name)).ok()
    }

    #[test]
    fn test_a_fresh_package_is_removed_and_purged() {
        let (dir, db, downloader) = scratch("fresh");
        let pkg = package("fresh", "1.0.0", &[]);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &pkg).unwrap();
        let downloaded = fake_download(&dir, &pkg);
        session.downloaded(&downloaded);
        record(&db, &pkg, &downloaded, true);
        session.recorded();

        session.unwind(&db, &downloader);

        assert!(matches!(
            db.get_package("fresh"),
            Err(BallError::PackageNotFound(_))
        ));
        assert!(!downloaded.extract_dir.exists());
        assert!(!downloaded.archive_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_package_that_was_already_installed_is_restored_not_removed() {
        let (dir, db, downloader) = scratch("restore");
        let old = package("kept", "1.0.0", &["libold>=1.0"]);
        let old_download = fake_download(&dir, &old);
        record(&db, &old, &old_download, true);

        let new = package("kept", "2.0.0", &["libnew"]);
        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &new).unwrap();
        let new_download = fake_download(&dir, &new);
        session.downloaded(&new_download);
        record(&db, &new, &new_download, false);
        session.recorded();

        session.unwind(&db, &downloader);

        let row = db.get_package("kept").unwrap();
        assert_eq!(row.version, "1.0.0");
        assert!(row.user_installed);
        assert_eq!(row.install_path, old_download.extract_dir.to_string_lossy());
        assert_eq!(
            db.get_dependencies("kept").unwrap(),
            vec![("libold".to_string(), "1.0".to_string())]
        );
        // The old tree is the install again; only the new one is purged.
        assert!(old_download.extract_dir.exists());
        assert!(!new_download.extract_dir.exists());
        assert!(!new_download.archive_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_same_version_reinstall_keeps_the_tree_it_extracted_over() {
        let (dir, db, downloader) = scratch("same_version");
        let pkg = package("same", "1.0.0", &[]);
        let downloaded = fake_download(&dir, &pkg);
        record(&db, &pkg, &downloaded, true);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &pkg).unwrap();
        session.downloaded(&downloaded);
        record(&db, &pkg, &downloaded, true);
        session.recorded();

        session.unwind(&db, &downloader);

        assert_eq!(db.get_package("same").unwrap().version, "1.0.0");
        assert!(downloaded.extract_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_packages_unwind_newest_first_and_untouched_ones_are_left_alone() {
        let (dir, db, downloader) = scratch("order");
        let dep = package("dep", "1.0.0", &[]);
        let root = package("root", "1.0.0", &["dep"]);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &dep).unwrap();
        let dep_download = fake_download(&dir, &dep);
        session.downloaded(&dep_download);
        record(&db, &dep, &dep_download, false);
        session.recorded();
        // The root failed before anything happened to it.
        session.begin(&db, &root).unwrap();

        assert_eq!(session.installed(), vec!["dep".to_string()]);
        session.unwind(&db, &downloader);

        assert!(db.list_packages().unwrap().is_empty());
        assert!(!dep_download.extract_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_fresh_link_in_a_custom_dir_is_removed_there() {
        let (dir, db, downloader) = scratch("custom_fresh");
        let custom = dir.join("custom-bin");
        let pkg = package("fresh", "1.0.0", &[]);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &pkg).unwrap();
        let downloaded = fake_download(&dir, &pkg);
        session.downloaded(&downloaded);
        link(&mut session, &custom, &downloaded, "fresh");
        record_linked(&db, &pkg, &downloaded, true, Some(&custom));
        session.recorded();

        session.unwind(&db, &downloader);

        assert!(!linked_in(&custom, "fresh"), "the custom-dir link must go");
        assert!(
            !default_dir(&dir).exists(),
            "the default dir is never touched"
        );
        assert!(matches!(
            db.get_package("fresh"),
            Err(BallError::PackageNotFound(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_previous_install_is_relinked_in_its_recorded_dir() {
        let (dir, db, downloader) = scratch("custom_restore");
        let custom = dir.join("custom-bin");
        let old = package("kept", "1.0.0", &[]);
        let old_download = fake_download(&dir, &old);
        ActiveManager::create_symlink_in(
            &custom,
            old_download.binary_path.as_ref().unwrap(),
            "kept",
        )
        .unwrap();
        let recorded = fs::canonicalize(&custom).unwrap();
        record_linked(&db, &old, &old_download, true, Some(&recorded));

        // The run relinks where the row says the package is, as update does.
        let new = package("kept", "2.0.0", &[]);
        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &new).unwrap();
        assert_eq!(session.link_dir().unwrap(), recorded);
        let new_download = fake_download(&dir, &new);
        session.downloaded(&new_download);
        link(&mut session, &recorded, &new_download, "kept");
        record_linked(&db, &new, &new_download, true, Some(&recorded));
        session.recorded();
        assert_eq!(
            exposed_in(&custom, "kept").as_deref(),
            Some("#!/bin/sh\necho kept 2.0.0\n")
        );

        session.unwind(&db, &downloader);

        assert_eq!(
            exposed_in(&custom, "kept").as_deref(),
            Some("#!/bin/sh\necho kept 1.0.0\n"),
            "the old link is back in its own directory"
        );
        let row = db.get_package("kept").unwrap();
        assert_eq!(row.version, "1.0.0");
        assert_eq!(row.link_dir, Some(recorded.to_string_lossy().to_string()));
        assert!(
            !default_dir(&dir).exists(),
            "nothing goes to the default dir"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_legacy_row_is_relinked_in_the_default_dir() {
        let (dir, db, downloader) = scratch("legacy_restore");
        let default = default_dir(&dir);
        let old = package("legacy", "1.0.0", &[]);
        let old_download = fake_download(&dir, &old);
        // Recorded before `link_dir` existed: its link is in the default dir.
        ActiveManager::create_symlink_in(
            &default,
            old_download.binary_path.as_ref().unwrap(),
            "legacy",
        )
        .unwrap();
        record_linked(&db, &old, &old_download, true, None);

        let new = package("legacy", "2.0.0", &[]);
        let mut session = Session::with_default_link_dir(&default);
        session.begin(&db, &new).unwrap();
        assert_eq!(session.link_dir().unwrap(), default);
        let new_download = fake_download(&dir, &new);
        session.downloaded(&new_download);
        link(&mut session, &default, &new_download, "legacy");
        let recorded = fs::canonicalize(&default).unwrap();
        record_linked(&db, &new, &new_download, true, Some(&recorded));
        session.recorded();

        session.unwind(&db, &downloader);

        assert_eq!(
            exposed_in(&default, "legacy").as_deref(),
            Some("#!/bin/sh\necho legacy 1.0.0\n")
        );
        // Restored as it was: still a legacy row
        assert_eq!(db.get_package("legacy").unwrap().link_dir, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_new_package_links_into_the_default_dir() {
        let (dir, db, _downloader) = scratch("default_for_new");
        let pkg = package("new", "1.0.0", &[]);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &pkg).unwrap();

        assert_eq!(session.link_dir().unwrap(), default_dir(&dir));
        assert_eq!(
            session.link_dir_or(&dir.join("old-dir")),
            dir.join("old-dir"),
            "with no row of its own, the fallback wins"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A session whose default link directory could not be resolved.
    fn without_default_dir() -> Session {
        Session {
            entries: Vec::new(),
            default_link_dir: Err("HOME environment variable not set".to_string()),
        }
    }

    #[test]
    fn test_an_unresolvable_default_dir_fails_only_when_needed() {
        let (dir, db, downloader) = scratch("no_default");
        let custom = dir.join("custom-bin");
        let fallback = dir.join("fallback-bin");

        // Nothing recorded: the default is needed, and its reason reported;
        // a caller's fallback is used without it.
        let mut session = without_default_dir();
        session.begin(&db, &package("fresh", "1.0.0", &[])).unwrap();
        let err = session.link_dir().expect_err("nowhere to link");
        assert!(matches!(err, BallError::FileIoErr(_)));
        assert_eq!(err.to_string(), "HOME environment variable not set");
        assert_eq!(session.link_dir_or(&fallback), fallback);

        // A row that records its directory needs no default.
        let kept = package("kept", "1.0.0", &[]);
        let kept_download = fake_download(&dir, &kept);
        record_linked(&db, &kept, &kept_download, true, Some(&custom));
        let mut session = without_default_dir();
        session.begin(&db, &kept).unwrap();
        assert_eq!(session.link_dir().unwrap(), custom);
        assert_eq!(session.link_dir_or(&fallback), custom);

        // A legacy row's directory is the default, so it is unknown.
        let legacy = package("legacy", "1.0.0", &[]);
        let legacy_download = fake_download(&dir, &legacy);
        record(&db, &legacy, &legacy_download, true);
        let mut session = without_default_dir();
        session.begin(&db, &legacy).unwrap();
        assert!(session.link_dir().is_err());
        assert_eq!(session.link_dir_or(&fallback), fallback);

        // Unwinding needs no default: a fresh row is removed, and a reinstall
        // of a row recorded in a custom dir puts its link back there.
        let mut session = without_default_dir();
        let fresh = package("fresh", "1.0.0", &[]);
        session.begin(&db, &fresh).unwrap();
        record(&db, &fresh, &fake_download(&dir, &fresh), true);
        session.recorded();
        let kept_again = package("kept", "2.0.0", &[]);
        session.begin(&db, &kept_again).unwrap();
        let again_download = fake_download(&dir, &kept_again);
        session.downloaded(&again_download);
        let link_dir = session.link_dir().unwrap();
        link(&mut session, &link_dir, &again_download, "kept");
        record_linked(&db, &kept_again, &again_download, true, Some(&custom));
        session.recorded();

        session.unwind(&db, &downloader);

        assert!(matches!(
            db.get_package("fresh"),
            Err(BallError::PackageNotFound(_))
        ));
        assert_eq!(db.get_package("kept").unwrap().version, "1.0.0");
        assert_eq!(
            exposed_in(&custom, "kept").as_deref(),
            Some("#!/bin/sh\necho kept 1.0.0\n"),
            "the previous link is put back in its recorded dir"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_an_empty_session_changes_nothing() {
        let (dir, db, downloader) = scratch("empty");
        let pkg = package("present", "1.0.0", &[]);
        let downloaded = fake_download(&dir, &pkg);
        record(&db, &pkg, &downloaded, true);

        let mut session = Session::with_default_link_dir(&default_dir(&dir));
        session.begin(&db, &pkg).unwrap();
        session.unwind(&db, &downloader);

        assert_eq!(db.get_package("present").unwrap().version, "1.0.0");
        assert!(downloaded.extract_dir.exists());
        assert!(downloaded.archive_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
