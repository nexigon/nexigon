//! Commands of the systemd integration.
//!
//! [`register`] adds the commands to the command registry. They list units,
//! show the details of a unit, start, stop, restart, and reload units, return
//! the journal records of a unit, and request an immediate check. Denied units
//! are hidden from all commands, and the agent's own unit cannot be changed.
//! The commands that change a unit wait until its job finishes. An interactive
//! invocation of the logs command that requests a stream follows the journal
//! until the caller ends it.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_api::types::properties::DeviceCommandStream;
use nexigon_api::types::systemd::SystemdLogsInput;
use nexigon_api::types::systemd::SystemdUnitDetails;
use nexigon_api::types::systemd::SystemdUnitInput;
use nexigon_api::types::systemd::SystemdUnitSummary;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use tracing::warn;

use super::SystemdControl;
use super::bus::JobKind;
use super::logs;
use crate::handlers::CommandRegistry;

/// Command that requests an immediate check.
const CHECK_COMMAND: &str = "nexigon.systemd.check";
/// Command that lists the units.
const LIST_UNITS_COMMAND: &str = "nexigon.systemd.list-units";
/// Command that returns the details of a unit.
const GET_UNIT_COMMAND: &str = "nexigon.systemd.get-unit";
/// Command that returns the journal records of a unit.
const LOGS_COMMAND: &str = "nexigon.systemd.logs";
/// Category of the commands.
const CATEGORY: &str = "systemd";
/// Time after which a command that changes a unit stops waiting for its job.
const JOB_TIMEOUT: Duration = Duration::from_secs(60);

/// Commands that change the state of a unit.
const JOB_COMMANDS: [(&str, JobKind, &str); 4] = [
    (
        "nexigon.systemd.start",
        JobKind::Start,
        "Start a systemd unit.",
    ),
    (
        "nexigon.systemd.stop",
        JobKind::Stop,
        "Stop a systemd unit.",
    ),
    (
        "nexigon.systemd.restart",
        JobKind::Restart,
        "Restart a systemd unit.",
    ),
    (
        "nexigon.systemd.reload",
        JobKind::Reload,
        "Reload the configuration of a systemd unit.",
    ),
];

/// Add the commands of the integration to the registry.
pub(crate) fn register(registry: &mut CommandRegistry, control: &SystemdControl) {
    let check_requested = control.check_requested.clone();
    registry.register_builtin(
        descriptor(
            CHECK_COMMAND,
            "Request an immediate check of the systemd units.",
        ),
        Arc::new(move |_, _| {
            check_requested.notify_one();
            Box::pin(async { Ok(None) })
        }),
    );
    register_typed(
        registry,
        descriptor(LIST_UNITS_COMMAND, "List the systemd units."),
        control,
        |control, NoInput {}| async move { control.list_units().await },
    );
    register_typed(
        registry,
        descriptor(GET_UNIT_COMMAND, "Get the details of a systemd unit.")
            .with_input(Some(unit_input_schema().into())),
        control,
        |control, input: SystemdUnitInput| async move { control.unit_details(&input.unit).await },
    );
    for (name, kind, description) in JOB_COMMANDS {
        register_typed(
            registry,
            descriptor(name, description).with_input(Some(unit_input_schema().into())),
            control,
            move |control, input: SystemdUnitInput| async move {
                control
                    .run_job(kind, &input.unit)
                    .await
                    .map(|()| None::<()>)
            },
        );
    }
    let logs_control = control.clone();
    registry.register_builtin(
        descriptor(
            LOGS_COMMAND,
            "Get the most recent journal records of a systemd unit, or follow them as a stream.",
        )
        .with_input(Some(logs_input_schema().into()))
        .with_stream(Some(DeviceCommandStream::new())),
        Arc::new(move |input, items| {
            let control = logs_control.clone();
            Box::pin(async move {
                let input: SystemdLogsInput = parse_input(input)?;
                let lines = input.lines.unwrap_or(logs::DEFAULT_LINES);
                let output = async {
                    let unit = control.resolve_log_unit(&input.unit, lines).await?;
                    match items {
                        Some(items) => logs::follow_logs(&unit, lines, &items).await.map(|()| None),
                        None => logs::read_logs(&unit, lines)
                            .await
                            .map(|logs| Some(to_output(logs))),
                    }
                };
                output.await.map_err(|error| format!("{error:#}"))
            })
        }),
    );
}

impl SystemdControl {
    /// Units that the integration may report, sorted by name.
    async fn list_units(&self) -> anyhow::Result<Vec<SystemdUnitSummary>> {
        let connected = self.connected().await?;
        let mut summaries = Vec::new();
        for unit in connected.systemd.list_units().await? {
            if connected.access.check_read(&unit.name).is_err() {
                continue;
            }
            let timer = if unit.is_timer() {
                let timer = async {
                    connected
                        .systemd
                        .unit_at(unit.path.clone())
                        .await?
                        .timer_info()
                        .await
                };
                timer
                    .await
                    .inspect_err(|error| {
                        warn!(
                            unit = unit.name,
                            error = format!("{error:#}"),
                            "failed to read a timer"
                        );
                    })
                    .ok()
            } else {
                None
            };
            summaries.push(
                SystemdUnitSummary::new(
                    unit.name,
                    unit.load,
                    unit.active,
                    unit.sub,
                    unit.description,
                )
                .with_timer(timer),
            );
        }
        summaries.sort_by(|a, b| a.unit.cmp(&b.unit));
        Ok(summaries)
    }

