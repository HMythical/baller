use colored::Colorize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use crate::commands::draft::{report_blocked, screen_artifact, screen_binary, source_label};
use crate::context::AppContext;
use crate::core::hooks::{run_hook, HookType};
use crate::core::manifest::{parse_github_url, ManifestParser};
use crate::core::package::{Package, PackageSource, Platform};
use crate::core::registry::{ensure_installable, ensure_source_supported, RegistrySource};
use crate::error::error::BallError;
use crate::http::cargo::install_cargo_package;
use crate::http::chocolatey::ChocolateyRegistry;
use crate::http::github::GitHubRegistry;
use crate::http::registry_api::BallerRegistryApi;
use crate::http::system::install_system_package;
use crate::platform::common::{recorded_dir, release_link, same_dir, ExposedLink, PlatformManager};
use crate::security::GateOutcome;
use crate::utils::output::print_json;

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

const MANIFEST_NAMES: [&str; 2] = ["baller.toml", "baller.json"];
const DEFAULT_CARGO_VERSION: &str = "0.0.0";
const CARGO_ERROR_LINES: usize = 12;

pub struct BuildOptions {
    pub dry_run: bool,
    pub no_deps: bool,
    pub install_dir: Option<String>,
    pub force: bool,
    pub source: Option<RegistrySource>,
}

pub fn execute_build(ctx: &AppContext, path: &str, opts: &BuildOptions) -> Result<(), BallError> {
    let quiet = ctx.flags.is_quiet();
    let manifest_path = match resolve_manifest_path(path) {
        Ok(manifest) => manifest,
        Err(err) => match detect_cargo_project(path) {
            Some(project_dir) => return build_cargo_project(ctx, &project_dir, opts),
            None => return Err(err),
        },
    };
    let manifest_str = manifest_path.to_string_lossy().to_string();

    tracing::info!("{} {}...", "Building".green().bold(), manifest_str.cyan(),);

    tracing::debug!("manifest: {}", manifest_path.display());

    let mut pkg = ManifestParser::parse_auto(&manifest_path)?;
    ManifestParser::validate(&pkg)?;

    if let Some(source) = &opts.source {
        tracing::debug!(
            "overriding manifest source with --source {}",
            source.config_name()
        );
        override_source(ctx, &mut pkg, source)?;
    }

    tracing::debug!(
        "parsed {} v{}, effective source {}",
        pkg.name,
        pkg.version,
        source_label(&pkg.source)
    );

    // The effective source — manifest-declared or `--source` — must be able
    // to serve this host. Checked before the dry run too: a plan the host
    // cannot carry out is not a plan worth reporting.
    ensure_installable(&pkg)?;

    if opts.no_deps {
        tracing::debug!("manifest dependencies dropped (--no-deps)");
        pkg.dependencies = None;
    }

    // The registry decides what version actually gets installed —
    // `resolve_download_url` overwrites `pkg.version` with it — so the URL is
    // resolved before Phase A, or the gate would check a version that is never
    // installed. It returns early for system and cargo sources, which is what
    // makes resolving above their dispatch below free on those paths.
    if pkg.download_url.is_none() {
        resolve_download_url(ctx, &mut pkg)?;
    }

    // Referee Phase A. `build` does no dependency resolution — manifest
    // dependencies are only recorded — so the plan is this one package. It
    // runs before the `--force` check so a dry run still previews an
    // installed package, and before the PreInstall hook so a package Referee
    // rejected never gets to run code of its own. The dry run returns before
    // the block check so it *shows* the block instead of failing on it.
    let gate = ctx.referee.gate(&ctx.db, std::slice::from_ref(&pkg))?;
    gate.report(quiet);

    if opts.dry_run {
        return report_plan(ctx, &pkg, &manifest_str, opts, &gate);
    }

    if let Some(blocked) = gate.block_error() {
        return Err(blocked);
    }

    if !opts.force && ctx.db.package_exists(&pkg.name)? {
        return Err(BallError::InvalidConfig(format!(
            "'{}' is already on the roster — pass --force to build over it",
            pkg.name
        )));
    }

    if let PackageSource::System { manager } = &pkg.source {
        ensure_system_source_supported(ctx.registry.system_manager_name(), manager, &pkg.name)?;
    }

    run_hook(
        &HookType::PreInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    if let PackageSource::System { manager } = &pkg.source {
        return build_system_package(ctx, &pkg, manager, &manifest_str);
    }

    if let PackageSource::Cargo { crate_name } = &pkg.source {
        return build_cargo_package(ctx, &pkg, crate_name, &manifest_str);
    }

    // Where to link, and what a `--force` build replaces there — probed
    // before the new release is extracted over the recorded binary.
    let link_dir = resolve_link_dir(ctx, &pkg.name, opts)?;
    let previous = previous_link(ctx, &pkg.name)?;

    tracing::debug!(
        "fetching {} into cache {}",
        pkg.download_url
            .as_deref()
            .unwrap_or("<resolved by source>"),
        ctx.config.cache_dir.display()
    );

    let downloaded = ctx.downloader.download_and_extract(&pkg, !quiet)?;

    tracing::debug!(
        "extracted to {} (binary: {})",
        downloaded.extract_dir.display(),
        downloaded
            .binary_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "none found".to_string())
    );

    // Referee Phase B, before anything is linked. A block purges the
    // extracted tree and the cached archive, as in draft/update/substitute.
    screen_artifact(ctx, &pkg, &downloaded)?;

    let install_path = downloaded.extract_dir.to_string_lossy().to_string();

    // Nothing executable came out of the archive, so there is nothing to link
    // and nothing worth recording — fail instead of reporting a built package.
    let binary_path = match downloaded.binary_path.as_ref() {
        Some(path) => path.clone(),
        None => return Err(ctx.downloader.no_binary_error(&pkg, &downloaded)),
    };
    let bin_path_str = Some(binary_path.to_string_lossy().to_string());

    ActiveManager::create_symlink_in(&link_dir, &binary_path, &pkg.name)?;
    announce_link(opts, &binary_path);
    let link_dir = recorded_dir(&link_dir)?;

    ctx.db.insert_package(
        &pkg,
        &install_path,
        bin_path_str.as_deref(),
        Some(&link_dir),
        Some(&manifest_str),
        true,
    )?;
    release_moved_link(&pkg.name, previous, &link_dir);

    let bin_path_ref = bin_path_str.as_deref().unwrap_or("");
    let post_env = [
        ("BALLER_INSTALL_PATH", install_path.as_str()),
        ("BALLER_BIN_PATH", bin_path_ref),
    ];
    run_hook(
        &HookType::PostInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &post_env,
    )?;

    announce_dependencies(&pkg);

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "manifest": manifest_str,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "install_path": install_path,
            "bin_path": bin_path_str,
            "status": "built",
            "referee": gate.to_json(),
        }));
    }

    println!(
        "{} {} v{} built!",
        "Done".green().bold(),
        pkg.name.cyan(),
        pkg.version.yellow()
    );

    Ok(())
}

