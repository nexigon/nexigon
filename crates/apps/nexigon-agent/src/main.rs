//! Nexigon Agent binary.
//!
//! A thin shim around the `nexigon_agent` library: parses CLI arguments,
//! initialises process-global state (logging + crypto provider) once, and
//! dispatches to the library or to one-shot CLI handlers.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use clap::Parser;
use nexigon_agent::device_api::DeviceExecutor;
use nexigon_agent::install_crypto_provider;
#[cfg(unix)]
use nexigon_agent_api::DEFAULT_SOCKET_PATH;
#[cfg(unix)]
use nexigon_agent_api::client::LocalConnectError;
#[cfg(unix)]
use nexigon_agent_api::client::LocalExecutor;
#[cfg(unix)]
use nexigon_agent_api::client::connect_local_executor;
#[cfg(unix)]
use nexigon_agent_api::client::fetch_status;
#[cfg(unix)]
use nexigon_agent_api::types::handshake::ServerErrorCode;
use nexigon_api::Action;
use nexigon_api::types::actor::Actor;
use nexigon_api::types::actor::GetActorAction;
use nexigon_api::types::datetime::Timestamp;
use nexigon_api::types::devices::DeviceEvent;
use nexigon_api::types::devices::DeviceEventSeverity;
use nexigon_api::types::devices::GetDevicePropertyAction;
use nexigon_api::types::devices::IssueDeviceTokenAction;
use nexigon_api::types::devices::PublishDeviceEventsAction;
use nexigon_api::types::devices::SetDevicePropertyAction;
use nexigon_client::ClientExecutor;
use nexigon_client::Execute;
use nexigon_client::ExecutionResult;
use nexigon_client::connect_executor;
use nexigon_common::RepositoriesCmd;
use nexigon_common::execute_repositories_cmd;
use nexigon_ids::Generate;
use nexigon_ids::ids::DeviceEventId;
#[cfg(unix)]
use tracing::debug;
use tracing::info;
#[cfg(unix)]
use tracing::warn;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let _logging_guard = si_observability::Initializer::new("NEXIGON")
        .apply(&args.logging)
        .init();
    info!("starting Nexigon Agent");
    install_crypto_provider();

    let config_path: PathBuf = args
        .config
        .clone()
        .unwrap_or_else(|| Path::new("/etc/nexigon/agent.toml").to_path_buf());

    match args.cmd {
        Cmd::Run => {
            nexigon_agent::run(&config_path, stop_requested()).await?;
        }
        #[cfg(unix)]
        Cmd::Status => {
            let socket_path = local_api_socket_path(&config_path).await;
            let status = fetch_status(&socket_path)
                .await
                .with_context(|| format!("cannot query the agent at {}", socket_path.display()))?;
            println!("{}", serde_json::to_string(&status).unwrap());
        }
        Cmd::Device(cmd) => {
            let mut session = OneShot::open(&config_path).await?;
            run_device_cmd(&mut session.executor, &session.actor, cmd).await?;
        }
        Cmd::Events(cmd) => {
            let mut session = OneShot::open(&config_path).await?;
            run_events_cmd(&mut session.executor, &session.actor, cmd).await?;
        }
        #[cfg(feature = "firewall")]
        Cmd::Firewall(FirewallCmd::Restore) => {
            let (config, config_dir) = nexigon_agent::load_config(&config_path).await?;
            nexigon_agent::firewall::restore(&config, &config_dir).await?;
        }
        Cmd::Repositories(cmd) => {
            let session = OneShot::open(&config_path).await?;
            // The repository commands are shared with Nexigon CLI and may invoke
            // actions outside the Device API.
            execute_repositories_cmd(&cmd, &mut session.executor.into_inner()).await?;
        }
    }
    Ok(())
}

/// Resolve when the agent is asked to stop with SIGINT or, on Unix, SIGTERM,
/// which service managers such as systemd send.
async fn stop_requested() {
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                terminate.recv().await;
            }
            Err(error) => {
                warn!("cannot handle SIGTERM: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!("cannot handle SIGINT: {error}");
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = terminate => info!("received SIGTERM, stopping"),
        () = interrupt => info!("received SIGINT, stopping"),
    }
}

/// Session scaffolding for one-shot CLI subcommands.
///
/// Resolves the device actor and an executor that targets either the
/// agent's local API socket (preferred — reuses the agent's existing
/// hub connection) or a fresh hub link as a fallback if the agent is not
/// running. If the agent runs but is not connected, the command fails rather
/// than adding a connection of its own while Nexigon Hub is unreachable.
struct OneShot {
    executor: DeviceExecutor<OneShotExecutor>,
    actor: nexigon_api::types::actor::DeviceActor,
    _connection_task: Option<tokio::task::JoinHandle<()>>,
}

