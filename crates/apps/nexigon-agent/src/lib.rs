//! Nexigon Agent library.
//!
//! [`run`] runs the agent until it is shut down. When the connection to Nexigon
//! Hub is lost or cannot be established, the agent reconnects with exponential
//! backoff and random jitter, configured in the `[connection]` section.
//! Interactive sessions such as terminals end with the connection, while the
//! integrations below and the local API keep running.
//!
//! In addition to telemetry, provisioning, and interactive remote commands, the agent
//! polls the Hub for asynchronous device-operation **command** steps. Before dispatching
//! a command it records the attempt in a durable local ledger. A completed result is
//! retried without re-executing the command if reporting fails; an attempt interrupted
//! after dispatch is failed conservatively because replaying an external side effect is
//! unsafe.
//!
//! With a system update integration enabled, the agent installs system updates with
//! Rugix Ctrl or RAUC. It reconciles the desired state in `dev.nexigon.ota.config` and
//! reports progress in `dev.nexigon.ota.status`. Hosts running the agent in-process
//! with [`run_with_connection`] may provide their own [`system_updates::SystemUpdater`].
//!
//! With app management enabled, the agent installs, updates, and removes apps with
//! Rugix Apps. It reconciles the desired state in `dev.nexigon.rugix-apps.config` and
//! reports the apps' status in `dev.nexigon.rugix-apps.status`.
//!
//! With the systemd integration enabled, the agent manages systemd units. It keeps
//! units in the desired state in `dev.nexigon.systemd.config`, reports their state in
//! `dev.nexigon.systemd.status`, and offers commands to inspect and control them.
//!
//! With the firewall integration enabled, the agent reports the firewalls of the device
//! in `dev.nexigon.firewall.status`. When it manages the firewall, it filters incoming
//! connections according to `dev.nexigon.firewall.config`; see [`firewall`].
//!
//! With the System Runtime integration enabled, the agent evaluates the records
//! of the System Runtime Specification on the device and reports the device's
//! components and health in `dev.nexigon.system-runtime.report` and
//! `dev.nexigon.system.health`.

use std::future::Future;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use anyhow::bail;
use jiff::Timestamp;
use nexigon_agent_protocol::AGENT_HELLO_VERSION;
use nexigon_agent_protocol::AgentHello;
use nexigon_agent_protocol::encode_agent_hello;
use nexigon_cert::SignatureAlgorithm;
use nexigon_client::ClientBuilder;
use nexigon_client::ClientIdentity;
use nexigon_client::ClientToken;
use nexigon_client::WebsocketConnection;
use nexigon_ids::ids::DeploymentToken;
use nexigon_ids::ids::DeviceFingerprint;
use nexigon_ids::ids::DeviceId;
use nexigon_multiplex::ConnectionLimits;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::info;

pub use nexigon_client::install_crypto_provider;

mod bounded_output;
pub mod config;
pub mod device_api;
mod docker;
pub mod firewall;
pub mod handlers;
mod hub_link;
#[cfg(unix)]
mod local_api;
#[cfg(target_os = "linux")]
mod network;
mod operation_ledger;
mod operations;
pub mod provisioning;
mod reconcile;
mod reconnect;
mod rugix_apps;
mod signer;
pub mod system_info;
#[cfg(target_os = "linux")]
mod system_runtime;
pub mod system_updates;
mod systemd;
#[cfg(target_os = "linux")]
pub mod terminal;

mod run;

pub use run::RunOptions;
pub use run::run;
pub use run::run_with_connection;

use crate::config::Config;
use crate::config::KeyAlgorithm;
use crate::config::MultiplexSettings;
use crate::config::SignerConfig;
use crate::reconnect::Reconnector;
use crate::reconnect::reconnect_settings;
use crate::run::Connections;

/// Default directory for persistent agent data.
pub const DEFAULT_DATA_PATH: &str = "/var/lib/nexigon/agent";

const CREDENTIALS_FILE_NAME: &str = "credentials.json";
const MAX_AGGREGATE_RECEIVE_BYTE_CREDIT: usize = 64 * 1024 * 1024;

/// Credentials persisted after successful pairing-key provisioning.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCredentials {
    /// Hub URL selected during pairing.
    pub hub_url: String,
    /// Device-bound deployment token issued by the hub.
    pub deployment_token: DeploymentToken,
    /// Timestamp at which the credentials were written.
    pub paired_at: Timestamp,
}

