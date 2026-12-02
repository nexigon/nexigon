//! Management of systemd units.
//!
//! When enabled in the agent configuration, the agent implements the systemd
//! integration with Nexigon Hub. [`run`] keeps the units listed in
//! `dev.nexigon.systemd.config` in their desired states and publishes the
//! state of the units in `dev.nexigon.systemd.status` when it changes,
//! together with a device event for every unit that it newly observes as
//! failed. The [`commands`] list, inspect, start, stop, restart, and reload
//! units and read their logs.
//!
//! The agent talks to systemd through the system bus ([`bus`]). [`SystemdControl`]
//! shares the connection between the loop and the commands, and the loop
//! connects again if the system bus closes it.
//! [`access::UnitAccess`] hides the units that the configuration denies and
//! protects the agent's own unit from changes.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use futures::FutureExt;
use futures::StreamExt;
use nexigon_ids::ids::DeviceId;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::config::Config;
use crate::hub_link::HubLink;

mod access;
mod bus;
pub(crate) mod commands;
mod logs;
mod status;

use access::AccessDenied;
use access::UnitAccess;
use bus::Systemd;
use bus::Unit;
use status::Checker;

/// Default time between checks of the desired state.
const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Time for which changes of units settle before the status is published.
const SETTLE_DELAY: Duration = Duration::from_secs(1);
/// Delay before connecting to systemd again after the connection failed.
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(30);

/// systemd settings from the agent configuration.
#[derive(Debug, Clone)]
pub(crate) struct SystemdSettings {
    /// Unit names and patterns to which access is denied.
    deny: Vec<String>,
    check_interval: Duration,
}

/// Read the systemd settings from the agent configuration, if enabled.
pub(crate) fn settings(config: &Config) -> Option<SystemdSettings> {
    let systemd = config
        .integrations
        .as_ref()?
        .systemd
        .as_ref()
        .filter(|systemd| systemd.enabled == Some(true))?;
    Some(SystemdSettings {
        deny: systemd
            .deny
            .iter()
            .flatten()
            .map(|pattern| pattern.to_string())
            .collect(),
        check_interval: systemd
            .check_interval_secs
            .map_or(DEFAULT_CHECK_INTERVAL, Duration::from_secs),
    })
}

/// State that the loop shares with the commands.
#[derive(Clone)]
pub(crate) struct SystemdControl {
    settings: Arc<SystemdSettings>,
    /// Connection to systemd, established on first use.
    connected: Arc<Mutex<Option<Arc<Connected>>>>,
    /// Wakes the loop for an immediate check.
    pub(crate) check_requested: Arc<Notify>,
}

/// Connection to systemd and the access that the integration has.
struct Connected {
    systemd: Systemd,
    access: UnitAccess,
}

impl SystemdControl {
    pub(crate) fn new(settings: SystemdSettings) -> Self {
        Self {
            settings: Arc::new(settings),
            connected: Arc::new(Mutex::new(None)),
            check_requested: Arc::new(Notify::new()),
        }
    }

    /// Connect to systemd unless already connected.
    async fn connected(&self) -> anyhow::Result<Arc<Connected>> {
        let mut connected = self.connected.lock().await;
        if let Some(connected) = &*connected {
            return Ok(connected.clone());
        }
        let systemd = Systemd::connect().await?;
        let own_unit = systemd.unit_of_process(std::process::id()).await?;
        match &own_unit {
            Some(unit) => info!(unit, "the agent runs in a systemd unit"),
            None => info!("the agent does not run in a systemd unit"),
        }
        let established = Arc::new(Connected {
            systemd,
            access: UnitAccess::new(self.settings.deny.clone(), own_unit),
        });
        *connected = Some(established.clone());
        Ok(established)
    }

    /// Forget a connection that the system bus closed, so that the next use
    /// connects again.
    async fn forget(&self, closed: &Arc<Connected>) {
        let mut connected = self.connected.lock().await;
        if connected
            .as_ref()
            .is_some_and(|connected| Arc::ptr_eq(connected, closed))
        {
            *connected = None;
        }
    }
}

