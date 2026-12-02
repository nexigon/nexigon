//! One check of the stack reconciliation loop.
//!
//! A check reads the desired state from `dev.nexigon.docker.config`, brings
//! every managed stack into its desired state, and publishes the status of the
//! managed stacks and the other stacks on the device in
//! `dev.nexigon.docker.status`.
//!
//! The agent only applies a protected configuration, which devices cannot write,
//! because deploying stacks grants root privileges on the device.
//!
//! A stack's directory records the digest of the configuration applied last.
//! The check applies a stack that should run or be stopped when its
//! configuration, desired state, or rollout number differs from the recorded one,
//! including after a failed attempt. Applying validates the new definition with
//! Compose, writes the stack's files, and runs Compose, which pulls missing
//! images and recreates changed containers. If the rollout number increased, it
//! first pulls the images of all services, so that containers of updated tags are
//! recreated. The check refuses to take over a Compose project that the agent did
//! not deploy.
//!
//! An applied stack drifts if a service lost its containers, if a container that
//! should run stopped although its restart policy keeps it running, or if a
//! container of a stopped stack runs. The check restores the drifted services
//! only, so that other services keep running and one-off jobs do not run again.
//! Containers whose restart policy lets them stop, such as one-off jobs, may
//! stop without drift.
//!
//! A stack that should be removed is taken down and its files are removed, while
//! its volumes and images remain.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Context;
use anyhow::bail;
use jiff::Timestamp;
use nexigon_api::types::devices::DeviceEventSeverity;
use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::docker::DockerConfig;
use nexigon_api::types::docker::DockerStackConfig;
use nexigon_api::types::docker::DockerStackDesiredState;
use nexigon_api::types::docker::DockerStackState;
use nexigon_api::types::docker::DockerStackStatus;
use nexigon_api::types::docker::DockerStatus;
use nexigon_ids::ids::DeviceId;
use serde::Deserialize;
use serde_json::Value;
use tracing::info;
use tracing::warn;

use super::Docker;
use super::api::StackCounts;
use super::api::stack_counts;
use super::commands::engine_info;
use super::stacks::Applied;
use super::stacks::ComposeOperation;
use super::stacks::StackDefinition;
use super::stacks::check_stack_name;
use crate::hub_link::HubExecutor;
use crate::reconcile::hub::FORMAT_VERSION;
use crate::reconcile::hub::Hub;
use crate::reconcile::hub::check_format;
use crate::reconcile::hub::truncate_event_text;
use crate::reconcile::policy::merge_patch;

/// Device property holding the desired state.
pub(crate) const CONFIG_PROPERTY: &str = "dev.nexigon.docker.config";
/// Device property holding the actual state.
pub(crate) const STATUS_PROPERTY: &str = "dev.nexigon.docker.status";
/// Event category of stack events.
const EVENT_CATEGORY: &str = "docker";

/// Executes checks against Nexigon Hub and the container engine for one device.
pub(crate) struct Checker {
    docker: Arc<Docker>,
    hub: Hub,
}

/// Outcome of bringing a managed stack into its desired state.
struct StackOutcome {
    state: DockerStackState,
    last_error: Option<String>,
    applied_at: Option<Timestamp>,
}

impl Checker {
    pub(crate) fn new(docker: Arc<Docker>, executor: HubExecutor, device_id: DeviceId) -> Self {
        Self {
            docker,
            hub: Hub::new(executor, device_id),
        }
    }

