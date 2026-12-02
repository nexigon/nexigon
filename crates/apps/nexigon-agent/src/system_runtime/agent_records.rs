//! Records that the agent publishes about itself.
//!
//! The agent declares the component `nexigon.agent` and the observed health
//! node `nexigon.agent.hub`, and publishes the status of the node: healthy
//! while the agent is connected to Nexigon Hub, not usable while it is
//! disconnected, and unknown before its first connection attempt completes.
//! Other software on the device, such as an update controller, can thereby
//! require a connection to Nexigon Hub, for example, before committing an
//! update. [`publish`] writes the records and updates the status until it is
//! cancelled. [`remove`] removes the records.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use system_runtime_spec::publish::publish_status;
use system_runtime_spec::types::component::ComponentDeclaration;
use system_runtime_spec::types::health::Answer;
use system_runtime_spec::types::health::HealthContext;
use system_runtime_spec::types::health::HealthNode;
use system_runtime_spec::types::health::HealthRule;
use system_runtime_spec::types::health::HealthStatus;
use system_runtime_spec::types::health::ObservationRule;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::hub_link::HubConnectionState;
use crate::hub_link::HubLink;

/// ID of the agent's component and owner of its records.
pub(crate) const COMPONENT_ID: &str = "nexigon.agent";
/// ID of the health node of the connection to Nexigon Hub.
pub(crate) const HUB_NODE_ID: &str = "nexigon.agent.hub";

/// Time between two status records.
const STATUS_INTERVAL: Duration = Duration::from_secs(30);
/// Validity of a status record, which tolerates two missed updates.
const STATUS_MAX_AGE: Duration = Duration::from_secs(90);

const COMPONENT_FILE: &str = "run/system-runtime/components/nexigon-agent.json";
const NODE_FILE: &str = "run/system-runtime/health/nodes/nexigon-agent.json";
const STATUS_FILE: &str = "run/system-runtime/health/status/nexigon.agent.hub.json";
const LEGACY_STATUS_FILE: &str = "run/system-runtime/health/status/nexigon-agent-hub.json";

/// Publish the agent's records below `root` until cancelled.
///
/// The status follows the state of `link`, and the agent renews it
/// periodically, so that it expires if the agent stops. The agent writes the
/// component and the health node with the first status and again with later
/// ones until it succeeds.
pub(crate) async fn publish(
    root: PathBuf,
    mut link: HubLink,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let mut declared = false;
    loop {
        let state = link.connection_state();
        let records = {
            let root = root.clone();
            tokio::task::spawn_blocking(move || {
                let declarations = if declared {
                    Ok(())
                } else {
                    write_declarations(&root)
                };
                (declarations, write_status(&root, &state))
            })
        };
        let (declarations, status) = records.await.expect("writing the records does not panic");
        match declarations {
            Ok(()) => declared = true,
            Err(error) => warn!(%error, "failed to write the agent's System Runtime records"),
        }
        if let Err(error) = status {
            warn!(%error, "failed to write the status of the Nexigon Hub connection");
        }
        tokio::select! {
            () = cancellation.cancelled() => return Ok(()),
            () = link.changed() => {}
            () = tokio::time::sleep(STATUS_INTERVAL) => {}
        }
    }
}

/// Remove the agent's records below `root`, if they exist.
///
/// Failures are logged, and the other records are still removed.
pub(crate) fn remove(root: &Path) {
    for file in [COMPONENT_FILE, NODE_FILE, STATUS_FILE, LEGACY_STATUS_FILE] {
        remove_record(&root.join(file));
    }
}

fn remove_record(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        warn!(%error, path = %path.display(), "failed to remove System Runtime record");
    }
}

/// Write the component and the health node of the agent.
fn write_declarations(root: &Path) -> io::Result<()> {
    write_record(
        &root.join(COMPONENT_FILE),
        &ComponentDeclaration::new(COMPONENT_ID)
            .with_spec_version(Some(system_runtime_spec::SPEC_VERSION.into()))
            .with_owner(Some(COMPONENT_ID.into()))
            .with_label(Some("Nexigon Agent".into()))
            .with_version(Some(env!("CARGO_PKG_VERSION").into())),
    )?;
    write_record(
        &root.join(NODE_FILE),
        &HealthNode::new(HUB_NODE_ID.into())
            .with_spec_version(Some(system_runtime_spec::SPEC_VERSION.into()))
            .with_owner(Some(COMPONENT_ID.into()))
            .with_label(Some("Nexigon Hub connection".into()))
            .with_components(Some(vec![COMPONENT_ID.into()]))
            .with_rule(Some(HealthRule::Observed(
                ObservationRule::new()
                    .with_expected_tag(Some(nexigon_version::NEXIGON_GIT_VERSION.into())),
            ))),
    )
}

