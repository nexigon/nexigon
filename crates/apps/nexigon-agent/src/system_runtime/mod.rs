//! Components and health of the device through the System Runtime Specification.
//!
//! When enabled in the agent configuration, the agent reads the records that
//! the parts of the device publish according to the
//! [System Runtime Specification](https://github.com/rugix/system-runtime-spec),
//! checks the compatibility of the components, and evaluates the health graph.
//! [`run`] evaluates the records periodically and publishes the results in
//! `dev.nexigon.system-runtime.report` and the health of the device in
//! `dev.nexigon.system.health`. To limit the writes to Nexigon Hub, it publishes
//! when the results change or the `nexigon.system-runtime.refresh` command runs.
//! It also tries to refresh unchanged reports after a configurable interval,
//! which defaults to 30 minutes.
//!
//! Each report carries since when the device and its checks have their states
//! and their recent changes, which [`history`] derives from the previous report
//! in Nexigon Hub. The agent attempts to publish each batch of up to 20 changes
//! once as device events in the `system-runtime` category. Events carry `state`
//! and, when available, `node` and `previous`. Warnings and errors can appear in
//! **Recent Alerts**.
//!
//! The agent also publishes its own records, which [`agent_records`]
//! describes. They start with the agent rather than with the first connection,
//! so that they report a missing connection, too.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use nexigon_api::types::devices::DeviceEvent;
use nexigon_api::types::devices::DeviceEventSeverity;
use nexigon_api::types::devices::GetDevicePropertyAction;
use nexigon_api::types::devices::GetDevicePropertyOutput;
use nexigon_api::types::devices::PublishDeviceEventsAction;
use nexigon_api::types::devices::SetDevicePropertyAction;
use nexigon_api::types::errors::ActionError;
use nexigon_api::types::errors::ActionErrorKind;
use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_api::types::properties::DeviceHealth;
use nexigon_api::types::properties::DeviceHealthIssue;
use nexigon_api::types::system_runtime::SystemRuntimeHealthChange;
use nexigon_api::types::system_runtime::SystemRuntimeHealthState;
use nexigon_api::types::system_runtime::SystemRuntimeReport;
use nexigon_ids::Generate;
use nexigon_ids::ids::DeviceEventId;
use nexigon_ids::ids::DeviceId;
use nexigon_rpc::ExecuteError;
use system_runtime_spec::HealthEvaluationOptions;
use system_runtime_spec::HealthState;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::config::Config;
use crate::handlers::CommandRegistry;
use crate::hub_link::HubExecutor;
use crate::hub_link::HubLink;
use crate::reconcile::hub::check_format;

pub(crate) mod agent_records;
mod history;
mod report;

use report::ReportKey;

/// Device command that requests publishing the report.
pub(crate) const REFRESH_COMMAND: &str = "nexigon.system-runtime.refresh";

/// Share the report loop's wakeup with the refresh command.
pub(crate) fn register(registry: &mut CommandRegistry, refresh_requested: Arc<Notify>) {
    registry.register_notification(
        DeviceCommandDescriptor::new(REFRESH_COMMAND)
            .with_description(Some(
                "Evaluate the components and health of the device and report them.".into(),
            ))
            .with_category(Some("System Runtime".into())),
        refresh_requested,
    );
}

const REPORT_PROPERTY: &str = "dev.nexigon.system-runtime.report";
const HEALTH_PROPERTY: &str = "dev.nexigon.system.health";
/// Category of the events about changes of the health.
const EVENT_CATEGORY: &str = "system-runtime";

const DEFAULT_ROOT: &str = "/";
const DEFAULT_EVALUATION_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_BOOT_GRACE_SECS: u64 = 120;
const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// System Runtime settings from the agent configuration.
#[derive(Debug, Clone)]
pub(crate) struct SystemRuntimeSettings {
    /// Directory below which the agent reads and writes records.
    pub(crate) root: PathBuf,
    /// ID of the health node that represents the device.
    health_node: Option<String>,
    evaluation_interval: Duration,
    evaluation_options: HealthEvaluationOptions,
    refresh_interval: Duration,
    /// Whether the agent publishes its own records.
    pub(crate) agent_records: bool,
}

/// Read the System Runtime settings from the agent configuration, if enabled.
pub(crate) fn settings(config: &Config) -> anyhow::Result<Option<SystemRuntimeSettings>> {
    let Some(integration) = config
        .integrations
        .as_ref()
        .and_then(|integrations| integrations.system_runtime.as_ref())
        .filter(|integration| integration.enabled == Some(true))
    else {
        return Ok(None);
    };
    let evaluation_interval = integration
        .evaluation_interval_secs
        .unwrap_or(DEFAULT_EVALUATION_INTERVAL.as_secs());
    let refresh_interval = integration
        .refresh_interval_secs
        .unwrap_or(DEFAULT_REFRESH_INTERVAL.as_secs());
    if evaluation_interval == 0 {
        bail!("evaluation-interval-secs must be at least 1");
    }
    if refresh_interval == 0 {
        bail!("refresh-interval-secs must be at least 1");
    }
    Ok(Some(SystemRuntimeSettings {
        root: integration
            .root
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT)),
        health_node: integration.health_node.clone().map(Into::into),
        evaluation_interval: Duration::from_secs(evaluation_interval),
        evaluation_options: HealthEvaluationOptions {
            default_boot_grace_ms: Some(
                integration
                    .default_boot_grace_secs
                    .unwrap_or(DEFAULT_BOOT_GRACE_SECS)
                    .saturating_mul(1_000),
            ),
        },
        refresh_interval: Duration::from_secs(refresh_interval),
        agent_records: integration.agent_records.unwrap_or(true),
    }))
}

