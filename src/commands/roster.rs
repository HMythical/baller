use colored::Colorize;
use serde_json::json;
use std::path::{Path, PathBuf};

use crate::commands::update::{is_distro_versioned, is_newer_release};
use crate::context::AppContext;
use crate::core::db::InstalledPackage;
use crate::core::registry::RegistrySource;
use crate::error::error::BallError;
use crate::platform::common::PlatformManager;
use crate::utils::fs::truncate_str;
use crate::utils::output::print_json;

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

pub struct RosterOptions {
    pub frozen: bool,
    pub source: Option<RegistrySource>,
    pub outdated: bool,
    pub remote: bool,
}

pub fn execute_roster(
    ctx: &AppContext,
    package_name: &Option<String>,
    opts: &RosterOptions,
) -> Result<(), BallError> {
    if opts.remote {
        let query = package_name
            .as_deref()
            .ok_or_else(|| BallError::InvalidConfig("--remote needs a search term".to_string()))?;
        return search_remote(ctx, query);
    }

    if let Some(pkg_name) = package_name {
        return match local_lookup(ctx.db.get_package(pkg_name))? {
            Some(pkg) => show_detail(ctx, &pkg),
            None => {
                // Progress, not data: on stderr, and silent under -q/--json so
                // the search result stays the only thing on stdout.
                tracing::info!(
                    "{} '{}' not found locally, searching registries...",
                    "Searching".cyan(),
                    pkg_name.cyan()
                );
                search_remote(ctx, pkg_name)
            }
        };
    }

    list_packages(ctx, opts)
}