impl OneShot {
    #[cfg(unix)]
    async fn open(config_path: &Path) -> anyhow::Result<Self> {
        let socket_path = local_api_socket_path(config_path).await;
        match connect_local_executor(&socket_path).await {
            Ok(executor) => {
                debug!(?socket_path, "connected to agent local API");
                let mut executor = DeviceExecutor::new(OneShotExecutor::Local(executor));
                let actor = resolve_device_actor(&mut executor).await?;
                Ok(Self {
                    executor,
                    actor,
                    _connection_task: None,
                })
            }
            Err(LocalConnectError::Rejected(error))
                if matches!(error.code, ServerErrorCode::HubUnavailable) =>
            {
                bail!("the agent cannot reach Nexigon Hub: {}", error.message);
            }
            Err(e) => {
                warn!(
                    ?socket_path,
                    "agent local API unavailable ({e}); falling back to direct hub connection",
                );
                Self::open_remote(config_path).await
            }
        }
    }

    #[cfg(not(unix))]
    async fn open(config_path: &Path) -> anyhow::Result<Self> {
        Self::open_remote(config_path).await
    }

    async fn open_remote(config_path: &Path) -> anyhow::Result<Self> {
        let (config, config_dir) = nexigon_agent::load_config(config_path).await?;
        let connection = nexigon_agent::connect(&config, &config_dir, false).await?;
        let mut connection_ref = connection.make_ref();
        let connection_task = connection.spawn();
        let executor = connect_executor(&mut connection_ref)
            .await
            .context("cannot open executor channel")?;
        let mut executor = DeviceExecutor::new(OneShotExecutor::Remote(executor));
        let actor = resolve_device_actor(&mut executor).await?;
        Ok(Self {
            executor,
            actor,
            _connection_task: Some(connection_task),
        })
    }
}

/// Executor variants used by [`OneShot`].
enum OneShotExecutor {
    #[cfg(unix)]
    Local(LocalExecutor),
    Remote(ClientExecutor),
}

impl Execute for OneShotExecutor {
    async fn execute<A: Action>(&mut self, action: A) -> ExecutionResult<A::Output> {
        match self {
            #[cfg(unix)]
            OneShotExecutor::Local(executor) => executor.execute(action).await,
            OneShotExecutor::Remote(executor) => executor.execute(action).await,
        }
    }
}

/// Path of the local API socket in the agent configuration.
///
/// Falls back to the default path if the configuration cannot be read, for
/// example by a user who may access the socket but not the configuration.
#[cfg(unix)]
async fn local_api_socket_path(config_path: &Path) -> PathBuf {
    match nexigon_agent::load_config(config_path).await {
        Ok((config, _)) => config
            .local_api
            .as_ref()
            .and_then(|local_api| local_api.socket_path.clone()),
        Err(error) => {
            debug!(?error, "cannot read the agent configuration");
            None
        }
    }
    .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH))
}

async fn resolve_device_actor(
    executor: &mut DeviceExecutor<OneShotExecutor>,
) -> anyhow::Result<nexigon_api::types::actor::DeviceActor> {
    match executor
        .execute(GetActorAction::new())
        .await
        .context("cannot execute GetActor")?
        .map_err(|e| anyhow::anyhow!("GetActor failed: {}", e.message))?
        .actor
    {
        Actor::Device(actor) => Ok(actor),
        _ => bail!("received unexpected actor type"),
    }
}

async fn run_device_cmd(
    executor: &mut DeviceExecutor<OneShotExecutor>,
    actor: &nexigon_api::types::actor::DeviceActor,
    cmd: DeviceCmd,
) -> anyhow::Result<()> {
    match cmd {
        DeviceCmd::Id => {
            println!("{}", actor.device_id);
        }
        DeviceCmd::Tokens(TokensCmd::Issue { valid_for, claims }) => {
            let claims = claims
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .context("claims must be valid JSON")?
                .unwrap_or(serde_json::Value::Null);
            let output = executor
                .execute(
                    IssueDeviceTokenAction::new(actor.device_id.clone())
                        .with_claims(Some(claims.into()))
                        .with_valid_for_secs(valid_for),
                )
                .await
                .context("unable to issue device token")??;
            println!("{}", serde_json::to_string(&output).unwrap());
        }
        DeviceCmd::Properties(PropertiesCmd::Set { name, value }) => {
            executor
                .execute(SetDevicePropertyAction::new(
                    actor.device_id.clone(),
                    name,
                    serde_json::from_str(&value)
                        .context("device property value must be valid JSON")?,
                ))
                .await
                .context("unable to set device property")??;
        }
        DeviceCmd::Properties(PropertiesCmd::Get { name }) => {
            let output = executor
                .execute(GetDevicePropertyAction::new(actor.device_id.clone(), name))
                .await
                .context("unable to get device property")??;
            println!("{}", serde_json::to_string(&output).unwrap());
        }
    }
    Ok(())
}