/// Evaluate the records and publish the results until cancelled.
///
/// The first evaluation runs immediately. `refresh_requested` requests an
/// evaluation whose results the loop publishes even if they did not change.
/// A publication that fails, for example while the agent is disconnected, is
/// repeated after the next evaluation. A rejected publication
/// is repeated only when the results change or a refresh is due. Before the
/// first publication, the loop reads the previous report from Nexigon Hub to
/// continue its history.
pub(crate) async fn run(
    settings: SystemRuntimeSettings,
    link: HubLink,
    device_id: DeviceId,
    refresh_requested: Arc<Notify>,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let mut executor = link.executor();
    // Results and time of the last successful or rejected publication.
    let mut last_publication: Option<(ReportKey, Instant)> = None;
    // Previous report, once read from Nexigon Hub.
    let mut previous: Option<Option<SystemRuntimeReport>> = None;
    // Changes not yet published as events, oldest first.
    let mut pending_changes = Vec::new();
    let mut refresh = false;
    loop {
        let evaluation = {
            let root = settings.root.clone();
            let health_node = settings.health_node.clone();
            let options = settings.evaluation_options;
            tokio::task::spawn_blocking(move || {
                report::evaluate(&root, health_node.as_deref(), options)
            })
        };
        match evaluation
            .await
            .expect("evaluating the records does not panic")
        {
            Ok(mut report) => {
                if previous.is_none() {
                    previous = read_previous(&mut executor, &device_id).await;
                }
                // Without the previous report, the history would restart.
                if let Some(previous) = &mut previous {
                    // The history follows every evaluation, so that it records
                    // when changes happen even while the agent is disconnected.
                    pending_changes.extend(history::carry(previous.as_ref(), &mut report));
                    let excess = pending_changes
                        .len()
                        .saturating_sub(history::DEFAULT_MAX_CHANGES);
                    pending_changes.drain(..excess);
                    *previous = Some(report.clone());
                    let key = ReportKey::of(&report);
                    let due = refresh
                        || last_publication.as_ref().is_none_or(|(last_key, at)| {
                            *last_key != key || at.elapsed() >= settings.refresh_interval
                        });
                    if due {
                        match publish(&mut executor, &device_id, &report).await {
                            Publication::Published | Publication::Rejected => {
                                publish_changes(&mut executor, &device_id, &pending_changes).await;
                                pending_changes.clear();
                                last_publication = Some((key, Instant::now()));
                                refresh = false;
                            }
                            Publication::Failed => {}
                        }
                    }
                }
            }
            Err(error) => warn!(%error, "failed to evaluate the System Runtime records"),
        }
        tokio::select! {
            () = cancellation.cancelled() => return Ok(()),
            () = refresh_requested.notified() => {
                info!("System Runtime report requested");
                refresh = true;
            }
            () = tokio::time::sleep(settings.evaluation_interval) => {}
        }
    }
}

/// Outcome of publishing a report.
enum Publication {
    /// Nexigon Hub stored the report and the health of the device.
    Published,
    /// At least one property was rejected locally or by Nexigon Hub.
    Rejected,
    /// The properties could not be sent, for example because the agent is
    /// disconnected, or Nexigon Hub failed temporarily.
    Failed,
}

/// Publish the health of the device and the report.
///
/// The health comes first and does not depend on the report, so that a report
/// that Nexigon Hub rejects, for example because of its size, does not keep
/// the status of the device outdated.
async fn publish(
    executor: &mut HubExecutor,
    device_id: &DeviceId,
    report: &SystemRuntimeReport,
) -> Publication {
    let health = device_health(report);
    let mut publication = Publication::Published;
    for (name, value) in [
        (HEALTH_PROPERTY, serde_json::to_value(health)),
        (REPORT_PROPERTY, serde_json::to_value(report)),
    ] {
        let value = value.expect("property values consist of JSON-serializable values");
        let update = executor
            .execute(SetDevicePropertyAction::new(
                device_id.clone(),
                name.to_owned(),
                value.into(),
            ))
            .await;
        match update {
            Ok(Ok(_)) => {}
            Ok(Err(error)) if is_transient(&error) => {
                debug!(property = name, message = %error.message, "failed to publish property");
                return Publication::Failed;
            }
            Ok(Err(error)) => {
                warn!(property = name, message = %error.message, "property update rejected");
                publication = Publication::Rejected;
            }
            Err(error @ ExecuteError::InputTooLarge(_)) => {
                warn!(property = name, %error, "property update rejected");
                publication = Publication::Rejected;
            }
            Err(error) => {
                debug!(property = name, %error, "failed to publish property");
                return Publication::Failed;
            }
        }
    }
    publication
}

