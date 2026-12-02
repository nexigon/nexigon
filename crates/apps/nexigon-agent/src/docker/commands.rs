//! The `nexigon.docker.*` commands.
//!
//! [`register`] adds the commands that the configuration allows to the agent's
//! command registry: commands that inspect the engine always, commands that
//! change it unless the integration is read-only, and commands that deploy and
//! change stacks only with stacks enabled. The inputs and outputs are the types
//! of `nexigon_api::types::docker`.
//!
//! Commands that change the engine run in their own task, so that a change runs
//! to completion once it has started, even if the command times out or the
//! connection is lost. Commands that inspect the engine end with their
//! invocation.
//! Deploying, starting, stopping, and removing reject stacks that
//! `dev.nexigon.docker.config` manages, because the next check would undo them.

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use anyhow::Context;
use futures::StreamExt;
use nexigon_api::types::docker::DockerContainerInput;
use nexigon_api::types::docker::DockerContainerInspectInput;
use nexigon_api::types::docker::DockerContainerList;
use nexigon_api::types::docker::DockerContainerRemoveInput;
use nexigon_api::types::docker::DockerContainerStats;
use nexigon_api::types::docker::DockerEngineInfo;
use nexigon_api::types::docker::DockerImageList;
use nexigon_api::types::docker::DockerImagePullInput;
use nexigon_api::types::docker::DockerImageRemoveInput;
use nexigon_api::types::docker::DockerInfo;
use nexigon_api::types::docker::DockerLogRecord;
use nexigon_api::types::docker::DockerLogs;
use nexigon_api::types::docker::DockerLogsInput;
use nexigon_api::types::docker::DockerNetworkCreateInput;
use nexigon_api::types::docker::DockerNetworkList;
use nexigon_api::types::docker::DockerNetworkRemoveInput;
use nexigon_api::types::docker::DockerPruneInput;
use nexigon_api::types::docker::DockerPruneResult;
use nexigon_api::types::docker::DockerStack;
use nexigon_api::types::docker::DockerStackDefinition;
use nexigon_api::types::docker::DockerStackDeployInput;
use nexigon_api::types::docker::DockerStackInput;
use nexigon_api::types::docker::DockerStackList;
use nexigon_api::types::docker::DockerStatsInput;
use nexigon_api::types::docker::DockerStatsList;
use nexigon_api::types::docker::DockerVolumeCreateInput;
use nexigon_api::types::docker::DockerVolumeList;
use nexigon_api::types::docker::DockerVolumeRemoveInput;
use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_api::types::properties::DeviceCommandStream;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::IgnoredAny;
use tokio::sync::mpsc;
use tracing::warn;

use super::Docker;
use super::api;
use super::check::ensure_new_project;
use super::logs;
use super::stacks::ComposeOperation;
use super::stacks::StackDefinition;
use super::stacks::check_stack_name;
use crate::handlers::CommandRegistry;

/// Category of the commands in the command manifest.
const CATEGORY: &str = "Docker";
/// Maximum number of containers whose statistics are sampled concurrently.
const STATS_CONCURRENCY: usize = 8;
/// Number of items that a streaming command buffers while the caller is slow.
const ITEM_BUFFER: usize = 64;

