//! App management through Rugix Apps.
//!
//! When enabled in the agent configuration, the agent implements the Rugix Apps
//! integration with Nexigon Hub: it converges the apps on the device toward the
//! desired state in `dev.nexigon.rugix-apps.config` and reports their status in
//! `dev.nexigon.rugix-apps.status`. `settings` reads the integration from the
//! configuration. `run` checks the apps periodically, when a scheduled attempt
//! is due, and when the `nexigon.rugix-apps.check` command requests a check. Scheduled
//! checks are delayed randomly, like the checks of system updates. The
//! [`commands`] start, stop, roll back, and remove apps that the configuration
//! does not manage. The [`logs`] command returns the most recent log records of
//! an app. With `allow-exports`, the checks report the exports of the apps and
//! the agent permits TCP forwarding to their ports (see [`AppExportPorts`]).
//!
//! The agent changes apps only while it holds the device lock that it shares
//! with the system update integration, so that a reboot into a new system does
//! not interrupt the installation of an app.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use nexigon_ids::ids::DeviceId;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::config::Config;
use crate::hub_link::HubLink;
use crate::reconcile::DEFAULT_CHECK_INTERVAL;
use crate::reconcile::DEFAULT_CHECK_JITTER;
use crate::reconcile::next_check_delay;
use crate::reconcile::wait_for_check;

mod check;
pub(crate) mod commands;
mod exports;
pub(crate) mod logs;
mod rugix;

use check::Checker;
pub(crate) use exports::AppExportPorts;

/// Device command that requests an immediate check.
pub(crate) const CHECK_COMMAND: &str = "nexigon.rugix-apps.check";
/// Number of previously active generations that garbage collection keeps by
/// default, like Rugix Ctrl.
const DEFAULT_GC_KEEP: u32 = 1;

/// State that the checks share with the app commands.
#[derive(Clone, Default)]
pub(crate) struct AppControl {
    /// Serializes changes of the device with the system update integration.
    pub(crate) device_lock: Arc<Mutex<()>>,
    /// Wakes the loop for an immediate check.
    pub(crate) check_requested: Arc<Notify>,
    /// Apps that the configuration lists, as of the last check, or `None`
    /// before the first check read the configuration.
    managed: Arc<std::sync::Mutex<Option<BTreeSet<String>>>>,
    /// Ports of the exports of the apps, as of the last check or a later
    /// confirmation with Rugix Ctrl.
    exports: AppExportPorts,
}

impl AppControl {
    /// Share the device lock with the system update integration.
    pub(crate) fn new(device_lock: Arc<Mutex<()>>) -> Self {
        Self {
            device_lock,
            ..Self::default()
        }
    }

    /// Ports of the exports of the apps, to which the agent permits TCP
    /// forwarding with `allow-exports`.
    pub(crate) fn exports(&self) -> &AppExportPorts {
        &self.exports
    }

    fn managed_apps(&self) -> Option<BTreeSet<String>> {
        self.managed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_managed_apps(&self, apps: BTreeSet<String>) {
        *self
            .managed
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(apps);
    }
}

/// Rugix Apps settings from the agent configuration.
#[derive(Debug, Clone)]
pub(crate) struct RugixAppsSettings {
    /// Architecture that selects the bundles the device installs.
    arch: String,
    check_interval: Duration,
    /// Maximum random delay of scheduled checks.
    check_jitter: Duration,
    /// Pass the bundle hash from the asset metadata to Rugix Ctrl.
    use_bundle_hash: bool,
    /// Number of previously active generations to keep, unless the `gc`
    /// policy sets it.
    gc_keep: u32,
    /// Report the exports of the apps and permit TCP forwarding to their
    /// ports.
    pub(crate) allow_exports: bool,
}

/// Read the Rugix Apps settings from the agent configuration, if enabled.
pub(crate) fn settings(config: &Config) -> Option<RugixAppsSettings> {
    let apps = config
        .integrations
        .as_ref()?
        .rugix
        .as_ref()?
        .apps
        .as_ref()
        .filter(|apps| apps.enabled == Some(true))?;
    Some(RugixAppsSettings {
        arch: apps
            .arch
            .as_deref()
            .unwrap_or(std::env::consts::ARCH)
            .to_owned(),
        check_interval: apps
            .check_interval_secs
            .map_or(DEFAULT_CHECK_INTERVAL, Duration::from_secs),
        check_jitter: apps
            .check_jitter_secs
            .map_or(DEFAULT_CHECK_JITTER, Duration::from_secs),
        use_bundle_hash: apps.use_bundle_hash.unwrap_or(false),
        gc_keep: apps
            .gc
            .as_ref()
            .and_then(|gc| gc.keep)
            .unwrap_or(DEFAULT_GC_KEEP),
        allow_exports: apps.allow_exports.unwrap_or(false),
    })
}

/// Check the apps until cancelled.
///
/// The first check runs immediately. `check_requested` wakes the loop for an
/// immediate check. Other checks wait for a random delay of up to the configured
/// jitter. `cancellation` stops the loop between checks and before changes of
/// the device, and interrupts the installation of a bundle. Other changes in
/// progress run to completion, so the caller must await the loop. A lost
/// connection to Nexigon Hub interrupts neither.
pub(crate) async fn run(
    settings: RugixAppsSettings,
    link: HubLink,
    device_id: DeviceId,
    control: AppControl,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let check_interval = settings.check_interval;
    let check_jitter = settings.check_jitter;
    let check_requested = control.check_requested.clone();
    let mut checker = Checker::new(
        settings,
        link.executor(),
        device_id,
        control,
        cancellation.clone(),
    );
    while !cancellation.is_cancelled() {
        let sessions = link.sessions();
        // A panicking check must not end the integration or the agent.
        let delay = match AssertUnwindSafe(checker.check()).catch_unwind().await {
            Ok(Ok(next_attempt_at)) => Some(next_check_delay(next_attempt_at, check_interval)),
            Ok(Err(error)) => {
                warn!(error = format!("{error:#}"), "app check failed");
                None
            }
            Err(payload) => {
                let panic = crate::run::panic_message(payload);
                error!(panic, "app check panicked");
                None
            }
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(()),
            () = check_requested.notified() => info!("app check requested"),
            () = wait_for_check(&link, sessions, delay, check_interval, check_jitter) => {}
        }
    }
    Ok(())
}