/// Write the status of the connection to Nexigon Hub.
fn write_status(root: &Path, state: &HubConnectionState) -> io::Result<()> {
    let (answer, message) = match state {
        HubConnectionState::Connecting => {
            (Answer::Unknown, "Connecting to Nexigon Hub.".to_owned())
        }
        HubConnectionState::Connected { since } => {
            (Answer::Yes, format!("Connected since {since:.0}."))
        }
        HubConnectionState::Disconnected { since, last_error } => (
            Answer::No,
            match last_error {
                Some(error) => format!("Disconnected since {since:.0}: {error}"),
                None => format!("Disconnected since {since:.0}."),
            },
        ),
    };
    let context = HealthContext::current()?;
    // Keep the previous status readable while moving it to the publisher's filename.
    if let Err(error) = std::fs::rename(root.join(LEGACY_STATUS_FILE), root.join(STATUS_FILE))
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    publish_status(
        root,
        None,
        &HealthStatus::new(
            HUB_NODE_ID.into(),
            answer,
            answer,
            context.boot_id,
            context.now_ms,
            STATUS_MAX_AGE.as_millis() as u64,
        )
        .with_spec_version(Some(system_runtime_spec::SPEC_VERSION.into()))
        .with_owner(Some(COMPONENT_ID.into()))
        .with_tag(Some(nexigon_version::NEXIGON_GIT_VERSION.into()))
        .with_message(Some(message)),
    )
}

/// Write a record so that readers never see a partially written file.
///
/// The temporary file's name starts with `.`, so that readers skip it.
fn write_record(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let directory = path
        .parent()
        .expect("record paths are below a directory of their kind");
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::Builder::new()
        .prefix(".nexigon-agent")
        .tempfile_in(directory)?;
    serde_json::to_writer(&mut file, record)?;
    // Readers may run as other users than the agent.
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use system_runtime_spec::Records;
    use system_runtime_spec::types::health::Answer;
    use system_runtime_spec::types::health::HealthContext;
    use tempfile::TempDir;

    use super::COMPONENT_ID;
    use super::HUB_NODE_ID;
    use super::LEGACY_STATUS_FILE;
    use super::STATUS_FILE;
    use super::remove;
    use super::write_declarations;
    use super::write_status;
    use crate::hub_link::HubConnectionState;

    /// The records are valid, and the node follows the connection: unknown
    /// while connecting, healthy while connected, and not usable while
    /// disconnected. An older status file is replaced, and removing the
    /// records removes both the node and its status.
    #[test]
    fn hub_node_follows_the_connection() {
        let root = TempDir::new().unwrap();
        write_declarations(root.path()).unwrap();
        write_status(root.path(), &HubConnectionState::Connecting).unwrap();
        std::fs::rename(
            root.path().join(STATUS_FILE),
            root.path().join(LEGACY_STATUS_FILE),
        )
        .unwrap();
        let disconnected = HubConnectionState::Disconnected {
            since: Timestamp::UNIX_EPOCH,
            last_error: Some("connection refused".into()),
        };
        let connected = HubConnectionState::Connected {
            since: Timestamp::UNIX_EPOCH,
        };

        let answers = [HubConnectionState::Connecting, connected, disconnected].map(|state| {
            write_status(root.path(), &state).unwrap();
            let records = Records::discover(root.path());
            assert_eq!(records.health_statuses().len(), 1);
            assert!(
                records.diagnostics().is_empty(),
                "{:?}",
                records.diagnostics()
            );
            assert!(
                records
                    .components()
                    .any(|component| component.id == COMPONENT_ID)
            );
            let report = records.evaluate_health(&HealthContext::current().unwrap());
            let result = report
                .results
                .iter()
                .find(|result| result.id.as_str() == HUB_NODE_ID)
                .unwrap();
            (result.usable, result.healthy)
        });
        remove(root.path());

        assert_eq!(
            answers,
            [
                (Answer::Unknown, Answer::Unknown),
                (Answer::Yes, Answer::Yes),
                (Answer::No, Answer::No),
            ]
        );
        let records = Records::discover(root.path());
        assert_eq!(records.health_nodes().len(), 0);
        assert_eq!(records.health_statuses().len(), 0);
    }
}