    /// Details of a unit.
    async fn unit_details(&self, name: &str) -> anyhow::Result<SystemdUnitDetails> {
        let connected = self.connected().await?;
        let loaded = connected.load_readable(name).await?;
        let protected = connected.check_change(&loaded).err();
        let super::ReadableUnit { unit, id, .. } = loaded;
        let changeable = protected.is_none();
        let service = if id.ends_with(".service") {
            Some(unit.service_info().await?)
        } else {
            None
        };
        let timer = if id.ends_with(".timer") {
            Some(unit.timer_info().await?)
        } else {
            None
        };
        Ok(SystemdUnitDetails::new(
            id,
            unit.description().await?,
            unit.load_state().await?,
            unit.active_state().await?,
            unit.sub_state().await?,
            changeable && unit.can_start().await?,
            changeable && unit.can_stop().await?,
            changeable && unit.can_reload().await?,
        )
        .with_unit_file_state(unit.unit_file_state().await?.map(Into::into))
        .with_fragment_path(unit.fragment_path().await?.map(Into::into))
        .with_state_changed_at(unit.state_changed_at().await?.map(Into::into))
        .with_protected(protected.map(|reason| reason.to_string().into()))
        .with_service(service)
        .with_timer(timer))
    }

    /// Run a job that changes a unit and wait until it finishes.
    async fn run_job(&self, kind: JobKind, name: &str) -> anyhow::Result<()> {
        let connected = self.connected().await?;
        let loaded = connected.load_readable(name).await?;
        connected.check_change(&loaded)?;
        connected
            .systemd
            .run_job(kind, &loaded.id, JOB_TIMEOUT)
            .await
    }

    /// Primary name of a unit whose journal records the integration may read.
    async fn resolve_log_unit(&self, name: &str, lines: u32) -> anyhow::Result<String> {
        check_lines(lines)?;
        let connected = self.connected().await?;
        Ok(connected.load_readable(name).await?.id)
    }
}

/// Check the number of journal records that a command reads.
fn check_lines(lines: u32) -> anyhow::Result<()> {
    if !(1..=logs::MAX_LINES).contains(&lines) {
        anyhow::bail!("lines must be between 1 and {}", logs::MAX_LINES);
    }
    Ok(())
}

/// Descriptor of a command of the integration.
fn descriptor(name: &str, description: &str) -> DeviceCommandDescriptor {
    DeviceCommandDescriptor::new(name)
        .with_description(Some(description.into()))
        .with_category(Some(CATEGORY.into()))
}

/// Input of a command without parameters.
#[derive(Deserialize)]
struct NoInput {}

/// Register a command whose handler takes and returns typed values.
///
/// A missing input counts as an empty object.
fn register_typed<I, O, F, Fut>(
    registry: &mut CommandRegistry,
    descriptor: DeviceCommandDescriptor,
    control: &SystemdControl,
    handler: F,
) where
    I: DeserializeOwned + Send + 'static,
    O: Serialize,
    F: Fn(SystemdControl, I) -> Fut + Send + Sync + Clone + 'static,
    Fut: Future<Output = anyhow::Result<O>> + Send + 'static,
{
    let control = control.clone();
    registry.register_builtin(
        descriptor,
        Arc::new(move |input, _| {
            let control = control.clone();
            let handler = handler.clone();
            Box::pin(async move {
                let output = handler(control, parse_input(input)?)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                let output = to_output(output);
                Ok((!output.is_null()).then_some(output))
            })
        }),
    );
}

/// Parse the input of a command, in which a missing input counts as an empty
/// object.
fn parse_input<I: DeserializeOwned>(input: Value) -> Result<I, String> {
    let input = match input {
        Value::Null => Value::Object(Default::default()),
        input => input,
    };
    serde_json::from_value(input).map_err(|error| format!("invalid input: {error}"))
}

/// Output of a command as JSON.
fn to_output(output: impl Serialize) -> Value {
    serde_json::to_value(output).expect("command outputs serialize to JSON")
}

/// JSON Schema of an input that names a unit.
fn unit_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "unit": { "type": "string", "description": "Name of the unit, such as `app.service`." }
        },
        "required": ["unit"]
    })
}

/// JSON Schema of the input of the logs command.
fn logs_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "unit": { "type": "string", "description": "Name of the unit." },
            "lines": {
                "type": "integer",
                "minimum": 1,
                "maximum": logs::MAX_LINES,
                "default": logs::DEFAULT_LINES,
                "description": "Maximum number of records, keeping the most recent ones."
            }
        },
        "required": ["unit"]
    })
}
