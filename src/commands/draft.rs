use colored::Colorize;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;

use crate::commands::rollback::Session;
use crate::context::{effective_source_order, AppContext};
use crate::core::dep_solver::{get_installed_map, resolve_deps_with_root};
use crate::core::downloader::DownloadedPackage;
use crate::core::hooks::{run_hook, HookType};
use crate::core::package::{Package, PackageSource, Platform};
use crate::core::registry::{ensure_installable, ensure_source_supported, RegistrySource};
use crate::error::error::BallError;
use crate::http::cargo::install_cargo_package;
use crate::http::system::install_system_package;
use crate::platform::common::{recorded_dir, PlatformManager};
use crate::security::GateOutcome;
use crate::utils::output::print_json;

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

pub struct DraftOptions {
    pub version: Option<String>,
    pub source: Option<RegistrySource>,
    pub no_deps: bool,
    pub dry_run: bool,
    pub force: bool,
}

pub fn execute_draft(
    ctx: &AppContext,
    package_name: &str,
    opts: &DraftOptions,
) -> Result<(), BallError> {
    let quiet = ctx.flags.is_quiet();

    // A pinned source that cannot serve this host fails before anything is
    // fetched from it.
    if let Some(source) = &opts.source {
        ensure_source_supported(source, package_name, Platform::host())?;
    }

    tracing::info!("{} {}...", "Drafting".green().bold(), package_name.cyan(),);

    tracing::debug!("registry chain: {}", registry_chain(ctx, opts));

    let pkg = fetch_root(ctx, package_name, opts)?;

    tracing::debug!(
        "resolved root: {} v{} from {}",
        pkg.name,
        pkg.version,
        source_label(&pkg.source)
    );
    tracing::debug!(
        "root asset url: {}",
        pkg.download_url.as_deref().unwrap_or("<none declared>")
    );

    let mut installed = get_installed_map(&ctx.db);
    let result_packages = if opts.no_deps {
        tracing::debug!("dependency resolution skipped (--no-deps)");
        vec![pkg.clone()]
    } else {
        let resolved = resolve_deps_with_root(&pkg, &ctx.registry, &installed)?;

        // A dependency that could not be resolved must never be silently
        // dropped from the plan: installing a subset is not a success (#73).
        if !resolved.unresolved.is_empty() {
            return Err(BallError::UnresolvedDependencies(resolved.unresolved));
        }

        tracing::debug!(
            "dependency resolution produced {} package(s)",
            resolved.packages.len()
        );
        resolved.packages
    };

    // Every package this draft would install — the root and each dependency
    // the chain resolved — must be able to run on this host. Gated before the
    // dry-run report and before the install loop, so a mismatch deep in the
    // graph is reported as a plan that cannot work rather than as a failure
    // the loop has to roll back.
    for candidate in &result_packages {
        if !installed.contains_key(&candidate.name) || opts.force {
            ensure_installable(candidate)?;
        }
    }

    for candidate in &result_packages {
        tracing::debug!(
            "plan: {} v{} -> {}",
            candidate.name,
            candidate.version,
            plan_action(candidate, &installed, opts)
        );
    }

    // Referee Phase A: the whole plan is checked before any of it is
    // installed. The loop below rolls back its own links and roster rows on a
    // failure, but not what a system package manager, cargo or a hook already
    // did, so blocking here is the only place a block is fully atomic. It also
    // runs before the PreInstall hook, so a package Referee rejected never
    // gets to run code of its own.
    let gate = ctx.referee.gate(&ctx.db, &result_packages)?;
    gate.report(quiet);

    if opts.dry_run {
        return report_plan(ctx, &pkg, &result_packages, &installed, opts, &gate);
    }

    if let Some(blocked) = gate.block_error() {
        return Err(blocked);
    }

    // Every step the loop takes is noted in `session`, so a failure partway
    // through the plan unwinds the packages already installed instead of
    // leaving a partial set behind (#59).
    let mut session = Session::new(ctx);
    let mut skipped: Vec<String> = Vec::new();

    if let Err(e) = install_plan(
        ctx,
        &pkg,
        &result_packages,
        opts,
        &mut installed,
        &mut session,
        &mut skipped,
    ) {
        session.rollback(ctx);
        return Err(e);
    }

    if ctx.flags.json {
        return print_json(&json!({
            "command": "draft",
            "package": pkg.name,
            "version": pkg.version,
            "source": source_label(&pkg.source),
            "installed": session.installed(),
            "skipped": skipped,
            "referee": gate.to_json(),
        }));
    }

    Ok(())
}