impl AgentCredentials {
    fn resolved(&self) -> ResolvedCredentials {
        ResolvedCredentials {
            hub_url: self.hub_url.clone(),
            token: self.deployment_token.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct ResolvedCredentials {
    hub_url: String,
    token: DeploymentToken,
}

#[derive(Debug)]
pub(crate) struct DeviceIdentity {
    client_identity: ClientIdentity,
    pub(crate) fingerprint: DeviceFingerprint,
}

/// Load and parse the agent configuration from the given path.
///
/// Returns the parsed config and the canonicalised parent directory of the
/// config file, which is used as the base for resolving relative paths
/// (certificates, fingerprint script, command directory).
pub async fn load_config(config_path: &Path) -> anyhow::Result<(Arc<Config>, PathBuf)> {
    let file_name = config_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("config path has no filename"))?;
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let config_dir = parent
        .canonicalize()
        .context("cannot canonicalize config directory")?;
    let config_path = config_dir.join(file_name);
    let raw_config = nexigon_common::secure_file::read_private(&config_path)
        .await
        .context("agent config must be a private non-symlink regular file")?;
    let raw_config = String::from_utf8(raw_config).context("agent config is not valid UTF-8")?;
    let config = toml::from_str::<Config>(&raw_config).context("cannot parse config")?;
    Ok((Arc::new(config), config_dir))
}

/// Return the configured persistent data directory.
pub fn data_path(config: &Config, config_dir: &Path) -> PathBuf {
    config_dir.join(
        config
            .data_path
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_DATA_PATH)),
    )
}

/// Return the provisioned-credentials path.
pub fn credentials_path(config: &Config, config_dir: &Path) -> PathBuf {
    data_path(config, config_dir).join(CREDENTIALS_FILE_NAME)
}

/// Establish a hub connection using the agent's configuration.
///
/// Generates a self-signed client certificate if one does not yet exist at
/// the configured path. `register_connection` controls whether the hub
/// should treat this as a long-running registered device (true for the
/// `run` command, false for one-shot CLI invocations).
pub async fn connect(
    config: &Config,
    config_dir: &Path,
    register_connection: bool,
) -> anyhow::Result<WebsocketConnection> {
    let Some(credentials) = resolve_credentials(config, config_dir).await? else {
        bail!(
            "agent credentials are missing; configure hub-url/token or provision {}",
            credentials_path(config, config_dir).display(),
        );
    };
    connect_with_credentials(config, config_dir, &credentials, register_connection).await
}

async fn connect_with_credentials(
    config: &Config,
    config_dir: &Path,
    credentials: &ResolvedCredentials,
    register_connection: bool,
) -> anyhow::Result<WebsocketConnection> {
    let identity = load_device_identity(config, config_dir).await?;
    connect_with_identity(config, credentials, identity, register_connection).await
}

async fn connect_with_identity(
    config: &Config,
    credentials: &ResolvedCredentials,
    identity: DeviceIdentity,
    register_connection: bool,
) -> anyhow::Result<WebsocketConnection> {
    client_builder(config, credentials, identity, register_connection)?
        .connect()
        .await
        .context("cannot connect to Nexigon Hub")
}

/// Build the client that connects the device to Nexigon Hub.
fn client_builder(
    config: &Config,
    credentials: &ResolvedCredentials,
    identity: DeviceIdentity,
    register_connection: bool,
) -> anyhow::Result<ClientBuilder> {
    let multiplex_settings =
        crate::config::multiplex_settings(config).context("invalid multiplex configuration")?;
    let connection_limits = hub_connection_limits(multiplex_settings);
    let connection_info = encode_agent_hello(&AgentHello::new(
        AGENT_HELLO_VERSION,
        u32::try_from(multiplex_settings.max_channels)
            .expect("configured channel limit originates from u32"),
        u32::try_from(multiplex_settings.forwarding_channels)
            .expect("configured forwarding limit originates from u32"),
        u32::try_from(multiplex_settings.max_channels)
            .expect("configured pending limit originates from u32"),
        multiplex_settings.max_channel_requests_per_second,
    ))
    .context("cannot encode Agent connection metadata")?;
    let builder = ClientBuilder::new(
        credentials
            .hub_url
            .parse()
            .context("cannot parse hub URL")?,
        ClientToken::DeploymentToken(credentials.token.clone()),
    )
    .with_identity(Some(identity.client_identity))
    .with_device_fingerprint(Some(identity.fingerprint))
    .with_register_connection(register_connection)
    .with_connection_limits(connection_limits)
    .with_connection_info(connection_info)
    .dangerous_with_allow_plaintext(config.dangerous_allow_plaintext.unwrap_or(false))
    .dangerous_with_accept_invalid_certificates(
        config
            .dangerous_accept_invalid_certificates
            .unwrap_or(false),
    );
    Ok(builder)
}

