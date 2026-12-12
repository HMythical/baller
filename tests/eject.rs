//! `eject` removes the tree the roster recorded, and nothing it did not
//! install (#63, #62, the eject half of #57).
//!
//! Each case drives the real binary against a roster seeded directly in its
//! SQLite database, so the recorded `install_path` can be anything a real row
//! could hold — an unconventional tree under the cache, a path outside it, a
//! file where a directory should be — and then checks the roster, the exposed
//! binary and the cache directly.
//!
//! The binary is exposed as a symlink under `$HOME/.local/bin` on Unix and as
//! a copy under `%LOCALAPPDATA%\baller\bin` on Windows; only fixture creation
//! is platform-specific, so every case runs on both. `BALLER_TEST_BIN`
//! overrides the binary, as in `json_output.rs`, so a Windows build of this
//! test can run on a Windows host.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

/// The binary under test.
fn baller_bin() -> PathBuf {
    std::env::var_os("BALLER_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_baller")))
}

/// A baller directory and home no other case can see.
struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir()
            .join("baller_eject_tests")
            .join(format!(
                "{}_{}_{}",
                std::process::id(),
                tag,
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        std::fs::write(dir.join("baller.conf"), "source_order = baller\n").unwrap();
        Sandbox { dir }
    }

    /// Run baller with `args` after `--config <sandbox>`.
    fn run(&self, args: &[&str]) -> Output {
        let mut full = vec!["--config", self.dir.to_str().unwrap()];
        full.extend_from_slice(args);
        Command::new(baller_bin())
            .args(&full)
            .env("HOME", &self.dir)
            .env("USERPROFILE", &self.dir)
            .env("LOCALAPPDATA", &self.dir)
            .env_remove("BALLER_LOG")
            .env_remove("CLICOLOR_FORCE")
            .stdin(Stdio::null())
            .output()
            .expect("run the baller binary")
    }

    /// Put `name` on the roster with exactly this source and recorded tree.
    fn seed(
        &self,
        name: &str,
        version: &str,
        source: &str,
        source_detail: &str,
        install_path: &str,
        user_installed: bool,
    ) {
        // The first run creates the database and its schema.
        let out = self.run(&["--json", "roster"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        db.execute(
            "INSERT INTO installed_packages
                (name, version, source, source_detail, install_path, bin_path, user_installed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            rusqlite::params![
                name,
                version,
                source,
                source_detail,
                install_path,
                user_installed
            ],
        )
        .unwrap();
    }

    /// Point `name`'s recorded binary at `bin_path`.
    fn set_bin_path(&self, name: &str, bin_path: &Path) {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        db.execute(
            "UPDATE installed_packages SET bin_path = ?1 WHERE name = ?2",
            rusqlite::params![bin_path.to_string_lossy(), name],
        )
        .unwrap();
    }

    /// A row as an archive install records it: a GitHub source and a tree.
    fn seed_archive(&self, name: &str, install_path: &Path, user_installed: bool) {
        self.seed(
            name,
            "1.0.0",
            "github",
            "owner/repo",
            &install_path.to_string_lossy(),
            user_installed,
        );
    }

    /// The roster row for `name`: `(version, install_path)`.
    fn row(&self, name: &str) -> Option<(String, String)> {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        db.query_row(
            "SELECT version, install_path FROM installed_packages WHERE name = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    fn cache(&self) -> PathBuf {
        self.dir.join("cache")
    }

    /// The file baller exposes `name` as: a symlink on Unix, a copy on Windows.
    fn exposed(&self, name: &str) -> PathBuf {
        #[cfg(windows)]
        let path = self
            .dir
            .join("baller")
            .join("bin")
            .join(format!("{}.exe", name));
        #[cfg(not(windows))]
        let path = self.dir.join(".local").join("bin").join(name);
        path
    }

    /// Expose `binary` as `name` the way an install does: a symlink to it on
    /// Unix, a copy of it on Windows.
    fn expose(&self, name: &str, binary: &Path) {
        let exposed = self.exposed(name);
        std::fs::create_dir_all(exposed.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(binary, &exposed).unwrap();
        #[cfg(windows)]
        std::fs::copy(binary, &exposed).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A directory at `path` holding a file named `name` with `marker` in it.
fn tree(path: &Path, name: &str, marker: &str) -> PathBuf {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join(name), marker).unwrap();
    path.to_path_buf()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn document(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({}):\n{}\nstderr:\n{}",
            e,
            String::from_utf8_lossy(&out.stdout),
            stderr(out)
        )
    })
}

#[test]
fn test_eject_removes_the_recorded_tree_not_the_conventional_one() {
    let sandbox = Sandbox::new("recorded");
    let recorded = tree(&sandbox.cache().join("custom-tree"), "tool", "recorded");
    // The `<name>-<version>` tree the old code rebuilt and deleted instead.
    let conventional = tree(&sandbox.cache().join("tool-1.0.0"), "tool", "conventional");
    sandbox.seed_archive("tool", &recorded, true);

    let out = sandbox.run(&["--yes", "eject", "tool"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sandbox.row("tool"), None);
    assert!(!recorded.exists(), "the recorded tree must be removed");
    assert!(
        conventional.join("tool").is_file(),
        "a tree the roster did not record must be left alone"
    );
}

#[test]
fn test_eject_leaves_a_recorded_tree_outside_the_cache() {
    let sandbox = Sandbox::new("outside");
    let outside = tree(&sandbox.dir.join("elsewhere").join("tree"), "tool", "mine");
    sandbox.seed_archive("tool", &outside, true);

    let out = sandbox.run(&["--yes", "eject", "tool"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sandbox.row("tool"), None);
    assert!(outside.join("tool").is_file(), "outside the cache stays");
    assert!(
        stderr(&out).contains("outside the cache"),
        "the skip is reported: {}",
        stderr(&out)
    );
}

#[test]
fn test_eject_refuses_a_cargo_package() {
    let sandbox = Sandbox::new("cargo");
    sandbox.seed("tool", "1.0.0", "cargo", "tool-crate", "", true);

    let out = sandbox.run(&["--json", "--yes", "eject", "tool"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let value = document(&out);
    assert_eq!(value["command"], "eject");
    assert_eq!(value["code"], "PackageManagerError");
    let message = value["error"].as_str().unwrap();
    assert!(
        message.contains("cargo uninstall tool-crate"),
        "{}",
        message
    );
    assert!(sandbox.row("tool").is_some(), "the row must be kept");
}

#[test]
fn test_eject_refuses_a_system_package() {
    let sandbox = Sandbox::new("system");
    sandbox.seed("tool", "1.0.0", "system", "apt", "", true);

    let out = sandbox.run(&["--json", "--yes", "eject", "tool"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let value = document(&out);
    assert_eq!(value["code"], "PackageManagerError");
    let message = value["error"].as_str().unwrap();
    assert!(message.contains("by apt"), "{}", message);
    assert!(message.contains("native package manager"), "{}", message);
    assert!(sandbox.row("tool").is_some(), "the row must be kept");
}

#[test]
fn test_eject_removes_an_orphans_tree_link_and_row() {
    let sandbox = Sandbox::new("orphan");
    let root = tree(&sandbox.cache().join("root-tree"), "app", "app");
    let orphan = tree(&sandbox.cache().join("orphan-tree"), "libdep", "libdep");
    sandbox.seed_archive("app", &root, true);
    sandbox.seed_archive("libdep", &orphan, false);
    sandbox.expose("libdep", &orphan.join("libdep"));

    let out = sandbox.run(&["--json", "--yes", "eject", "app"]);

    assert!(out.status.success(), "{}", stderr(&out));
    let value = document(&out);
    assert_eq!(value["orphans_removed"], serde_json::json!(["libdep"]));
    assert_eq!(sandbox.row("app"), None);
    assert_eq!(sandbox.row("libdep"), None);
    assert!(!root.exists());
    assert!(!orphan.exists(), "the orphan's tree must be removed too");
    assert!(
        std::fs::symlink_metadata(sandbox.exposed("libdep")).is_err(),
        "the orphan must no longer be exposed"
    );
}

#[test]
fn test_an_orphan_that_cannot_be_removed_is_not_reported_as_removed() {
    let sandbox = Sandbox::new("orphan_fail");
    let root = tree(&sandbox.cache().join("root-tree"), "app", "app");
    // A file where the orphan's tree should be: removing it fails for real.
    let not_a_dir = sandbox.cache().join("orphan-not-a-dir");
    std::fs::write(&not_a_dir, "not a directory").unwrap();
    sandbox.seed_archive("app", &root, true);
    sandbox.seed_archive("libdep", &not_a_dir, false);

    let out = sandbox.run(&["--json", "--yes", "eject", "app"]);

    // The failure is surfaced instead of being swallowed (#62), and the
    // orphan stays on the roster to retry. The sweep runs after the named
    // package is gone, so `app` itself stays ejected.
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let value = document(&out);
    assert_eq!(value["code"], "FileIoErr");
    assert!(sandbox.row("libdep").is_some());
    assert!(not_a_dir.is_file());
    assert_eq!(sandbox.row("app"), None);
    assert!(!root.exists());

    // The orphan can then be removed on its own once the cause is fixed.
    std::fs::remove_file(&not_a_dir).unwrap();
    let out = sandbox.run(&["--yes", "eject", "libdep"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sandbox.row("libdep"), None);
}

#[test]
fn test_a_tree_that_cannot_be_removed_leaves_the_package_intact() {
    let sandbox = Sandbox::new("hard_fail");
    // A file where the tree should be: `remove_dir_all` fails on it with a
    // real error on both Unix and Windows, never `NotFound`.
    let not_a_dir = sandbox.cache().join("not-a-dir");
    std::fs::write(&not_a_dir, "not a directory").unwrap();
    sandbox.seed_archive("tool", &not_a_dir, true);
    sandbox.expose("tool", &not_a_dir);

    let out = sandbox.run(&["--yes", "eject", "tool"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("could not remove extract directory"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        sandbox.row("tool"),
        Some(("1.0.0".to_string(), not_a_dir.to_string_lossy().to_string())),
        "the row must be kept so the eject can be retried"
    );
    assert!(
        std::fs::symlink_metadata(sandbox.exposed("tool")).is_ok(),
        "the exposed binary must be kept"
    );
    assert!(not_a_dir.is_file());
}

#[test]
fn test_keep_bin_keeps_the_tree_and_a_working_binary() {
    let sandbox = Sandbox::new("keep_bin");
    let recorded = tree(&sandbox.cache().join("custom-tree"), "tool", "marker-bytes");
    sandbox.seed_archive("tool", &recorded, true);
    sandbox.expose("tool", &recorded.join("tool"));

    let out = sandbox.run(&["--yes", "eject", "--keep-bin", "tool"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sandbox.row("tool"), None);
    assert!(recorded.join("tool").is_file(), "the tree must be kept");
    // The Unix link still resolves into the kept tree; the Windows copy is
    // intact. Either way the exposed binary still reads as the install.
    assert_eq!(
        std::fs::read_to_string(sandbox.exposed("tool")).unwrap(),
        "marker-bytes"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(sandbox.exposed("tool")).unwrap(),
        recorded.join("tool")
    );
}

#[test]
fn test_keep_bin_keeps_a_conventional_tree_so_the_link_does_not_dangle() {
    // The old `--keep-bin` kept the link but still deleted the conventional
    // `<name>-<version>` tree it points into, leaving a dangling link.
    let sandbox = Sandbox::new("keep_bin_conventional");
    let conventional = tree(&sandbox.cache().join("tool-1.0.0"), "tool", "marker-bytes");
    sandbox.seed_archive("tool", &conventional, true);
    sandbox.expose("tool", &conventional.join("tool"));

    let out = sandbox.run(&["--yes", "eject", "--keep-bin", "tool"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(sandbox.row("tool"), None);
    assert!(conventional.join("tool").is_file(), "the tree must be kept");
    assert_eq!(
        std::fs::read_to_string(sandbox.exposed("tool")).unwrap(),
        "marker-bytes",
        "the kept binary must still resolve"
    );
}

#[test]
fn test_eject_removes_a_cargo_project_build_but_not_the_project() {
    // `build <cargo project>` records a cargo row with no tree but with the
    // compiled binary, and links that binary itself: BALLER's to remove.
    let sandbox = Sandbox::new("cargo_project");
    let release = tree(
        &sandbox.dir.join("proj").join("target").join("release"),
        "tool",
        "compiled",
    );
    sandbox.seed("tool", "0.1.0", "cargo", "tool", "", true);
    sandbox.set_bin_path("tool", &release.join("tool"));
    sandbox.expose("tool", &release.join("tool"));

    let out = sandbox.run(&["--json", "--yes", "eject", "tool"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(document(&out)["status"], "ejected");
    assert_eq!(sandbox.row("tool"), None);
    assert!(
        std::fs::symlink_metadata(sandbox.exposed("tool")).is_err(),
        "the link BALLER made must be removed"
    );
    assert!(
        release.join("tool").is_file(),
        "the user's own build output is left alone"
    );
}

#[cfg(unix)]
#[test]
fn test_a_tree_that_cannot_be_moved_aside_leaves_the_package_intact() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("no_detach");
    let parent = sandbox.cache().join("nest");
    let recorded = tree(&parent.join("tool-1.0.0"), "tool", "marker");
    sandbox.seed_archive("tool", &recorded, true);
    sandbox.expose("tool", &recorded.join("tool"));
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
    let privileged = std::fs::create_dir(parent.join("probe")).is_ok();
    let _ = std::fs::remove_dir(parent.join("probe"));

    let out = sandbox.run(&["--yes", "eject", "tool"]);

    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    if privileged {
        return; // root ignores directory permissions
    }
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(sandbox.row("tool").is_some(), "the row must be kept");
    assert_eq!(
        std::fs::read_to_string(sandbox.exposed("tool")).unwrap(),
        "marker",
        "the link must still resolve: nothing was deleted"
    );
}

#[test]
fn test_keep_bin_keeps_an_orphans_tree_and_link() {
    let sandbox = Sandbox::new("keep_bin_orphan");
    let root = tree(&sandbox.cache().join("root-tree"), "app", "app");
    let orphan = tree(&sandbox.cache().join("orphan-tree"), "libdep", "libdep");
    sandbox.seed_archive("app", &root, true);
    sandbox.seed_archive("libdep", &orphan, false);
    sandbox.expose("libdep", &orphan.join("libdep"));

    let out = sandbox.run(&["--json", "--yes", "eject", "--keep-bin", "app"]);

    // With --keep-bin an orphan loses only its roster entry, like the root.
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        document(&out)["orphans_removed"],
        serde_json::json!(["libdep"])
    );
    assert_eq!(sandbox.row("libdep"), None);
    assert!(orphan.join("libdep").is_file());
    assert_eq!(
        std::fs::read_to_string(sandbox.exposed("libdep")).unwrap(),
        "libdep"
    );
}

#[test]
fn test_a_failed_dependency_check_does_not_remove_the_orphan() {
    let sandbox = Sandbox::new("dep_check_fail");
    let root = tree(&sandbox.cache().join("root-tree"), "app", "app");
    let orphan = tree(&sandbox.cache().join("orphan-tree"), "libdep", "libdep");
    sandbox.seed_archive("app", &root, true);
    sandbox.seed_archive("libdep", &orphan, false);
    // A dependency table `remove_package` can still delete from, but that
    // `is_depended_on` cannot query: the check fails, it does not say "no".
    let db = rusqlite::Connection::open(sandbox.dir.join("db").join("baller.db")).unwrap();
    db.execute_batch(
        "DROP TABLE package_dependencies;
         CREATE TABLE package_dependencies (id INTEGER PRIMARY KEY, pkg_name TEXT NOT NULL);",
    )
    .unwrap();
    drop(db);

    let out = sandbox.run(&["--json", "--yes", "eject", "app"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(document(&out)["code"], "InvalidConfig");
    assert!(sandbox.row("libdep").is_some());
    assert!(orphan.join("libdep").is_file());
}