/// Install each package of the plan in order, noting every step in `session`.
///
/// Returns at the first failure without undoing anything; the caller rolls
/// the session back.
fn install_plan(
    ctx: &AppContext,
    root: &Package,
    plan: &[Package],
    opts: &DraftOptions,
    installed: &mut HashMap<String, String>,
    session: &mut Session,
    skipped: &mut Vec<String>,
) -> Result<(), BallError> {
    let quiet = ctx.flags.is_quiet();

    for pkg_to_install in plan {
        if installed.contains_key(&pkg_to_install.name) && !opts.force {
            tracing::info!(
                "{} {} already installed",
                "Skipping".yellow(),
                pkg_to_install.name.cyan()
            );
            skipped.push(pkg_to_install.name.clone());
            continue;
        }

        // D2: Remove dead extra_env variable, pass &[] directly
        run_hook(
            &HookType::PreInstall,
            &pkg_to_install.name,
            &pkg_to_install.version,
            &ctx.config.hooks_dir,
            &ctx.config.hooks,
            &[],
        )?;

        session.begin(&ctx.db, pkg_to_install)?;

        // System packages are installed via the native package manager,
        // not downloaded/archived. Record them in the DB and continue.
        if let PackageSource::System { manager } = &pkg_to_install.source {
            tracing::info!("{} installing via {}...", "System".green(), manager.cyan());
            install_system_package(manager, &pkg_to_install.name)?;

            let is_root = pkg_to_install.name == root.name;
            ctx.db
                .insert_package(pkg_to_install, "", None, None, None, is_root)?;
            session.recorded();
            installed.insert(pkg_to_install.name.clone(), pkg_to_install.version.clone());

            run_hook(
                &HookType::PostInstall,
                &pkg_to_install.name,
                &pkg_to_install.version,
                &ctx.config.hooks_dir,
                &ctx.config.hooks,
                &[],
            )?;

            tracing::info!(
                "{} {} v{} installed via {}!",
                "Done".green().bold(),
                pkg_to_install.name.cyan(),
                pkg_to_install.version.yellow(),
                manager.cyan()
            );
            continue;
        }

        // Crates are compiled and installed by cargo into ~/.cargo/bin,
        // so there is nothing to download or extract here either.
        if let PackageSource::Cargo { crate_name } = &pkg_to_install.source {
            tracing::info!(
                "{} installing {} via cargo...",
                "Cargo".green(),
                crate_name.cyan()
            );
            install_cargo_package(crate_name)?;

            let is_root = pkg_to_install.name == root.name;
            ctx.db
                .insert_package(pkg_to_install, "", None, None, None, is_root)?;
            session.recorded();
            installed.insert(pkg_to_install.name.clone(), pkg_to_install.version.clone());

            run_hook(
                &HookType::PostInstall,
                &pkg_to_install.name,
                &pkg_to_install.version,
                &ctx.config.hooks_dir,
                &ctx.config.hooks,
                &[],
            )?;

            tracing::info!(
                "{} {} v{} installed via {}!",
                "Done".green().bold(),
                pkg_to_install.name.cyan(),
                pkg_to_install.version.yellow(),
                "cargo".cyan()
            );
            continue;
        }

        tracing::debug!(
            "{}: fetching {} into cache {}",
            pkg_to_install.name,
            pkg_to_install
                .download_url
                .as_deref()
                .unwrap_or("<resolved by source>"),
            ctx.config.cache_dir.display()
        );

        let downloaded = ctx
            .downloader
            .download_and_extract(pkg_to_install, !quiet)?;
        session.downloaded(&downloaded);

        tracing::debug!(
            "{}: extracted to {} (binary: {})",
            pkg_to_install.name,
            downloaded.extract_dir.display(),
            downloaded
                .binary_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "none found".to_string())
        );

        // Referee Phase B: the archive is on disk but nothing has been linked
        // or recorded yet, so a flagged artifact is purged instead of
        // installed.
        screen_artifact(ctx, pkg_to_install, &downloaded)?;

        let install_path = downloaded.extract_dir.to_string_lossy().to_string();

        // An extracted tree with no executable cannot be installed: linking,
        // recording it on the roster and reporting success would all be lies.
        let binary_path = match downloaded.binary_path.as_ref() {
            Some(path) => path.clone(),
            None => return Err(ctx.downloader.no_binary_error(pkg_to_install, &downloaded)),
        };
        let bin_path_str = Some(binary_path.to_string_lossy().to_string());

        // A `--force` reinstall stays in the directory its row records (#51)
        let link_dir = session.link_dir()?;
        ActiveManager::create_symlink_in(&link_dir, &binary_path, &pkg_to_install.name)?;
        session.linked(&link_dir);
        let link_dir = recorded_dir(&link_dir)?;
        tracing::info!(
            "{} symlinked to {}",
            "Linked".green(),
            binary_path.display().to_string().cyan()
        );

        // Pass user_installed=true for root packages, false for deps
        let is_root = pkg_to_install.name == root.name;
        ctx.db.insert_package(
            pkg_to_install,
            &install_path,
            bin_path_str.as_deref(),
            Some(&link_dir),
            None,
            is_root,
        )?;
        session.recorded();

        // D3: Update the installed map so subsequent packages see this one
        installed.insert(pkg_to_install.name.clone(), pkg_to_install.version.clone());

        let bin_path_ref = bin_path_str.as_deref().unwrap_or("");
        let post_env = [
            ("BALLER_INSTALL_PATH", install_path.as_str()),
            ("BALLER_BIN_PATH", bin_path_ref),
        ];
        run_hook(
            &HookType::PostInstall,
            &pkg_to_install.name,
            &pkg_to_install.version,
            &ctx.config.hooks_dir,
            &ctx.config.hooks,
            &post_env,
        )?;

        tracing::info!(
            "{} {} v{} drafted!",
            "Done".green().bold(),
            pkg_to_install.name.cyan(),
            pkg_to_install.version.yellow()
        );
    }

    Ok(())
}