/// Build multiplex limits that can absorb the configured channel burst.
fn hub_connection_limits(settings: MultiplexSettings) -> ConnectionLimits {
    let mut connection_limits = ConnectionLimits::default();
    connection_limits.max_channels = settings.max_channels;
    connection_limits.max_pending_channel_requests = connection_limits.max_channels;
    connection_limits.max_queued_commands = connection_limits
        .max_queued_commands
        .max(settings.max_channels * 4);
    connection_limits.max_queued_frames = connection_limits
        .max_queued_frames
        .max(settings.max_channels * 8);
    connection_limits.reserved_control_queue_frames = connection_limits
        .reserved_control_queue_frames
        .max(settings.max_channels);
    connection_limits.max_channel_requests_per_second = settings.max_channel_requests_per_second;
    connection_limits.max_control_frames_per_second = connection_limits
        .max_control_frames_per_second
        .max(settings.max_channel_requests_per_second * 4);
    connection_limits.max_closed_channel_tombstones = connection_limits
        .max_closed_channel_tombstones
        .max(settings.max_channels * 2);
    connection_limits.max_frames_processed_per_poll = connection_limits
        .max_frames_processed_per_poll
        .max(settings.max_channels.min(1_024));
    connection_limits.bound_aggregate_receive_byte_credit(MAX_AGGREGATE_RECEIVE_BYTE_CREDIT);
    connection_limits
}

pub(crate) async fn load_device_identity(
    config: &Config,
    config_dir: &Path,
) -> anyhow::Result<DeviceIdentity> {
    let cert_path = config_dir.join(
        config
            .ssl_cert
            .as_deref()
            .unwrap_or(Path::new("/etc/nexigon/agent/ssl/cert.pem")),
    );
    let client_identity = match &config.signer {
        Some(signer) => load_signer_identity(config, config_dir, signer, &cert_path).await?,
        None => load_pem_identity(config, config_dir, &cert_path).await?,
    };
    let fingerprint_data =
        tokio::process::Command::new(config_dir.join(&config.fingerprint_script))
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped())
            .output()
            .await
            .context("running fingerprint script")?
            .stdout;
    let fingerprint = DeviceFingerprint::from_data(&fingerprint_data);
    Ok(DeviceIdentity {
        client_identity,
        fingerprint,
    })
}

/// Load the identity with the private key held by the configured signer.
///
/// Generates a certificate signed by the signer if none exists.
async fn load_signer_identity(
    config: &Config,
    config_dir: &Path,
    signer: &SignerConfig,
    cert_path: &Path,
) -> anyhow::Result<ClientIdentity> {
    if config.ssl_key.is_some() {
        bail!("set either ssl-key or signer, not both");
    }
    if config.ssl_key_algorithm.is_some() {
        bail!("ssl-key-algorithm does not apply to a signer, whose key is created in hardware");
    }
    let key = signer::load_signer_key(signer, config_dir)
        .await
        .context("cannot load device key from signer")?;
    if !regular_file_exists(cert_path, "SSL certificate").await? {
        info!(?cert_path, "generating SSL certificate with signer");
        let certificate = tokio::task::spawn_blocking({
            let key = key.clone();
            move || nexigon_cert::generate_self_signed_certificate_for(&key)
        })
        .await
        .expect("certificate generation does not panic")
        .map_err(anyhow::Error::from_boxed)
        .context("cannot generate SSL certificate with signer")?;
        nexigon_common::secure_file::write_public(
            cert_path,
            certificate.to_pem(),
            config.ssl_cert.is_none(),
        )
        .await
        .context("cannot create certificate atomically")?;
    }
    let cert = nexigon_common::secure_file::read_regular(cert_path)
        .await
        .context("cannot read certificate")?;
    let cert = String::from_utf8(cert).context("certificate is not valid UTF-8")?;
    ClientIdentity::from_external_key(&cert, key).with_context(|| {
        format!(
            "cannot use SSL certificate {} with the signer's key",
            cert_path.display()
        )
    })
}

