//! Desired states and status of units.
//!
//! [`Checker::check`] reads `dev.nexigon.systemd.config`, starts and stops the
//! managed units to bring them into their desired states, and publishes the
//! status. [`Checker::publish`] publishes the status without changing units,
//! after systemd announced a change. The status is published only when it
//! changed, and the checker publishes a device event for every unit that
//! fails while it observes the units.
//!
//! While Nexigon Hub is unreachable, the checker keeps the units in the
//! desired states of the configuration that it read last.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use nexigon_api::types::devices::DeviceEventSeverity;
use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::systemd::SystemdActiveState;
use nexigon_api::types::systemd::SystemdConfig;
use nexigon_api::types::systemd::SystemdLoadState;
use nexigon_api::types::systemd::SystemdManagedUnitStatus;
use nexigon_api::types::systemd::SystemdStatus;
use nexigon_api::types::systemd::SystemdUnitDesiredState;
use nexigon_api::types::systemd::SystemdUnitError;
use nexigon_api::types::systemd::SystemdUnitErrorCode;
use nexigon_api::types::systemd::SystemdUnitState;
use nexigon_ids::ids::DeviceId;
use tracing::info;
use tracing::warn;

use super::AccessDenied;
use super::Connected;
use super::bus::JobKind;
use super::bus::parse_state;
use crate::hub_link::HubExecutor;
use crate::reconcile::hub::FORMAT_VERSION;
use crate::reconcile::hub::Hub;
use crate::reconcile::hub::check_format;
use crate::reconcile::hub::truncate_event_text;

/// Property with the desired states of units.
const CONFIG_PROPERTY: &str = "dev.nexigon.systemd.config";
/// Property with the status of units.
const STATUS_PROPERTY: &str = "dev.nexigon.systemd.status";
/// Category of the device events of the integration.
const EVENT_CATEGORY: &str = "systemd";
/// Time after which a job of a check fails.
const JOB_TIMEOUT: Duration = Duration::from_secs(90);

/// Checks of the desired states and publications of the status.
pub(crate) struct Checker {
    hub: Hub,
    /// Configuration read last.
    config: Option<ObservedConfig>,
    /// Why the managed units are not in their desired states, by unit.
    unit_errors: BTreeMap<String, SystemdUnitError>,
    /// Status published last, encoded as JSON.
    published: Option<serde_json::Value>,
    /// Units that failed when the checker looked last, or `None` before it
    /// looked the first time.
    failed: Option<BTreeSet<String>>,
}

/// Configuration and the version of the property it was read from.
struct ObservedConfig {
    /// Desired states, unless the configuration cannot be applied.
    units: BTreeMap<String, SystemdUnitDesiredState>,
    version: Option<u64>,
    /// Why the configuration cannot be applied, if it cannot.
    error: Option<String>,
}

impl Checker {
    pub(crate) fn new(executor: HubExecutor, device_id: DeviceId) -> Self {
        Self {
            hub: Hub::new(executor, device_id),
            config: None,
            unit_errors: BTreeMap::new(),
            published: None,
            failed: None,
        }
    }