/// Resolve a build target to a manifest file.
///
/// A directory resolves `baller.toml` then `baller.json`; a file is taken as-is.
fn resolve_manifest_path(path: &str) -> Result<PathBuf, BallError> {
    let candidate = Path::new(path);

    if candidate.is_dir() {
        for name in MANIFEST_NAMES {
            let manifest = candidate.join(name);
            if manifest.is_file() {
                return Ok(manifest);
            }
        }

        return Err(BallError::InvalidConfig(format!(
            "no baller.toml or baller.json found in '{}'",
            candidate.display()
        )));
    }

    if candidate.is_file() {
        return Ok(candidate.to_path_buf());
    }

    Err(BallError::InvalidConfig(format!(
        "manifest not found: {}",
        candidate.display()
    )))
}

/// `--source`: replace the manifest's source, discarding a `download_url` that
/// belonged to the old one so the new source is actually consulted.
fn override_source(
    ctx: &AppContext,
    pkg: &mut Package,
    source: &RegistrySource,
) -> Result<(), BallError> {
    let replacement = match source {
        RegistrySource::GitHub => {
            let repo_url = pkg.repository.as_deref().ok_or_else(|| {
                BallError::InvalidConfig(
                    "--source github needs a github.com 'repository' URL in the manifest"
                        .to_string(),
                )
            })?;
            let (owner, repo) = parse_github_url(repo_url).ok_or_else(|| {
                BallError::InvalidConfig(format!(
                    "--source github could not read owner/repo from '{}'",
                    repo_url
                ))
            })?;
            PackageSource::GitHub { owner, repo }
        }
        RegistrySource::Chocolatey => {
            ensure_source_supported(source, &pkg.name, Platform::host())?;
            PackageSource::Chocolatey {
                feed_url: ctx.config.registry.chocolatey_feed_url.clone(),
            }
        }
        RegistrySource::BallerRegistry => PackageSource::BallerRegistry {
            url: ctx.config.registry.baller_registry_url.clone(),
        },
        RegistrySource::System => {
            let manager = ctx.registry.system_manager_name().ok_or_else(|| {
                BallError::UnsupportedOs(
                    "--source system needs a native package manager, which only Linux hosts have"
                        .to_string(),
                )
            })?;
            PackageSource::System {
                manager: manager.to_string(),
            }
        }
        RegistrySource::Cargo => {
            ctx.registry.cargo_manager_name().ok_or_else(|| {
                BallError::PackageManagerError(
                    "--source cargo needs a cargo toolchain on PATH".to_string(),
                )
            })?;
            PackageSource::Cargo {
                crate_name: pkg.name.clone(),
            }
        }
    };

    pkg.source = replacement;
    pkg.download_url = None;
    Ok(())
}

