//! A failed `draft`, `substitute` or `update` leaves nothing of itself behind
//! (#59).
//!
//! Each case drives the real binary against a mock baller registry, makes one
//! step partway through the plan fail — a 404 archive or a vetoing pre-hook —
//! and then checks the roster, the links and the cache directly. Packages the
//! run installed fresh must be gone; packages it found already installed must
//! be back at the version, link and roster row they had.
//!
//! Which version a package is exposed as is read from the binary itself — each
//! archive holds a script that names its version — so the same checks cover a
//! Unix symlink under `$HOME/.local/bin` and the copy Windows makes under
//! `%LOCALAPPDATA%\baller\bin`. `BALLER_TEST_BIN` overrides the binary, as in
//! `json_output.rs`, so a Windows build of this test can run on a Windows host.
//!
//! The last group follows a link made with `build --install-dir` through every
//! command that touches it — eject, update, a failed update, substitute,
//! `draft --force`, rebuilds — and checks it stays in the recorded directory
//! and nothing appears in the default one (#51).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

/// The binary under test.
fn baller_bin() -> PathBuf {
    std::env::var_os("BALLER_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_baller")))
}

/// A baller registry stand-in whose packages and archives can change between
/// runs, the way a new release appears upstream.
#[derive(Clone)]
struct Registry {
    base: String,
    packages: Arc<Mutex<HashMap<String, Value>>>,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl Registry {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let registry = Registry {
            base: format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()),
            packages: Arc::default(),
            files: Arc::default(),
        };
        let serving = registry.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serving.answer(stream);
            }
        });
        registry
    }

    /// Publish `name` at `version`. Its archive is served unless `broken`.
    fn publish(&self, name: &str, version: &str, deps: &[&str], broken: bool) {
        let file = format!("{}-{}.tar.gz", name, version);
        self.packages.lock().unwrap().insert(
            name.to_string(),
            json!({
                "name": name,
                "version": version,
                "dependencies": deps,
                "download_url": format!("{}/files/{}", self.base, file),
            }),
        );
        let mut files = self.files.lock().unwrap();
        if broken {
            files.remove(&file);
        } else {
            files.insert(file, archive(name, version));
        }
    }

    fn answer(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() {
            return;
        }
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or("");

        let found = if let Some(name) = path.strip_prefix("/api/packages/") {
            self.packages
                .lock()
                .unwrap()
                .get(name)
                .map(|pkg| pkg.to_string().into_bytes())
        } else if let Some(file) = path.strip_prefix("/files/") {
            self.files.lock().unwrap().get(file).cloned()
        } else {
            None
        };

        let (status, body) = match found {
            Some(body) => ("200 OK", body),
            None => ("404 Not Found", b"{}".to_vec()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status,
            body.len()
        );
        let _ = stream.write_all(&body);
    }
}

