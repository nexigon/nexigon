//! Discover device servers over verified HTTPS for registered deployment-token sessions.

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use nexigon_agent_protocol::DeviceServerDiscovery;
use nexigon_agent_protocol::MAX_DEVICE_SERVERS;
use nexigon_agent_protocol::MAX_DISCOVERY_BYTES;
use nexigon_agent_protocol::device_server_url;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::HeaderMap;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::debug;
use tracing::warn;
use url::Url;

use super::ClientBuilder;
use super::ClientError;
use super::ClientToken;
use super::WebsocketConnection;
use super::install_crypto_provider;
use super::retry_after_delay;

/// A reconnecting device's placement and credentials. Cached endpoints belong
/// to this identity and are only used when the Hub is temporarily unavailable.
pub struct DeviceConnector {
    client: Arc<ClientBuilder>,
    cached: Option<Placement>,
    last_successful_endpoint: Option<Url>,
}

struct Placement {
    endpoints: Vec<Url>,
    received: Instant,
    max_age: Duration,
}

impl DeviceConnector {
    /// Use one connector per device so cached placements never cross identities.
    pub fn new(client: ClientBuilder) -> Self {
        Self {
            client: Arc::new(client),
            cached: None,
            last_successful_endpoint: None,
        }
    }

    /// The original client for independent network probes.
    pub fn client(&self) -> Arc<ClientBuilder> {
        self.client.clone()
    }

    /// A stable session ended. Resume the Hub's preferred order on reconnect.
    pub fn reset_preference(&mut self) {
        self.last_successful_endpoint = None;
    }

    /// Share a single timeout across discovery and WebSocket handshakes.
    pub async fn connect(&mut self, budget: Duration) -> Result<WebsocketConnection, ClientError> {
        if self.client.hub_url.scheme() != "https"
            || self.client.accept_invalid_certificates
            || !self.client.register_connection
            || !matches!(self.client.token, ClientToken::DeploymentToken(_))
        {
            return self.connect_direct(budget).await;
        }
        let started = Instant::now();
        let discovery = timeout(budget / 3, self.discover())
            .await
            .unwrap_or_else(|_| {
                Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "device discovery timed out",
                )))
            });
        let placement = match discovery {
            Ok(Some(placement)) => self.cached.insert(placement),
            Ok(None) => {
                self.cached = None;
                self.last_successful_endpoint = None;
                return self
                    .connect_direct(budget.saturating_sub(started.elapsed()))
                    .await;
            }
            Err(error) => {
                let Some(cached) = self.cached.as_ref().filter(|p| p.usable_after(&error)) else {
                    self.cached = None;
                    return Err(error);
                };
                warn!(%error, "using cached device servers while discovery is unavailable");
                cached
            }
        };
        // An upgrade can succeed even when a server cannot sustain a session.
        // Rotate until the caller reports that a session was stable.
        let mut endpoints = placement.endpoints.clone();
        if let Some(last) = &self.last_successful_endpoint
            && let Some(index) = endpoints.iter().position(|url| url == last)
        {
            let count = endpoints.len();
            endpoints.rotate_left((index + 1) % count);
        }
        for (index, endpoint) in endpoints.iter().enumerate() {
            let remaining = endpoints.len() - index;
            let attempt_timeout = budget.saturating_sub(started.elapsed()) / remaining as u32;
            let attempt = self.client.connect_at(endpoint, false, true, None);
            let error = match timeout(attempt_timeout, attempt).await {
                Ok(Ok(connection)) => {
                    self.last_successful_endpoint = Some(endpoint.clone());
                    return Ok(connection);
                }
                Ok(Err(error)) => error,
                Err(_) => ClientError::Other(format!("connecting to {endpoint} timed out")),
            };
            warn!(%error, %endpoint, "device server connection failed");
            if remaining == 1 || error.retry_after().is_some() {
                return Err(error);
            }
        }
        unreachable!("validated placement has at least one endpoint")
    }

    async fn connect_direct(&self, limit: Duration) -> Result<WebsocketConnection, ClientError> {
        timeout(limit, self.client.connect())
            .await
            .map_err(|_| ClientError::Other("connecting to Nexigon Hub timed out".into()))?
    }

    async fn discover(&self) -> Result<Option<Placement>, ClientError> {
        install_crypto_provider();
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(self.client.tls_config().await?)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|error| {
                ClientError::Other(format!("failed to build discovery client: {error}"))
            })?;
        let url = self.client.endpoint_url("/api/v1/connect/discover");
        let mut headers = HeaderMap::new();
        self.client.apply_credentials(&mut headers, false);
        let mut response = http
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(classify_request_error)?;
        let status = response.status();
        // Older Hubs can serve the frontend's index.html for unknown GET paths.
        let legacy_html = response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/html"));
        match status {
            StatusCode::NO_CONTENT => return Ok(None),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
                debug!(%status, "discovery route unavailable, connecting directly");
                return Ok(None);
            }
            StatusCode::OK if legacy_html => {
                debug!("discovery returned HTML, connecting directly");
                return Ok(None);
            }
            StatusCode::OK => {}
            _ => {
                return Err(ClientError::DiscoveryRejected {
                    status: status.as_u16(),
                    retry_after: retry_after_delay(response.headers()),
                });
            }
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(classify_request_error)? {
            if chunk.len() > MAX_DISCOVERY_BYTES - data.len() {
                return Err(ClientError::Other(
                    "device server response too large".into(),
                ));
            }
            data.extend_from_slice(&chunk);
        }
        Placement::decode(&data).map(Some)
    }
}