/// `--dry-run`: report the manifest as parsed, touching nothing
fn report_plan(
    ctx: &AppContext,
    pkg: &Package,
    manifest_path: &str,
    opts: &BuildOptions,
    gate: &GateOutcome,
) -> Result<(), BallError> {
    let already_installed = ctx.db.package_exists(&pkg.name).unwrap_or(false);
    let deps = pkg.dependencies.clone().unwrap_or_default();
    // A system or cargo package is installed by its own tool and never
    // linked, so there is no directory to report.
    let install_dir = match &pkg.source {
        PackageSource::System { .. } | PackageSource::Cargo { .. } => None,
        _ => Some(planned_link_dir(ctx, &pkg.name, opts)?),
    };

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "manifest": manifest_path,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "download_url": pkg.download_url,
            "dependencies": deps,
            "install_dir": install_dir,
            "already_installed": already_installed,
            "dry_run": true,
            "referee": gate.to_json(),
        }));
    }

    println!(
        "{} {} v{} from {}",
        "Dry run".yellow().bold(),
        pkg.name.cyan(),
        pkg.version.yellow(),
        source_label(&pkg.source).cyan()
    );
    println!("  {} {}", "Manifest:".yellow(), manifest_path);
    match &pkg.download_url {
        Some(url) => println!("  {} {}", "Download:".yellow(), url),
        None => println!(
            "  {} resolved from the source at build time",
            "Download:".yellow()
        ),
    }
    if let Some(hash) = &pkg.sha256 {
        println!("  {} {}", "Checksum:".yellow(), hash);
    }
    if let Some(install_dir) = &install_dir {
        println!("  {} {}", "Install dir:".yellow(), install_dir);
    }
    if deps.is_empty() {
        println!("  {} none", "Dependencies:".yellow());
    } else {
        println!("  {} {}", "Dependencies:".yellow(), deps.join(", "));
    }
    if already_installed {
        println!(
            "  {} already on the roster — needs {}",
            "Note:".yellow(),
            "--force".cyan()
        );
    }

    report_blocked(ctx, gate);

    println!("{} nothing was installed", "Note".yellow());
    Ok(())
}

/// Pre-flight: a system source is only buildable when the host has a native
/// package manager. Gated before any lifecycle hook so a guaranteed-failing
/// build never runs user scripts (#66).
///
/// This is the *capability* probe (a Linux host with no apt/dnf/pacman); the
/// *platform* check is [`ensure_installable`], which runs first.
fn ensure_system_source_supported(
    host_manager: Option<&'static str>,
    requested_manager: &str,
    origin: &str,
) -> Result<(), BallError> {
    if host_manager.is_none() {
        return Err(BallError::UnsupportedOs(format!(
            "'{origin}' needs the {requested_manager} system package manager, which is only available on Linux hosts"
        )));
    }
    Ok(())
}

/// Install a manifest that names a system package via the native manager
fn build_system_package(
    ctx: &AppContext,
    pkg: &Package,
    manager: &str,
    manifest_path: &str,
) -> Result<(), BallError> {
    tracing::info!("{} installing via {}...", "System".green(), manager.cyan(),);
    install_system_package(manager, &pkg.name)?;

    ctx.db
        .insert_package(pkg, "", None, None, Some(manifest_path), true)?;

    run_hook(
        &HookType::PostInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    announce_dependencies(pkg);

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "manifest": manifest_path,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "status": "installed",
        }));
    }

    println!(
        "{} {} v{} installed via {}!",
        "Done".green().bold(),
        pkg.name.cyan(),
        pkg.version.yellow(),
        manager.cyan()
    );

    Ok(())
}

/// Install a manifest that names a crate via `cargo install`
fn build_cargo_package(
    ctx: &AppContext,
    pkg: &Package,
    crate_name: &str,
    manifest_path: &str,
) -> Result<(), BallError> {
    tracing::info!(
        "{} installing {} via cargo...",
        "Cargo".green(),
        crate_name.cyan()
    );
    install_cargo_package(crate_name)?;

    ctx.db
        .insert_package(pkg, "", None, None, Some(manifest_path), true)?;

    run_hook(
        &HookType::PostInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    announce_dependencies(pkg);

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "manifest": manifest_path,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "status": "installed",
        }));
    }

    println!(
        "{} {} v{} installed via {}!",
        "Done".green().bold(),
        pkg.name.cyan(),
        pkg.version.yellow(),
        "cargo".cyan()
    );

    Ok(())
}

/// A build target that is a directory holding a Cargo project
fn detect_cargo_project(path: &str) -> Option<PathBuf> {
    let candidate = Path::new(path);

    if candidate.is_dir() && candidate.join("Cargo.toml").is_file() {
        return Some(candidate.to_path_buf());
    }

    None
}

#[derive(Debug)]
struct CargoMeta {
    name: String,
    version: String,
    bin: String,
}

/// Read the crate name, version and binary name out of `<dir>/Cargo.toml`
fn read_cargo_meta(dir: &Path) -> Result<CargoMeta, BallError> {
    let manifest = dir.join("Cargo.toml");
    let content = std::fs::read_to_string(&manifest).map_err(|e| {
        BallError::InvalidConfig(format!("failed to read {}: {}", manifest.display(), e))
    })?;

    let raw: toml::Value = toml::from_str(&content).map_err(|e| {
        BallError::InvalidConfig(format!("Failed to parse {}: {}", manifest.display(), e))
    })?;

    let package = raw.get("package");

    let name = package
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .ok_or_else(|| {
            BallError::InvalidConfig(format!(
                "{} has no [package] name — workspace roots are not supported",
                manifest.display()
            ))
        })?
        .to_string();

    let version = package
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_CARGO_VERSION)
        .to_string();

    let bin = raw
        .get("bin")
        .and_then(|b| b.as_array())
        .and_then(|bins| bins.first())
        .and_then(|first| first.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or(&name)
        .to_string();

    Ok(CargoMeta { name, version, bin })
}

/// The file names cargo may have written for `bin_name`, in preference order
fn cargo_binary_names(bin_name: &str) -> Vec<String> {
    let mut names = Vec::new();

    for base in [bin_name.to_string(), bin_name.replace('-', "_")] {
        let candidate = if cfg!(target_os = "windows") {
            format!("{}.exe", base)
        } else {
            base
        };

        if !names.contains(&candidate) {
            names.push(candidate);
        }
    }

    names
}