    /// Run one check and publish the resulting status.
    ///
    /// Returns whether every managed stack has its desired state. Fails if
    /// Nexigon Hub or the container engine is unreachable.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn check(&mut self) -> anyhow::Result<bool> {
        let property = self.hub.property(CONFIG_PROPERTY).await?;
        let ParsedConfig {
            stacks: managed,
            invalid,
            error,
        } = parse_config(property.as_ref());
        // The commands must not change stacks that the configuration lists.
        self.docker.set_managed_stacks(
            managed
                .keys()
                .chain(invalid.keys())
                .cloned()
                .collect::<BTreeSet<_>>(),
        );
        let mut settled = invalid.is_empty() && error.is_none();
        let mut status = DockerStatus::new(Default::default())
            .with_format_version(Some(FORMAT_VERSION))
            .with_config_version(property.as_ref().map(|property| property.version))
            .with_last_error(error.map(Into::into));
        let engine = match self.docker.engine.version().await {
            Ok(version) => engine_info(version),
            Err(error) => {
                let error = error.context("failed to reach the container engine");
                // A configuration error remains the more specific diagnostic.
                status
                    .last_error
                    .get_or_insert_with(|| format!("{error:#}").into());
                if let Err(publish_error) = self.publish(&status).await {
                    warn!(
                        error = format!("{publish_error:#}"),
                        "failed to publish the status"
                    );
                }
                return Err(error);
            }
        };
        status.engine = Some(engine);

        let mut outcomes = BTreeMap::new();
        for (name, error) in invalid {
            warn!(stack = %name, %error, "invalid stack configuration");
            outcomes.insert(
                name,
                StackOutcome {
                    state: DockerStackState::Failed,
                    last_error: Some(error),
                    applied_at: None,
                },
            );
        }
        for (name, config) in &managed {
            let outcome = self.reconcile(name, config).await;
            settled &= matches!(outcome.state, DockerStackState::Applied);
            outcomes.insert(name.clone(), outcome);
        }

