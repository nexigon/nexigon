//! Firewall integration.
//!
//! When enabled in the agent configuration, the integration reports the
//! firewalls of the device, nftables and firewalld, in
//! `dev.nexigon.firewall.status`. With firewall management, it also filters
//! incoming connections in the nftables table `inet nexigon` according to
//! `dev.nexigon.firewall.config`, applied to the defaults of the agent
//! configuration.
//!
//! The managed firewall applies before the agent connects: [`restore`], which
//! `nexigon-agent firewall restore` runs during boot, applies the configuration
//! that the agent applied last. Until the device first applies its
//! configuration, the initial rules of the agent configuration apply, for
//! example to allow pairing. `reset_for_pairing` returns to them when the
//! agent lost its provisioned credentials.
//!
//! The agent checks the configuration periodically and when the
//! `nexigon.firewall.check` command requests it. It follows changes of the
//! ruleset with `nft monitor`, so that it reports them shortly after they
//! settle and restores the managed table when it is missing or its chains no
//! longer have the rendered number of rules.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nexigon_api::types::firewall::FirewallConfig;
use nexigon_api::types::firewall::FirewallDump;
use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_ids::ids::DeviceId;
use tokio::io::AsyncBufReadExt;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::config::Config;
use crate::handlers::CommandRegistry;
use crate::hub_link::HubLink;
use crate::reconcile::DEFAULT_CHECK_JITTER;
use crate::reconcile::error_delay;
use crate::reconcile::random_delay;

mod check;
mod firewalld;
mod nftables;
mod policy;
mod state;

use check::Checker;
use nftables::Ruleset;
use policy::Policy;

/// Expose both the firewall check and a live nftables dump.
pub(crate) fn register(registry: &mut CommandRegistry, check_requested: Arc<Notify>) {
    registry.register_notification(
        DeviceCommandDescriptor::new(CHECK_COMMAND)
            .with_description(Some("Request an immediate firewall check.".into()))
            .with_category(Some("Firewall".into())),
        check_requested,
    );
    registry.register_builtin(
        DeviceCommandDescriptor::new(DUMP_COMMAND)
            .with_description(Some("Get the complete nftables ruleset.".into()))
            .with_category(Some("Firewall".into())),
        Arc::new(|_, _items| {
            Box::pin(async move {
                serde_json::to_value(dump().await)
                    .map(Some)
                    .map_err(|error| error.to_string())
            })
        }),
    );
}

/// Device command that requests an immediate check.
pub(crate) const CHECK_COMMAND: &str = "nexigon.firewall.check";
/// Device command that returns the complete ruleset.
pub(crate) const DUMP_COMMAND: &str = "nexigon.firewall.dump";

const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Time to wait for further changes of the ruleset before observing it.
const SETTLE_DELAY: Duration = Duration::from_millis(500);

/// Settings of the enabled firewall integration.
#[derive(Debug, Clone)]
pub(crate) struct FirewallSettings {
    manage: bool,
    initial: FirewallConfig,
    defaults: FirewallConfig,
    check_interval: Duration,
    check_jitter: Duration,
    /// Data directory of the agent, which holds the state.
    data_path: PathBuf,
}

/// Read the enabled firewall integration from the agent configuration.
pub(crate) fn settings(config: &Config, config_dir: &Path) -> Option<FirewallSettings> {
    let firewall = config
        .integrations
        .as_ref()?
        .firewall
        .as_ref()
        .filter(|firewall| firewall.enabled == Some(true))?;
    Some(FirewallSettings {
        manage: firewall.manage == Some(true),
        initial: firewall.initial.clone().unwrap_or_else(FirewallConfig::new),
        defaults: firewall
            .defaults
            .clone()
            .unwrap_or_else(FirewallConfig::new),
        check_interval: firewall
            .check_interval_secs
            .map_or(DEFAULT_CHECK_INTERVAL, Duration::from_secs),
        check_jitter: firewall
            .check_jitter_secs
            .map_or(DEFAULT_CHECK_JITTER, Duration::from_secs),
        data_path: crate::data_path(config, config_dir),
    })
}

/// Apply the configuration that the agent applied last, or the initial rules,
/// to the managed firewall.
///
/// Does nothing unless the agent manages the firewall. If the saved
/// configuration cannot be read or a configuration is invalid, this applies
/// the firewall without rules, which blocks every incoming connection apart
/// from the traffic that it always accepts, and fails.
pub async fn restore(config: &Config, config_dir: &Path) -> anyhow::Result<()> {
    let Some(settings) = settings(config, config_dir).filter(|settings| settings.manage) else {
        info!("the agent does not manage the firewall");
        return Ok(());
    };
    let rules = match state::load(&settings.data_path).await {
        Ok(state) => state.map_or(settings.initial, |state| state.config),
        Err(error) => return Err(block_after(error).await),
    };
    apply_or_block(&rules).await
}