/// A `.tar.gz` holding one runnable script named after the package.
fn archive(name: &str, version: &str) -> Vec<u8> {
    let script = format!("#!/bin/sh\necho {} {}\n", name, version);
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();

    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    builder
        .append_data(&mut header, name, script.as_bytes())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

/// A baller directory and `HOME` no other case can see.
struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(tag: &str, registry: &Registry) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir()
            .join("baller_rollback_tests")
            .join(format!(
                "{}_{}_{}",
                std::process::id(),
                tag,
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("baller.conf"),
            format!(
                "source_order = baller\nballer_registry_url = {}/api\n",
                registry.base
            ),
        )
        .unwrap();
        Sandbox { dir }
    }

    /// Run baller with `args`, Referee off: these cases are about rollback,
    /// not about what the gate would say.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run the baller binary")
    }

    /// The command `run` runs, for a case that needs another working
    /// directory or `PATH`.
    fn command(&self, args: &[&str]) -> Command {
        let mut full = vec!["--config", self.dir.to_str().unwrap(), "--no-referee"];
        full.extend_from_slice(args);
        let mut command = Command::new(baller_bin());
        command
            .args(&full)
            .env("HOME", &self.dir)
            .env("USERPROFILE", &self.dir)
            .env("LOCALAPPDATA", &self.dir)
            .env_remove("BALLER_LOG")
            .stdin(Stdio::null());
        command
    }

    fn succeeds(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(out.status.success(), "{:?} failed: {}", args, stderr(&out));
    }

    /// Run `args`, which must fail, and return its stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{:?} should have failed", args);
        stderr(&out)
    }

    /// A pre-hook for `package` that vetoes the operation.
    fn veto(&self, package: &str, hook: &str) {
        let hooks = self.dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        #[cfg(windows)]
        let (file, body) = (
            format!("{}_{}.ps1", package, hook),
            "Write-Output vetoed\nexit 1\n",
        );
        #[cfg(not(windows))]
        let (file, body) = (format!("{}_{}.sh", package, hook), "echo vetoed\nexit 1\n");
        std::fs::write(hooks.join(file), body).unwrap();
    }

    /// The roster row for `name`: `(version, user_installed)`.
    fn row(&self, name: &str) -> Option<(String, bool)> {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        db.query_row(
            "SELECT version, user_installed FROM installed_packages WHERE name = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    /// Point `name`'s recorded tree at `path`, as a row written by an older
    /// baller or another command might, without touching anything on disk.
    fn set_install_path(&self, name: &str, path: &std::path::Path) {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        let changed = db
            .execute(
                "UPDATE installed_packages SET install_path = ?1 WHERE name = ?2",
                rusqlite::params![path.to_string_lossy(), name],
            )
            .unwrap();
        assert_eq!(changed, 1, "{} is not on the roster", name);
    }

    fn roster(&self) -> Vec<String> {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT name FROM installed_packages ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The default link directory: `$HOME/.local/bin`, or
    /// `%LOCALAPPDATA%\baller\bin` on Windows.
    fn default_dir(&self) -> PathBuf {
        #[cfg(windows)]
        let dir = self.dir.join("baller").join("bin");
        #[cfg(not(windows))]
        let dir = self.dir.join(".local").join("bin");
        dir
    }

    /// The file baller exposes `name` as: a symlink on Unix, a copy on Windows.
    fn exposed(&self, name: &str) -> PathBuf {
        exposed_in(&self.default_dir(), name)
    }

    /// The version `name`'s exposed binary runs, read from the script in it;
    /// `None` when nothing is exposed or the symlink dangles.
    fn exposed_version(&self, name: &str) -> Option<String> {
        version_in(&self.default_dir(), name)
    }

    /// The link directory the roster records for `name`.
    fn link_dir(&self, name: &str) -> Option<String> {
        let db = rusqlite::Connection::open(self.dir.join("db").join("baller.db")).unwrap();
        db.query_row(
            "SELECT link_dir FROM installed_packages WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// A manifest for `name` at `version` that downloads from `registry`, in
    /// a directory of its own.
    fn manifest(&self, registry: &Registry, name: &str, version: &str) -> String {
        let dir = self.dir.join(format!("manifest-{}-{}", name, version));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("baller.toml"),
            format!(
                "name = \"{name}\"\nversion = \"{version}\"\n\
                 download_url = \"{base}/files/{name}-{version}.tar.gz\"\n\n\
                 [source]\nGitHub = {{ owner = \"owner\", repo = \"{name}\" }}\n",
                base = registry.base
            ),
        )
        .unwrap();
        dir.to_string_lossy().to_string()
    }

    fn extract_dir(&self, name: &str, version: &str) -> PathBuf {
        self.dir.join("cache").join(format!("{}-{}", name, version))
    }

    /// Whether any cached archive of `name` at `version` is left.
    fn archive_cached(&self, name: &str, version: &str) -> bool {
        let suffix = format!("{}-{}.tar.gz", name, version);
        std::fs::read_dir(self.dir.join("cache"))
            .unwrap()
            .flatten()
            .any(|entry| {
                entry.path().is_file() && entry.file_name().to_string_lossy().ends_with(&suffix)
            })
    }

    /// Assert `name` was installed by the failed run and is now fully gone.
    fn assert_gone(&self, name: &str, version: &str) {
        assert_eq!(self.row(name), None, "{} is still on the roster", name);
        assert!(
            std::fs::symlink_metadata(self.exposed(name)).is_err(),
            "{} is still exposed at {}",
            name,
            self.exposed(name).display()
        );
        assert!(
            !self.extract_dir(name, version).exists(),
            "{} v{} is still extracted",
            name,
            version
        );
        assert!(
            !self.archive_cached(name, version),
            "{} v{}'s archive is still cached",
            name,
            version
        );
    }

    /// Assert `name` is installed at `version`, linked to that version's binary.
    fn assert_installed(&self, name: &str, version: &str) {
        let (installed, _) = self
            .row(name)
            .unwrap_or_else(|| panic!("{} is not on the roster", name));
        assert_eq!(installed, version, "{} is at the wrong version", name);
        assert_eq!(
            self.exposed_version(name).as_deref(),
            Some(version),
            "{} is exposed at the wrong version",
            name
        );
        let target = self.extract_dir(name, version).join(name);
        #[cfg(not(windows))]
        assert_eq!(
            std::fs::read_link(self.exposed(name)).ok(),
            Some(target.clone()),
            "{} link",
            name
        );
        assert!(
            target.exists(),
            "{}'s binary {} is gone",
            name,
            target.display()
        );
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

/// The file `name` is exposed as in `dir`.
fn exposed_in(dir: &Path, name: &str) -> PathBuf {
    #[cfg(windows)]
    let path = dir.join(format!("{}.exe", name));
    #[cfg(not(windows))]
    let path = dir.join(name);
    path
}

/// The version `name` is exposed at in `dir`, read from the script.
fn version_in(dir: &Path, name: &str) -> Option<String> {
    let script = std::fs::read_to_string(exposed_in(dir, name)).ok()?;
    script
        .lines()
        .nth(1)?
        .strip_prefix(&format!("echo {} ", name))
        .map(str::to_string)
}

/// Whether anything is at `path`, a dangling symlink included.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `dir` as the roster records a link directory.
/// `dir` as baller records it: canonical, and on Windows a drive path
/// without the verbatim `\\?\` prefix `canonicalize` gives it.
fn canonical(dir: &Path) -> String {
    let path = std::fs::canonicalize(dir)
        .unwrap()
        .to_string_lossy()
        .to_string();
    match path.strip_prefix(r"\\?\") {
        Some(rest) if cfg!(windows) && rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => path,
    }
}

fn document(out: &Output) -> Value {
    assert!(out.status.success(), "{}", stderr(out));
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({}):\n{}",
            e,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// Assert the rollback warning names exactly `names`, in any order: the
/// resolver may install independent dependencies either way round.
fn assert_reports_rollback(stderr: &str, names: &[&str]) {
    let marker = "undid this run's changes to ";
    let mut reported: Vec<&str> = stderr
        .lines()
        .find_map(|line| line.split_once(marker).map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no rollback report, got:\n{}", stderr))
        .split(", ")
        .collect();
    reported.sort_unstable();
    let mut expected = names.to_vec();
    expected.sort_unstable();
    assert_eq!(reported, expected, "stderr:\n{}", stderr);
}

#[test]
fn test_a_failed_draft_removes_the_dependencies_it_installed() {
    let registry = Registry::start();
    registry.publish("liba", "1.0.0", &[], false);
    registry.publish("libb", "1.0.0", &[], false);
    registry.publish("app", "1.0.0", &["liba", "libb"], true);
    let sandbox = Sandbox::new("draft_fresh", &registry);

    let err = sandbox.fails(&["draft", "app"]);

    assert_reports_rollback(&err, &["liba", "libb"]);
    sandbox.assert_gone("liba", "1.0.0");
    sandbox.assert_gone("libb", "1.0.0");
    assert!(sandbox.roster().is_empty(), "{:?}", sandbox.roster());
}

#[test]
fn test_a_vetoed_root_rolls_back_its_dependencies() {
    let registry = Registry::start();
    registry.publish("liba", "1.0.0", &[], false);
    registry.publish("app", "1.0.0", &["liba"], false);
    let sandbox = Sandbox::new("draft_veto", &registry);
    sandbox.veto("app", "pre_install");

    let err = sandbox.fails(&["draft", "app"]);

    assert_reports_rollback(&err, &["liba"]);
    sandbox.assert_gone("liba", "1.0.0");
    sandbox.assert_gone("app", "1.0.0");
}

#[test]
fn test_a_failed_forced_draft_restores_what_it_reinstalled() {
    let registry = Registry::start();
    registry.publish("liba", "1.0.0", &[], false);
    let sandbox = Sandbox::new("draft_force", &registry);
    sandbox.succeeds(&["draft", "liba"]);

    // A new liba appears, and an app that needs it but cannot be fetched.
    registry.publish("liba", "2.0.0", &[], false);
    registry.publish("app", "1.0.0", &["liba"], true);
    let err = sandbox.fails(&["draft", "app", "--force"]);

    assert_reports_rollback(&err, &["liba"]);
    // liba was reinstalled at 2.0.0 as a dependency; it comes back as the
    // 1.0.0 the user drafted, still marked as user-installed.
    sandbox.assert_installed("liba", "1.0.0");
    assert_eq!(sandbox.row("liba"), Some(("1.0.0".to_string(), true)));
    assert!(!sandbox.extract_dir("liba", "2.0.0").exists());
    assert_eq!(sandbox.roster(), vec!["liba"]);
}

#[test]
fn test_a_failed_substitute_leaves_both_packages_as_they_were() {
    let registry = Registry::start();
    registry.publish("old", "1.0.0", &[], false);
    registry.publish("shared", "1.0.0", &[], false);
    let sandbox = Sandbox::new("substitute", &registry);
    sandbox.succeeds(&["draft", "old"]);
    sandbox.succeeds(&["draft", "shared"]);

    // The replacement needs a newer `shared` and then cannot be fetched.
    registry.publish("shared", "2.0.0", &[], false);
    registry.publish("new", "1.0.0", &["shared"], true);
    let err = sandbox.fails(&["--yes", "substitute", "old", "new"]);

    assert_reports_rollback(&err, &["shared"]);
    sandbox.assert_installed("old", "1.0.0");
    sandbox.assert_installed("shared", "1.0.0");
    assert!(!sandbox.extract_dir("shared", "2.0.0").exists());
    assert_eq!(sandbox.row("new"), None);
    assert_eq!(sandbox.roster(), vec!["old", "shared"]);
}

#[test]
fn test_a_failed_update_keeps_the_old_release_and_drops_new_dependencies() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_fetch", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    // 2.0.0 pulls in a new dependency, then its own archive is missing.
    registry.publish("libnew", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &["libnew"], true);
    let err = sandbox.fails(&["update", "tool"]);

    assert_reports_rollback(&err, &["libnew"]);
    sandbox.assert_gone("libnew", "1.0.0");
    // The old extract dir is pruned only after a committed update.
    sandbox.assert_installed("tool", "1.0.0");
    assert_eq!(sandbox.roster(), vec!["tool"]);
}

#[test]
fn test_a_vetoed_update_drops_the_dependencies_it_fetched() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_veto", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    registry.publish("libnew", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &["libnew"], false);
    sandbox.veto("tool", "pre_update");
    let err = sandbox.fails(&["update", "tool"]);

    assert_reports_rollback(&err, &["libnew"]);
    sandbox.assert_gone("libnew", "1.0.0");
    sandbox.assert_installed("tool", "1.0.0");
    assert!(!sandbox.extract_dir("tool", "2.0.0").exists());
}

#[test]
fn test_a_successful_update_still_prunes_the_old_release() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_ok", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    registry.publish("libnew", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &["libnew"], false);
    sandbox.succeeds(&["update", "tool"]);

    sandbox.assert_installed("tool", "2.0.0");
    sandbox.assert_installed("libnew", "1.0.0");
    assert!(!sandbox.extract_dir("tool", "1.0.0").exists());
}

#[test]
fn test_a_successful_draft_reports_what_it_installed() {
    let registry = Registry::start();
    registry.publish("liba", "1.0.0", &[], false);
    registry.publish("app", "1.0.0", &["liba"], false);
    let sandbox = Sandbox::new("draft_ok", &registry);

    let out = sandbox.run(&["--json", "draft", "app"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["installed"], json!(["liba", "app"]));
    sandbox.assert_installed("liba", "1.0.0");
    sandbox.assert_installed("app", "1.0.0");
}

#[test]
fn test_a_successful_update_prunes_the_recorded_tree_not_the_convention() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_recorded", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    // The roster records an unconventional tree; the conventional one is
    // what the old code rebuilt from name and version and deleted instead.
    let recorded = sandbox.dir.join("cache").join("custom-old");
    std::fs::create_dir_all(&recorded).unwrap();
    std::fs::write(recorded.join("tool"), "recorded").unwrap();
    sandbox.set_install_path("tool", &recorded);

    registry.publish("tool", "2.0.0", &[], false);
    sandbox.succeeds(&["update", "tool"]);

    sandbox.assert_installed("tool", "2.0.0");
    assert!(!recorded.exists(), "the recorded old tree must be pruned");
    assert!(
        sandbox.extract_dir("tool", "1.0.0").exists(),
        "a tree the roster did not record must be left alone"
    );
    assert!(sandbox.extract_dir("tool", "2.0.0").exists());
}

#[test]
fn test_an_update_whose_old_tree_cannot_be_pruned_is_rolled_back() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_prune_fail", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    // A file where the recorded tree should be: pruning it fails for real on
    // both Unix and Windows. The row's binary still lives in the untouched
    // conventional tree, so the restored link is valid.
    let not_a_dir = sandbox.dir.join("cache").join("not-a-dir");
    std::fs::write(&not_a_dir, "not a directory").unwrap();
    sandbox.set_install_path("tool", &not_a_dir);

    registry.publish("libnew", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &["libnew"], false);
    let err = sandbox.fails(&["update", "tool"]);

    assert!(err.contains("could not prune"), "stderr:\n{}", err);
    assert_reports_rollback(&err, &["libnew", "tool"]);
    sandbox.assert_installed("tool", "1.0.0");
    sandbox.assert_gone("libnew", "1.0.0");
    assert!(
        !sandbox.extract_dir("tool", "2.0.0").exists(),
        "the new release's tree must be purged"
    );
    assert!(not_a_dir.is_file());
    assert_eq!(sandbox.roster(), vec!["tool"]);
}

#[cfg(unix)]
#[test]
fn test_an_update_prunes_an_old_tree_with_read_only_directories() {
    use std::os::unix::fs::PermissionsExt;
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_readonly", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    // What extracting an archive with 0555 directories leaves behind: tar
    // applies the archive's own modes.
    let docs = sandbox
        .extract_dir("tool", "1.0.0")
        .join("share")
        .join("doc");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("README"), "docs").unwrap();
    for dir in [docs.clone(), docs.parent().unwrap().to_path_buf()] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    registry.publish("tool", "2.0.0", &[], false);
    sandbox.succeeds(&["update", "tool"]);

    sandbox.assert_installed("tool", "2.0.0");
    assert!(!sandbox.extract_dir("tool", "1.0.0").exists());
}

#[cfg(unix)]
#[test]
fn test_an_update_whose_old_tree_cannot_be_moved_aside_deletes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("update_no_detach", &registry);
    sandbox.succeeds(&["draft", "tool"]);

    // The recorded tree sits in a directory that cannot be written, so it
    // cannot be moved aside — and so nothing of it may be deleted.
    let nest = sandbox.dir.join("cache").join("nest");
    let recorded = nest.join("custom-old");
    std::fs::create_dir_all(&recorded).unwrap();
    std::fs::write(recorded.join("tool"), "recorded").unwrap();
    sandbox.set_install_path("tool", &recorded);
    std::fs::set_permissions(&nest, std::fs::Permissions::from_mode(0o555)).unwrap();
    let privileged = std::fs::create_dir(nest.join("probe")).is_ok();
    let _ = std::fs::remove_dir(nest.join("probe"));

    registry.publish("tool", "2.0.0", &[], false);
    let out = sandbox.run(&["update", "tool"]);
    std::fs::set_permissions(&nest, std::fs::Permissions::from_mode(0o755)).unwrap();
    if privileged {
        return; // root ignores directory permissions
    }

    assert!(!out.status.success(), "the update must fail");
    assert_reports_rollback(&stderr(&out), &["tool"]);
    sandbox.assert_installed("tool", "1.0.0");
    assert!(recorded.join("tool").is_file(), "nothing may be deleted");
    assert!(!sandbox.extract_dir("tool", "2.0.0").exists());
}

// ------------------------------------- links made with --install-dir (#51)

/// A custom link directory, as `build --install-dir` takes one.
fn custom(sandbox: &Sandbox) -> PathBuf {
    sandbox.dir.join("custom-bin")
}

#[test]
fn test_eject_removes_the_link_build_made_in_its_install_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_eject", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");

    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    assert_eq!(version_in(&x, "tool").as_deref(), Some("1.0.0"));
    assert!(
        !occupied(&sandbox.exposed("tool")),
        "nothing in the default dir"
    );
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&x)));
    let detail = sandbox.run(&["roster", "tool"]);
    let text = String::from_utf8_lossy(&detail.stdout).to_string();
    let linked_as = exposed_in(Path::new(&canonical(&x)), "tool");
    assert!(
        text.contains(&format!("Linked As: {}", linked_as.display())),
        "{}",
        text
    );
    let value = document(&sandbox.run(&["--json", "roster", "tool"]));
    assert_eq!(value["package"]["link_dir"], json!(canonical(&x)));

    sandbox.succeeds(&["--yes", "eject", "tool"]);

    assert!(
        !occupied(&exposed_in(&x, "tool")),
        "the custom link must go"
    );
    assert!(!occupied(&sandbox.exposed("tool")));
}