/// Register the commands that the configuration allows.
pub(crate) fn register(registry: &mut CommandRegistry, docker: &Arc<Docker>) {
    let mut commands = Commands { registry, docker };
    commands.add(
        "nexigon.docker.info",
        "Get information about the container engine.",
        info,
    );
    commands.add(
        "nexigon.docker.containers.list",
        "List all containers.",
        list_containers,
    );
    commands.add(
        "nexigon.docker.containers.inspect",
        "Get the details of a container.",
        inspect_container,
    );
    commands.add_streaming(
        "nexigon.docker.containers.logs",
        "Get the most recent log records of a container. With streaming, follow \
         the logs until the container stops.",
        container_logs,
    );
    commands.add_streaming(
        "nexigon.docker.containers.stats",
        "Get the resource usage of running containers. With streaming, follow the \
         usage of one container until it stops.",
        container_stats,
    );
    commands.add(
        "nexigon.docker.images.list",
        "List all images.",
        list_images,
    );
    commands.add(
        "nexigon.docker.volumes.list",
        "List all volumes.",
        list_volumes,
    );
    commands.add(
        "nexigon.docker.networks.list",
        "List all networks.",
        list_networks,
    );
    commands.add(
        "nexigon.docker.stacks.list",
        "List the Compose stacks.",
        list_stacks,
    );
    commands.add(
        "nexigon.docker.stacks.get",
        "Get the Compose file of a stack that the agent deployed.",
        get_stack,
    );
    if docker.settings.changes_allowed() {
        commands.add_change(
            "nexigon.docker.containers.start",
            "Start a container.",
            |docker, input: DockerContainerInput| async move {
                docker
                    .engine
                    .start_container(&check_container(&input.container)?)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.containers.stop",
            "Stop a container.",
            |docker, input: DockerContainerInput| async move {
                docker
                    .engine
                    .stop_container(&check_container(&input.container)?)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.containers.restart",
            "Restart a container.",
            |docker, input: DockerContainerInput| async move {
                docker
                    .engine
                    .restart_container(&check_container(&input.container)?)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.containers.remove",
            "Remove a container.",
            |docker, input: DockerContainerRemoveInput| async move {
                docker
                    .engine
                    .remove_container(
                        &check_container(&input.container)?,
                        input.force.unwrap_or(false),
                        input.volumes.unwrap_or(false),
                    )
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.images.pull",
            "Pull an image with the registry credentials of the device.",
            |docker, input: DockerImagePullInput| async move {
                docker
                    .cli
                    .pull(&check_reference("image", &input.image)?)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.images.remove",
            "Remove an image.",
            |docker, input: DockerImageRemoveInput| async move {
                docker
                    .engine
                    .remove_image(
                        &check_reference("image", &input.image)?,
                        input.force.unwrap_or(false),
                    )
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.images.prune",
            "Remove unused images.",
            |docker, input: DockerPruneInput| async move {
                prune_result(
                    docker
                        .engine
                        .prune_images(input.all.unwrap_or(false))
                        .await?,
                )
            },
        );
        commands.add_change(
            "nexigon.docker.volumes.create",
            "Create a volume.",
            |docker, input: DockerVolumeCreateInput| async move {
                let driver = input.driver.as_deref().unwrap_or("local");
                docker
                    .engine
                    .create_volume(&check_reference("volume", &input.name)?, driver)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.volumes.remove",
            "Remove a volume.",
            |docker, input: DockerVolumeRemoveInput| async move {
                docker
                    .engine
                    .remove_volume(
                        &check_reference("volume", &input.name)?,
                        input.force.unwrap_or(false),
                    )
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.volumes.prune",
            "Remove unused volumes.",
            |docker, input: DockerPruneInput| async move {
                prune_result(
                    docker
                        .engine
                        .prune_volumes(input.all.unwrap_or(false))
                        .await?,
                )
            },
        );
        commands.add_change(
            "nexigon.docker.networks.create",
            "Create a network.",
            |docker, input: DockerNetworkCreateInput| async move {
                let driver = input.driver.as_deref().unwrap_or("bridge");
                docker
                    .engine
                    .create_network(
                        &check_reference("network", &input.name)?,
                        driver,
                        input.internal.unwrap_or(false),
                    )
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.networks.remove",
            "Remove a network.",
            |docker, input: DockerNetworkRemoveInput| async move {
                docker
                    .engine
                    .remove_network(&check_reference("network", &input.network)?)
                    .await
            },
        );
        commands.add_change(
            "nexigon.docker.networks.prune",
            "Remove unused networks.",
            |docker, _: IgnoredAny| async move {
                prune_result(docker.engine.prune_networks().await?)
            },
        );
    }
    if docker.settings.stacks_allowed() {
        commands.add_change(
            "nexigon.docker.stacks.deploy",
            "Create or update a Compose stack that the configuration does not manage and start it.",
            deploy_stack,
        );
        for (name, description, operation) in [
            (
                "nexigon.docker.stacks.start",
                "Start a Compose stack that the configuration does not manage.",
                ComposeOperation::Start,
            ),
            (
                "nexigon.docker.stacks.stop",
                "Stop a Compose stack that the configuration does not manage.",
                ComposeOperation::Stop,
            ),
            (
                "nexigon.docker.stacks.restart",
                "Restart the containers of a Compose stack.",
                ComposeOperation::Restart,
            ),
            (
                "nexigon.docker.stacks.remove",
                "Remove a Compose stack that the configuration does not manage, keeping its volumes.",
                ComposeOperation::Down,
            ),
        ] {
            commands.add_change(name, description, move |docker, input: DockerStackInput| {
                change_stack(docker, input, operation)
            });
        }
        commands.add_change(
            "nexigon.docker.stacks.update",
            "Pull the images of a Compose stack that the agent deployed and recreate the \
             containers whose image changed.",
            update_stack,
        );
        commands.add_change(
            super::CHECK_COMMAND,
            "Request an immediate check of the managed Compose stacks.",
            |docker, _: IgnoredAny| async move {
                docker.request_check();
                Ok(())
            },
        );
    }
}

/// Describe the engine from its version information.
///
/// Podman names its component `Podman Engine`, while Docker names it `Engine`.
pub(crate) fn engine_info(version: api::Version) -> DockerEngineInfo {
    let name = version
        .components
        .into_iter()
        .map(|component| component.name)
        .find(|name| name.ends_with("Engine") && name != "Engine")
        .unwrap_or_else(|| "Docker Engine".to_owned());
    DockerEngineInfo::new(name, version.version)
        .with_api_version(version.api_version.map(Into::into))
        .with_os(version.os.map(Into::into))
        .with_arch(version.arch.map(Into::into))
        .with_kernel_version(version.kernel_version.map(Into::into))
}

/// Registration of commands with a shared integration.
struct Commands<'a> {
    registry: &'a mut CommandRegistry,
    docker: &'a Arc<Docker>,
}

impl Commands<'_> {
    /// Register a command that inspects the engine, whose handler receives the
    /// decoded input.
    ///
    /// Handlers without output return `()`, which the command omits.
    fn add<I, O, F, Fut>(&mut self, name: &'static str, description: &'static str, handler: F)
    where
        I: DeserializeOwned + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(Arc<Docker>, I) -> Fut + Send + Sync + Copy + 'static,
        Fut: Future<Output = anyhow::Result<O>> + Send + 'static,
    {
        self.register(name, description, false, handler);
    }

    /// Register a command that changes the engine, which runs to completion in
    /// its own task.
    fn add_change<I, O, F, Fut>(
        &mut self,
        name: &'static str,
        description: &'static str,
        handler: F,
    ) where
        I: DeserializeOwned + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(Arc<Docker>, I) -> Fut + Send + Sync + Copy + 'static,
        Fut: Future<Output = anyhow::Result<O>> + Send + 'static,
    {
        self.register(name, description, true, handler);
    }

    fn register<I, O, F, Fut>(
        &mut self,
        name: &'static str,
        description: &'static str,
        detached: bool,
        handler: F,
    ) where
        I: DeserializeOwned + Send + 'static,
        O: Serialize + Send + 'static,
        F: Fn(Arc<Docker>, I) -> Fut + Send + Sync + Copy + 'static,
        Fut: Future<Output = anyhow::Result<O>> + Send + 'static,
    {
        let docker = self.docker.clone();
        self.registry.register_builtin(
            DeviceCommandDescriptor::new(name)
                .with_description(Some(description.into()))
                .with_category(Some(CATEGORY.into())),
            Arc::new(move |input, _| {
                let docker = docker.clone();
                Box::pin(async move {
                    let input: I = serde_json::from_value(input)
                        .map_err(|error| format!("invalid input: {error}"))?;
                    let output = if detached {
                        let Ok(permit) = docker.changes.clone().try_acquire_owned() else {
                            return Err("too many changes are in progress, try again later".into());
                        };
                        tokio::spawn(async move {
                            let _permit = permit;
                            handler(docker, input).await
                        })
                        .await
                        .map_err(|error| format!("the command failed: {error}"))?
                    } else {
                        handler(docker, input).await
                    }
                    .map_err(|error| format!("{error:#}"))?;
                    let output =
                        serde_json::to_value(output).expect("command outputs serialize to JSON");
                    Ok((!output.is_null()).then_some(output))
                })
            }),
        );
    }

    /// Register a command that sends items while it runs if the caller requests
    /// them.
    ///
    /// The handler runs as part of the invocation, so it ends when the caller
    /// stops the command.
    fn add_streaming<I, T, O, F, Fut>(
        &mut self,
        name: &'static str,
        description: &'static str,
        handler: F,
    ) where
        I: DeserializeOwned + Send + 'static,
        T: Serialize,
        O: Serialize + Send + 'static,
        F: Fn(Arc<Docker>, I, Option<Items<T>>) -> Fut + Send + Sync + Copy + 'static,
        Fut: Future<Output = anyhow::Result<O>> + Send + 'static,
    {
        let docker = self.docker.clone();
        self.registry.register_builtin(
            DeviceCommandDescriptor::new(name)
                .with_description(Some(description.into()))
                .with_category(Some(CATEGORY.into()))
                .with_stream(Some(DeviceCommandStream::new())),
            Arc::new(move |input, sink| {
                let docker = docker.clone();
                Box::pin(async move {
                    let input: I = serde_json::from_value(input)
                        .map_err(|error| format!("invalid input: {error}"))?;
                    let output = match sink {
                        None => handler(docker, input, None).await,
                        Some(sink) => {
                            let (sender, mut receiver) = mpsc::channel(ITEM_BUFFER);
                            let run = handler(docker, input, Some(Items(sender, PhantomData)));
                            tokio::pin!(run);
                            let output = loop {
                                tokio::select! {
                                    output = &mut run => break output,
                                    Some(item) = receiver.recv() => sink.send(item).await?,
                                }
                            };
                            while let Ok(item) = receiver.try_recv() {
                                sink.send(item).await?;
                            }
                            output
                        }
                    };
                    let output =
                        serde_json::to_value(output.map_err(|error| format!("{error:#}"))?)
                            .expect("command outputs serialize to JSON");
                    Ok((!output.is_null()).then_some(output))
                })
            }),
        );
    }
}

/// Sender of the items of a streaming command.
struct Items<T>(mpsc::Sender<serde_json::Value>, PhantomData<fn(&T)>);

impl<T: Serialize> Items<T> {
    /// Send an item, waiting while the caller is slow.
    ///
    /// Fails if the caller stopped the command.
    async fn send(&self, item: &T) -> anyhow::Result<()> {
        let value = serde_json::to_value(item).expect("items serialize to JSON");
        self.0
            .send(value)
            .await
            .map_err(|_| anyhow::anyhow!("the caller stopped the command"))
    }
}

async fn info(docker: Arc<Docker>, _: IgnoredAny) -> anyhow::Result<DockerInfo> {
    let (version, info) = tokio::try_join!(docker.engine.version(), docker.engine.info())?;
    Ok(DockerInfo::new(
        engine_info(version),
        info.containers,
        info.containers_running,
        info.images,
    )
    .with_cpus(info.ncpu)
    .with_memory(info.mem_total))
}

async fn list_containers(
    docker: Arc<Docker>,
    _: IgnoredAny,
) -> anyhow::Result<DockerContainerList> {
    let containers = docker.engine.containers().await?;
    Ok(DockerContainerList::new(
        containers
            .into_iter()
            .map(api::Container::into_contract)
            .collect::<anyhow::Result<Vec<_>>>()?
            .into(),
    ))
}

async fn inspect_container(
    docker: Arc<Docker>,
    input: DockerContainerInspectInput,
) -> anyhow::Result<nexigon_api::types::docker::DockerContainerDetails> {
    let inspect = docker
        .engine
        .inspect_container(&check_container(&input.container)?)
        .await?;
    inspect.into_contract(input.env_values.unwrap_or(false))
}

/// Read the most recent log records of a container, or follow them if the caller
/// requests items.
///
/// When following, the records arrive as items in the order in which the engine
/// reports them, and the output has no records.
async fn container_logs(
    docker: Arc<Docker>,
    input: DockerLogsInput,
    items: Option<Items<DockerLogRecord>>,
) -> anyhow::Result<DockerLogs> {
    let container = check_container(&input.container)?;
    let tail = input.tail.unwrap_or(logs::DEFAULT_TAIL);
    if !(1..=logs::MAX_TAIL).contains(&tail) {
        anyhow::bail!("tail must be between 1 and {}", logs::MAX_TAIL);
    }
    let since = input.since.map(|since| {
        let since = jiff::Timestamp::from(since);
        format!("{}.{:09}", since.as_second(), since.subsec_nanosecond())
    });
    let tty = docker.engine.inspect_container(&container).await?.has_tty();
    let output = docker
        .engine
        .logs(&container, tail, since, items.is_some())
        .await?;
    let mut output = std::pin::pin!(output);
    let mut decoder = logs::LogDecoder::new(tty);
    let mut snapshot = logs::LogSnapshot::default();
    loop {
        let decoded = match output.next().await {
            Some(chunk) => {
                decoder.push(&chunk.context("failed to read the logs from the container engine")?)
            }
            None => break,
        };
        match &items {
            Some(items) => {
                for record in decoded {
                    items.send(&record).await?;
                }
            }
            None => snapshot.extend(decoded),
        }
    }
    let remaining = decoder.finish()?;
    let Some(items) = items else {
        snapshot.extend(remaining);
        return Ok(snapshot.finish(tty));
    };
    for record in remaining {
        items.send(&record).await?;
    }
    Ok(DockerLogs::new(Vec::new().into()))
}

/// Sample the resource usage of running containers, or follow the usage of one
/// container if the caller requests items.
///
/// When following, a sample arrives as an item about every second until the
/// container stops, and the output has no samples.
async fn container_stats(
    docker: Arc<Docker>,
    input: DockerStatsInput,
    items: Option<Items<DockerContainerStats>>,
) -> anyhow::Result<DockerStatsList> {
    if let Some(items) = items {
        let container = check_container(
            input
                .container
                .as_deref()
                .context("following resource usage requires a container")?,
        )?;
        let samples = docker.engine.follow_stats(&container).await?;
        // Podman's first sample lacks the previous CPU usage.
        let mut samples = std::pin::pin!(samples.skip(1));
        while let Some(sample) = samples.next().await {
            items
                .send(&sample?.into_contract(&container, &container))
                .await?;
        }
        return Ok(DockerStatsList::new(Vec::new().into()));
    }
    if let Some(container) = input.container {
        let container = check_container(&container)?;
        let stats = docker.engine.stats(&container).await?;
        return Ok(DockerStatsList::new(
            vec![stats.into_contract(&container, &container)].into(),
        ));
    }
    let running = docker
        .engine
        .containers()
        .await?
        .into_iter()
        .filter(api::Container::is_running)
        .collect::<Vec<_>>();
    let stats = futures::stream::iter(running)
        .map(|container| {
            let docker = docker.clone();
            async move {
                match docker.engine.stats(&container.id).await {
                    Ok(stats) => Some(stats.into_contract(&container.id, container.name())),
                    // The container may have stopped since it was listed.
                    Err(error) => {
                        warn!(
                            container = container.name(),
                            error = format!("{error:#}"),
                            "failed to sample container statistics"
                        );
                        None
                    }
                }
            }
        })
        .buffer_unordered(STATS_CONCURRENCY)
        .filter_map(std::future::ready)
        .collect::<Vec<_>>()
        .await;
    Ok(DockerStatsList::new(stats.into()))
}

async fn list_images(docker: Arc<Docker>, _: IgnoredAny) -> anyhow::Result<DockerImageList> {
    let (images, containers) =
        tokio::try_join!(docker.engine.images(), docker.engine.containers())?;
    let mut usage = HashMap::<String, u32>::new();
    for container in containers {
        if let Some(image_id) = container.image_id {
            *usage.entry(image_id).or_default() += 1;
        }
    }
    Ok(DockerImageList::new(
        images
            .into_iter()
            .map(|image| {
                let containers = usage.get(&image.id).copied().unwrap_or(0);
                image.into_contract(Some(containers))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into(),
    ))
}

async fn list_volumes(docker: Arc<Docker>, _: IgnoredAny) -> anyhow::Result<DockerVolumeList> {
    let (volumes, containers) =
        tokio::try_join!(docker.engine.volumes(), docker.engine.containers())?;
    let mut users = HashMap::<String, Vec<String>>::new();
    for container in &containers {
        for volume in container.volumes() {
            users
                .entry(volume.to_owned())
                .or_default()
                .push(container.name().to_owned());
        }
    }
    Ok(DockerVolumeList::new(
        volumes
            .into_iter()
            .map(|volume| {
                let containers = users.remove(&volume.name).unwrap_or_default();
                volume.into_contract(containers)
            })
            .collect::<Vec<_>>()
            .into(),
    ))
}

async fn list_networks(docker: Arc<Docker>, _: IgnoredAny) -> anyhow::Result<DockerNetworkList> {
    let networks = docker.engine.networks().await?;
    Ok(DockerNetworkList::new(
        networks
            .into_iter()
            .map(api::Network::into_contract)
            .collect::<Vec<_>>()
            .into(),
    ))
}

async fn list_stacks(docker: Arc<Docker>, _: IgnoredAny) -> anyhow::Result<DockerStackList> {
    let containers = docker.engine.containers().await?;
    let deployed = docker.files.names().await?;
    let managed = docker.managed_stacks().unwrap_or_default();
    let mut stacks = api::stack_counts(&containers);
    for name in deployed.iter().chain(&managed) {
        stacks.entry(name.clone()).or_default();
    }
    Ok(DockerStackList::new(
        stacks
            .into_iter()
            .map(|(name, counts)| {
                let is_deployed = deployed.contains(&name);
                let is_managed = managed.contains(&name);
                DockerStack::new(
                    name,
                    is_managed,
                    is_deployed,
                    counts.containers,
                    counts.running,
                )
            })
            .collect::<Vec<_>>()
            .into(),
    ))
}

async fn get_stack(
    docker: Arc<Docker>,
    input: DockerStackInput,
) -> anyhow::Result<DockerStackDefinition> {
    let stack = checked_stack_name(&input.stack)?;
    let Some(definition) = docker.files.read(&stack).await? else {
        anyhow::bail!("the agent did not deploy stack {stack}");
    };
    Ok(DockerStackDefinition::new(
        definition.compose,
        definition
            .env
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    ))
}

async fn deploy_stack(docker: Arc<Docker>, input: DockerStackDeployInput) -> anyhow::Result<()> {
    let stack = checked_stack_name(&input.stack)?;
    let definition = StackDefinition::new(&input.compose, input.env.iter().flatten());
    definition.validate().map_err(anyhow::Error::msg)?;
    let files = &docker.files;
    files
        .prepare(&docker.cli, &stack, &definition, false)
        .await?;
    let _guard = docker.lock_device().await;
    ensure_unmanaged(&docker, &stack)?;
    if files.read(&stack).await?.is_none() {
        ensure_new_project(&docker, &stack).await?;
    }
    // A recorded managed configuration no longer describes the stack.
    files.set_applied(&stack, None).await?;
    files.replace(&stack, &definition).await?;
    let result = docker
        .cli
        .compose(&stack, Some(&files.path(&stack)), ComposeOperation::Up)
        .await;
    // The stack's operations keep using the definition that worked.
    match &result {
        Ok(()) => files.commit(&stack).await?,
        Err(_) => files.rollback(&stack).await?,
    }
    docker.request_check();
    result
}

/// Run a Compose operation on a stack.
///
/// Operations that change the state of a stack are rejected for managed stacks,
/// whose desired state the configuration defines. Restarting keeps the state.
async fn change_stack(
    docker: Arc<Docker>,
    input: DockerStackInput,
    operation: ComposeOperation,
) -> anyhow::Result<()> {
    let stack = checked_stack_name(&input.stack)?;
    let _guard = docker.lock_device().await;
    if operation != ComposeOperation::Restart {
        ensure_unmanaged(&docker, &stack)?;
    }
    let deployed = docker.files.read(&stack).await?.is_some();
    let directory = deployed.then(|| docker.files.path(&stack));
    let result = docker
        .cli
        .compose(&stack, directory.as_deref(), operation)
        .await;
    if result.is_ok() && operation == ComposeOperation::Down {
        docker.files.remove(&stack).await?;
    }
    docker.request_check();
    result
}

/// Pull the images of a stack that the agent deployed and recreate the containers
/// whose image changed.
///
/// Updating keeps the stack's state, so it also applies to managed stacks, and a
/// stopped stack stays stopped.
async fn update_stack(docker: Arc<Docker>, input: DockerStackInput) -> anyhow::Result<()> {
    let stack = checked_stack_name(&input.stack)?;
    if docker.files.read(&stack).await?.is_none() {
        anyhow::bail!("only stacks that the agent deployed can be updated");
    }
    let directory = docker.files.path(&stack);
    // Pulling only adds images, so it does not need the device lock, which
    // would otherwise delay system updates for as long as pulls take.
    docker
        .cli
        .compose(&stack, Some(&directory), ComposeOperation::Pull)
        .await?;
    let _guard = docker.lock_device().await;
    let running = docker
        .engine
        .containers()
        .await?
        .iter()
        .any(|container| container.stack() == Some(stack.as_str()) && container.is_running());
    let recreate = if running {
        ComposeOperation::Up
    } else {
        ComposeOperation::Create
    };
    let result = docker.cli.compose(&stack, Some(&directory), recreate).await;
    docker.request_check();
    result
}

/// Reject a stack that the configuration manages, which the next check would
/// change back.
///
/// The caller must hold the device lock, so that a check does not change the
/// managed stacks concurrently.
fn ensure_unmanaged(docker: &Docker, stack: &str) -> anyhow::Result<()> {
    match docker.managed_stacks() {
        None => anyhow::bail!("the agent has not checked the stacks yet"),
        Some(managed) if managed.contains(stack) => anyhow::bail!(
            "dev.nexigon.docker.config manages stack {stack}, so change its configuration instead"
        ),
        Some(_) => Ok(()),
    }
}

fn prune_result(report: api::PruneReport) -> anyhow::Result<DockerPruneResult> {
    Ok(
        DockerPruneResult::new(u32::try_from(report.removed()).unwrap_or(u32::MAX))
            .with_reclaimed(report.space_reclaimed),
    )
}

/// Check the name or ID of a container.
pub(crate) fn check_container(container: &str) -> anyhow::Result<String> {
    let mut chars = container.chars();
    let valid = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && chars.all(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '.' | '-'));
    if !valid {
        anyhow::bail!("invalid container {container:?}");
    }
    Ok(container.to_owned())
}

/// Check a reference to an image, volume, or network.
///
/// References must not look like options of the command-line tool.
fn check_reference(kind: &str, reference: &str) -> anyhow::Result<String> {
    if reference.is_empty()
        || reference.starts_with('-')
        || reference
            .chars()
            .any(|char| char.is_whitespace() || char.is_control())
    {
        anyhow::bail!("invalid {kind} {reference:?}");
    }
    Ok(reference.to_owned())
}

fn checked_stack_name(stack: &str) -> anyhow::Result<String> {
    check_stack_name(stack).map_err(anyhow::Error::msg)?;
    Ok(stack.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Container and other references reject values that could be options or
    /// escape a path segment of the API.
    #[test]
    fn references_are_validated() {
        assert!(check_container("web-1").is_ok());
        assert!(check_container("0f3a_b.c").is_ok());
        for invalid in ["", "-x", "a/b", "a b", "../x"] {
            assert!(check_container(invalid).is_err(), "{invalid}");
        }
        assert!(check_reference("image", "docker.io/library/alpine:3").is_ok());
        assert!(check_reference("image", "sha256:abc").is_ok());
        for invalid in ["", "--help", "a b", "a\nb"] {
            assert!(check_reference("image", invalid).is_err(), "{invalid}");
        }
    }
}
