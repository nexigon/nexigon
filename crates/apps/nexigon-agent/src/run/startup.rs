//! Provision and start a reconnecting agent, either inline or as a Tokio task.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use nexigon_client::ClientBuilder;
use nexigon_ids::ids::DeviceId;
use tokio::sync::oneshot;
use tokio::sync::watch;

use super::Connections;
use super::RunOptions;
use super::run_sessions;
use crate::config::Config;
use crate::connection::client_builder;
use crate::credentials::credentials_path;
use crate::credentials::resolve_credentials;
use crate::identity::load_device_identity;
use crate::load_config;
use crate::provisioning;
use crate::reconnect::Reconnector;
use crate::reconnect::reconnect_settings;

/// Run a Nexigon agent until `shutdown` resolves.
///
/// An enabled integration with a missing Cargo feature fails startup before pairing.
/// The agent retries recoverable connection failures. A permanent connection
/// error or a change of device ID across sessions stops the agent.
/// Shutdown during provisioning can return an error. Once the session loop
/// starts, normal shutdown closes the connection and returns `Ok(())`.
///
/// The caller must ensure a Rustls crypto provider has been installed
/// before invoking `run`; see [`crate::install_crypto_provider`].
pub async fn run(
    config_path: &Path,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    run_agent(config_path.to_path_buf(), shutdown, None).await
}

/// A dropped sender also stops the agent if its shutdown task panics.
async fn shutdown_signal(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|requested| *requested).await;
}

/// Pair only when neither a configured token nor a saved one is available.
async fn prepare_registered_client(
    config: &Config,
    config_dir: &Path,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<ClientBuilder> {
    let credentials = resolve_credentials(config, config_dir).await?;
    if credentials.is_none() {
        if config.provisioning.as_ref().and_then(|p| p.enabled) != Some(true) {
            bail!(
                "agent credentials are missing and provisioning is disabled; expected {}",
                credentials_path(config, config_dir).display(),
            );
        }
        // Pairing must remain possible when the previous firewall rules blocked it.
        #[cfg(feature = "firewall")]
        if let Err(error) = crate::firewall::reset_for_pairing(config, config_dir).await {
            tracing::error!(
                error = format!("{error:#}"),
                "failed to apply the initial firewall rules"
            );
        }
    }

    // The fingerprint script runs to completion even if shutdown was requested.
    let identity = load_device_identity(config, config_dir).await?;
    let credentials = match credentials {
        Some(credentials) => credentials,
        None => {
            provisioning::serve_until_paired(config, config_dir, &identity.fingerprint, shutdown)
                .await?
                .into()
        }
    };
    client_builder(config, credentials, identity, true)
}

/// Watch for shutdown during provisioning and throughout all sessions.
async fn run_agent(
    config_path: PathBuf,
    shutdown: impl Future<Output = ()> + Send + 'static,
    ready: Option<oneshot::Sender<DeviceId>>,
) -> anyhow::Result<()> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        let _ = shutdown_tx.send(true);
    });

    let result = async {
        let (config, config_dir) = load_config(&config_path).await?;
        crate::config::validate_integration_features(&config)?;
        let reconnect = reconnect_settings(&config).context("invalid connection configuration")?;
        let client = prepare_registered_client(&config, &config_dir, shutdown_rx.clone()).await?;
        run_sessions(
            config,
            &config_dir,
            Connections::Reconnecting(Reconnector::new(client, reconnect)),
            shutdown_signal(shutdown_rx),
            RunOptions {
                ready,
                #[cfg(feature = "system-updates")]
                system_updates: None,
            },
        )
        .await
    }
    .await;

    shutdown_task.abort();
    if let Err(error) = shutdown_task.await
        && !error.is_cancelled()
    {
        if result.is_ok() {
            return Err(error).context("shutdown signal task panicked");
        }
        tracing::error!(?error, "shutdown signal task also panicked");
    }
    result
}

/// Handle for an agent running in the background.
///
/// Returned by [`spawn`]. Use [`AgentHandle::stop`] to request shutdown and wait
/// for all sessions to close.
pub struct AgentHandle {
    /// Resolves to the device id once the agent has registered with the hub.
    pub ready: oneshot::Receiver<DeviceId>,
    /// Join handle for the background task running the agent.
    pub join: tokio::task::JoinHandle<anyhow::Result<()>>,
    /// Sender that, when fired or dropped, signals the agent to shut down.
    pub shutdown: oneshot::Sender<()>,
}

impl AgentHandle {
    /// Signal the agent to shut down and wait for it to finish.
    pub async fn stop(self) -> anyhow::Result<()> {
        let _ = self.shutdown.send(());
        self.join.await.context("agent task panicked")?
    }
}

/// Spawn an agent on the current Tokio runtime.
///
/// The returned [`AgentHandle`] exposes the device id (once the agent has
/// registered) and a shutdown channel. The caller must have already
/// installed a Rustls crypto provider via [`crate::install_crypto_provider`].
pub fn spawn(config_path: PathBuf) -> AgentHandle {
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (ready_tx, ready_rx) = oneshot::channel::<DeviceId>();
    let join = tokio::spawn(async move {
        let shutdown = async move {
            let _ = shutdown_rx.await;
        };
        run_agent(config_path, shutdown, Some(ready_tx)).await
    });
    AgentHandle {
        ready: ready_rx,
        join,
        shutdown: shutdown_tx,
    }
}