        let counts = stack_counts(&self.docker.engine.containers().await?);
        let deployed = self.docker.files.names().await?;
        let names = outcomes
            .keys()
            .cloned()
            .chain(deployed)
            .chain(counts.keys().cloned())
            .collect::<BTreeSet<_>>();
        for name in names {
            let StackCounts {
                containers,
                running,
            } = counts.get(&name).copied().unwrap_or_default();
            let stack_status = match outcomes.remove(&name) {
                Some(outcome) => DockerStackStatus::new(true, containers, running)
                    .with_state(Some(outcome.state))
                    .with_last_error(outcome.last_error.map(Into::into))
                    .with_applied_at(outcome.applied_at.map(Into::into)),
                None => DockerStackStatus::new(false, containers, running),
            };
            status.stacks.insert(name.into(), stack_status);
        }
        self.publish(&status).await?;
        Ok(settled)
    }

    /// Bring a managed stack into its desired state.
    ///
    /// A failure becomes part of the stack's status, so that it does not keep the
    /// check from bringing the other stacks into their desired states.
    async fn reconcile(&mut self, name: &str, config: &DockerStackConfig) -> StackOutcome {
        let desired = config
            .state
            .clone()
            .unwrap_or(DockerStackDesiredState::Running);
        let result = match desired {
            DockerStackDesiredState::Removed => self.remove(name).await,
            _ => self.apply(name, config, &desired).await,
        };
        match result {
            Ok(applied_at) => StackOutcome {
                state: DockerStackState::Applied,
                last_error: None,
                applied_at,
            },
            Err(error) => {
                let error = format!("{error:#}");
                warn!(stack = name, %error, "applying stack failed");
                self.event(
                    name,
                    DeviceEventSeverity::Error,
                    "applying stack failed",
                    Some(&error),
                )
                .await;
                StackOutcome {
                    state: DockerStackState::Failed,
                    last_error: Some(error),
                    applied_at: None,
                }
            }
        }
    }

    /// Apply a stack that should run or be stopped, unless its configuration has
    /// been applied already. Returns when the configuration was applied.
    async fn apply(
        &mut self,
        name: &str,
        config: &DockerStackConfig,
        desired: &DockerStackDesiredState,
    ) -> anyhow::Result<Option<Timestamp>> {
        let definition = StackDefinition::new(&config.compose, config.env.iter().flatten());
        let (operation, state) = match desired {
            DockerStackDesiredState::Running => (ComposeOperation::Up, "running"),
            _ => (ComposeOperation::Create, "stopped"),
        };
        let rollout = config.rollout.unwrap_or(0);
        let digest = definition.digest(&format!("{state}:{rollout}"));
        let files = &self.docker.files;
        let previous = files.applied(name).await;
        if let Some(applied) = &previous
            && applied.digest == digest
        {
            let drifted = self.drifted(name, desired, applied).await?;
            if !drifted.is_empty() {
                let _guard = self.docker.lock_device().await;
                let directory = files.path(name);
                let operation = match desired {
                    DockerStackDesiredState::Running => ComposeOperation::Up,
                    _ => ComposeOperation::Stop,
                };
                self.docker
                    .cli
                    .compose_services(name, Some(&directory), operation, &drifted)
                    .await
                    .context("failed to restore the stack after it drifted")?;
                info!(stack = name, state, ?drifted, "restored drifted stack");
                self.event(
                    name,
                    DeviceEventSeverity::Warning,
                    "restored stack after it drifted from its desired state",
                    None,
                )
                .await;
            }
            return Ok(Some(applied.applied_at));
        }
        let pull = previous
            .as_ref()
            .is_some_and(|previous| rollout > previous.rollout);
        files
            .prepare(&self.docker.cli, name, &definition, pull)
            .await?;
        let _guard = self.docker.lock_device().await;
        if files.read(name).await?.is_none() {
            ensure_new_project(&self.docker, name).await?;
        }
        // The configuration may change the stack, so it must not count as applied
        // if the agent stops while Compose runs. Keeping the rollout number
        // repeats a failed pull.
        let pending = previous.as_ref().map(|previous| Applied {
            digest: String::new(),
            ..previous.clone()
        });
        files.set_applied(name, pending.as_ref()).await?;
        files.replace(name, &definition).await?;
        let directory = files.path(name);
        let cli = &self.docker.cli;
        let result = async {
            cli.compose(name, Some(&directory), operation).await?;
            if operation == ComposeOperation::Create {
                cli.compose(name, Some(&directory), ComposeOperation::Stop)
                    .await?;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = result {
            // The stack's operations keep using the definition that worked.
            files.rollback(name).await?;
            return Err(error);
        }
        files.commit(name).await?;
        let services = match desired {
            DockerStackDesiredState::Running => self.continuous_services(name).await?,
            _ => Vec::new(),
        };
        let applied = Applied {
            digest,
            applied_at: Timestamp::now(),
            rollout,
            services,
        };
        files.set_applied(name, Some(&applied)).await?;
        info!(stack = name, state, "applied stack");
        self.event(name, DeviceEventSeverity::Info, "applied stack", None)
            .await;
        Ok(Some(applied.applied_at))
    }

    /// Services of a stack whose containers the engine keeps running, which
    /// must not stop.
    async fn continuous_services(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let mut services = BTreeSet::new();
        for container in self.docker.engine.containers().await? {
            if container.stack() != Some(name) {
                continue;
            }
            if let Some(service) = container.service()
                && self
                    .docker
                    .engine
                    .inspect_container(&container.id)
                    .await?
                    .has_continuous_restart_policy()
            {
                services.insert(service.to_owned());
            }
        }
        Ok(services.into_iter().collect())
    }

    /// Services of an applied stack that drifted from its desired state: the
    /// services that must not stop but have no running container, or the
    /// services of a stack that should be stopped with running containers.
    async fn drifted(
        &self,
        name: &str,
        desired: &DockerStackDesiredState,
        applied: &Applied,
    ) -> anyhow::Result<Vec<String>> {
        let running = self
            .docker
            .engine
            .containers()
            .await?
            .into_iter()
            .filter(|container| container.stack() == Some(name) && container.is_running())
            .collect::<Vec<_>>();
        if !matches!(desired, DockerStackDesiredState::Running) {
            let services = running
                .iter()
                .filter_map(|container| container.service())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
            return Ok(services.into_iter().collect());
        }
        Ok(applied
            .services
            .iter()
            .filter(|service| {
                !running
                    .iter()
                    .any(|container| container.service() == Some(service.as_str()))
            })
            .cloned()
            .collect())
    }

    /// Take down a stack that the agent deployed and remove its files.
    ///
    /// Fails for a Compose project that the agent did not deploy, which the
    /// configuration must not remove.
    async fn remove(&mut self, name: &str) -> anyhow::Result<Option<Timestamp>> {
        let deployed = self.docker.files.read(name).await?.is_some();
        if !deployed {
            ensure_new_project(&self.docker, name).await?;
            return Ok(None);
        }
        let _guard = self.docker.lock_device().await;
        let directory = self.docker.files.path(name);
        self.docker
            .cli
            .compose(name, Some(&directory), ComposeOperation::Down)
            .await?;
        self.docker.files.remove(name).await?;
        info!(stack = name, "removed stack");
        self.event(name, DeviceEventSeverity::Info, "removed stack", None)
            .await;
        Ok(Some(Timestamp::now()))
    }

    async fn publish(&mut self, status: &DockerStatus) -> anyhow::Result<()> {
        // Only the integration writes the status, so the write is unconditional.
        self.hub.set_property(STATUS_PROPERTY, status, None).await?;
        Ok(())
    }

    /// Emit a stack event, logging failures instead of interrupting the check.
    async fn event(
        &mut self,
        stack: &str,
        severity: DeviceEventSeverity,
        message: &str,
        error: Option<&str>,
    ) {
        let mut attributes = sidex::types::Map::new();
        attributes.insert("stack".into(), stack.into());
        if let Some(error) = error {
            attributes.insert("error".into(), truncate_event_text(error).into());
        }
        self.hub
            .event(EVENT_CATEGORY, severity, message, attributes)
            .await;
    }
}

/// Configuration read from `dev.nexigon.docker.config`.
struct ParsedConfig {
    /// Valid managed stacks.
    stacks: BTreeMap<String, DockerStackConfig>,
    /// Managed stacks with an invalid configuration and the reason.
    invalid: BTreeMap<String, String>,
    /// Why the configuration as a whole is invalid, if it is.
    error: Option<String>,
}

/// Parse the configuration, so that an invalid stack does not affect the others.
///
/// The merged value of the property may keep `null` members of profiles and the
/// device, which remove a stack or variable. They are applied as a merge patch.
fn parse_config(property: Option<&DeviceProperty>) -> ParsedConfig {
    let mut parsed = ParsedConfig {
        stacks: BTreeMap::new(),
        invalid: BTreeMap::new(),
        error: None,
    };
    let Some(property) = property else {
        return parsed;
    };
    if !property.protected {
        parsed.error = Some(format!(
            "{CONFIG_PROPERTY} is not protected, so the agent ignores it; protect it to \
             manage stacks"
        ));
        return parsed;
    }
    let mut value = match serde_json::to_value(&property.value) {
        Ok(patch @ Value::Object(_)) => {
            let mut value = Value::Object(Default::default());
            merge_patch(&mut value, &patch);
            value
        }
        Ok(_) => {
            parsed.error = Some("invalid Docker configuration: expected an object".to_owned());
            return parsed;
        }
        Err(error) => {
            parsed.error = Some(format!("invalid Docker configuration: {error}"));
            return parsed;
        }
    };
    if let Err(unsupported) = check_format(&value) {
        let error = unsupported.config_message();
        if let Some(Value::Object(stacks)) = value.get("stacks") {
            for name in stacks.keys() {
                parsed.invalid.insert(name.clone(), error.clone());
            }
        }
        parsed.error = Some(error);
        return parsed;
    }
    let object = value
        .as_object_mut()
        .expect("merge patches of objects are objects");
    let stacks = match object.remove("stacks") {
        Some(Value::Object(stacks)) => stacks,
        None => Default::default(),
        Some(_) => {
            parsed.error =
                Some("invalid Docker configuration: stacks must be an object".to_owned());
            return parsed;
        }
    };
    for (name, stack) in stacks {
        match parse_stack(&name, &stack) {
            Ok(config) => {
                parsed.stacks.insert(name, config);
            }
            Err(error) => {
                parsed
                    .invalid
                    .insert(name, format!("invalid stack configuration: {error}"));
            }
        }
    }
    // Decoding the stacks again would turn the error of one stack into an error
    // of the whole configuration.
    if let Err(error) = DockerConfig::deserialize(value) {
        parsed.error = Some(format!("invalid Docker configuration: {error}"));
    }
    parsed
}

fn parse_stack(name: &str, value: &Value) -> anyhow::Result<DockerStackConfig> {
    check_stack_name(name).map_err(anyhow::Error::msg)?;
    let config = DockerStackConfig::deserialize(value)?;
    if let Some(DockerStackDesiredState::Other(state)) = &config.state {
        bail!("unknown desired state {state:?}");
    }
    StackDefinition::new(&config.compose, config.env.iter().flatten())
        .validate()
        .map_err(anyhow::Error::msg)
        .context("invalid variables")?;
    Ok(config)
}

/// Refuse to take over a Compose project that the agent did not deploy.
///
/// Compose would remove the project's containers that the new definition lacks.
pub(crate) async fn ensure_new_project(docker: &Docker, stack: &str) -> anyhow::Result<()> {
    let exists = docker
        .engine
        .containers()
        .await?
        .iter()
        .any(|container| container.stack() == Some(stack));
    if exists {
        bail!(
            "a Compose project named {stack} that the agent did not deploy exists already; \
             remove it or choose another name"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property(value: Value) -> DeviceProperty {
        DeviceProperty::new(
            CONFIG_PROPERTY,
            value.into(),
            true,
            1,
            Timestamp::now().into(),
        )
    }

    /// An unprotected configuration, which the device could have written, manages
    /// no stack.
    #[test]
    fn unprotected_configuration_is_ignored() {
        let mut unprotected = property(serde_json::json!({
            "stacks": { "web": { "compose": "services: {}" } }
        }));
        unprotected.protected = false;
        let parsed = parse_config(Some(&unprotected));
        assert!(parsed.stacks.is_empty());
        assert!(parsed.error.unwrap().contains("not protected"));
    }

    /// Invalid stacks are reported individually, while valid stacks remain
    /// managed. `null` members remove stacks and variables.
    #[test]
    fn invalid_stacks_do_not_affect_others() {
        let parsed = parse_config(Some(&property(serde_json::json!({
            "stacks": {
                "web": { "compose": "services: {}", "env": { "A": "1", "B": null } },
                "Bad": { "compose": "services: {}" },
                "nostate": { "compose": "services: {}", "state": "paused" },
                "vars": { "compose": "services: {}", "env": { "1A": "x" } },
                "missing": {},
                "removed": null,
            }
        }))));
        assert_eq!(parsed.stacks.keys().collect::<Vec<_>>(), ["web"]);
        let env = parsed.stacks["web"].env.as_ref().unwrap();
        assert_eq!(
            env.keys().map(ToString::to_string).collect::<Vec<_>>(),
            ["A"]
        );
        assert_eq!(
            parsed.invalid.keys().collect::<Vec<_>>(),
            ["Bad", "missing", "nostate", "vars"]
        );
        assert!(parsed.invalid["nostate"].contains("unknown desired state"));
        assert!(parsed.error.is_none());
    }

    /// A configuration with an unsupported format version applies no stack.
    #[test]
    fn unsupported_format_applies_nothing() {
        let parsed = parse_config(Some(&property(serde_json::json!({
            "formatVersion": 2,
            "stacks": { "web": { "compose": "services: {}" } }
        }))));
        assert!(parsed.stacks.is_empty());
        assert!(parsed.invalid.contains_key("web"));
        assert!(parsed.error.unwrap().contains("format version 2"));
    }
}