/// The registry order this draft will consult, as `--verbose` reports it.
///
/// `--source` pins resolution to one registry, so the configured chain is only
/// relevant when the flag is absent.
fn registry_chain(ctx: &AppContext, opts: &DraftOptions) -> String {
    match opts.source.as_ref() {
        Some(source) => format!("{} (pinned by --source)", source.config_name()),
        None => effective_source_order(&ctx.config.registry)
            .iter()
            .map(|source| source.config_name())
            .collect::<Vec<_>>()
            .join(" -> "),
    }
}

/// Fetch the root package, honoring `--version` and `--source`
fn fetch_root(
    ctx: &AppContext,
    package_name: &str,
    opts: &DraftOptions,
) -> Result<Package, BallError> {
    match (opts.version.as_deref(), opts.source.as_ref()) {
        (Some(version), Some(source)) => {
            ctx.registry
                .fetch_package_at_version_from_source(source, package_name, version)
        }
        (Some(version), None) => ctx.registry.fetch_package_at_version(package_name, version),
        (None, Some(source)) => ctx.registry.fetch_package_from_source(source, package_name),
        (None, None) => ctx.registry.fetch_package(package_name),
    }
}

/// `--dry-run`: print the resolved plan and change nothing
fn report_plan(
    ctx: &AppContext,
    root: &Package,
    packages: &[Package],
    installed: &std::collections::HashMap<String, String>,
    opts: &DraftOptions,
    gate: &GateOutcome,
) -> Result<(), BallError> {
    if ctx.flags.json {
        let entries: Vec<_> = packages
            .iter()
            .map(|pkg| {
                json!({
                    "name": pkg.name,
                    "version": pkg.version,
                    "source": source_label(&pkg.source),
                    "role": if pkg.name == root.name { "root" } else { "dependency" },
                    "action": plan_action(pkg, installed, opts),
                    "download_url": pkg.download_url,
                })
            })
            .collect();

        return print_json(&json!({
            "command": "draft",
            "package": root.name,
            "version": root.version,
            "dry_run": true,
            "plan": entries,
            "referee": gate.to_json(),
        }));
    }

    println!(
        "{} {} v{} from {}",
        "Dry run".yellow().bold(),
        root.name.cyan(),
        root.version.yellow(),
        source_label(&root.source).cyan()
    );

    for pkg in packages {
        let role = if pkg.name == root.name {
            "root"
        } else {
            "dependency"
        };
        println!(
            "  {} {} v{} ({}, {})",
            "•".cyan(),
            pkg.name.white().bold(),
            pkg.version.yellow(),
            role,
            plan_action(pkg, installed, opts)
        );
        match pkg.download_url.as_deref() {
            Some(url) => println!("    {} {}", "Download:".yellow(), url),
            None => println!("    {} <resolved by source>", "Download:".yellow()),
        }
    }

    report_blocked(ctx, gate);

    println!("{} nothing was installed", "Note".yellow());
    Ok(())
}

/// The blocked-packages section of a `--dry-run` report, shared with `build`.
///
/// A dry run reports the block it would hit rather than returning it: the
/// point of the command is to show the plan, and a plan that would be refused
/// is the most important thing it can show.
pub(crate) fn report_blocked(ctx: &AppContext, gate: &GateOutcome) {
    for report in gate.blocked() {
        println!(
            "  {} {} v{} would be blocked — {}",
            "✗".red().bold(),
            report.name.red(),
            report.version.yellow(),
            report.block_reason(&gate.thresholds)
        );
        if let Some(age) = report
            .verdicts
            .iter()
            .filter_map(|v| v.age_days(&ctx.db))
            .max()
        {
            println!(
                "    {} replayed from the verdict cache, {} day(s) old",
                "Cached:".yellow(),
                age
            );
        }
        for advisory in report.advisories() {
            println!("    {} {}", "•".red(), advisory.describe());
        }
    }
}

