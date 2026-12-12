use crate::config::config::{BallerConfig, RegistryConfig};
use crate::core::db::DbManager;
use crate::core::downloader::Downloader;
use crate::core::registry::{RegistryClient, RegistrySource};
use crate::error::error::BallError;
use crate::http::HttpClient;
use crate::platform::common::PlatformManager;
use crate::security::Referee;
use crate::utils::fs::ensure_dir;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use crate::platform::linux::LinuxManager as ActiveManager;

#[cfg(target_os = "windows")]
use crate::platform::windows::WindowsManager as ActiveManager;

/// Resolve the configured `source_order` into the chain the registry client
/// actually queries: entries whose source is disabled — and names that match no
/// known source — are dropped, and the configured order is preserved.
pub fn effective_source_order(registry: &RegistryConfig) -> Vec<RegistrySource> {
    registry
        .source_order
        .iter()
        .filter_map(|name| RegistrySource::from_config_name(name))
        .filter(|source| match source {
            RegistrySource::GitHub => registry.github_enabled,
            RegistrySource::BallerRegistry => registry.baller_enabled,
            RegistrySource::Chocolatey => registry.chocolatey_enabled,
            RegistrySource::System => registry.system_enabled,
            RegistrySource::Cargo => registry.cargo_enabled,
        })
        .collect()
}

/// Flags accepted by every subcommand, resolved once from the CLI.
#[derive(Debug, Clone, Default)]
pub struct GlobalFlags {
    pub yes: bool,
    pub quiet: bool,
    pub json: bool,
    pub verbose: bool,
    /// `--no-referee`: the CLI escape hatch out of the security layer.
    ///
    /// Distinct from `referee.enabled = false` in `baller.conf`: config is the
    /// policy default, the flag is a per-invocation override.
    pub no_referee: bool,
}

impl GlobalFlags {
    /// Whether human-readable progress output should be withheld.
    ///
    /// `--json` implies quiet so stdout stays parseable.
    pub fn is_quiet(&self) -> bool {
        self.quiet || self.json
    }
}

pub struct AppContext {
    pub config: BallerConfig,
    pub db: DbManager,
    #[allow(dead_code)]
    pub http_client: HttpClient,
    pub registry: RegistryClient,
    pub downloader: Downloader,
    pub referee: Referee,
    pub flags: GlobalFlags,
}

impl AppContext {
    pub fn new(config: BallerConfig, flags: GlobalFlags) -> Result<Self, BallError> {
        ensure_dir(&config.hooks_dir)?;
        ensure_dir(&config.cache_dir)?;

        let http_client = HttpClient::new()?;
        let db = DbManager::init_at_path(&config.db_path)?;
        let downloader = Downloader::new(config.cache_dir.clone(), http_client.clone());

        // Referee is off when either the config or the flag says so: the
        // config sets the policy, the flag overrides it for one run.
        let referee = Referee::new(
            http_client.clone(),
            config.referee.enabled && !flags.no_referee,
            config.referee.thresholds(),
            config.referee.fail_policy,
            config.referee.cache_ttl_days,
            config.referee.osv_base_url.clone(),
            config.referee.virustotal_api_key.clone(),
            config.referee.virustotal_base_url.clone(),
        );

        let effective_order = effective_source_order(&config.registry);

        let registry = RegistryClient::with_source_order(
            http_client.clone(),
            effective_order,
            config.registry.baller_registry_url.clone(),
            config.registry.chocolatey_feed_url.clone(),
            config.registry.github_default_owner.clone(),
        );

        Ok(Self {
            config,
            db,
            http_client,
            registry,
            downloader,
            referee,
            flags,
        })
    }

    /// Where a binary is linked when nothing says otherwise: no
    /// `--install-dir`, and no link directory recorded for the package.
    ///
    /// The one place that answers it, so every command links new packages
    /// into the same directory and finds legacy rows' links there. Today it
    /// is the platform default (`~/.local/bin`, `%LOCALAPPDATA%\baller\bin`).
    pub fn default_link_dir(&self) -> Result<PathBuf, BallError> {
        ActiveManager::get_install_dir()
    }
}