/// Return the managed firewall to the initial rules, so that the device can
/// be paired again.
///
/// Does nothing unless the agent manages the firewall.
pub(crate) async fn reset_for_pairing(config: &Config, config_dir: &Path) -> anyhow::Result<()> {
    let Some(settings) = settings(config, config_dir).filter(|settings| settings.manage) else {
        return Ok(());
    };
    apply_or_block(&settings.initial).await?;
    // Without the state, the initial rules also apply after a reboot.
    state::delete(&settings.data_path).await
}

/// Apply a configuration to the managed firewall, or apply the firewall
/// without rules and fail if the configuration is invalid.
async fn apply_or_block(config: &FirewallConfig) -> anyhow::Result<()> {
    match Policy::new(config) {
        Ok(policy) => nftables::apply(&Ruleset::render(&policy)).await,
        Err(error) => Err(block_after(error).await),
    }
}

/// Apply the managed firewall without rules because of `cause`, and return
/// `cause` with the outcome.
async fn block_after(cause: anyhow::Error) -> anyhow::Error {
    match nftables::apply(&Ruleset::render(&Policy { rules: Vec::new() })).await {
        Ok(()) => cause.context("blocking every incoming connection"),
        Err(error) => cause.context(format!("failed to block incoming connections: {error:#}")),
    }
}

/// Read the complete ruleset for the `nexigon.firewall.dump` command.
pub(crate) async fn dump() -> FirewallDump {
    match nftables::dump().await {
        Ok(ruleset) => FirewallDump::new().with_nftables(Some(ruleset.into())),
        Err(error) => FirewallDump::new().with_error(Some(format!("{error:#}").into())),
    }
}

/// Check the configuration and report the firewalls until cancelled.
///
/// The first check runs immediately. `check_requested` wakes the loop for an
/// immediate check. After a failed check, the next one follows a reconnection.
pub(crate) async fn run(
    settings: FirewallSettings,
    link: HubLink,
    device_id: DeviceId,
    check_requested: Arc<Notify>,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let check_interval = settings.check_interval;
    let check_jitter = settings.check_jitter;
    let mut checker = Checker::start(settings, link.executor(), device_id).await;
    let ruleset_changed = Arc::new(Notify::new());
    let monitor = tokio::spawn(monitor_ruleset(ruleset_changed.clone()));
    let mut next_check = Instant::now();
    let mut failed_sessions = None;
    loop {
        let reconnected = async {
            match failed_sessions {
                Some(sessions) => {
                    link.connected_after(sessions).await;
                    tokio::time::sleep(random_delay(check_jitter)).await;
                }
                None => std::future::pending().await,
            }
        };
        let check = tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            () = check_requested.notified() => {
                info!("firewall check requested");
                true
            }
            () = tokio::time::sleep_until(next_check) => true,
            () = reconnected => true,
            () = ruleset_changed.notified() => {
                tokio::time::sleep(SETTLE_DELAY).await;
                false
            }
        };
        if check {
            let sessions = link.sessions();
            match checker.check().await {
                Ok(()) => {
                    failed_sessions = None;
                    next_check = Instant::now() + check_interval + random_delay(check_jitter);
                }
                Err(error) => {
                    warn!(error = format!("{error:#}"), "firewall check failed");
                    failed_sessions = Some(sessions);
                    next_check =
                        Instant::now() + error_delay(check_interval) + random_delay(check_jitter);
                }
            }
        } else if let Err(error) = checker.refresh().await {
            debug!(
                error = format!("{error:#}"),
                "failed to report a ruleset change"
            );
        }
    }
    monitor.abort();
    Ok(())
}

/// Notify about changes of the ruleset until `nft monitor` ends.
async fn monitor_ruleset(changed: Arc<Notify>) {
    let Some(nft) = find_program("nft") else {
        return;
    };
    let result = async {
        let mut child = Command::new(nft)
            .args(["monitor", "ruleset"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("failed to run nft monitor")?;
        let stdout = child.stdout.take().expect("standard output is piped");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while lines.next_line().await?.is_some() {
            changed.notify_one();
        }
        anyhow::Ok(child.wait().await?)
    };
    match result.await {
        Ok(status) => warn!(%status, "nft monitor ended, ruleset changes are reported at checks"),
        Err(error) => warn!(
            error = format!("{error:#}"),
            "cannot follow ruleset changes, they are reported at checks"
        ),
    }
}

/// Path of a program in a directory of `PATH` or in an `sbin` directory,
/// which the `PATH` of a user may not include.
fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|directory| directory.join(name))
        .find(|program| program.is_file())
}