#[test]
fn test_update_relinks_in_the_recorded_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_update", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    registry.publish("tool", "2.0.0", &[], false);
    sandbox.succeeds(&["update", "tool"]);

    assert_eq!(version_in(&x, "tool").as_deref(), Some("2.0.0"));
    assert!(
        !occupied(&sandbox.exposed("tool")),
        "no second link in the default dir"
    );
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&x)));
    assert!(!sandbox.extract_dir("tool", "1.0.0").exists());
}

#[test]
fn test_a_failed_update_puts_the_old_link_back_in_the_recorded_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_update_fail", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    // The new release links into X, then the old tree cannot be pruned: the
    // update is rolled back after the new link was made.
    let not_a_dir = sandbox.dir.join("cache").join("not-a-dir");
    std::fs::write(&not_a_dir, "not a directory").unwrap();
    sandbox.set_install_path("tool", &not_a_dir);
    registry.publish("libnew", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &["libnew"], false);
    let err = sandbox.fails(&["update", "tool"]);

    assert_reports_rollback(&err, &["libnew", "tool"]);
    assert_eq!(version_in(&x, "tool").as_deref(), Some("1.0.0"));
    assert!(
        !occupied(&sandbox.exposed("tool")),
        "nothing in the default dir"
    );
    sandbox.assert_gone("libnew", "1.0.0");
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&x)));
}