/// Release-directory entries that could be the program itself
fn is_executable_artifact(path: &Path) -> bool {
    let extension = path.extension().and_then(|ext| ext.to_str());

    if cfg!(target_os = "windows") {
        extension == Some("exe")
    } else {
        extension.is_none()
    }
}

/// Find the artifact cargo built for `bin_name` inside a `target/release` directory
fn locate_cargo_binary(release_dir: &Path, bin_name: &str) -> Option<PathBuf> {
    for name in cargo_binary_names(bin_name) {
        let candidate = release_dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let wanted = bin_name.replace('-', "_").to_lowercase();

    for entry in std::fs::read_dir(release_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() || !is_executable_artifact(&path) {
            continue;
        }

        let stem = match path.file_stem() {
            Some(stem) => stem.to_string_lossy().replace('-', "_").to_lowercase(),
            None => continue,
        };

        if stem == wanted {
            return Some(path);
        }
    }

    None
}

/// Trim cargo's stderr down to the tail that explains the failure
fn cargo_error_snippet(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();

    if lines.is_empty() {
        return "no output".to_string();
    }

    lines[lines.len().saturating_sub(CARGO_ERROR_LINES)..].join("\n")
}

/// Compile a crate in release mode
fn compile_cargo_project(dir: &Path) -> Result<(), BallError> {
    let output = Command::new("cargo")
        .args(["build", "--release"])
        .current_dir(dir)
        .output()
        .map_err(|e| BallError::PackageManagerError(format!("failed to run cargo: {}", e)))?;

    if !output.status.success() {
        return Err(BallError::PackageManagerError(format!(
            "cargo build --release failed in '{}':\n{}",
            dir.display(),
            cargo_error_snippet(&String::from_utf8_lossy(&output.stderr))
        )));
    }

    Ok(())
}

/// The directory a build links its binary into — for both build paths and
/// both dry runs, so a dry run reports the directory a build would use.
///
/// `--install-dir`, made absolute against the current directory so the
/// recorded directory still means the same place from anywhere else (#51);
/// else the directory the package is already linked in, so a rebuild stays
/// put (only `--install-dir` moves a link); else the default link directory.
fn resolve_link_dir(
    ctx: &AppContext,
    name: &str,
    opts: &BuildOptions,
) -> Result<PathBuf, BallError> {
    match chosen_link_dir(ctx, name, opts)? {
        Some(dir) => Ok(dir),
        None => ctx.default_link_dir(),
    }
}

/// The part of [`resolve_link_dir`] that needs no default directory:
/// `--install-dir`, else the directory the package's row records. `None`
/// means the default — no `--install-dir`, and no row, a row with no binary,
/// or a legacy row recorded before link directories were.
fn chosen_link_dir(
    ctx: &AppContext,
    name: &str,
    opts: &BuildOptions,
) -> Result<Option<PathBuf>, BallError> {
    if let Some(dir) = &opts.install_dir {
        return std::path::absolute(dir).map(Some).map_err(|e| {
            BallError::InvalidConfig(format!("invalid --install-dir '{}': {}", dir, e))
        });
    }

    match ctx.db.get_package(name) {
        Ok(row) if row.bin_path.as_deref().is_some_and(|bin| !bin.is_empty()) => {
            Ok(row.link_dir.map(PathBuf::from))
        }
        Ok(_) | Err(BallError::PackageNotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The link directory a dry run reports. A dry run links nothing, so a
/// default directory it cannot resolve (`HOME` unset) does not fail it.
fn planned_link_dir(
    ctx: &AppContext,
    name: &str,
    opts: &BuildOptions,
) -> Result<String, BallError> {
    let dir = match chosen_link_dir(ctx, name, opts)? {
        Some(dir) => dir,
        None => match ctx.default_link_dir() {
            Ok(dir) => dir,
            Err(_) => return Ok("the platform default".to_string()),
        },
    };
    Ok(dir.to_string_lossy().to_string())
}

/// The link a `--force` build may leave behind in another directory.
struct PreviousLink {
    /// The directory the roster recorded it in
    dir: PathBuf,
    link: ExposedLink,
    /// The entry as it was when probed, to tell whether it changed since
    seen: Option<EntryStamp>,
}

/// Enough of an entry's metadata to tell that it was replaced.
#[derive(Debug, PartialEq)]
struct EntryStamp {
    symlink: bool,
    len: u64,
    modified: Option<SystemTime>,
}

fn entry_stamp(path: &Path) -> Option<EntryStamp> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(EntryStamp {
        symlink: metadata.file_type().is_symlink(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// What the package's existing row has linked, probed before the build
/// replaces anything: on Windows the probe compares the copy's bytes with
/// the recorded binary, which a Cargo project's rebuild overwrites in place.
fn previous_link(ctx: &AppContext, name: &str) -> Result<Option<PreviousLink>, BallError> {
    let row = match ctx.db.get_package(name) {
        Ok(row) => row,
        Err(BallError::PackageNotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    // The default directory is where a legacy row is linked, and the one
    // Windows trusts outright. Without one (`HOME` unset) a recorded
    // directory is still probed, trusting nothing — an empty path never
    // resolves — and a legacy row's link cannot be found, so it is left.
    let default_dir = match ctx.default_link_dir() {
        Ok(dir) => dir,
        Err(_) if row.link_dir.is_some() => PathBuf::new(),
        Err(e) => {
            tracing::debug!("not looking for {}'s previous link: {}", name, e);
            return Ok(None);
        }
    };
    let Some(dir) = row.linked_dir(&default_dir) else {
        return Ok(None);
    };
    let link = row.exposed_link(&default_dir);
    let seen = match &link {
        ExposedLink::Owned(path) => entry_stamp(path),
        _ => None,
    };
    Ok(Some(PreviousLink { dir, link, seen }))
}

/// After a build linked into `new_dir` and recorded it, drop the link the
/// previous row had in another directory — if baller made it.
///
/// Directories are compared canonically: `sub/../bin` and `bin` are the same
/// place, and there the new link has just replaced the old one. Elsewhere
/// the old path is looked at again and released only if it still holds the
/// entry the probe judged baller's, unchanged, so a link this build made is
/// never removed whatever path led to it. The build has already succeeded,
/// so a link that cannot be removed is a warning.
fn release_moved_link(name: &str, previous: Option<PreviousLink>, new_dir: &Path) {
    let Some(previous) = previous else {
        return;
    };
    if same_dir(&previous.dir, new_dir) {
        return;
    }

    let link = match previous.link {
        ExposedLink::Owned(path) => match entry_stamp(&path) {
            None => ExposedLink::Absent,
            now if now == previous.seen => ExposedLink::Owned(path),
            _ => ExposedLink::Foreign(path),
        },
        other => other,
    };
    if let Err(e) = release_link(name, &link) {
        tracing::warn!("could not remove the old link for {}: {}", name, e);
    }
}

/// The existing "Linked" progress line: the directory when `--install-dir`
/// named one, the binary otherwise.
fn announce_link(opts: &BuildOptions, binary_path: &Path) {
    match &opts.install_dir {
        Some(dir) => tracing::info!("{} linked into {}", "Linked".green(), dir.cyan(),),
        None => tracing::info!(
            "{} symlinked to {}",
            "Linked".green(),
            binary_path.display().to_string().cyan(),
        ),
    }
}

/// `--dry-run` for a Cargo project: report the compile plan, touching nothing
fn report_cargo_plan(
    ctx: &AppContext,
    pkg: &Package,
    meta: &CargoMeta,
    dir: &Path,
    release_dir: &Path,
    opts: &BuildOptions,
    gate: &GateOutcome,
) -> Result<(), BallError> {
    let already_installed = ctx.db.package_exists(&pkg.name).unwrap_or(false);
    let project_dir = dir.to_string_lossy().to_string();
    let install_dir = planned_link_dir(ctx, &pkg.name, opts)?;
    let expected_binary = locate_cargo_binary(release_dir, &meta.bin)
        .unwrap_or_else(|| release_dir.join(&cargo_binary_names(&meta.bin)[0]))
        .to_string_lossy()
        .to_string();

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "project": project_dir,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "bin_path": expected_binary,
            "install_dir": install_dir,
            "already_installed": already_installed,
            "dry_run": true,
            "referee": gate.to_json(),
        }));
    }

    println!(
        "{} {} v{} from {}",
        "Dry run".yellow().bold(),
        pkg.name.cyan(),
        pkg.version.yellow(),
        "cargo build --release".cyan()
    );
    println!("  {} {}", "Project:".yellow(), project_dir);
    println!("  {} {}", "Binary:".yellow(), expected_binary);
    println!("  {} {}", "Install dir:".yellow(), install_dir);
    println!(
        "  {} resolved by cargo while compiling",
        "Dependencies:".yellow()
    );
    if already_installed {
        println!(
            "  {} already on the roster — needs {}",
            "Note:".yellow(),
            "--force".cyan()
        );
    }

    report_blocked(ctx, gate);

    println!("{} nothing was compiled", "Note".yellow());
    Ok(())
}

/// Compile a Cargo project from source and install the binary it produces
fn build_cargo_project(ctx: &AppContext, dir: &Path, opts: &BuildOptions) -> Result<(), BallError> {
    if opts.source.is_some() {
        return Err(BallError::InvalidConfig(
            "--source does not apply to a Cargo project — its sources are compiled from disk"
                .to_string(),
        ));
    }

    if opts.no_deps {
        return Err(BallError::InvalidConfig(
            "--no-deps does not apply to a Cargo project — cargo resolves its own dependencies"
                .to_string(),
        ));
    }

    let project_dir = dir.to_string_lossy().to_string();
    let manifest_str = dir.join("Cargo.toml").to_string_lossy().to_string();

    tracing::info!("{} {}...", "Building".green().bold(), manifest_str.cyan(),);

    let meta = read_cargo_meta(dir)?;
    let release_dir = dir.join("target").join("release");

    let mut pkg = Package::new(&meta.name, &meta.version);
    pkg.source = PackageSource::Cargo {
        crate_name: meta.name.clone(),
    };

    // Referee Phase A, before any compile time is spent: the crate's
    // crates.io identity is checked as one package (cargo resolves the
    // dependencies itself). An unpublished crate simply has no advisories.
    // Same order as the manifest path: report, dry run, then the block.
    let gate = ctx.referee.gate(&ctx.db, std::slice::from_ref(&pkg))?;
    gate.report(ctx.flags.is_quiet());

    if opts.dry_run {
        return report_cargo_plan(ctx, &pkg, &meta, dir, &release_dir, opts, &gate);
    }

    if let Some(blocked) = gate.block_error() {
        return Err(blocked);
    }

    if !opts.force && ctx.db.package_exists(&pkg.name)? {
        return Err(BallError::InvalidConfig(format!(
            "'{}' is already on the roster — pass --force to build over it",
            pkg.name
        )));
    }

    run_hook(
        &HookType::PreInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    // Where to link, and what a `--force` build replaces there — probed
    // before the compile overwrites the recorded binary.
    let link_dir = resolve_link_dir(ctx, &pkg.name, opts)?;
    let previous = previous_link(ctx, &pkg.name)?;

    tracing::info!("{} cargo build --release...", "Compiling".green(),);
    compile_cargo_project(dir)?;

    let binary_path = locate_cargo_binary(&release_dir, &meta.bin).ok_or_else(|| {
        BallError::PackageManagerError(format!(
            "cargo build --release left no '{}' binary in {}",
            meta.bin,
            release_dir.display()
        ))
    })?;

    // Referee Phase B over the one binary about to be linked — never the
    // `target/release` tree; see `Referee::screen_binary` for why. A block
    // leaves the binary where cargo put it: it is the user's build output.
    screen_binary(ctx, &pkg, &binary_path)?;

    ActiveManager::create_symlink_in(&link_dir, &binary_path, &pkg.name)?;
    announce_link(opts, &binary_path);
    let link_dir = recorded_dir(&link_dir)?;

    let bin_path_str = binary_path.to_string_lossy().to_string();

    ctx.db.insert_package(
        &pkg,
        "",
        Some(&bin_path_str),
        Some(&link_dir),
        Some(&manifest_str),
        true,
    )?;
    release_moved_link(&pkg.name, previous, &link_dir);

    let post_env = [
        ("BALLER_INSTALL_PATH", project_dir.as_str()),
        ("BALLER_BIN_PATH", bin_path_str.as_str()),
    ];
    run_hook(
        &HookType::PostInstall,
        &pkg.name,
        &pkg.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &post_env,
    )?;

    if ctx.flags.json {
        return print_json(&json!({
            "command": "build",
            "project": project_dir,
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "bin_path": bin_path_str,
            "status": "built",
            "referee": gate.to_json(),
        }));
    }

    println!(
        "{} {} v{} built!",
        "Done".green().bold(),
        pkg.name.cyan(),
        pkg.version.yellow()
    );

    Ok(())
}

/// Fill in a missing `download_url` from the manifest's declared source
fn resolve_download_url(ctx: &AppContext, pkg: &mut Package) -> Result<(), BallError> {
    let resolved = match &pkg.source {
        PackageSource::GitHub { owner, repo } => {
            if owner.is_empty() || repo.is_empty() {
                return Err(BallError::InvalidConfig(format!(
                    "'{}' has no download_url and an incomplete github source",
                    pkg.name
                )));
            }

            tracing::info!(
                "{} latest release of {}...",
                "Scouting".green(),
                format!("{}/{}", owner, repo).cyan()
            );
            GitHubRegistry::new(ctx.http_client.clone(), None)
                .fetch_package(&format!("{}/{}", owner, repo))?
        }
        PackageSource::Chocolatey { feed_url } => {
            tracing::info!(
                "{} {} on Chocolatey...",
                "Scouting".green(),
                pkg.name.cyan()
            );
            let registry =
                ChocolateyRegistry::with_feed_url(ctx.http_client.clone(), feed_url.clone());
            registry.fetch_package(&pkg.name)?
        }
        PackageSource::BallerRegistry { url } => {
            tracing::info!(
                "{} {} in the Baller registry...",
                "Scouting".green(),
                pkg.name.cyan()
            );
            BallerRegistryApi::new(ctx.http_client.clone(), url.clone()).fetch_package(&pkg.name)?
        }
        PackageSource::System { .. } | PackageSource::Cargo { .. } => return Ok(()),
    };

    let download_url = resolved.download_url.ok_or_else(|| {
        BallError::NetworkError(format!(
            "no download URL found for '{}' — add 'download_url' to the manifest",
            pkg.name
        ))
    })?;

    if !resolved.version.is_empty() && resolved.version != pkg.version {
        tracing::info!(
            "{} {} -> {}",
            "Version".green(),
            pkg.version.yellow(),
            resolved.version.yellow()
        );
        pkg.version = resolved.version;
    }

    tracing::debug!("resolved download url for {}: {}", pkg.name, download_url);

    pkg.download_url = Some(download_url);

    if pkg.sha256.is_none() {
        pkg.sha256 = resolved.sha256;
        if pkg.hash_algorithm.is_none() {
            pkg.hash_algorithm = resolved.hash_algorithm;
        }
    }

    Ok(())
}

/// Manifest dependencies are recorded in the DB but not drafted by `build`
fn announce_dependencies(pkg: &Package) {
    if let Some(deps) = &pkg.dependencies {
        if !deps.is_empty() {
            tracing::info!(
                "{} {} declared dependencies recorded — draft them separately",
                "Bench".yellow(),
                deps.len().to_string().cyan()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_source_rejected_without_host_manager() {
        let err = ensure_system_source_supported(None, "apt", "vim").unwrap_err();
        assert!(matches!(err, BallError::UnsupportedOs(_)));
    }

    #[test]
    fn system_source_accepted_with_host_manager() {
        assert!(ensure_system_source_supported(Some("apt"), "apt", "vim").is_ok());
    }

    #[test]
    fn guard_accepts_registry_manager_name_type() {
        // Signature drift guard: must accept Registry::system_manager_name()'s return type
        let _: fn(&crate::core::registry::RegistryClient) -> Option<&'static str> =
            crate::core::registry::RegistryClient::system_manager_name;
        let _: fn(Option<&'static str>, &str, &str) -> Result<(), BallError> =
            ensure_system_source_supported;
    }

    fn test_dir(tag: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("baller_test_build_{}_{}", tag, nanos));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_resolve_manifest_path_prefers_toml_in_dir() {
        let dir = test_dir("toml_first");
        std::fs::write(dir.join("baller.toml"), "name = \"a\"\nversion = \"1.0.0\"").unwrap();
        std::fs::write(dir.join("baller.json"), "{}").unwrap();

        let resolved = resolve_manifest_path(dir.to_str().unwrap()).unwrap();
        assert_eq!(resolved, dir.join("baller.toml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_manifest_path_falls_back_to_json_in_dir() {
        let dir = test_dir("json_fallback");
        std::fs::write(dir.join("baller.json"), "{}").unwrap();

        let resolved = resolve_manifest_path(dir.to_str().unwrap()).unwrap();
        assert_eq!(resolved, dir.join("baller.json"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_manifest_path_dir_without_manifest() {
        let dir = test_dir("empty_dir");

        let result = resolve_manifest_path(dir.to_str().unwrap());
        assert!(result.is_err());
        match result.unwrap_err() {
            BallError::InvalidConfig(msg) => assert!(msg.contains("no baller.toml or baller.json")),
            other => panic!("expected InvalidConfig, got {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_manifest_path_accepts_file() {
        let dir = test_dir("direct_file");
        let manifest = dir.join("custom.toml");
        std::fs::write(&manifest, "name = \"a\"\nversion = \"1.0.0\"").unwrap();

        let resolved = resolve_manifest_path(manifest.to_str().unwrap()).unwrap();
        assert_eq!(resolved, manifest);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_manifest_path_missing() {
        let result = resolve_manifest_path("/nonexistent/baller.toml");
        assert!(result.is_err());
        match result.unwrap_err() {
            BallError::InvalidConfig(msg) => assert!(msg.contains("manifest not found")),
            other => panic!("expected InvalidConfig, got {:?}", other),
        }
    }

    #[test]
    fn test_no_deps_clears_manifest_dependencies() {
        let mut pkg = Package::new("pkg", "1.0.0");
        pkg.dependencies = Some(vec!["dep".to_string()]);

        let opts = BuildOptions {
            dry_run: false,
            no_deps: true,
            install_dir: None,
            force: false,
            source: None,
        };

        if opts.no_deps {
            pkg.dependencies = None;
        }

        assert!(pkg.dependencies.is_none());
    }

    #[test]
    fn test_detect_cargo_project_finds_manifest() {
        let dir = test_dir("cargo_detect");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"tool\"").unwrap();

        assert_eq!(
            detect_cargo_project(dir.to_str().unwrap()),
            Some(dir.clone())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_detect_cargo_project_ignores_plain_dir_and_files() {
        let dir = test_dir("cargo_detect_none");
        let manifest = dir.join("Cargo.toml");
        std::fs::write(&manifest, "[package]\nname = \"tool\"").unwrap();

        let empty = test_dir("cargo_detect_empty");

        assert!(detect_cargo_project(empty.to_str().unwrap()).is_none());
        assert!(detect_cargo_project(manifest.to_str().unwrap()).is_none());
        assert!(detect_cargo_project("/nonexistent/project").is_none());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn test_read_cargo_meta_reads_name_version_and_bin() {
        let dir = test_dir("cargo_meta");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"my-tool\"\nversion = \"1.2.3\"\n\n[[bin]]\nname = \"mt\"\npath = \"src/main.rs\"\n",
        )
        .unwrap();

        let meta = read_cargo_meta(&dir).unwrap();
        assert_eq!(meta.name, "my-tool");
        assert_eq!(meta.version, "1.2.3");
        assert_eq!(meta.bin, "mt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_cargo_meta_defaults_version_and_bin() {
        let dir = test_dir("cargo_meta_defaults");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"my-tool\"\n").unwrap();

        let meta = read_cargo_meta(&dir).unwrap();
        assert_eq!(meta.version, DEFAULT_CARGO_VERSION);
        assert_eq!(meta.bin, "my-tool");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_cargo_meta_requires_a_package_name() {
        let dir = test_dir("cargo_meta_workspace");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();

        match read_cargo_meta(&dir).unwrap_err() {
            BallError::InvalidConfig(msg) => assert!(msg.contains("no [package] name")),
            other => panic!("expected InvalidConfig, got {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cargo_binary_names_dedupe_and_platform_suffix() {
        let hyphenated = cargo_binary_names("my-tool");
        assert_eq!(hyphenated.len(), 2);

        let plain = cargo_binary_names("tool");
        assert_eq!(plain.len(), 1);

        if cfg!(target_os = "windows") {
            assert_eq!(hyphenated, vec!["my-tool.exe", "my_tool.exe"]);
            assert_eq!(plain, vec!["tool.exe"]);
        } else {
            assert_eq!(hyphenated, vec!["my-tool", "my_tool"]);
            assert_eq!(plain, vec!["tool"]);
        }
    }

    #[test]
    fn test_locate_cargo_binary_prefers_the_exact_name() {
        let dir = test_dir("cargo_locate_exact");
        let names = cargo_binary_names("my-tool");
        std::fs::write(dir.join(&names[0]), "binary").unwrap();
        std::fs::write(dir.join(&names[1]), "binary").unwrap();

        assert_eq!(
            locate_cargo_binary(&dir, "my-tool"),
            Some(dir.join(&names[0]))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_locate_cargo_binary_falls_back_to_underscores() {
        let dir = test_dir("cargo_locate_underscore");
        let names = cargo_binary_names("my-tool");
        std::fs::write(dir.join(&names[1]), "binary").unwrap();

        assert_eq!(
            locate_cargo_binary(&dir, "my-tool"),
            Some(dir.join(&names[1]))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_locate_cargo_binary_scans_for_a_case_insensitive_match() {
        let dir = test_dir("cargo_locate_scan");
        let scanned = &cargo_binary_names("My-Tool")[1];
        std::fs::write(dir.join(scanned), "binary").unwrap();
        std::fs::write(dir.join("my_tool.d"), "deps").unwrap();

        let found =
            locate_cargo_binary(&dir, "my-tool").expect("case-insensitive match should be found");
        assert!(found.is_file());
        assert_eq!(
            found.file_name().unwrap().to_string_lossy().to_lowercase(),
            scanned.to_lowercase()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_locate_cargo_binary_missing_release_dir() {
        assert!(locate_cargo_binary(Path::new("/nonexistent/release"), "tool").is_none());
    }

    #[test]
    fn test_cargo_error_snippet_keeps_the_tail() {
        let stderr = (1..=20)
            .map(|n| format!("line {}", n))
            .collect::<Vec<_>>()
            .join("\n\n");

        let snippet = cargo_error_snippet(&stderr);
        let lines: Vec<&str> = snippet.lines().collect();
        assert_eq!(lines.len(), CARGO_ERROR_LINES);
        assert_eq!(lines[CARGO_ERROR_LINES - 1], "line 20");

        assert_eq!(cargo_error_snippet("   \n\n"), "no output");
    }

    /// The text of one function in this file, from its signature to the next
    /// top-level item.
    fn function_body(name: &str) -> &'static str {
        let source = include_str!("build.rs");
        let start = source
            .find(&format!("fn {}(", name))
            .unwrap_or_else(|| panic!("fn {} not found", name));
        let rest = &source[start..];
        let end = rest[1..].find("\nfn ").map(|i| i + 1).unwrap_or(rest.len());
        &rest[..end]
    }

    fn position(body: &str, needle: &str) -> usize {
        body.find(needle)
            .unwrap_or_else(|| panic!("`{}` not found", needle))
    }

    // `execute_build` needs a live registry, so the Phase A/B ordering is
    // pinned on the source itself. Each of these orders is load-bearing: see
    // the comments at the call sites.
    #[test]
    fn test_manifest_build_gates_after_url_resolution_and_before_the_hook() {
        let body = function_body("execute_build");
        let resolve = position(body, "resolve_download_url(ctx, &mut pkg)");
        let gate = position(body, "ctx.referee.gate(");
        let dry_run = position(body, "return report_plan(");
        let block = position(body, "gate.block_error()");
        let force = position(body, "pass --force to build over it");
        let hook = position(body, "HookType::PreInstall");
        let system = position(body, "return build_system_package(");
        let extract = position(body, "download_and_extract(");
        let scan = position(body, "screen_artifact(ctx, &pkg, &downloaded)");
        let link = position(body, "create_symlink");

        assert!(resolve < gate, "the gate must see the resolved version");
        assert!(gate < dry_run && dry_run < block, "dry run shows the block");
        assert!(block < force && block < hook, "the gate precedes the hook");
        assert!(hook < system, "system/cargo dispatch stays after the gate");
        assert!(extract < scan && scan < link, "phase B precedes linking");
        assert_eq!(body.matches("resolve_download_url(").count(), 1);
    }

    #[test]
    fn test_cargo_project_gates_before_compiling_and_scans_before_linking() {
        let body = function_body("build_cargo_project");
        let gate = position(body, "ctx.referee.gate(");
        let dry_run = position(body, "return report_cargo_plan(");
        let block = position(body, "gate.block_error()");
        let hook = position(body, "HookType::PreInstall");
        let compile = position(body, "compile_cargo_project(dir)");
        let locate = position(body, "locate_cargo_binary(&release_dir");
        let scan = position(body, "screen_binary(ctx, &pkg, &binary_path)");
        let link = position(body, "create_symlink");

        assert!(gate < dry_run && dry_run < block && block < hook);
        assert!(hook < compile);
        assert!(locate < scan && scan < link);
        // The non-purging wrapper: purging here would delete the user's build.
        assert!(!body.contains("screen_artifact("));
        assert!(!body.contains("purge_download"));
    }
}