async fn run_events_cmd(
    executor: &mut DeviceExecutor<OneShotExecutor>,
    actor: &nexigon_api::types::actor::DeviceActor,
    cmd: EventsCmd,
) -> anyhow::Result<()> {
    match cmd {
        EventsCmd::Emit {
            severity,
            category,
            attributes,
            emitted_at,
            body,
        } => {
            let timestamp = match emitted_at {
                Some(raw) => raw.parse().context("unable to parse `--emitted-at`")?,
                None => Timestamp::now(),
            };
            let publish_events = PublishDeviceEventsAction::new(
                actor.device_id.clone(),
                (vec![
                    DeviceEvent::new(
                        DeviceEventId::generate(),
                        severity,
                        serde_json::from_str(&body).context("unable to parse event body")?,
                        {
                            let mut map = sidex::types::Map::new();
                            for attribute in attributes {
                                let Some((key, value)) = attribute.split_once('=') else {
                                    bail!("invalid attribute: {attribute}")
                                };
                                map.insert(key.into(), serde_json::from_str(value)?);
                            }
                            map
                        },
                        timestamp,
                    )
                    .with_category(category.map(Into::into)),
                ])
                .into(),
            );
            executor
                .execute(publish_events)
                .await
                .context("unable to emit event")??;
        }
    }
    Ok(())
}

/// CLI arguments.
#[derive(Debug, Parser)]
#[clap(version = nexigon_version::NEXIGON_GIT_VERSION)]
pub struct Args {
    /// Logging arguments.
    #[clap(flatten)]
    logging: si_observability::clap4::LoggingArgs,
    /// Configuration file.
    #[clap(long)]
    config: Option<PathBuf>,
    /// Command.
    #[clap(subcommand)]
    cmd: Cmd,
}

/// CLI command.
#[derive(Debug, Parser)]
enum Cmd {
    /// Run the agent.
    Run,
    /// Print the status of the running agent as JSON.
    #[cfg(unix)]
    Status,
    /// Device subcommand.
    #[clap(subcommand)]
    Device(DeviceCmd),
    /// Events subcommand.
    #[clap(subcommand)]
    Events(EventsCmd),
    #[cfg(feature = "firewall")]
    /// Firewall subcommand.
    #[clap(subcommand)]
    Firewall(FirewallCmd),
    /// Repositories subcommand.
    #[clap(subcommand)]
    Repositories(RepositoriesCmd),
}

/// Firewall subcommand.
#[cfg(feature = "firewall")]
#[derive(Debug, Parser)]
enum FirewallCmd {
    /// Apply the firewall rules that the agent applied last, or the initial
    /// rules, to the firewall that the agent manages.
    ///
    /// Run it during boot, before the network is configured.
    Restore,
}

/// Device subcommand.
#[derive(Debug, Parser)]
enum DeviceCmd {
    /// Output the device id on stdout.
    Id,
    /// Tokens subcommand.
    #[clap(subcommand)]
    Tokens(TokensCmd),
    /// Properties subcommand.
    #[clap(subcommand)]
    Properties(PropertiesCmd),
}

/// Tokens subcommand.
#[derive(Debug, Parser)]
enum TokensCmd {
    /// Issue a device token.
    Issue {
        /// Seconds for which the token should be valid.
        #[clap(long)]
        valid_for: Option<u32>,
        /// Additional JSON claims to attach to the token.
        #[clap(long)]
        claims: Option<String>,
    },
}

/// Events subcommand.
#[derive(Debug, Parser)]
enum EventsCmd {
    /// Emit an events.
    Emit {
        /// Event severity.
        #[clap(long, default_value = "info")]
        severity: DeviceEventSeverity,
        /// Event category.
        #[clap(long)]
        category: Option<String>,
        /// Event attribute.
        #[clap(long = "attribute")]
        attributes: Vec<String>,
        /// Event timestamp (RFC 3339; defaults to now).
        #[clap(long = "emitted-at")]
        emitted_at: Option<String>,
        /// Event body.
        body: String,
    },
}

/// Properties subcommand.
#[derive(Debug, Parser)]
enum PropertiesCmd {
    /// Set a device property.
    Set {
        /// Name of the property.
        name: String,
        /// Value of the property.
        value: String,
    },
    Get {
        /// Name of the property.
        name: String,
    },
}