#[test]
fn test_substitute_links_the_replacement_where_the_old_package_was() {
    let registry = Registry::start();
    registry.publish("old", "1.0.0", &[], false);
    registry.publish("new", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_substitute", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "old", "1.0.0");
    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    sandbox.succeeds(&["--yes", "substitute", "old", "new"]);

    assert!(!occupied(&exposed_in(&x, "old")), "the old link must go");
    assert_eq!(version_in(&x, "new").as_deref(), Some("1.0.0"));
    assert!(
        !occupied(&sandbox.exposed("new")),
        "nothing in the default dir"
    );
    assert_eq!(sandbox.link_dir("new"), Some(canonical(&x)));
    assert_eq!(sandbox.roster(), vec!["new"]);
}

#[test]
fn test_a_forced_draft_stays_in_the_recorded_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_draft", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    registry.publish("tool", "2.0.0", &[], false);
    sandbox.succeeds(&["draft", "tool", "--force"]);

    assert_eq!(version_in(&x, "tool").as_deref(), Some("2.0.0"));
    assert!(
        !occupied(&sandbox.exposed("tool")),
        "nothing in the default dir"
    );
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&x)));
}

#[test]
fn test_a_rebuild_moves_the_link_only_with_install_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_rebuild", &registry);
    let x = custom(&sandbox);
    let y = sandbox.dir.join("other-bin");
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    // Without the flag a rebuild stays where the roster says
    sandbox.succeeds(&["build", &manifest, "--force"]);
    assert_eq!(version_in(&x, "tool").as_deref(), Some("1.0.0"));
    assert!(!occupied(&sandbox.exposed("tool")));

    // With it the link moves, and the old one goes
    sandbox.succeeds(&[
        "build",
        &manifest,
        "--force",
        "--install-dir",
        y.to_str().unwrap(),
    ]);
    assert_eq!(version_in(&y, "tool").as_deref(), Some("1.0.0"));
    assert!(!occupied(&exposed_in(&x, "tool")), "the old link must go");
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&y)));
}

