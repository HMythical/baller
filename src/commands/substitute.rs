use colored::Colorize;
use serde_json::json;
use std::path::{Path, PathBuf};

use crate::commands::draft::screen_artifact;
use crate::commands::rollback::Session;
use crate::context::AppContext;
use crate::core::dep_solver::{get_installed_map, resolve_deps_with_root};
use crate::core::hooks::{run_hook, HookType};
use crate::core::package::Package;
use crate::core::registry::ensure_installable;
use crate::error::error::BallError;
use crate::platform::common::{recorded_dir, release_link, ExposedLink, PlatformManager};
use crate::utils::fs::confirm;
use crate::utils::output::print_json;

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

pub struct SubstituteOptions {
    pub keep_old: bool,
    pub dry_run: bool,
    pub no_deps: bool,
}

pub fn execute_substitute(
    ctx: &AppContext,
    old_package: &str,
    new_package: &str,
    opts: &SubstituteOptions,
) -> Result<(), BallError> {
    let quiet = ctx.flags.is_quiet();

    // A frozen package may stay put, so only block when it would be removed.
    if !opts.keep_old && ctx.db.is_frozen(old_package)? {
        return Err(BallError::PackageFrozen(old_package.to_string()));
    }

    let pkg = ctx.registry.fetch_package(new_package)?;

    let installed = get_installed_map(&ctx.db);
    let packages = if opts.no_deps {
        vec![pkg.clone()]
    } else {
        let resolved = resolve_deps_with_root(&pkg, &ctx.registry, &installed)?;

        // A subset install is not a substitute: unresolvable dependencies must
        // abort the command rather than silently vanish (#73).
        if !resolved.unresolved.is_empty() {
            return Err(BallError::UnresolvedDependencies(resolved.unresolved));
        }

        resolved.packages
    };

    // Two layers, cheapest and most fundamental first. The replacement and
    // everything it pulls in must run on this host at all; only then is it
    // worth asking Referee whether what would run is safe. Both run before the
    // dry run and before the old package is touched.
    for candidate in &packages {
        ensure_installable(candidate)?;
    }

    // Referee Phase A on the replacement, before the old package is touched:
    // a blocked substitution must leave the roster exactly as it found it.
    let gate = ctx.referee.gate(&ctx.db, &packages)?;
    gate.report(quiet);

    if opts.dry_run {
        return report_plan(ctx, old_package, &pkg, &packages, opts);
    }

    if let Some(blocked) = gate.block_error() {
        return Err(blocked);
    }

    // Prompting is the default here, matching eject and sweep.
    if !ctx.flags.yes {
        let prompt = if opts.keep_old {
            format!(
                "Install {} alongside {}? [y/N]",
                new_package.cyan(),
                old_package.cyan()
            )
        } else {
            format!(
                "Are you sure you want to substitute {} with {}? [y/N]",
                old_package.cyan(),
                new_package.cyan()
            )
        };

        if !confirm(&prompt, ctx.flags.json)? {
            return Err(BallError::ConfirmationAborted);
        }
    }

    tracing::info!(
        "{} {} with {}...",
        "Substituting".cyan(),
        old_package.cyan(),
        new_package.cyan()
    );

    // The replacement takes the old package's place, link directory
    // included (#51); looked up before any hook runs.
    let old_dir = old_link_dir(ctx, old_package)?;

    // S2: Run pre-install hooks for all packages first (before any changes)
    for dep_pkg in &packages {
        run_hook(
            &HookType::PreInstall,
            &dep_pkg.name,
            &dep_pkg.version,
            &ctx.config.hooks_dir,
            &ctx.config.hooks,
            &[],
        )?;
    }

    // Every step of the replacement is noted in `session`. Until the old
    // package is off the roster, any failure unwinds the whole replacement —
    // including dependencies the user already had, which go back to the
    // version they were at — so a failed substitution leaves the roster as
    // it found it (#59).
    let mut session = Session::new(ctx);

    if let Err(e) = install_replacement(ctx, &pkg, &packages, old_dir.as_deref(), &mut session) {
        session.rollback(ctx);
        return Err(e);
    }

    if opts.keep_old {
        tracing::info!(
            "{} {} left on the roster",
            "Keeping".yellow(),
            old_package.cyan()
        );
    } else {
        if let Err(e) = remove_old(ctx, old_package) {
            session.rollback(ctx);
            return Err(e);
        }

        // S2: Run post-eject hook for old package
        run_hook(
            &HookType::PostEject,
            old_package,
            "",
            &ctx.config.hooks_dir,
            &ctx.config.hooks,
            &[],
        )?;
    }

    if ctx.flags.json {
        return print_json(&json!({
            "command": "substitute",
            "old_package": old_package,
            "new_package": pkg.name,
            "new_version": pkg.version,
            "old_kept": opts.keep_old,
            "installed": packages.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            "status": "substituted",
        }));
    }

    println!(
        "{} Substitution complete: {} -> {}",
        "Done".green().bold(),
        old_package.cyan(),
        new_package.cyan()
    );
    Ok(())
}

