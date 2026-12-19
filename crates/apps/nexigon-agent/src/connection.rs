//! Build authenticated Hub clients for one-shot commands and long-running agent sessions.

use std::path::Path;

use anyhow::Context;
use anyhow::bail;
use nexigon_agent_protocol::AGENT_HELLO_VERSION;
use nexigon_agent_protocol::AgentHello;
use nexigon_agent_protocol::encode_agent_hello;
use nexigon_client::ClientBuilder;
use nexigon_client::ClientToken;
use nexigon_client::WebsocketConnection;
use nexigon_multiplex::ConnectionLimits;

use crate::config::Config;
use crate::config::MultiplexSettings;
use crate::credentials::ResolvedCredentials;
use crate::credentials::credentials_path;
use crate::credentials::resolve_credentials;
use crate::identity::DeviceIdentity;
use crate::identity::load_device_identity;

const MAX_AGGREGATE_RECEIVE_BYTE_CREDIT: usize = 64 * 1024 * 1024;

/// Establish a hub connection using the agent's configuration.
///
/// With PEM files, the agent generates a key and certificate only when both
/// are absent. A missing file in an existing pair is an error. With an external
/// signer, the agent can generate a missing certificate using the signer's key.
///
/// `register_connection` controls whether the Hub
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
    let identity = load_device_identity(config, config_dir).await?;
    client_builder(config, credentials, identity, register_connection)?
        .connect()
        .await
        .context("cannot connect to Nexigon Hub")
}

/// Advertise the channel limits in the agent Hello so the Hub can budget forwarding
/// requests.
pub(crate) fn client_builder(
    config: &Config,
    credentials: ResolvedCredentials,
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
        ClientToken::DeploymentToken(credentials.token),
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
pub(crate) fn hub_connection_limits(settings: MultiplexSettings) -> ConnectionLimits {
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
