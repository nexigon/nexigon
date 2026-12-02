//! Management of a Docker or Podman engine over a Unix socket.
//!
//! When enabled in the agent configuration, the integration lets Nexigon Hub
//! manage the containers, images, volumes, networks, and Compose stacks of the
//! container engine on the device. [`settings`] reads the integration from the
//! configuration, and [`Docker`] holds the state that the parts of the
//! integration share:
//!
//! - The [`commands`] inspect and change the engine through its API and run Compose with
//!   the engine's command-line tool.
//! - [`exec`] serves consoles in containers over channels that Nexigon Hub opens.
//! - With stacks enabled, [`run`] converges the stacks on the device toward the desired
//!   state in `dev.nexigon.docker.config` and reports their status in
//!   `dev.nexigon.docker.status`. It checks periodically and when the
//!   `nexigon.docker.check` command requests a check.
//!
//! Access to the engine grants root privileges on the device. The configuration
//! therefore enables changes, consoles, and stacks separately, and the agent only
//! offers the commands and channels that the configuration allows.
//!
//! Stacks change only while the integration holds the device lock that it shares
//! with the other integrations, so that a reboot into a new system does not
//! interrupt a deployment.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use nexigon_api::types::properties::AgentDockerConfig;
use nexigon_ids::ids::DeviceId;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::config::Config;
use crate::config::DockerEngine;
use crate::config::DockerIntegrationConfig;
use crate::hub_link::HubLink;
use crate::reconcile::DEFAULT_CHECK_INTERVAL;
use crate::reconcile::DEFAULT_CHECK_JITTER;
use crate::reconcile::error_delay;
use crate::reconcile::wait_for_check;

mod api;
mod check;
pub(crate) mod commands;
mod engine;
pub(crate) mod exec;
mod logs;
mod stacks;

use check::Checker;
use engine::Engine;
use stacks::Cli;
use stacks::StackFiles;

/// Device command that requests an immediate check of the managed stacks.
pub(crate) const CHECK_COMMAND: &str = "nexigon.docker.check";
/// Default API socket of Docker.
const DEFAULT_DOCKER_SOCKET: &str = "/var/run/docker.sock";
/// Default API socket of rootful Podman.
const DEFAULT_PODMAN_SOCKET: &str = "/run/podman/podman.sock";
/// Maximum number of changes of the engine that run at the same time.
const MAX_CONCURRENT_CHANGES: usize = 4;
/// Directory of the stacks below the agent's data directory.
const DEFAULT_STACKS_DIRECTORY: &str = "docker/stacks";

/// Docker settings from the agent configuration.
#[derive(Debug, Clone)]
pub(crate) struct DockerSettings {
    engine: DockerEngine,
    socket: PathBuf,
    read_only: bool,
    exec: bool,
    stacks: bool,
    stacks_path: PathBuf,
    check_interval: Duration,
    check_jitter: Duration,
}

impl DockerSettings {
    /// Whether the integration may change the engine.
    pub(crate) fn changes_allowed(&self) -> bool {
        !self.read_only
    }

    /// Whether the integration offers consoles in containers.
    pub(crate) fn exec_allowed(&self) -> bool {
        !self.read_only && self.exec
    }

    /// Whether the integration deploys and changes stacks.
    pub(crate) fn stacks_allowed(&self) -> bool {
        !self.read_only && self.stacks
    }
}

/// Read the Docker settings from the agent configuration, if enabled.
///
/// `data_path` is the agent's data directory, below which the stacks are stored
/// by default.
pub(crate) fn settings(config: &Config, data_path: &Path) -> Option<DockerSettings> {
    let docker = enabled_config(config)?;
    let engine = docker.engine.clone().unwrap_or(DockerEngine::Docker);
    let socket = docker.socket.clone().unwrap_or_else(|| {
        PathBuf::from(match engine {
            DockerEngine::Docker => DEFAULT_DOCKER_SOCKET,
            DockerEngine::Podman => DEFAULT_PODMAN_SOCKET,
        })
    });
    Some(DockerSettings {
        engine,
        socket,
        read_only: docker.read_only.unwrap_or(false),
        exec: docker.exec.unwrap_or(false),
        stacks: docker.stacks.unwrap_or(false),
        stacks_path: docker
            .stacks_path
            .clone()
            .unwrap_or_else(|| data_path.join(DEFAULT_STACKS_DIRECTORY)),
        check_interval: docker
            .check_interval_secs
            .map_or(DEFAULT_CHECK_INTERVAL, Duration::from_secs),
        check_jitter: docker
            .check_jitter_secs
            .map_or(DEFAULT_CHECK_JITTER, Duration::from_secs),
    })
}

