//! Verify Hub reachability on a fresh authenticated transport.

use anyhow::Context;
use anyhow::bail;
use anyhow::ensure;
use futures::StreamExt;
use nexigon_client::ClientBuilder;
use nexigon_client::ClientError;
use nexigon_ids::ids::DeviceId;

use crate::device_api::connect_device_executor;

pub(crate) async fn confirm(
    client: &ClientBuilder,
    device_id: &DeviceId,
    interface: Option<&str>,
) -> anyhow::Result<()> {
    let mut connection = client.connect_network_probe(interface).await?;
    let mut reference = connection.make_ref();
    let identify = async {
        let identity = connect_device_executor(&mut reference)
            .await?
            .identity()
            .await?;
        ensure!(
            identity.id == *device_id,
            "the trial connection identifies a different device"
        );
        identity.require_network_management()?;
        Ok(())
    };
    let serve = async {
        while let Some(event) = connection.next().await {
            event.context("Hub probe connection failed")?;
        }
        bail!("Hub probe connection ended before confirmation");
    };
    tokio::select! {
        result = identify => result,
        result = serve => result,
    }
}

/// Explain a failed probe without exposing an authentication response body.
pub(crate) fn diagnostic(error: &anyhow::Error) -> String {
    match error.downcast_ref::<ClientError>() {
        Some(ClientError::Io(error)) => error.to_string(),
        Some(ClientError::Ws(_)) => "the WebSocket connection failed".to_owned(),
        Some(error @ ClientError::Tls(_)) => error.to_string(),
        Some(_) => "the Hub transport could not be established".to_owned(),
        None => "the authenticated device could not be verified".to_owned(),
    }
}
