//! Run a device agent from the command line or embed one with [`run_with_connection`].
//!
//! The local API can start before the agent connects to Nexigon Hub. Once
//! the Hub identifies the device, the agent starts the configured reconciliation
//! loops, operation poller and system information publisher. They use [`HubLink`]
//! to follow the current connection and keep running across reconnects.
//!
//! Each connection has its own session. The session serves incoming channels
//! for terminals, TCP forwarding and commands. The agent closes those channels
//! and drains the session's tasks before reconnecting.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nexigon_agent_protocol::MAX_CONCURRENT_COMMANDS;
use nexigon_api::types::devices::SetDevicePropertyAction;
use nexigon_client::WebsocketConnection;
use nexigon_ids::ids::DeviceId;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

use self::integrations::Integrations;
use self::session::Connections;
use self::session::Session;
use self::tasks::TaskCompletion;
use self::tasks::TaskKind;
#[cfg(any(
    feature = "systemd",
    feature = "system-updates",
    feature = "rugix-apps",
    feature = "docker"
))]
pub(crate) use self::tasks::panic_message;
use self::tasks::run_until_cancelled;
use self::tasks::shutdown_tasks;
use self::tasks::spawn_background;
use crate::config::Config;
#[cfg(feature = "docker")]
use crate::docker::Docker;
use crate::handlers::CommandRegistry;
use crate::hub_link::HubExecutor;
use crate::hub_link::HubLink;
use crate::hub_link::LinkController;
use crate::hub_link::hub_link;
use crate::operation_ledger::OperationLedger;
use crate::operations;
use crate::operations::OperationPoller;
use crate::reconnect::reconnect_settings;
#[cfg(feature = "rugix-apps")]
use crate::rugix_apps::AppExportPorts;
use crate::system_info::get_system_info;
#[cfg(feature = "system-updates")]
use crate::system_updates::SystemUpdates;

mod channels;
mod integrations;
mod session;
mod startup;
mod tasks;

pub use startup::AgentHandle;
pub use startup::run;
pub use startup::spawn;

const SYSTEM_INFO_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Startup overrides for [`run_with_connection`].
#[derive(Default)]
pub struct RunOptions {
    /// Receives the [`DeviceId`] after the first successful identification.
    pub ready: Option<oneshot::Sender<DeviceId>>,
    /// System updates replacing the integration in the agent configuration.
    #[cfg(feature = "system-updates")]
    pub system_updates: Option<SystemUpdates>,
}

/// Run the agent on an already-established connection.
///
/// Returns an error if an enabled integration requires a missing Cargo feature.
/// The agent stops when the connection ends or `shutdown` resolves.
pub async fn run_with_connection(
    config: Arc<Config>,
    config_dir: &Path,
    connection: WebsocketConnection,
    shutdown: impl Future<Output = ()> + Send + 'static,
    options: RunOptions,
) -> anyhow::Result<()> {
    crate::config::validate_integration_features(&config)?;
    run_sessions(
        config,
        config_dir,
        Connections::Single(Some(connection)),
        shutdown,
        options,
    )
    .await
}