#[test]
fn test_a_rebuild_into_the_same_dir_spelled_differently_keeps_its_link() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    registry.publish("tool", "2.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_same", &registry);
    let x = custom(&sandbox);
    let v1 = sandbox.manifest(&registry, "tool", "1.0.0");
    let v2 = sandbox.manifest(&registry, "tool", "2.0.0");
    sandbox.succeeds(&["build", &v1, "--install-dir", x.to_str().unwrap()]);

    // `sub/../custom-bin` is X: comparing the text, the prototype "moved"
    // the link out of X and deleted the one it had just made there.
    std::fs::create_dir_all(sandbox.dir.join("sub")).unwrap();
    let spelled = sandbox.dir.join("sub").join("..").join("custom-bin");
    sandbox.succeeds(&[
        "build",
        &v2,
        "--force",
        "--install-dir",
        spelled.to_str().unwrap(),
    ]);

    assert_eq!(version_in(&x, "tool").as_deref(), Some("2.0.0"));
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&x)));
}

#[test]
fn test_a_relative_install_dir_is_recorded_absolute() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_relative", &registry);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    let work = sandbox.dir.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let out = sandbox
        .command(&["build", &manifest, "--install-dir", "rel-bin"])
        .current_dir(&work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));

    let linked = work.join("rel-bin");
    assert_eq!(version_in(&linked, "tool").as_deref(), Some("1.0.0"));
    assert_eq!(sandbox.link_dir("tool"), Some(canonical(&linked)));

    // Ejected from anywhere else, the recorded directory still means the same
    let out = sandbox
        .command(&["--yes", "eject", "tool"])
        .current_dir(&sandbox.dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!occupied(&exposed_in(&linked, "tool")));
}

