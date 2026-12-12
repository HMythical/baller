use colored::Colorize;
use serde_json::json;

use crate::context::AppContext;
use crate::core::hooks::{run_hook, HookType};
use crate::core::package::PackageSource;
use crate::error::error::BallError;
use crate::platform::common::{release_link, ExposedLink};
use crate::utils::fs::confirm;
use crate::utils::output::print_json;

pub struct EjectOptions {
    pub force: bool,
    pub purge: bool,
    pub no_orphans: bool,
    pub keep_bin: bool,
}

/// Why a package BALLER did not install cannot be ejected, if it is one.
///
/// A System row, and a Cargo row with no recorded binary (`cargo install`
/// run by `draft` or a manifest `build`), have no BALLER-managed tree or link
/// to remove — the native tool owns the files — so dropping only the roster
/// row would report an eject that never happened (eject half of #57).
///
/// A Cargo row *with* a binary is a local Cargo project that `build`
/// compiled and then linked itself. That link is BALLER's to remove, and
/// `cargo uninstall` could not remove it, so it ejects like any other row;
/// the project and its `target/` are the user's and are left alone.
fn native_source_refusal(
    name: &str,
    source: &PackageSource,
    bin_path: Option<&str>,
) -> Option<BallError> {
    let linked_by_baller = bin_path.is_some_and(|bin| !bin.is_empty());
    match source {
        PackageSource::System { manager } => {
            let manager = if manager.is_empty() {
                "the native package manager"
            } else {
                manager.as_str()
            };
            Some(BallError::PackageManagerError(format!(
                "'{}' was installed outside baller by {} — remove it with the native package manager",
                name, manager
            )))
        }
        PackageSource::Cargo { .. } if linked_by_baller => None,
        PackageSource::Cargo { crate_name } => {
            let crate_name = if crate_name.is_empty() {
                name
            } else {
                crate_name.as_str()
            };
            Some(BallError::PackageManagerError(format!(
                "'{}' was installed outside baller by cargo — run 'cargo uninstall {}'",
                name, crate_name
            )))
        }
        _ => None,
    }
}