/// Load the identity with the private key from a PEM file.
///
/// Generates a private key and certificate if neither exists.
async fn load_pem_identity(
    config: &Config,
    config_dir: &Path,
    cert_path: &Path,
) -> anyhow::Result<ClientIdentity> {
    let key_path = config_dir.join(
        config
            .ssl_key
            .as_deref()
            .unwrap_or(Path::new("/etc/nexigon/agent/ssl/key.pem")),
    );
    let cert_exists = regular_file_exists(cert_path, "SSL certificate").await?;
    let key_exists = private_file_exists(&key_path, "SSL private key").await?;
    match (cert_exists, key_exists) {
        (false, true) => bail!("found SSL key but certificate is missing"),
        (true, false) => bail!("found SSL certificate but private key is missing"),
        (false, false) => {
            info!(?cert_path, "generating SSL certificate and key");
            generate_device_identity_files(
                cert_path,
                &key_path,
                config
                    .ssl_key_algorithm
                    .as_ref()
                    .unwrap_or(&KeyAlgorithm::EcdsaP256),
                config.ssl_cert.is_none(),
                config.ssl_key.is_none(),
            )
            .await?;
        }
        (true, true) => {}
    }
    let cert = nexigon_common::secure_file::read_regular(cert_path)
        .await
        .context("cannot read certificate")?;
    let key = nexigon_common::secure_file::read_private(&key_path)
        .await
        .context("cannot read private key")?;
    let cert = String::from_utf8(cert).context("certificate is not valid UTF-8")?;
    let key = String::from_utf8(key).context("private key is not valid UTF-8")?;
    ClientIdentity::from_pem(&cert, &key).context("cannot parse identity")
}

async fn generate_device_identity_files(
    cert_path: &Path,
    key_path: &Path,
    algorithm: &KeyAlgorithm,
    protect_cert_parent: bool,
    protect_key_parent: bool,
) -> anyhow::Result<()> {
    let algorithm = match algorithm {
        KeyAlgorithm::EcdsaP256 => SignatureAlgorithm::EcdsaP256Sha256,
        KeyAlgorithm::EcdsaP384 => SignatureAlgorithm::EcdsaP384Sha384,
        KeyAlgorithm::MlDsa44 => SignatureAlgorithm::MlDsa44,
        KeyAlgorithm::MlDsa65 => SignatureAlgorithm::MlDsa65,
        KeyAlgorithm::MlDsa87 => SignatureAlgorithm::MlDsa87,
    };
    let (certificate, key) = nexigon_cert::generate_self_signed_certificate_with(algorithm);
    nexigon_common::secure_file::write_private(key_path, key, protect_key_parent)
        .await
        .context("cannot create private key securely")?;
    nexigon_common::secure_file::write_public(cert_path, certificate.to_pem(), protect_cert_parent)
        .await
        .context("cannot create certificate atomically")?;
    Ok(())
}

async fn regular_file_exists(path: &Path, description: &str) -> anyhow::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => {
            nexigon_common::secure_file::validate_regular(path)
                .await
                .with_context(|| format!("{description} must be a non-symlink regular file"))?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

async fn private_file_exists(path: &Path, description: &str) -> anyhow::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => {
            // The subsequent descriptor-based read attempts to repair an insecure
            // mode. Existing agents must still start when that chmod is not allowed.
            nexigon_common::secure_file::validate_regular(path)
                .await
                .with_context(|| format!("{description} must be a non-symlink regular file"))?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

async fn resolve_credentials(
    config: &Config,
    config_dir: &Path,
) -> anyhow::Result<Option<ResolvedCredentials>> {
    match (&config.hub_url, &config.token) {
        (Some(hub_url), Some(token)) => {
            return Ok(Some(ResolvedCredentials {
                hub_url: hub_url.clone().into(),
                token: token.clone(),
            }));
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("agent config must set both hub-url and token, or neither");
        }
        (None, None) => {}
    }

    let path = credentials_path(config, config_dir);
    let raw = match nexigon_common::secure_file::read_private(&path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "credentials must be a private regular file: {}",
                    path.display()
                )
            });
        }
    };
    let raw = String::from_utf8(raw)
        .with_context(|| format!("credentials are not valid UTF-8: {}", path.display()))?;
    let credentials: AgentCredentials =
        serde_json::from_str(&raw).with_context(|| format!("cannot parse {}", path.display()))?;
    Ok(Some(credentials.resolved()))
}