/// Unit that the integration may report.
struct ReadableUnit {
    unit: Unit,
    /// Name under which the unit was requested.
    requested: String,
    /// Primary name of the unit, which differs from `requested` for aliases.
    id: String,
}

impl Connected {
    /// Load a unit that the integration may report under the requested name
    /// and its primary name.
    async fn load_readable(&self, name: &str) -> anyhow::Result<ReadableUnit> {
        self.access.check_read(name)?;
        let unit = self.systemd.load(name).await?;
        let id = unit.id().await?;
        if id != name {
            self.access.check_read(&id)?;
        }
        Ok(ReadableUnit {
            unit,
            requested: name.to_owned(),
            id,
        })
    }

    /// Whether the integration may change a unit.
    fn check_change(&self, unit: &ReadableUnit) -> Result<(), AccessDenied> {
        self.access.check_protected(&[&unit.requested, &unit.id])
    }
}

/// Keep the units in their desired states and publish their status until
/// cancelled.
///
/// The first check runs once systemd is reachable. `check_requested` wakes the
/// loop for an immediate check. Changes of units publish the status without a
/// check of the desired states, and a session that starts after a failed
/// iteration runs it again. If the connection to systemd fails, the loop
/// connects again after a delay.
pub(crate) async fn run(
    control: SystemdControl,
    link: HubLink,
    device_id: DeviceId,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let mut checker = Checker::new(link.executor(), device_id);
    while !cancellation.is_cancelled() {
        if let Err(error) = watch(&control, &link, &mut checker, &cancellation).await {
            warn!(
                error = format!("{error:#}"),
                "failed to watch systemd, connecting again"
            );
        }
        tokio::select! {
            () = cancellation.cancelled() => {}
            () = tokio::time::sleep(CONNECT_RETRY_DELAY) => {}
        }
    }
    Ok(())
}

/// Watch the units through one connection to systemd until cancelled or until
/// the connection fails.
async fn watch(
    control: &SystemdControl,
    link: &HubLink,
    checker: &mut Checker,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    let connected = control.connected().await?;
    let mut changes = match connected.systemd.unit_changes().await {
        Ok(changes) => changes,
        Err(error) => {
            control.forget(&connected).await;
            return Err(error);
        }
    };
    let check_interval = control.settings.check_interval;
    let mut check_due = true;
    let mut next_check_at = Instant::now();
    while !cancellation.is_cancelled() {
        let sessions = link.sessions();
        // A panicking iteration must not end the integration or the agent.
        let (outcome, iteration) = if check_due {
            next_check_at = Instant::now() + check_interval;
            let outcome = AssertUnwindSafe(checker.check(&connected))
                .catch_unwind()
                .await;
            (outcome, "systemd check")
        } else {
            let outcome = AssertUnwindSafe(checker.publish(&connected))
                .catch_unwind()
                .await;
            (outcome, "systemd status refresh")
        };
        let succeeded = match outcome {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                warn!(error = format!("{error:#}"), "{iteration} failed");
                false
            }
            Err(payload) => {
                error!(
                    panic = crate::run::panic_message(payload),
                    "{iteration} panicked"
                );
                false
            }
        };
        check_due = false;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {}
            () = control.check_requested.notified() => {
                info!("systemd check requested");
                check_due = true;
            }
            () = tokio::time::sleep_until(next_check_at) => check_due = true,
            () = link.connected_after(sessions), if !succeeded => {}
            change = changes.next() => {
                let drained = async {
                    change.context("the system bus closed the connection")??;
                    // Units usually change in bursts, such as while a job runs.
                    tokio::time::sleep(SETTLE_DELAY).await;
                    while let Some(change) = changes.next().now_or_never().flatten() {
                        change?;
                    }
                    anyhow::Ok(())
                };
                if let Err(error) = drained.await {
                    control.forget(&connected).await;
                    return Err(error.context("failed to receive changes of units"));
                }
            }
        }
    }
    Ok(())
}