/// A roster lookup: the installed package, or `None` when it is simply not
/// installed here — the cue to search the registries instead.
///
/// Any other failure is the database's and is returned as-is: falling back to
/// a registry search would report a broken roster as "not installed".
fn local_lookup(
    lookup: Result<InstalledPackage, BallError>,
) -> Result<Option<InstalledPackage>, BallError> {
    match lookup {
        Ok(pkg) => Ok(Some(pkg)),
        Err(BallError::PackageNotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn list_packages(ctx: &AppContext, opts: &RosterOptions) -> Result<(), BallError> {
    let mut pkgs = ctx.db.list_packages()?;

    if opts.frozen {
        pkgs.retain(|pkg| pkg.frozen);
    }

    if let Some(source) = &opts.source {
        let wanted = source.db_name();
        pkgs.retain(|pkg| pkg.source == wanted);
    }

    if opts.outdated {
        return report_outdated(ctx, &pkgs);
    }

    if ctx.flags.json {
        return print_json(&json!({
            "command": "roster",
            "count": pkgs.len(),
            "packages": pkgs,
        }));
    }

    if pkgs.is_empty() {
        if opts.frozen || opts.source.is_some() {
            println!("{} No packages match that filter", "Empty".yellow());
        } else {
            println!(
                "{} No packages installed. Use 'baller draft <name>' to install.",
                "Empty".yellow()
            );
        }
        return Ok(());
    }

    println!(
        "\n{} Active Roster ({}):",
        "Roster".cyan(),
        format!("{} players", pkgs.len()).cyan()
    );
    println!("{}", "─".repeat(60));

    for pkg in &pkgs {
        if ctx.flags.verbose {
            print_detail_block(ctx, pkg)?;
            continue;
        }

        let freeze_tag = if pkg.frozen { " ❄️" } else { "" };
        println!(
            "  {} {} v{}{}",
            "•".cyan(),
            pkg.name.white().bold(),
            pkg.version.yellow(),
            freeze_tag
        );
        if let Some(desc) = &pkg.description {
            // R1 & R3: Use safe character-based truncation via truncate_str helper
            println!("    {}", truncate_str(desc, 50));
        }
    }

    println!("{}", "─".repeat(60));
    Ok(())
}

fn show_detail(ctx: &AppContext, pkg: &InstalledPackage) -> Result<(), BallError> {
    if ctx.flags.json {
        let deps = ctx.db.get_dependencies(&pkg.name)?;
        return print_json(&json!({
            "command": "roster",
            "package": pkg,
            "dependencies": deps.iter().map(|(name, version)| json!({
                "name": name,
                "version": version,
            })).collect::<Vec<_>>(),
        }));
    }

    println!("\n{} - {}", "Roster".cyan(), pkg.name.cyan().bold());
    print_detail_fields(pkg, ctx.default_link_dir().ok().as_deref());

    let deps = ctx.db.get_dependencies(&pkg.name)?;
    if !deps.is_empty() {
        println!("  {}:", "Dependencies".yellow());
        for (dep_name, dep_ver) in &deps {
            println!("    - {} {}", dep_name.cyan(), dep_ver);
        }
    }

    Ok(())
}

/// The detail view reused by `--verbose` in list mode
fn print_detail_block(ctx: &AppContext, pkg: &InstalledPackage) -> Result<(), BallError> {
    println!("  {} {}", "•".cyan(), pkg.name.cyan().bold());
    print_detail_fields(pkg, ctx.default_link_dir().ok().as_deref());

    let deps = ctx.db.get_dependencies(&pkg.name)?;
    if !deps.is_empty() {
        println!("  {}:", "Dependencies".yellow());
        for (dep_name, dep_ver) in &deps {
            println!("    - {} {}", dep_name.cyan(), dep_ver);
        }
    }

    Ok(())
}

/// `default_dir` is the default link directory, where a legacy row's link is
/// assumed to be; `None` when it cannot be resolved.
fn print_detail_fields(pkg: &InstalledPackage, default_dir: Option<&Path>) {
    println!("  {} {}", "Version:".yellow(), pkg.version);
    println!("  {} {}", "Source:".yellow(), pkg.source);
    if let Some(detail) = &pkg.source_detail {
        println!("  {} {}", "Source Detail:".yellow(), detail);
    }
    if let Some(desc) = &pkg.description {
        // R3: Use truncate_str helper for safe truncation in detail view too
        println!("  {} {}", "Description:".yellow(), truncate_str(desc, 80));
    }
    if let Some(author) = &pkg.author {
        println!("  {} {}", "Author:".yellow(), author);
    }
    println!(
        "  {} {}",
        "Frozen:".yellow(),
        if pkg.frozen {
            "yes".red()
        } else {
            "no".green()
        }
    );
    println!("  {} {}", "Install Path:".yellow(), pkg.install_path);
    if let Some(bp) = &pkg.bin_path {
        println!("  {} {}", "Binary:".yellow(), bp);
    }
    if let Some(linked_as) = linked_as(pkg, default_dir) {
        println!("  {} {}", "Linked As:".yellow(), linked_as);
    }
}

/// Where `pkg`'s binary is exposed, for the detail view: the link path in its
/// recorded directory, or — for a row recorded before baller kept track — in
/// the default directory, saying so. `None` when baller linked nothing.
fn linked_as(pkg: &InstalledPackage, default_dir: Option<&Path>) -> Option<String> {
    if pkg.bin_path.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    let (dir, note) = match (&pkg.link_dir, default_dir) {
        (Some(dir), _) => (PathBuf::from(dir), ""),
        (None, Some(default_dir)) => (
            default_dir.to_path_buf(),
            " (not recorded; platform default assumed)",
        ),
        (None, None) => return None,
    };
    Some(format!(
        "{}{}",
        ActiveManager::link_path(&dir, &pkg.name).display(),
        note
    ))
}

/// `--outdated`: compare installed versions against the registries
fn report_outdated(ctx: &AppContext, pkgs: &[InstalledPackage]) -> Result<(), BallError> {
    let mut stale: Vec<serde_json::Value> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();

    for pkg in pkgs {
        match ctx.registry.fetch_package(&pkg.name) {
            Ok(remote) => {
                let is_stale = is_newer_release(
                    &pkg.version,
                    &remote.version,
                    is_distro_versioned(&pkg.source, &remote.source),
                );

                if is_stale {
                    stale.push(json!({
                        "name": pkg.name,
                        "installed": pkg.version,
                        "available": remote.version,
                        "frozen": pkg.frozen,
                    }));
                }
            }
            Err(_) => unknown.push(pkg.name.clone()),
        }
    }

    if ctx.flags.json {
        return print_json(&json!({
            "command": "roster",
            "checked": pkgs.len(),
            "outdated": stale,
            "unresolved": unknown,
        }));
    }

    if stale.is_empty() {
        println!("{} Every package is up-to-date", "OK".green());
    } else {
        println!("\n{} Outdated ({}):", "Roster".cyan(), stale.len());
        println!("{}", "─".repeat(60));
        for entry in &stale {
            let frozen_tag = if entry["frozen"].as_bool().unwrap_or(false) {
                " ❄️"
            } else {
                ""
            };
            println!(
                "  {} {} {} -> {}{}",
                "•".cyan(),
                entry["name"].as_str().unwrap_or("").white().bold(),
                entry["installed"].as_str().unwrap_or("").yellow(),
                entry["available"].as_str().unwrap_or("").green(),
                frozen_tag
            );
        }
        println!("{}", "─".repeat(60));
    }

    if !unknown.is_empty() {
        println!(
            "{} could not check {}",
            "Note".yellow(),
            unknown.join(", ").cyan()
        );
    }

    Ok(())
}

fn search_remote(ctx: &AppContext, query: &str) -> Result<(), BallError> {
    let results = ctx.registry.search(query)?;

    if ctx.flags.json {
        return print_json(&json!({
            "command": "roster",
            "query": query,
            "results": results.iter().map(|pkg| json!({
                "name": pkg.name,
                "version": pkg.version,
                "description": pkg.description,
            })).collect::<Vec<_>>(),
        }));
    }

    if results.is_empty() {
        println!(
            "{} No packages found matching '{}'",
            "Not found".red(),
            query.cyan()
        );
        return Ok(());
    }

    println!(
        "\n{} Remote results for '{}':",
        "Results".cyan(),
        query.cyan()
    );
    // R2: Show description in remote search results
    for pkg in &results {
        println!(
            "  {} {} {}",
            "•".cyan(),
            pkg.name.white().bold(),
            format!("v{}", pkg.version).yellow()
        );
        if let Some(desc) = &pkg.description {
            println!("    {}", desc);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_source_filter_uses_db_names() {
        assert_eq!(RegistrySource::GitHub.db_name(), "github");
        assert_eq!(RegistrySource::BallerRegistry.db_name(), "baller_registry");
        assert_eq!(RegistrySource::Chocolatey.db_name(), "chocolatey");
        assert_eq!(RegistrySource::System.db_name(), "system");
    }

    #[test]
    fn test_a_missing_package_falls_back_to_the_registries() {
        let lookup = local_lookup(Err(BallError::PackageNotFound("fd".to_string())));
        assert!(matches!(lookup, Ok(None)));
    }

    #[test]
    fn test_a_failed_lookup_is_reported_not_searched() {
        let lookup = local_lookup(Err(BallError::InvalidConfig(
            "failed to query package 'fd': disk I/O error".to_string(),
        )));
        match lookup {
            Err(BallError::InvalidConfig(msg)) => assert!(msg.contains("disk I/O error")),
            other => panic!("expected the lookup error back, got {:?}", other),
        }
    }

    fn row(bin_path: Option<&str>, link_dir: Option<&str>) -> InstalledPackage {
        InstalledPackage {
            name: "tool".to_string(),
            version: "1.0.0".to_string(),
            source: "github".to_string(),
            source_detail: None,
            description: None,
            author: None,
            repository: None,
            download_url: None,
            sha256: None,
            frozen: false,
            user_installed: true,
            install_path: String::new(),
            bin_path: bin_path.map(str::to_string),
            link_dir: link_dir.map(str::to_string),
            manifest_path: None,
            installed_at: String::new(),
            advisory: None,
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn test_linked_as_shows_the_recorded_link_path() {
        let custom = std::env::temp_dir().join("custom-bin");
        let pkg = row(Some("/tree/tool"), Some(&custom.to_string_lossy()));
        let shown = linked_as(&pkg, None).unwrap();
        assert_eq!(
            shown,
            ActiveManager::link_path(&custom, "tool")
                .display()
                .to_string()
        );
    }

    #[test]
    fn test_linked_as_marks_a_legacy_row_as_assumed() {
        let default_dir = std::env::temp_dir().join("default-bin");
        let pkg = row(Some("/tree/tool"), None);
        let shown = linked_as(&pkg, Some(&default_dir)).unwrap();
        assert!(
            shown.starts_with(
                &ActiveManager::link_path(&default_dir, "tool")
                    .display()
                    .to_string()
            ),
            "{}",
            shown
        );
        assert!(shown.ends_with("(not recorded; platform default assumed)"));
        assert_eq!(linked_as(&pkg, None), None);
    }

    #[test]
    fn test_linked_as_is_absent_without_a_binary() {
        let default_dir = std::env::temp_dir().join("default-bin");
        assert_eq!(linked_as(&row(None, None), Some(&default_dir)), None);
        assert_eq!(linked_as(&row(Some(""), None), Some(&default_dir)), None);
    }

    #[test]
    fn test_roster_options_default_to_plain_list() {
        let opts = RosterOptions {
            frozen: false,
            source: None,
            outdated: false,
            remote: false,
        };
        assert!(!opts.frozen);
        assert!(opts.source.is_none());
        assert!(!opts.outdated);
        assert!(!opts.remote);
    }
}