/// Run Referee's artifact scan and act on the result.
///
/// A blocking finding purges the extract directory and the cached archive on
/// the way out — the same cleanup a package with no binary gets — so a retry
/// starts from a fresh download rather than the rejected one.
pub(crate) fn screen_artifact(
    ctx: &AppContext,
    pkg: &Package,
    downloaded: &DownloadedPackage,
) -> Result<(), BallError> {
    match ctx.referee.screen_artifact(pkg, &downloaded.extract_dir) {
        Ok(findings) => {
            ctx.referee.report_scan_findings(pkg, &findings);
            Ok(())
        }
        Err(e) => {
            ctx.downloader.purge_download(pkg, downloaded);
            Err(e)
        }
    }
}

/// Run Referee's artifact scan over one file the user built themselves.
///
/// The counterpart of [`screen_artifact`] for `build`'s cargo-project path,
/// and deliberately **not** purging on a block: the scanned file is the
/// binary `cargo build --release` left in the user's own `target/release`,
/// not a download baller fetched. Purging it would delete the user's build
/// output. The error says the binary was left in place, and nothing is linked.
pub(crate) fn screen_binary(
    ctx: &AppContext,
    pkg: &Package,
    binary: &Path,
) -> Result<(), BallError> {
    let findings = ctx.referee.screen_binary(pkg, binary)?;
    ctx.referee.report_scan_findings(pkg, &findings);
    Ok(())
}

fn plan_action(
    pkg: &Package,
    installed: &std::collections::HashMap<String, String>,
    opts: &DraftOptions,
) -> &'static str {
    if !installed.contains_key(&pkg.name) {
        "install"
    } else if opts.force {
        "reinstall"
    } else {
        "skip — already installed"
    }
}

pub(crate) fn source_label(source: &PackageSource) -> String {
    match source {
        PackageSource::GitHub { owner, repo } => format!("github:{}/{}", owner, repo),
        PackageSource::BallerRegistry { .. } => "baller".to_string(),
        PackageSource::Chocolatey { .. } => "chocolatey".to_string(),
        PackageSource::System { manager } => format!("system:{}", manager),
        PackageSource::Cargo { crate_name } => format!("cargo:{}", crate_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn options() -> DraftOptions {
        DraftOptions {
            version: None,
            source: None,
            no_deps: false,
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn test_source_label_variants() {
        assert_eq!(
            source_label(&PackageSource::GitHub {
                owner: "owner".to_string(),
                repo: "repo".to_string()
            }),
            "github:owner/repo"
        );
        assert_eq!(
            source_label(&PackageSource::Chocolatey {
                feed_url: "feed".to_string()
            }),
            "chocolatey"
        );
        assert_eq!(
            source_label(&PackageSource::BallerRegistry {
                url: "url".to_string()
            }),
            "baller"
        );
        assert_eq!(
            source_label(&PackageSource::System {
                manager: "apt".to_string()
            }),
            "system:apt"
        );
    }

    #[test]
    fn test_plan_action_install() {
        let pkg = Package::new("fresh", "1.0.0");
        let installed = HashMap::new();
        assert_eq!(plan_action(&pkg, &installed, &options()), "install");
    }

    #[test]
    fn test_plan_action_skip_when_installed() {
        let pkg = Package::new("present", "1.0.0");
        let mut installed = HashMap::new();
        installed.insert("present".to_string(), "1.0.0".to_string());
        assert_eq!(
            plan_action(&pkg, &installed, &options()),
            "skip — already installed"
        );
    }

    #[test]
    fn test_plan_action_reinstall_with_force() {
        let pkg = Package::new("present", "1.0.0");
        let mut installed = HashMap::new();
        installed.insert("present".to_string(), "1.0.0".to_string());
        let opts = DraftOptions {
            force: true,
            ..options()
        };
        assert_eq!(plan_action(&pkg, &installed, &opts), "reinstall");
    }

    #[test]
    fn test_screen_binary_never_purges() {
        // The cargo-path wrapper scans the user's own build output; a purge
        // here would delete it. Pinned on the source, as the wrapper needs a
        // full `AppContext` to run.
        // A Windows checkout is CRLF, so the embedded source carries `\r\n` and
        // a search for a bare `\n}` would never match.
        let source = include_str!("draft.rs").replace("\r\n", "\n");
        let start = source.find("pub(crate) fn screen_binary(").unwrap();
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        assert!(!body.contains("purge"));
    }
}