/// Health of the device in `dev.nexigon.system.health`.
fn device_health(report: &SystemRuntimeReport) -> DeviceHealth {
    let issues = report
        .device
        .issues
        .iter()
        .map(|id| {
            let node = report.health_nodes.iter().find(|node| node.id == *id);
            DeviceHealthIssue::new(
                id.clone(),
                report::device_status(node.map_or(HealthState::Unknown, report::node_state)),
            )
            .with_label(node.and_then(|node| node.label.clone()))
            .with_since(node.and_then(|node| node.since))
        })
        .collect::<Vec<_>>();
    DeviceHealth::new(report::device_status(report::device_state(&report.device)))
        .with_since(report.device.since)
        .with_issues(Some(issues.into()))
}

/// Read the report in Nexigon Hub, or return `None` if it cannot be read now.
///
/// Returns `Some(None)` if there is no report or the agent cannot use it.
async fn read_previous(
    executor: &mut HubExecutor,
    device_id: &DeviceId,
) -> Option<Option<SystemRuntimeReport>> {
    let output = executor
        .execute(GetDevicePropertyAction::new(
            device_id.clone(),
            REPORT_PROPERTY.to_owned(),
        ))
        .await;
    match output {
        Ok(Ok(GetDevicePropertyOutput::Found(property))) => {
            let value = serde_json::Value::from(property.value);
            if let Err(error) = check_format(&value) {
                warn!(%error, "ignoring the history of the previous report");
                return Some(None);
            }
            match serde_json::from_value(value) {
                Ok(report) => Some(Some(report)),
                Err(error) => {
                    warn!(%error, "ignoring the history of the previous report");
                    Some(None)
                }
            }
        }
        Ok(Ok(GetDevicePropertyOutput::NotFound)) => Some(None),
        Ok(Err(error)) if is_transient(&error) => {
            debug!(message = %error.message, "failed to read the previous report");
            None
        }
        Ok(Err(error)) => {
            warn!(message = %error.message, "ignoring the history of the previous report");
            Some(None)
        }
        Err(error) => {
            debug!(%error, "failed to read the previous report");
            None
        }
    }
}

/// Publish health changes as device events.
///
/// Each batch gets one attempt. Publication failures are logged.
async fn publish_changes(
    executor: &mut HubExecutor,
    device_id: &DeviceId,
    changes: &[SystemRuntimeHealthChange],
) {
    if changes.is_empty() {
        return;
    }
    let events = changes.iter().map(change_event).collect::<Vec<_>>();
    let action = PublishDeviceEventsAction::new(device_id.clone(), events.into());
    match executor.execute(action).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => warn!(message = %error.message, "health events rejected"),
        Err(error) => debug!(%error, "failed to publish health events"),
    }
}

/// Device event about a change of the health of the device or of a check.
fn change_event(change: &SystemRuntimeHealthChange) -> DeviceEvent {
    let state = state_name(&change.state);
    let mut attributes = sidex::types::Map::new();
    attributes.insert("state".into(), serde_json::Value::from(state).into());
    let subject = match &change.node {
        Some(node) => {
            attributes.insert("node".into(), serde_json::Value::from(node.as_str()).into());
            format!("Check {}", change.label.as_deref().unwrap_or(node))
        }
        None => "Device".to_owned(),
    };
    let message = match &change.previous {
        Some(previous) => {
            let previous = state_name(previous);
            attributes.insert("previous".into(), serde_json::Value::from(previous).into());
            format!("{subject} is {state} (was {previous}).")
        }
        None => format!("{subject} is {state}."),
    };
    let severity = match change.state {
        SystemRuntimeHealthState::Healthy => DeviceEventSeverity::Info,
        SystemRuntimeHealthState::Unhealthy => DeviceEventSeverity::Error,
        _ => DeviceEventSeverity::Warning,
    };
    DeviceEvent::new(
        DeviceEventId::generate(),
        severity,
        message.into(),
        attributes,
        change.at,
    )
    .with_category(Some(EVENT_CATEGORY.into()))
}

fn state_name(state: &SystemRuntimeHealthState) -> &str {
    match state {
        SystemRuntimeHealthState::Healthy => "healthy",
        SystemRuntimeHealthState::Degraded => "degraded",
        SystemRuntimeHealthState::Unhealthy => "unhealthy",
        SystemRuntimeHealthState::Unknown => "unknown",
        SystemRuntimeHealthState::Other(other) => other,
    }
}

/// Whether an action may succeed when repeated later.
fn is_transient(error: &ActionError) -> bool {
    matches!(
        error.kind,
        ActionErrorKind::Internal | ActionErrorKind::RateLimited | ActionErrorKind::Unavailable
    )
}