    /// Bring the managed units into their desired states and publish the
    /// status.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn check(&mut self, connected: &Connected) -> anyhow::Result<()> {
        match self.hub.property(CONFIG_PROPERTY).await {
            Ok(property) => self.config = Some(read_config(property.as_ref())),
            Err(error) => warn!(
                error = format!("{error:#}"),
                "failed to read the systemd configuration, applying the last one read"
            ),
        }
        self.unit_errors.clear();
        if let Some(config) = &self.config {
            for (unit, desired) in &config.units {
                if let Err(error) = apply(connected, unit, desired).await {
                    self.unit_errors.insert(unit.clone(), error);
                }
            }
        }
        self.publish(connected).await
    }

    /// Publish the status if it changed, and an event for every unit that
    /// failed since the checker looked last.
    ///
    /// The first status is the baseline, and a unit that fails and recovers
    /// between two looks produces no event. Events are best effort: an event
    /// that cannot be delivered is not sent again.
    pub(crate) async fn publish(&mut self, connected: &Connected) -> anyhow::Result<()> {
        let status = self.status(connected).await?;
        let failed = status
            .failed_units
            .iter()
            .map(|unit| unit.unit.to_string())
            .collect::<BTreeSet<_>>();
        if let Some(previous) = self.failed.replace(failed) {
            for unit in status
                .failed_units
                .iter()
                .filter(|unit| !previous.contains(&*unit.unit))
            {
                self.report_failure(unit).await;
            }
        }
        let value = serde_json::to_value(&status)?;
        if self.published.as_ref() == Some(&value) {
            return Ok(());
        }
        self.hub.set_property(STATUS_PROPERTY, &value, None).await?;
        info!("published the systemd status");
        self.published = Some(value);
        Ok(())
    }

    /// Current status of the units.
    async fn status(&self, connected: &Connected) -> anyhow::Result<SystemdStatus> {
        let Connected { systemd, access } = connected;
        let mut failed_units = Vec::new();
        for unit in systemd.list_units().await? {
            if !matches!(unit.active, SystemdActiveState::Failed)
                || access.check_read(&unit.name).is_err()
            {
                continue;
            }
            let state_changed_at = logged(
                &unit.name,
                async { systemd.unit_at(unit.path).await?.state_changed_at().await }.await,
            )
            .flatten();
            failed_units.push(
                SystemdUnitState::new(unit.name, unit.active, unit.sub)
                    .with_description(Some(unit.description.into()))
                    .with_state_changed_at(state_changed_at.map(Into::into)),
            );
        }
        failed_units.sort_by(|a, b| a.unit.cmp(&b.unit));
        let mut managed_units = sidex::types::Map::new();
        if let Some(config) = &self.config {
            for (unit, desired) in &config.units {
                let status = self.managed_status(connected, unit, desired.clone()).await;
                managed_units.insert(unit.as_str().into(), status);
            }
        }
        let system_state = logged("systemd", systemd.system_state().await);
        let version = logged("systemd", systemd.version().await);
        Ok(SystemdStatus::new(failed_units.into(), managed_units)
            .with_format_version(Some(FORMAT_VERSION))
            .with_config_version(self.config.as_ref().and_then(|config| config.version))
            .with_last_error(
                self.config
                    .as_ref()
                    .and_then(|config| config.error.clone())
                    .map(Into::into),
            )
            .with_systemd_version(version.map(Into::into))
            .with_system_state(system_state.as_deref().map(parse_state)))
    }

    /// Status of a managed unit.
    async fn managed_status(
        &self,
        connected: &Connected,
        unit: &str,
        desired: SystemdUnitDesiredState,
    ) -> SystemdManagedUnitStatus {
        // The error of the last check takes precedence over read errors.
        let check_error = self.unit_errors.get(unit).cloned();
        let status = SystemdManagedUnitStatus::new(desired);
        let loaded = match connected.load_readable(unit).await {
            Ok(loaded) => loaded,
            Err(error) => {
                return status.with_error(check_error.or_else(|| Some(error_of(error))));
            }
        };
        let load = logged(unit, loaded.unit.load_state().await);
        let active = logged(unit, loaded.unit.active_state().await);
        let sub = logged(unit, loaded.unit.sub_state().await);
        let read_error = (load.is_none() || active.is_none() || sub.is_none()).then(|| {
            unit_error(
                SystemdUnitErrorCode::ReadFailed,
                format!("failed to read the state of {unit}"),
            )
        });
        status
            .with_error(check_error.or(read_error))
            .with_load(load)
            .with_active(active)
            .with_sub(sub.map(Into::into))
    }

    async fn report_failure(&mut self, unit: &SystemdUnitState) {
        warn!(unit = %unit.unit, "unit failed");
        let mut attributes = sidex::types::Map::new();
        attributes.insert("unit".into(), unit.unit.to_string().into());
        attributes.insert("subState".into(), unit.sub.to_string().into());
        let message = format!("Unit {} failed", unit.unit);
        self.hub
            .event(
                EVENT_CATEGORY,
                DeviceEventSeverity::Error,
                truncate_event_text(&message),
                attributes,
            )
            .await;
    }
}