fn provisioning_enabled(config: &Config) -> bool {
    config
        .provisioning
        .as_ref()
        .and_then(|p| p.enabled)
        .unwrap_or(false)
}

async fn shutdown_signal(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

pub(crate) async fn run_agent(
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
        let reconnect = reconnect_settings(&config).context("invalid connection configuration")?;
        let (credentials, identity) = match resolve_credentials(&config, &config_dir).await? {
            Some(credentials) => {
                let identity = load_device_identity(&config, &config_dir).await?;
                (credentials, identity)
            }
            None => {
                if !provisioning_enabled(&config) {
                    bail!(
                        "agent credentials are missing and provisioning is disabled; expected {}",
                        credentials_path(&config, &config_dir).display(),
                    );
                }
                // A device whose credentials are gone must be pairable again,
                // even if the firewall of its last configuration blocks pairing.
                if let Err(error) = firewall::reset_for_pairing(&config, &config_dir).await {
                    tracing::error!(
                        error = format!("{error:#}"),
                        "failed to apply the initial firewall rules"
                    );
                }
                let identity = load_device_identity(&config, &config_dir).await?;
                let credentials = provisioning::serve_until_paired(
                    &config,
                    &config_dir,
                    &identity.fingerprint,
                    shutdown_rx.clone(),
                )
                .await?;
                (credentials.resolved(), identity)
            }
        };
        // Identity loading completes before connecting because the fingerprint
        // script runs without a timeout and cannot be cancelled. The agent owns
        // cooperative cancellation from here on.
        let client = client_builder(&config, &credentials, identity, true)?;
        run::run_sessions(
            config,
            &config_dir,
            Connections::Reconnecting(Reconnector::new(client, reconnect)),
            shutdown_signal(shutdown_rx.clone()),
            RunOptions {
                ready,
                ..RunOptions::default()
            },
        )
        .await
    }
    .await;

    shutdown_task.abort();
    if let Err(error) = shutdown_task.await
        && !error.is_cancelled()
    {
        return Err(error).context("shutdown signal task panicked");
    }
    result
}

/// Handle for an agent running in the background.
///
/// Returned by [`spawn`]. The agent runs until [`AgentHandle::stop`] is called
/// and reconnects whenever the connection to the hub is lost.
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
/// installed a Rustls crypto provider via [`install_crypto_provider`].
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

#[cfg(all(test, unix))]
mod credential_file_tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::KeyAlgorithm;
    use super::generate_device_identity_files;
    use super::load_config;
    use super::private_file_exists;

    #[tokio::test]
    async fn generated_private_key_is_atomic_and_mode_0600() {
        let root = tempdir().unwrap();
        let identity_dir = root.path().join("identity");
        let cert_path = identity_dir.join("cert.pem");
        let key_path = identity_dir.join("key.pem");

        generate_device_identity_files(&cert_path, &key_path, &KeyAlgorithm::EcdsaP256, true, true)
            .await
            .unwrap();

        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600,
        );
        assert_eq!(
            std::fs::metadata(&identity_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700,
        );
        assert!(private_file_exists(&key_path, "test key").await.unwrap());
    }

    #[tokio::test]
    async fn existing_insecure_private_key_is_accepted_but_symlink_is_rejected() {
        let root = tempdir().unwrap();
        let key_path = root.path().join("key.pem");
        std::fs::write(&key_path, b"key").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(private_file_exists(&key_path, "test key").await.unwrap());

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link_path = root.path().join("key-link.pem");
        std::os::unix::fs::symlink(&key_path, &link_path).unwrap();
        assert!(private_file_exists(&link_path, "test key").await.is_err());
    }

    #[tokio::test]
    async fn config_read_repairs_mode_but_never_follows_a_symlink() {
        let root = tempdir().unwrap();
        let config_path = root.path().join("agent.toml");
        std::fs::write(&config_path, "fingerprint-script = \"fingerprint\"\n").unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        load_config(&config_path).await.unwrap();
        assert_eq!(
            std::fs::metadata(&config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
        );

        let link_path = root.path().join("agent-link.toml");
        std::os::unix::fs::symlink(&config_path, &link_path).unwrap();
        assert!(load_config(&link_path).await.is_err());
    }
}

