//! Nexigon Agent library.
//!
//! [`run()`] retries recoverable failures to connect to Nexigon Hub using
//! exponential backoff and random jitter, configured in the `[connection]` section.
//! Interactive sessions such as terminals end with the connection, while the
//! integrations below and the local API keep running.
//!
//! In addition to telemetry, provisioning, and interactive remote commands, the agent
//! polls the Hub for asynchronous device-operation **command** steps. Before dispatching
//! a command it records the attempt in a durable local ledger. A completed result is
//! retried without re-executing the command if reporting fails; an attempt interrupted
//! after dispatch is failed conservatively because replaying an external side effect is
//! unsafe.
//!
//! Cargo features select which integrations are available to the configuration.
//! All integration features are enabled by default, subject to platform support.
//! Use `--no-default-features` to include only the features you select explicitly.
//!
//! With a system update integration enabled, the agent installs system updates with
//! Rugix Ctrl or RAUC. It reconciles the desired state in `dev.nexigon.ota.config` and
//! reports progress in `dev.nexigon.ota.status`. Hosts running the agent in-process
//! with [`run_with_connection`] may provide their own `system_updates::SystemUpdater`.
//!
//! With app management enabled, the agent installs, updates, and removes apps with
//! Rugix Apps. It reconciles the desired state in `dev.nexigon.rugix-apps.config` and
//! reports the apps' status in `dev.nexigon.rugix-apps.status`.
//!
//! With the systemd integration enabled, the agent manages systemd units. It keeps
//! units in the desired state in `dev.nexigon.systemd.config`, reports their state in
//! `dev.nexigon.systemd.status`, and offers commands to inspect and control them.
//!
//! With the firewall integration enabled, the agent reports the firewalls of the device
//! in `dev.nexigon.firewall.status`. When it manages the firewall, it filters incoming
//! connections according to `dev.nexigon.firewall.config`; see the `firewall` module.
//!
//! With the System Runtime integration enabled, the agent evaluates the records
//! of the System Runtime Specification on the device and reports the device's
//! components and health in `dev.nexigon.system-runtime.report` and
//! `dev.nexigon.system.health`.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;

use crate::config::Config;

pub use nexigon_client::install_crypto_provider;

#[cfg(any(feature = "rugix-apps", feature = "systemd"))]
mod bounded_output;
pub mod config;
mod connection;
mod credentials;
pub mod device_api;
#[cfg(feature = "docker")]
mod docker;
#[cfg(feature = "firewall")]
pub mod firewall;
pub mod handlers;
mod hub_link;
mod identity;
#[cfg(unix)]
mod local_api;
#[cfg(all(target_os = "linux", feature = "network"))]
mod network;
mod operation_ledger;
mod operations;
pub mod provisioning;
#[cfg_attr(
    not(all(
        feature = "system-updates",
        feature = "rugix-apps",
        feature = "firewall"
    )),
    allow(
        dead_code,
        reason = "integrations use different subsets of the shared reconciliation helpers"
    )
)]
mod reconcile;
mod reconnect;
#[cfg(feature = "rugix-apps")]
mod rugix_apps;
mod run;
mod signer;
pub mod system_info;
#[cfg(all(target_os = "linux", feature = "system-runtime"))]
mod system_runtime;
#[cfg(feature = "system-updates")]
pub mod system_updates;
#[cfg(feature = "systemd")]
mod systemd;
#[cfg(target_os = "linux")]
pub mod terminal;

pub use connection::connect;
pub use credentials::AgentCredentials;
pub use credentials::credentials_path;
pub use run::AgentHandle;
pub use run::RunOptions;
pub use run::run;
pub use run::run_with_connection;
pub use run::spawn;

/// Default directory for persistent agent data.
pub const DEFAULT_DATA_PATH: &str = "/var/lib/nexigon/agent";

/// Load and parse the agent configuration from the given path.
///
/// Returns the parsed config and the canonicalised parent directory of the
/// config file, which is used as the base for resolving relative paths
/// (certificates, fingerprint script, command directory).
pub async fn load_config(config_path: &Path) -> anyhow::Result<(Arc<Config>, PathBuf)> {
    let file_name = config_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("config path has no filename"))?;
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let config_dir = parent
        .canonicalize()
        .context("cannot canonicalize config directory")?;
    let config_path = config_dir.join(file_name);
    let raw_config = nexigon_common::secure_file::read_private(&config_path)
        .await
        .context("agent config must be a private non-symlink regular file")?;
    let raw_config = String::from_utf8(raw_config).context("agent config is not valid UTF-8")?;
    let config = toml::from_str::<Config>(&raw_config).context("cannot parse config")?;
    Ok((Arc::new(config), config_dir))
}

/// Return the configured persistent data directory.
pub fn data_path(config: &Config, config_dir: &Path) -> PathBuf {
    config_dir.join(
        config
            .data_path
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_DATA_PATH)),
    )
}