fn classify_request_error(error: reqwest::Error) -> ClientError {
    let error = error.without_url();
    let mut cause = error.source();
    while let Some(source) = cause {
        if let Some(io_error) = source.downcast_ref::<io::Error>() {
            // DNS lookup errors can have an unspecified kind. Rustls reports
            // verification and protocol failures as InvalidData.
            if (error.is_connect() && io_error.kind() != io::ErrorKind::InvalidData)
                || matches!(
                    io_error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                )
            {
                return ClientError::Io(io::Error::new(io_error.kind(), error));
            }
        }
        cause = source.source();
    }
    ClientError::DiscoveryRequest(error)
}

impl Placement {
    fn usable_after(&self, error: &ClientError) -> bool {
        self.received.elapsed() < self.max_age
            && matches!(
                error,
                ClientError::Io(_)
                    | ClientError::DiscoveryRejected {
                        status: 500..=599,
                        retry_after: None
                    }
            )
    }

    fn decode(data: &[u8]) -> Result<Self, ClientError> {
        let response: DeviceServerDiscovery = serde_json::from_slice(data)?;
        if !(1..=MAX_DEVICE_SERVERS).contains(&response.endpoints.len()) {
            return Err(ClientError::Other("invalid device server count".into()));
        }
        let endpoints = response
            .endpoints
            .iter()
            .map(|value| device_server_url(value))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| ClientError::Other("invalid device server URL".into()))?;
        Ok(Self {
            endpoints,
            received: Instant::now(),
            max_age: Duration::from_secs(response.max_age.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only transient outages permit reuse, up to the exact expiry boundary.
    #[tokio::test(start_paused = true)]
    async fn cache_respects_server_rejections_and_expiry() {
        let placement = Placement::decode(
            br#"{"endpoints":["wss://node.example/api/v1/connect/ws"],"maxAge":60}"#,
        )
        .unwrap();
        let rejection = |status, retry_after| ClientError::DiscoveryRejected {
            status,
            retry_after,
        };
        let unavailable = rejection(503, None);
        assert!(placement.usable_after(&unavailable));
        assert!(!placement.usable_after(&rejection(503, Some(Duration::from_secs(5)))));
        assert!(!placement.usable_after(&rejection(403, None)));
        assert!(!placement.usable_after(&rejection(429, None)));
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(placement.usable_after(&unavailable));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!placement.usable_after(&unavailable));
    }
}
