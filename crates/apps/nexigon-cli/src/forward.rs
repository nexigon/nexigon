//! Relay local TCP connections over device channels.

use std::io::Write;
use std::net::Ipv4Addr;
use std::net::SocketAddr;

use anyhow::Context;
use nexigon_client::ClientError;
use nexigon_ids::ids::DeviceId;
use nexigon_multiplex::ConnectionRef;
use nexigon_multiplex::OpenError;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use tracing::error;
use tracing::info;

/// Forward ports.
#[derive(Debug, Clone)]
pub struct ForwardPorts {
    /// Local port.
    local: u16,
    /// Remote port.
    remote: u16,
}

impl std::str::FromStr for ForwardPorts {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (local, remote) = s.split_once(':').context("expected local:remote ports")?;
        Ok(Self {
            local: local.parse().context("invalid local port")?,
            remote: remote.parse().context("invalid remote port")?,
        })
    }
}

/// Stop all listeners when the connection ends or a listener fails.
pub(crate) async fn run(
    connection: ConnectionRef,
    driver: AbortOnDropHandle<Result<(), ClientError>>,
    device: DeviceId,
    ports: Vec<ForwardPorts>,
) -> anyhow::Result<()> {
    let mut listeners = JoinSet::new();
    for port in ports {
        listeners.spawn(forward_tcp(connection.clone(), device.clone(), port));
    }
    tokio::select! {
        result = driver => result.context("connection task failed")?.context("Hub connection failed"),
        Some(result) = listeners.join_next() => {
            result.context("forwarding task failed")?
        }
    }
}

/// Bind only to loopback. Dropping this listener also stops its active relays.
async fn forward_tcp(
    connection: ConnectionRef,
    device: DeviceId,
    forward: ForwardPorts,
) -> anyhow::Result<()> {
    let endpoint = format!("device/{}/proxy/forward/tcp/{}", device, forward.remote);
    info!("forward port {} to endpoint {endpoint}", forward.local);
    let listener = TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), forward.local))
        .await
        .with_context(|| format!("binding local port {}", forward.local))?;
    let mut relays = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (socket, _) = accepted.context("accepting local connection")?;
                relays.spawn(relay(socket, connection.clone(), endpoint.clone()));
            }
            Some(result) = relays.join_next() => result.context("TCP relay task failed")?,
        }
    }
}

async fn relay(mut socket: TcpStream, mut connection: ConnectionRef, endpoint: String) {
    let mut channel = match connection.open(endpoint.as_bytes()).await {
        Ok(channel) => channel,
        Err(error) => {
            error!("error opening channel: {error}");
            if let OpenError::Rejected(rejection) = &error {
                let reason = String::from_utf8_lossy(rejection.reason());
                if let Err(error) = writeln!(std::io::stdout(), "reason: {reason}") {
                    error!(%error, "writing rejection reason");
                }
            }
            return;
        }
    };
    if let Err(error) = tokio::io::copy_bidirectional(&mut socket, &mut channel).await {
        error!(%error, "TCP forwarding failed");
    }
}

#[cfg(test)]
mod tests {
    use nexigon_ids::Generate;
    use nexigon_multiplex::Connection;
    use nexigon_multiplex::transport::InMemory;

    use super::*;

    /// A bind failure stops forwarding even while the Hub connection stays open.
    #[tokio::test]
    async fn occupied_port_fails_forwarding() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (transport, _peer) = InMemory::new();
        let connection = Connection::new(transport);
        let driver = AbortOnDropHandle::new(tokio::spawn(std::future::pending()));
        let result = run(
            connection.make_ref(),
            driver,
            DeviceId::generate(),
            vec![format!("{port}:80").parse().unwrap()],
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), result)
            .await
            .expect("forwarding did not stop")
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AddrInUse
        );
    }

    /// A failed transport must not look like a clean end to the forwarding session.
    #[tokio::test]
    async fn transport_error_ends_forwarding() {
        let (transport, _peer) = InMemory::new();
        let connection = Connection::new(transport);
        let driver = AbortOnDropHandle::new(tokio::spawn(async {
            Err(ClientError::Other("disconnected".into()))
        }));
        let result = run(connection.make_ref(), driver, DeviceId::generate(), vec![]).await;
        assert!(
            matches!(result.unwrap_err().downcast_ref::<ClientError>(), Some(ClientError::Other(message)) if message == "disconnected")
        );
    }
}