/// Run the agent with one session per connection until the connections are
/// exhausted or `shutdown` resolves.
///
/// With a single connection, the result is the result of its session.
async fn run_sessions(
    config: Arc<Config>,
    config_dir: &Path,
    connections: Connections,
    shutdown: impl Future<Output = ()> + Send + 'static,
    mut options: RunOptions,
) -> anyhow::Result<()> {
    let ready = options.ready.take();
    crate::config::exports::log_export_problems(&config);

    let configured = Integrations::new(&config, config_dir, options);
    let services = configured.channel_services(config.clone());
    let device_lock = configured.device_lock.clone();
    let settings = SessionSettings {
        services,
        command_slots: command_slots(),
        supervisor_queue_capacity: crate::config::multiplex_settings(&config)
            .context("invalid multiplex configuration")?
            .supervisor_queue_capacity(),
        identify_timeout: reconnect_settings(&config)
            .context("invalid connection configuration")?
            .connect_timeout(),
    };
    let operation_ledger = if operations::polling_enabled(config.operations.as_ref()) {
        Some(
            OperationLedger::load(&crate::data_path(&config, config_dir))
                .await
                .context("cannot open operation execution ledger")?,
        )
    } else {
        None
    };

    // `shutdown_requested` signals a requested shutdown, while `stopping`
    // also signals that the connections are exhausted. The system update loop
    // tells them apart when it finishes an installation.
    let shutdown_requested = CancellationToken::new();
    let shutdown_watcher = tokio::spawn({
        let shutdown_requested = shutdown_requested.clone();
        async move {
            shutdown.await;
            shutdown_requested.cancel();
        }
    });
    let stopping = shutdown_requested.child_token();
    let (link_controller, link) = hub_link();
    let mut agent_tasks = JoinSet::new();
    #[cfg(unix)]
    start_local_api(&config, &mut agent_tasks, link.clone(), stopping.clone());
    #[cfg(all(target_os = "linux", feature = "system-runtime"))]
    configured.start_agent_record_publisher(&mut agent_tasks, &link, &stopping);

    let mut runtime = Runtime {
        connections,
        settings,
        link,
        controller: link_controller,
        shutdown_requested,
        stopping,
        tasks: agent_tasks,
    };

    let first = runtime.next_session().await;
    let (result, integration_tasks) = match first {
        Ok(Some(session)) => {
            runtime.mark_session_connected(&session);
            if let Some(ready) = ready {
                let _ = ready.send(session.device_id.clone());
            }
            runtime.start_device_tasks(&session.device_id, operation_ledger);
            let integration_tasks = configured.start(&session.device_id, &mut runtime);
            (runtime.serve_sessions(session).await, integration_tasks)
        }
        Ok(None) => (Ok(()), Vec::new()),
        Err(error) => (Err(error), Vec::new()),
    };

    runtime.stopping.cancel();
    shutdown_tasks(&mut runtime.tasks).await;
    for (name, task) in integration_tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => error!(?error, "{name} failed"),
            Err(error) => error!(?error, "{name} panicked"),
        }
    }
    // Commands may still change apps after their invocations ended. A service
    // manager may end the agent before they finish, after its stop timeout.
    let _ = device_lock.lock().await;
    shutdown_watcher.abort();
    result
}

/// Long-lived resources shared across connections. Sessions own their channel tasks.
struct Runtime {
    connections: Connections,
    settings: SessionSettings,
    link: HubLink,
    controller: LinkController,
    shutdown_requested: CancellationToken,
    stopping: CancellationToken,
    tasks: JoinSet<TaskCompletion>,
}

impl Runtime {
    async fn next_session(&mut self) -> anyhow::Result<Option<Session>> {
        self.connections
            .next_session(&self.settings, &self.controller, &self.shutdown_requested)
            .await
    }

    fn mark_session_connected(&self, session: &Session) {
        self.controller
            .connected(session.device_id.clone(), session.connection_ref.clone());
    }

    /// Start device-specific work once the first session has identified the device.
    fn start_device_tasks(&mut self, device_id: &DeviceId, ledger: Option<OperationLedger>) {
        let config = &self.settings.services.config;
        if config
            .telemetry
            .as_ref()
            .and_then(|t| t.system_info)
            .unwrap_or(true)
        {
            spawn_background(
                &mut self.tasks,
                TaskKind::SystemInfo,
                publish_system_info(
                    config.clone(),
                    self.link.clone(),
                    device_id.clone(),
                    self.stopping.clone(),
                ),
            );
        }
        if let Some(ledger) = ledger {
            let poller = OperationPoller {
                link: self.link.clone(),
                device_id: device_id.clone(),
                command_registry: self.settings.services.command_registry.clone(),
                command_slots: self.settings.command_slots.clone(),
                ledger,
                poll_interval: operations::poll_interval(config),
            };
            spawn_background(
                &mut self.tasks,
                TaskKind::Operations,
                operations::run(poller, self.stopping.clone()),
            );
        }
    }