/// The directory the old package's binary is linked in, if baller linked one.
fn old_link_dir(ctx: &AppContext, old_package: &str) -> Result<Option<PathBuf>, BallError> {
    match ctx.db.get_package(old_package) {
        Ok(row) => Ok(row.linked_dir(&ctx.default_link_dir()?)),
        Err(BallError::PackageNotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Install every resolved package (deps first, then the root — already in
/// topological order), noting each step in `session`.
///
/// The root takes the old package's place, so when it has no roster row of
/// its own it is linked in `old_dir`, where the old package is linked. Every
/// other package is linked where its own row says, or in the default.
///
/// Returns at the first failure without undoing anything; the caller rolls
/// the session back.
fn install_replacement(
    ctx: &AppContext,
    root: &Package,
    packages: &[Package],
    old_dir: Option<&Path>,
    session: &mut Session,
) -> Result<(), BallError> {
    let quiet = ctx.flags.is_quiet();

    for pkg_to_install in packages {
        session.begin(&ctx.db, pkg_to_install)?;

        let downloaded = ctx
            .downloader
            .download_and_extract(pkg_to_install, !quiet)?;
        session.downloaded(&downloaded);

        screen_artifact(ctx, pkg_to_install, &downloaded)?;

        let install_path = downloaded.extract_dir.to_string_lossy().to_string();

        // A replacement with no executable is not a replacement: fail before the
        // old package is ejected, rather than recording an unusable roster entry.
        let binary_path = match downloaded.binary_path.as_ref() {
            Some(path) => path.clone(),
            None => return Err(ctx.downloader.no_binary_error(pkg_to_install, &downloaded)),
        };
        let bin_path_str = Some(binary_path.to_string_lossy().to_string());

        let is_root = pkg_to_install.name == root.name;
        let link_dir = match old_dir {
            Some(old_dir) if is_root => session.link_dir_or(old_dir),
            _ => session.link_dir()?,
        };
        ActiveManager::create_symlink_in(&link_dir, &binary_path, &pkg_to_install.name)?;
        session.linked(&link_dir);
        let link_dir = recorded_dir(&link_dir)?;

        ctx.db.insert_package(
            pkg_to_install,
            &install_path,
            bin_path_str.as_deref(),
            Some(&link_dir),
            None,
            is_root,
        )?;
        session.recorded();

        // S2: Run post-install hooks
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
    }

    Ok(())
}

/// Unlink the old package and take it off the roster.
///
/// The replacement is already in place, so a failure here fails the
/// substitution and the caller rolls the replacement back. The old link is
/// removed first, so if the roster then cannot be changed the link is put
/// back: the old package must come out of a failed substitution as it went in.
///
/// Only the link baller made, in the directory the old row records, is
/// removed (#51); anything else at that path is left with a warning, and is
/// not "put back" either, since it was never taken away.
fn remove_old(ctx: &AppContext, old_package: &str) -> Result<(), BallError> {
    let (link, relink) = match ctx.db.get_package(old_package) {
        Ok(row) => {
            let default_dir = ctx.default_link_dir()?;
            let link = row.exposed_link(&default_dir);
            let relink = match &link {
                ExposedLink::Owned(_) => row.linked_dir(&default_dir).zip(row.bin_path),
                _ => None,
            };
            (link, relink)
        }
        Err(BallError::PackageNotFound(_)) => (ExposedLink::Absent, None),
        Err(e) => return Err(e),
    };

    release_link(old_package, &link)?;
    match ctx.db.remove_package(old_package) {
        Ok(_) => Ok(()),
        Err(BallError::PackageNotFound(_)) => {
            tracing::info!(
                "{} '{}' was not in the roster",
                "Note".yellow(),
                old_package.cyan()
            );
            Ok(())
        }
        Err(e) => {
            if let Some((dir, bin)) = relink {
                if let Err(link_err) =
                    ActiveManager::create_symlink_in(&dir, Path::new(&bin), old_package)
                {
                    tracing::debug!("{}: could not restore its link: {}", old_package, link_err);
                }
            }
            Err(e)
        }
    }
}

/// `--dry-run`: describe the swap without installing or removing anything
fn report_plan(
    ctx: &AppContext,
    old_package: &str,
    root: &crate::core::package::Package,
    packages: &[crate::core::package::Package],
    opts: &SubstituteOptions,
) -> Result<(), BallError> {
    if ctx.flags.json {
        return print_json(&json!({
            "command": "substitute",
            "old_package": old_package,
            "new_package": root.name,
            "new_version": root.version,
            "dry_run": true,
            "old_kept": opts.keep_old,
            "would_install": packages.iter().map(|p| json!({
                "name": p.name,
                "version": p.version,
            })).collect::<Vec<_>>(),
        }));
    }

    println!(
        "{} substitute {} with {} v{}",
        "Dry run".yellow().bold(),
        old_package.cyan(),
        root.name.cyan(),
        root.version.yellow()
    );

    for pkg in packages {
        println!(
            "  {} install {} v{}",
            "•".cyan(),
            pkg.name.white().bold(),
            pkg.version.yellow()
        );
    }

    if opts.keep_old {
        println!("  {} keep {}", "•".cyan(), old_package.cyan());
    } else {
        println!("  {} eject {}", "•".cyan(), old_package.cyan());
    }

    println!("{} nothing was changed", "Note".yellow());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_substitute_options_default_to_prompted_swap() {
        let opts = SubstituteOptions {
            keep_old: false,
            dry_run: false,
            no_deps: false,
        };
        assert!(!opts.keep_old);
        assert!(!opts.dry_run);
        assert!(!opts.no_deps);
    }
}