#[cfg(all(test, unix))]
mod signer_identity_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;
    use tempfile::tempdir;

    use super::load_config;
    use super::load_device_identity;

    /// Without a certificate, the agent obtains the public key from the signer
    /// script, has it sign a new certificate, and reuses that certificate later.
    #[tokio::test]
    async fn signer_generates_and_reuses_the_certificate() {
        let root = device_with_signer(&signer_script(OPENSSL_SIGN), "");
        let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();

        load_device_identity(&config, &config_dir).await.unwrap();
        let certificate = std::fs::read(root.path().join("cert.pem")).unwrap();
        load_device_identity(&config, &config_dir).await.unwrap();

        assert_eq!(
            std::fs::read(root.path().join("cert.pem")).unwrap(),
            certificate
        );
    }

    /// The signer signs on a runtime worker thread, where rustls signs TLS
    /// handshakes, and its signature verifies with the public key.
    #[tokio::test(flavor = "multi_thread")]
    async fn signer_signs_on_a_runtime_worker() {
        let root = device_with_signer(&signer_script(OPENSSL_SIGN), "");
        let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();
        let key = crate::signer::load_signer_key(config.signer.as_ref().unwrap(), &config_dir)
            .await
            .unwrap();

        tokio::spawn(async move { key.sign(b"handshake transcript") })
            .await
            .unwrap()
            .unwrap();
    }

    /// Signer failures, timeouts, and invalid signatures are reported clearly,
    /// and the agent neither creates a certificate nor falls back to a key file.
    #[tokio::test]
    async fn signer_failures_are_reported_without_creating_an_identity() {
        let locked = signer_script("echo 'key is SIGN_LOCKED' >&2; exit 3");
        let hanging = signer_script("sleep 10");
        let invalid = signer_script("cat >/dev/null; printf 'not a signature'");
        for (script, timeout, expected) in [
            (
                locked.as_str(),
                "",
                "failed operation `sign` with exit status: 3: key is SIGN_LOCKED",
            ),
            (
                hanging.as_str(),
                "timeout-secs = 1",
                "timed out after 1 seconds in operation `sign`",
            ),
            (
                invalid.as_str(),
                "",
                "signature does not verify with the public key",
            ),
        ] {
            let root = device_with_signer(script, timeout);
            let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();

            let error = load_device_identity(&config, &config_dir)
                .await
                .unwrap_err();

            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!root.path().join("cert.pem").exists());
        }
    }

    /// Signs stdin with the software key `$KEY`.
    const OPENSSL_SIGN: &str = "openssl dgst -sha256 -sign \"$KEY\"";

    /// Signer script that reads the public key of the software key `$KEY` with
    /// OpenSSL and runs the given command for the `sign` operation. Requires an
    /// `openssl` executable.
    fn signer_script(sign: &str) -> String {
        format!(
            "#!/bin/sh\nset -e\nKEY=\"$(dirname \"$0\")/key.pem\"\ncase \"$1\" in\n  public-key) openssl pkey -in \"$KEY\" -pubout -outform DER ;;\n  sign) {sign} ;;\nesac\n"
        )
    }

    /// Create a device directory with the given signer script and options.
    fn device_with_signer(script: &str, signer_options: &str) -> TempDir {
        let root = tempdir().unwrap();
        let (_, key) = nexigon_cert::generate_self_signed_certificate();
        std::fs::write(root.path().join("key.pem"), key).unwrap();
        write_executable(&root.path().join("fingerprint"), "#!/bin/sh\necho device\n");
        write_executable(&root.path().join("signer"), script);
        std::fs::write(
            root.path().join("agent.toml"),
            format!(
                "fingerprint-script = \"fingerprint\"\nssl-cert = \"cert.pem\"\n\n[signer]\nscript = \"signer\"\n{signer_options}\n"
            ),
        )
        .unwrap();
        root
    }

    fn write_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