/// Read the desired states from the configuration property.
fn read_config(property: Option<&DeviceProperty>) -> ObservedConfig {
    let version = property.map(|property| property.version);
    let invalid = |error: String| ObservedConfig {
        units: BTreeMap::new(),
        version,
        error: Some(error),
    };
    let Some(property) = property else {
        return ObservedConfig {
            units: BTreeMap::new(),
            version,
            error: None,
        };
    };
    let value = match serde_json::to_value(&property.value) {
        Ok(value) => value,
        Err(error) => return invalid(format!("The configuration is invalid: {error}")),
    };
    if let Err(unsupported) = check_format(&value) {
        return invalid(unsupported.config_message());
    }
    let config: SystemdConfig = match serde_json::from_value(value) {
        Ok(config) => config,
        Err(error) => return invalid(format!("The configuration is invalid: {error}")),
    };
    ObservedConfig {
        units: config
            .units
            .into_iter()
            .flatten()
            .map(|(unit, config)| {
                (
                    unit.to_string(),
                    config.state.unwrap_or(SystemdUnitDesiredState::Running),
                )
            })
            .collect(),
        version,
        error: None,
    }
}

/// Bring a unit into its desired state.
async fn apply(
    connected: &Connected,
    unit: &str,
    desired: &SystemdUnitDesiredState,
) -> Result<(), SystemdUnitError> {
    // The job that brings the unit into its desired state, and whether an
    // activation state requires it.
    let (kind, required): (JobKind, fn(&SystemdActiveState) -> bool) = match desired {
        SystemdUnitDesiredState::Running => (JobKind::Start, |active| {
            matches!(
                active,
                SystemdActiveState::Inactive | SystemdActiveState::Failed
            )
        }),
        SystemdUnitDesiredState::Stopped => (JobKind::Stop, |active| {
            matches!(
                active,
                SystemdActiveState::Active
                    | SystemdActiveState::Activating
                    | SystemdActiveState::Reloading
                    | SystemdActiveState::Refreshing
            )
        }),
        SystemdUnitDesiredState::Other(state) => {
            return Err(unit_error(
                SystemdUnitErrorCode::UnsupportedState,
                format!("The desired state {state} is unknown to this version of the agent."),
            ));
        }
    };
    let loaded = connected.load_readable(unit).await.map_err(error_of)?;
    connected
        .check_change(&loaded)
        .map_err(|denied| unit_error(denied.code(), denied.to_string()))?;
    let read_failed =
        |error: anyhow::Error| unit_error(SystemdUnitErrorCode::ReadFailed, format!("{error:#}"));
    if matches!(
        loaded.unit.load_state().await.map_err(read_failed)?,
        SystemdLoadState::NotFound
    ) {
        return Err(unit_error(
            SystemdUnitErrorCode::NotFound,
            format!("systemd does not know {unit}."),
        ));
    }
    if !required(&loaded.unit.active_state().await.map_err(read_failed)?) {
        return Ok(());
    }
    info!(
        unit = loaded.id,
        ?kind,
        "bringing unit into its desired state"
    );
    connected
        .systemd
        .run_job(kind, &loaded.id, JOB_TIMEOUT)
        .await
        .map_err(|error| unit_error(SystemdUnitErrorCode::JobFailed, format!("{error:#}")))
}

/// Why a unit cannot be read or changed.
fn error_of(error: anyhow::Error) -> SystemdUnitError {
    match error.downcast::<AccessDenied>() {
        Ok(denied) => unit_error(denied.code(), denied.to_string()),
        Err(error) => unit_error(SystemdUnitErrorCode::ReadFailed, format!("{error:#}")),
    }
}

/// The value of a successful read, or `None` after logging why the read of a
/// property of `subject` failed.
fn logged<T>(subject: &str, result: anyhow::Result<T>) -> Option<T> {
    result
        .inspect_err(|error| {
            warn!(
                subject,
                error = format!("{error:#}"),
                "failed to read systemd"
            )
        })
        .ok()
}

fn unit_error(code: SystemdUnitErrorCode, message: String) -> SystemdUnitError {
    SystemdUnitError::new(code).with_message(Some(message.into()))
}