#[test]
fn test_a_dry_run_reports_the_directory_a_build_would_use() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_dry_run", &registry);
    let x = custom(&sandbox);
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    // A Cargo project of the same name: its dry run compiles nothing
    let project = sandbox.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let project = project.to_string_lossy().to_string();

    // Nothing on the roster yet: the default directory
    let value = document(&sandbox.run(&["--json", "build", "--dry-run", &manifest]));
    assert_eq!(
        value["install_dir"],
        json!(sandbox.default_dir().to_string_lossy())
    );

    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);

    // Over a row linked in X, both paths report X, where a rebuild stays
    for target in [&manifest, &project] {
        let value = document(&sandbox.run(&["--json", "build", "--dry-run", target]));
        assert_eq!(value["install_dir"], json!(canonical(&x)), "{}", target);
    }
}

/// A system or cargo package is installed by its own tool and never linked,
/// so its dry run reports no link directory, as before link directories were
/// recorded.
#[test]
fn test_a_dry_run_of_a_package_baller_does_not_link_reports_no_dir() {
    let registry = Registry::start();
    let sandbox = Sandbox::new("install_dir_dry_run_unlinked", &registry);
    let mut sources = vec![("crate-tool", "Cargo = { crate_name = \"crate-tool\" }")];
    if cfg!(target_os = "linux") {
        sources.push(("apt-tool", "System = { manager = \"apt\" }"));
    }
    for (name, source) in sources {
        let dir = sandbox.dir.join(format!("manifest-{}", name));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("baller.toml"),
            format!("name = \"{name}\"\nversion = \"1.0.0\"\n\n[source]\n{source}\n"),
        )
        .unwrap();
        let manifest = dir.to_string_lossy().to_string();

        let value = document(&sandbox.run(&["--json", "build", "--dry-run", &manifest]));
        assert_eq!(value["install_dir"], Value::Null, "{}", name);
        let out = sandbox.run(&["build", "--dry-run", &manifest]);
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("Install dir:"),
            "{}",
            name
        );
    }
}