    /// Reconnect only after closing the current session and draining its tasks.
    async fn serve_sessions(&mut self, mut session: Session) -> anyhow::Result<()> {
        let device_id = session.device_id.clone();
        let mut registry_to_publish = self.settings.services.command_registry.clone();
        loop {
            if let Some(registry) = &registry_to_publish {
                let mut executor = self.link.executor();
                let publish = publish_property(
                    &mut executor,
                    &device_id,
                    "dev.nexigon.commands",
                    registry.manifest(),
                );
                if run_until_cancelled(&self.shutdown_requested, publish).await == Some(true) {
                    registry_to_publish = None;
                }
            }
            let result = session.run().await;
            match &result {
                Ok(()) if self.shutdown_requested.is_cancelled() => {}
                Ok(()) => info!("connection to Nexigon Hub ended"),
                Err(error) => warn!(
                    error = format!("{error:#}"),
                    "connection to Nexigon Hub failed"
                ),
            }
            self.controller
                .disconnected(result.as_ref().err().map(|e| format!("{e:#}")));
            session.close().await;
            if matches!(self.connections, Connections::Single(_)) {
                return result;
            }
            let Some(next) = self.next_session().await? else {
                return Ok(());
            };
            if next.device_id != device_id {
                let error = anyhow::anyhow!(
                    "the device ID changed from {device_id} to {}; restart the agent",
                    next.device_id
                );
                next.close().await;
                return Err(error);
            }
            self.mark_session_connected(&next);
            session = next;
        }
    }
}

/// Configuration and limits shared by all sessions.
pub(crate) struct SessionSettings {
    services: ChannelServices,
    command_slots: Arc<Semaphore>,
    supervisor_queue_capacity: usize,
    /// Time allowed for identifying the device after connecting.
    identify_timeout: Duration,
}

/// Configuration and integrations that the channels of a connection use.
#[derive(Clone)]
struct ChannelServices {
    #[cfg(target_os = "linux")]
    terminal: Option<Arc<crate::terminal::TerminalSettings>>,
    config: Arc<Config>,
    command_registry: Option<Arc<CommandRegistry>>,
    #[cfg(feature = "docker")]
    docker: Option<Arc<Docker>>,
    /// Ports of app exports to which the agent permits TCP forwarding, if any.
    #[cfg(feature = "rugix-apps")]
    app_exports: Option<AppExportPorts>,
}

/// Write an unconditional property. The caller decides when to retry a failed write.
async fn publish_property(
    executor: &mut HubExecutor,
    device_id: &DeviceId,
    name: &str,
    value: impl serde::Serialize,
) -> bool {
    let value = match serde_json::to_value(value) {
        Ok(value) => value,
        Err(error) => {
            warn!(property = name, ?error, "cannot serialize device property");
            return false;
        }
    };
    let action = SetDevicePropertyAction::new(device_id.clone(), name.to_owned(), value.into());
    match executor.execute(action).await {
        Ok(Ok(_)) => true,
        Ok(Err(error)) => {
            warn!(property = name, message = %error.message, "device property rejected");
            false
        }
        Err(error) => {
            warn!(property = name, ?error, "failed to publish device property");
            false
        }
    }
}

/// Publish the system information periodically until cancelled.
///
/// After a failure, retry at the next interval or sooner on reconnection.
async fn publish_system_info(
    config: Arc<Config>,
    link: HubLink,
    device_id: DeviceId,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let mut executor = link.executor();
    loop {
        let sessions = link.sessions();
        let update = publish_property(
            &mut executor,
            &device_id,
            "dev.nexigon.system.info",
            get_system_info(&config),
        );
        let Some(published) = run_until_cancelled(&cancellation, update).await else {
            return Ok(());
        };
        tokio::select! {
            () = cancellation.cancelled() => return Ok(()),
            () = tokio::time::sleep(SYSTEM_INFO_INTERVAL) => {}
            () = link.connected_after(sessions), if !published => {}
        }
    }
}

fn command_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_CONCURRENT_COMMANDS))
}

#[cfg(unix)]
fn start_local_api(
    config: &Config,
    tasks: &mut JoinSet<TaskCompletion>,
    link: HubLink,
    cancellation: CancellationToken,
) {
    let local = config.local_api.clone().unwrap_or_default();
    if local.enabled != Some(false) {
        spawn_background(tasks, TaskKind::LocalApi, async move {
            crate::local_api::serve(&local, link, cancellation.cancelled_owned()).await
        });
    }
}