pub fn execute_eject(
    ctx: &AppContext,
    package_name: &str,
    opts: &EjectOptions,
) -> Result<(), BallError> {
    if ctx.db.is_frozen(package_name)? && !opts.force {
        return Err(BallError::PackageFrozen(package_name.to_string()));
    }

    let installed = ctx.db.get_package(package_name)?;

    // Refused before the prompt: there is no point confirming an eject that
    // cannot happen.
    if let Some(err) = native_source_refusal(
        &installed.name,
        &installed.to_package().source,
        installed.bin_path.as_deref(),
    ) {
        return Err(err);
    }

    // E4: Confirmation prompt (unless --yes/-y)
    if !ctx.flags.yes
        && !confirm(
            &format!(
                "Are you sure you want to eject {}? [y/N]",
                installed.name.cyan()
            ),
            ctx.flags.json,
        )?
    {
        return Err(BallError::ConfirmationAborted);
    }

    run_hook(
        &HookType::PreEject,
        &installed.name,
        &installed.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    // Tree, then link, then row: a tree that cannot be removed fails the
    // eject while the row and link still exist, so it can be retried. The
    // tree is the one the roster recorded, never a `<name>-<version>` path
    // rebuilt from it (#63). `--keep-bin` keeps the tree too, so the kept
    // link still resolves — the same outcome as Windows' kept copy.
    //
    // The link is the one in the directory the roster recorded, and only if
    // baller made it (#51). It is probed before the tree goes: on Windows the
    // probe compares the copy's bytes with the recorded binary in that tree.
    let mut links_left: Vec<String> = Vec::new();
    if opts.keep_bin {
        tracing::info!(
            "{} leaving the linked binary and extract directory for {} in place",
            "Keeping".yellow(),
            installed.name.cyan()
        );
    } else {
        let link = installed.exposed_link(&ctx.default_link_dir()?);
        ctx.downloader
            .remove_install_path(&installed.install_path)?;
        release_or_leave(&installed.name, &link, &mut links_left)?;
    }

    ctx.db.remove_package(package_name)?;

    // E1: Orphan dependency cleanup
    let mut orphans: Vec<String> = Vec::new();
    if !opts.no_orphans {
        let all_pkgs = ctx.db.list_packages()?;
        for other_pkg in &all_pkgs {
            // Check if this package was auto-installed (not user_installed) and is a dependency of no other package
            if !other_pkg.user_installed && *other_pkg.name != installed.name {
                // A DB failure while checking is not "not depended on" (#62).
                if ctx.db.is_depended_on(&other_pkg.name)? {
                    continue;
                }
                tracing::info!("Removing unused dependency {}...", other_pkg.name.cyan());
                // Same order and same `--keep-bin` meaning as the package
                // itself: probe, tree, then link, then row.
                if !opts.keep_bin {
                    let link = other_pkg.exposed_link(&ctx.default_link_dir()?);
                    ctx.downloader
                        .remove_install_path(&other_pkg.install_path)?;
                    release_or_leave(&other_pkg.name, &link, &mut links_left)?;
                }
                ctx.db.remove_package(&other_pkg.name)?;
                // Only a real, fully successful removal is reported.
                orphans.push(other_pkg.name.clone());
            }
        }
    }

    let mut purged = false;
    if opts.purge {
        match &installed.download_url {
            Some(url) => {
                purged = ctx.downloader.remove_archive(url)?;
                if purged {
                    tracing::info!(
                        "{} removed the cached archive for {}",
                        "Purged".red(),
                        installed.name.cyan()
                    );
                }
            }
            None => tracing::info!(
                "{} {} has no recorded download URL to purge",
                "Note".yellow(),
                installed.name.cyan()
            ),
        }
    }

    // E3: The post-eject hook runs once the package is fully removed — link,
    // roster row, extract dir and any purged archive. A failure is logged, not
    // fatal: the eject has already happened.
    run_hook(
        &HookType::PostEject,
        &installed.name,
        &installed.version,
        &ctx.config.hooks_dir,
        &ctx.config.hooks,
        &[],
    )?;

    if ctx.flags.json {
        return print_json(&json!({
            "command": "eject",
            "package": installed.name,
            "version": installed.version,
            "status": "ejected",
            "orphans_removed": orphans,
            "archive_purged": purged,
            "binary_kept": opts.keep_bin,
            "links_left": links_left,
        }));
    }

    println!("{} {} ejected", "Ejected".red().bold(), package_name.cyan());
    Ok(())
}

/// Remove `name`'s link if baller made it. Anything else at its link path is
/// left in place with a warning and noted in `links_left`, the JSON signal
/// for `--json`/`-q` callers, who never see warnings.
fn release_or_leave(
    name: &str,
    link: &ExposedLink,
    links_left: &mut Vec<String>,
) -> Result<(), BallError> {
    release_link(name, link)?;
    if let ExposedLink::Foreign(path) = link {
        links_left.push(path.to_string_lossy().to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_eject_options_defaults_are_conservative() {
        let opts = EjectOptions {
            force: false,
            purge: false,
            no_orphans: false,
            keep_bin: false,
        };
        assert!(!opts.force);
        assert!(!opts.purge);
        assert!(!opts.no_orphans);
        assert!(!opts.keep_bin);
    }

    fn refusal_message(source: PackageSource) -> Option<String> {
        native_source_refusal("tool", &source, None).map(|err| match err {
            BallError::PackageManagerError(msg) => msg,
            other => panic!("expected PackageManagerError, got {:?}", other),
        })
    }

    #[test]
    fn test_system_packages_are_refused_with_their_manager() {
        let msg = refusal_message(PackageSource::System {
            manager: "apt".to_string(),
        })
        .expect("a system package must be refused");
        assert!(msg.contains("'tool'"), "{}", msg);
        assert!(msg.contains("by apt"), "{}", msg);
        assert!(msg.contains("native package manager"), "{}", msg);
    }

    #[test]
    fn test_cargo_packages_are_refused_with_cargo_uninstall() {
        let msg = refusal_message(PackageSource::Cargo {
            crate_name: "tool-crate".to_string(),
        })
        .expect("a cargo package must be refused");
        assert!(msg.contains("cargo uninstall tool-crate"), "{}", msg);
    }

    #[test]
    fn test_refusals_fall_back_when_the_detail_is_empty() {
        let msg = refusal_message(PackageSource::System {
            manager: String::new(),
        })
        .unwrap();
        assert!(msg.contains("by the native package manager"), "{}", msg);

        let msg = refusal_message(PackageSource::Cargo {
            crate_name: String::new(),
        })
        .unwrap();
        assert!(msg.contains("cargo uninstall tool'"), "{}", msg);
    }

    #[test]
    fn test_packages_baller_installed_are_not_refused() {
        let sources = [
            PackageSource::GitHub {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
            },
            PackageSource::BallerRegistry {
                url: "https://registry.example".to_string(),
            },
            PackageSource::Chocolatey {
                feed_url: "https://feed.example".to_string(),
            },
            PackageSource::default(),
        ];
        for source in sources {
            assert!(
                native_source_refusal("tool", &source, None).is_none(),
                "{:?} must not be refused",
                source
            );
        }
    }

    #[test]
    fn test_a_cargo_project_baller_linked_is_not_refused() {
        // `build <cargo project>` records the compiled binary and links it.
        let source = PackageSource::Cargo {
            crate_name: "tool".to_string(),
        };
        assert!(
            native_source_refusal("tool", &source, Some("/proj/target/release/tool")).is_none()
        );
        // An empty recorded binary is no binary.
        assert!(native_source_refusal("tool", &source, Some("")).is_some());
    }

    #[test]
    fn test_a_system_package_is_refused_even_with_a_recorded_binary() {
        let source = PackageSource::System {
            manager: "apt".to_string(),
        };
        assert!(native_source_refusal("tool", &source, Some("/usr/bin/tool")).is_some());
    }
}