/// Describe the integration for `dev.nexigon.system.info`, so that Nexigon Hub
/// offers what the configuration allows.
pub(crate) fn agent_config(config: &Config) -> AgentDockerConfig {
    let Some(docker) = enabled_config(config) else {
        return AgentDockerConfig::new().with_enabled(Some(false));
    };
    let read_only = docker.read_only.unwrap_or(false);
    AgentDockerConfig::new()
        .with_enabled(Some(true))
        .with_read_only(Some(read_only))
        .with_exec(Some(!read_only && docker.exec.unwrap_or(false)))
        .with_stacks(Some(!read_only && docker.stacks.unwrap_or(false)))
}

/// State of the integration that the commands, consoles, and checks share.
pub(crate) struct Docker {
    settings: DockerSettings,
    engine: Engine,
    cli: Cli,
    files: StackFiles,
    /// Serializes changes of the device with the other integrations.
    device_lock: Arc<Mutex<()>>,
    /// Wakes the check loop for an immediate check.
    check_requested: Notify,
    /// Stacks that the configuration lists, as of the last check, or `None`
    /// before the first check read the configuration.
    managed: std::sync::Mutex<Option<BTreeSet<String>>>,
    /// Limits the changes that run on after their commands ended.
    pub(crate) changes: Arc<tokio::sync::Semaphore>,
}

impl Docker {
    /// Create the integration, sharing the device lock with the other
    /// integrations.
    pub(crate) fn new(
        settings: DockerSettings,
        device_lock: Arc<Mutex<()>>,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            engine: Engine::new(&settings.socket)?,
            cli: Cli::new(&settings.engine, &settings.socket),
            files: StackFiles::new(settings.stacks_path.clone()),
            settings,
            device_lock,
            changes: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CHANGES)),
            check_requested: Notify::new(),
            managed: std::sync::Mutex::new(None),
        }))
    }

    pub(crate) fn settings(&self) -> &DockerSettings {
        &self.settings
    }

    /// Request an immediate check of the managed stacks.
    pub(crate) fn request_check(&self) {
        self.check_requested.notify_one();
    }

    async fn lock_device(&self) -> OwnedMutexGuard<()> {
        self.device_lock.clone().lock_owned().await
    }

    fn managed_stacks(&self) -> Option<BTreeSet<String>> {
        self.managed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_managed_stacks(&self, stacks: BTreeSet<String>) {
        *self
            .managed
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(stacks);
    }
}

/// Check the managed stacks until cancelled.
///
/// The first check runs immediately, and `nexigon.docker.check` wakes the loop
/// for an immediate check. After a failed attempt, the next check follows
/// after five minutes plus the jitter. `cancellation` stops the loop between checks. A
/// deployment in progress runs to completion, so the caller must await the loop.
pub(crate) async fn run(
    docker: Arc<Docker>,
    link: HubLink,
    device_id: DeviceId,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let check_interval = docker.settings.check_interval;
    let check_jitter = docker.settings.check_jitter;
    {
        let _guard = docker.lock_device().await;
        match docker.files.recover().await {
            Ok(stacks) if !stacks.is_empty() => {
                warn!(?stacks, "restored stacks whose deployment was interrupted");
            }
            Ok(_) => {}
            Err(error) => warn!(error = format!("{error:#}"), "failed to recover stacks"),
        }
    }
    let mut checker = Checker::new(docker.clone(), link.executor(), device_id);
    while !cancellation.is_cancelled() {
        let sessions = link.sessions();
        // A panicking check must not end the integration or the agent.
        let delay = match AssertUnwindSafe(checker.check()).catch_unwind().await {
            Ok(Ok(true)) => Some(check_interval),
            Ok(Ok(false)) => Some(error_delay(check_interval)),
            Ok(Err(error)) => {
                warn!(error = format!("{error:#}"), "Docker check failed");
                None
            }
            Err(payload) => {
                let panic = crate::run::panic_message(payload);
                error!(panic, "Docker check panicked");
                None
            }
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(()),
            () = docker.check_requested.notified() => info!("Docker check requested"),
            () = wait_for_check(&link, sessions, delay, check_interval, check_jitter) => {}
        }
    }
    Ok(())
}

fn enabled_config(config: &Config) -> Option<&DockerIntegrationConfig> {
    config
        .integrations
        .as_ref()?
        .docker
        .as_ref()
        .filter(|docker| cfg!(unix) && docker.enabled == Some(true))
}