/// A dry run links nothing and a move names its directory, so neither needs
/// the default link directory: with `HOME` unset (on Unix the default comes
/// from it) both dry runs succeed and report `the platform default`, a dry
/// run over a row linked in X still reports X, and `build --force
/// --install-dir Y` still moves the link out of X.
#[cfg(unix)]
#[test]
fn test_dry_runs_and_moves_need_no_default_dir() {
    let registry = Registry::start();
    registry.publish("tool", "1.0.0", &[], false);
    let sandbox = Sandbox::new("install_dir_no_home", &registry);
    let x = custom(&sandbox);
    let y = sandbox.dir.join("other-bin");
    let manifest = sandbox.manifest(&registry, "tool", "1.0.0");
    let project = sandbox.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let project = project.to_string_lossy().to_string();
    let without_home = |args: &[&str]| {
        let mut command = sandbox.command(args);
        command.env_remove("HOME");
        command.output().expect("run the baller binary")
    };

    for target in [&manifest, &project] {
        let out = without_home(&["--json", "build", "--dry-run", target]);
        assert_eq!(
            document(&out)["install_dir"],
            json!("the platform default"),
            "{}",
            target
        );
    }

    sandbox.succeeds(&["build", &manifest, "--install-dir", x.to_str().unwrap()]);
    for target in [&manifest, &project] {
        let out = without_home(&["--json", "build", "--dry-run", target]);
        assert_eq!(
            document(&out)["install_dir"],
            json!(canonical(&x)),
            "{}",
            target
        );
    }

    let out = without_home(&[
        "build",
        &manifest,
        "--force",
        "--install-dir",
        y.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!occupied(&exposed_in(&x, "tool")));
    assert_eq!(version_in(&y, "tool").as_deref(), Some("1.0.0"));
}

/// A `cargo` stand-in that "compiles" a script into `target/release`, so the
/// Cargo-project path runs without a toolchain or a compile.
#[cfg(unix)]
fn fake_cargo(sandbox: &Sandbox, name: &str, version: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = sandbox.dir.join("fake-cargo");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    std::fs::write(
        &cargo,
        format!(
            "#!/bin/sh\nmkdir -p target/release\n\
             printf '#!/bin/sh\\necho {name} {version}\\n' > target/release/{name}\n\
             chmod +x target/release/{name}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[cfg(unix)]
#[test]
fn test_a_cargo_project_built_into_an_install_dir_ejects_from_it() {
    let registry = Registry::start();
    let sandbox = Sandbox::new("install_dir_cargo", &registry);
    let x = custom(&sandbox);
    let y = sandbox.dir.join("other-bin");
    let project = sandbox.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"cargotool\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let path = fake_cargo(&sandbox, "cargotool", "0.1.0");
    let build = |extra: &[&str]| {
        let mut args = vec!["build", project.to_str().unwrap()];
        args.extend_from_slice(extra);
        let out = sandbox.command(&args).env("PATH", &path).output().unwrap();
        assert!(out.status.success(), "{:?}: {}", args, stderr(&out));
    };

    build(&["--install-dir", x.to_str().unwrap()]);

    let binary = project.join("target").join("release").join("cargotool");
    assert_eq!(
        std::fs::read_link(exposed_in(&x, "cargotool")).unwrap(),
        binary
    );
    assert_eq!(sandbox.link_dir("cargotool"), Some(canonical(&x)));
    assert!(!occupied(&sandbox.exposed("cargotool")));

    // Moved by a rebuild: the old link was probed before the compile
    build(&["--force", "--install-dir", y.to_str().unwrap()]);
    assert!(!occupied(&exposed_in(&x, "cargotool")));
    assert_eq!(version_in(&y, "cargotool").as_deref(), Some("0.1.0"));

    sandbox.succeeds(&["--yes", "eject", "cargotool"]);

    assert!(!occupied(&exposed_in(&y, "cargotool")), "the link must go");
    assert!(binary.is_file(), "the project's own build output stays");
    assert_eq!(sandbox.row("cargotool"), None);
}
