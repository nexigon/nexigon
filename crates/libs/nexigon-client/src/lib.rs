//! Execute typed actions on Nexigon Hub over a shared WebSocket connection.
//!
//! [`ClientBuilder::connect`] authenticates and returns a [`WebsocketConnection`].
//! Use [`WebsocketConnection::make_ref`] to get a handle. Pass that handle to
//! [`connect_executor`] to open a channel for actions.
//!
//! Every channel depends on the connection being polled to send and receive
//! data. For outbound calls, [`WebsocketConnection::spawn`] polls the connection
//! in a Tokio task and rejects incoming channel requests. To serve incoming
//! channels too, poll the connection as a [`Stream`] and handle those requests.
//!
//! Each [`ClientExecutor`] runs one action at a time. Open another executor on
//! the same connection for concurrent calls. Use the re-exported [`Execute`]
//! trait when a function should also work with the agent's local executor.
//!
//! # Example
//!
//! This example prints the actor, the identity authenticated by Nexigon Hub.
//! Add `nexigon-api`, `nexigon-client` and Tokio with the `macros` and
//! `rt-multi-thread` features to your project.
//!
//! Set `NEXIGON_URL` to the HTTPS URL of your Hub instance. Create a
//! personal API token in your Hub user settings and set `NEXIGON_USER_TOKEN`
//! to the entire secret, including the `u_sk_` prefix.
//!
//! In `.await??`, the first `?` propagates an exchange failure and the second
//! propagates a rejected action. After a rejection the executor is reusable.
//! After an interrupted exchange open a new executor. See [`ExecutionResult`].
//! The connection task logs connection errors internally.
//!
//! ```no_run
//! use nexigon_api::types::actor::GetActorAction;
//! use nexigon_client::{ClientBuilder, ClientToken, connect_executor};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let url = std::env::var("NEXIGON_URL")?.parse()?;
//!     let token = std::env::var("NEXIGON_USER_TOKEN")?.parse()?;
//!     let connection = ClientBuilder::new(url, ClientToken::UserToken(token))
//!         .connect().await?;
//!     let mut handle = connection.make_ref();
//!     let driver = connection.spawn();
//!     let mut executor = connect_executor(&mut handle).await?;
//!     let response = executor.execute(GetActorAction::new()).await??;
//!     println!("{}", response.actor);
//!     handle.terminate();
//!     driver.await?;
//!     Ok(())
//! }
//! ```

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::ServerName;
use rustls::pki_types::UnixTime;
use rustls::pki_types::pem::PemObject;
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderMap;
use tokio_tungstenite::tungstenite::http::header::RETRY_AFTER;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;
use url::Url;
use x509_cert::der::Decode;

use nexigon_api::Action;
use nexigon_api::types::errors::ActionError;
use nexigon_cert::ExternalKey;
use nexigon_ids::Id;
use nexigon_ids::ids::DeploymentToken;
use nexigon_ids::ids::DeviceFingerprint;
use nexigon_ids::ids::OrganizationApiToken;
use nexigon_ids::ids::OrganizationId;
use nexigon_ids::ids::UserToken;
use nexigon_multiplex::Channel;
use nexigon_multiplex::Connection;
use nexigon_multiplex::ConnectionError;
use nexigon_multiplex::ConnectionEvent;
use nexigon_multiplex::ConnectionLimits;
use nexigon_multiplex::ConnectionRef;
pub use nexigon_rpc::Execute;
pub use nexigon_rpc::ExecutionResult;

use crate::external_key::ExternalSigningKey;
use crate::websocket::WebSocketTransport;

#[cfg(feature = "device-discovery")]
mod discovery;
#[cfg(feature = "device-discovery")]
pub use discovery::DeviceConnector;

mod external_key;
mod websocket;

/// Install Rustls crypto provider.
///
/// Idempotent: subsequent calls after the first are no-ops, so libraries that
/// embed the agent (e.g. an in-process test host) can call this without
/// caring whether someone else already installed a provider.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Client mTLS identity.
#[derive(Debug)]
pub struct ClientIdentity {
    /// Client certificate in PEM format.
    certificate_pem: String,
    /// Client certificate chain in leaf-to-root DER order and its private key.
    certified_key: Arc<rustls::sign::CertifiedKey>,
}

impl ClientIdentity {
    /// Create a new [`ClientIdentity`] with the given PEM-encoded certificate and private
    /// key.
    pub fn from_pem(certificate_pem: &str, private_key_pem: &str) -> Result<Self, InvalidPemError> {
        let certificate_chain_der = parse_certificate_chain(certificate_pem)?;
        let mut private_keys = PrivateKeyDer::pem_slice_iter(private_key_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(InvalidPemError::PrivateKeyPem)?;
        if private_keys.len() != 1 {
            return Err(InvalidPemError::PrivateKeyCount(private_keys.len()));
        }
        let private_key_der = private_keys
            .pop()
            .ok_or(InvalidPemError::PrivateKeyCount(0))?;

        install_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .ok_or(InvalidPemError::CryptoProviderUnavailable)?;
        let certified_key =
            rustls::sign::CertifiedKey::from_der(certificate_chain_der, private_key_der, provider)
                .map_err(InvalidPemError::InvalidPrivateKey)?;

        Ok(Self {
            certificate_pem: certificate_pem.to_owned(),
            certified_key: Arc::new(certified_key),
        })
    }

    /// Create a new [`ClientIdentity`] with the given PEM-encoded certificate and a
    /// private key held by an external signer.
    ///
    /// The signer signs during each TLS handshake.
    pub fn from_external_key(
        certificate_pem: &str,
        key: ExternalKey,
    ) -> Result<Self, InvalidPemError> {
        let certificate_chain_der = parse_certificate_chain(certificate_pem)?;
        let certified_key = rustls::sign::CertifiedKey::new(
            certificate_chain_der,
            Arc::new(ExternalSigningKey(key)),
        );
        certified_key
            .keys_match()
            .map_err(InvalidPemError::InvalidPrivateKey)?;
        Ok(Self {
            certificate_pem: certificate_pem.to_owned(),
            certified_key: Arc::new(certified_key),
        })
    }
}

/// Invalid PEM error.
#[derive(Debug, Error)]
pub enum InvalidPemError {
    /// A certificate PEM block could not be decoded.
    #[error("cannot parse the client certificate PEM chain: {0}")]
    CertificatePem(#[source] rustls::pki_types::pem::Error),
    /// No certificate was provided.
    #[error("the client certificate PEM contains no certificates")]
    EmptyCertificateChain,
    /// A decoded certificate is not valid X.509 DER.
    #[error("client certificate #{index} is malformed: {source}")]
    InvalidCertificate {
        /// One-based position in the supplied chain.
        index: usize,
        /// Certificate parsing error.
        #[source]
        source: x509_cert::der::Error,
    },
    /// A private-key PEM block could not be decoded.
    #[error("cannot parse the client private-key PEM: {0}")]
    PrivateKeyPem(#[source] rustls::pki_types::pem::Error),
    /// The input did not contain exactly one supported private key.
    #[error("expected exactly one supported client private key, found {0}")]
    PrivateKeyCount(usize),
    /// The private key is unsupported, invalid, or does not match the leaf certificate.
    #[error(
        "the client private key is unsupported, invalid, or does not match the leaf certificate: {0}"
    )]
    InvalidPrivateKey(#[source] rustls::Error),
    /// No rustls cryptography provider is available.
    #[error("no rustls cryptography provider is available to validate the client identity")]
    CryptoProviderUnavailable,
}

/// Parse a PEM-encoded certificate chain and validate each certificate.
fn parse_certificate_chain(
    certificate_pem: &str,
) -> Result<Vec<CertificateDer<'static>>, InvalidPemError> {
    let certificate_chain_der = CertificateDer::pem_slice_iter(certificate_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(InvalidPemError::CertificatePem)?;
    if certificate_chain_der.is_empty() {
        return Err(InvalidPemError::EmptyCertificateChain);
    }
    for (index, certificate) in certificate_chain_der.iter().enumerate() {
        x509_cert::Certificate::from_der(certificate.as_ref()).map_err(|source| {
            InvalidPemError::InvalidCertificate {
                index: index + 1,
                source,
            }
        })?;
    }
    Ok(certificate_chain_der)
}

/// Load and validate the operating system's native TLS trust roots.
fn load_native_root_store() -> Result<rustls::RootCertStore, ClientError> {
    let native = rustls_native_certs::load_native_certs();
    root_store_from_native_certificates(
        native.certs,
        native.errors.into_iter().map(|error| error.to_string()),
    )
}

/// Build a trust store from a native certificate-loader result.
fn root_store_from_native_certificates(
    certificates: Vec<CertificateDer<'static>>,
    load_errors: impl IntoIterator<Item = String>,
) -> Result<rustls::RootCertStore, ClientError> {
    let load_errors = load_errors.into_iter().collect::<Vec<_>>();
    if !load_errors.is_empty() {
        return Err(ClientError::NativeRootLoad(load_errors.join("; ")));
    }
    if certificates.is_empty() {
        return Err(ClientError::NoNativeRoots);
    }

    let mut root_store = rustls::RootCertStore::empty();
    for (index, certificate) in certificates.into_iter().enumerate() {
        root_store.add(certificate).map_err(|source| {
            ClientError::InvalidNativeRootCertificate {
                index: index + 1,
                source,
            }
        })?;
    }
    Ok(root_store)
}

/// Client token to use for authentication.
#[derive(Debug, Clone)]
pub enum ClientToken {
    /// Deployment token.
    DeploymentToken(DeploymentToken),
    /// Organization API token.
    OrganizationApiToken(OrganizationApiToken),
    /// User token.
    UserToken(UserToken),
}

impl ClientToken {
    /// Return the token as a string.
    pub fn stringify(&self) -> String {
        match self {
            Self::DeploymentToken(token) => token.stringify(),
            Self::OrganizationApiToken(token) => token.stringify(),
            Self::UserToken(token) => token.stringify(),
        }
    }
}

/// Configure authentication, transport policy and channel limits for [`Self::connect`].
#[derive(Debug)]
pub struct ClientBuilder {
    /// Server URL.
    hub_url: Url,
    /// Token to use for authentication.
    token: ClientToken,
    /// Optional client identity.
    identity: Option<ClientIdentity>,
    /// Optional device fingerprint.
    device_fingerprint: Option<DeviceFingerprint>,
    /// Allow credentials to be sent over a plaintext HTTP/WebSocket connection.
    allow_plaintext: bool,
    /// Accept an invalid TLS server certificate.
    accept_invalid_certificates: bool,
    /// Indicates whether the connection should be registered.
    register_connection: bool,
    /// Resource limits for the multiplex connection.
    connection_limits: ConnectionLimits,
    /// Metadata sent in the multiplex Hello frame.
    connection_info: Bytes,
    /// Optional organization boundary for requests on this connection.
    organization: Option<OrganizationId>,
}

impl ClientBuilder {
    /// Create a new [`ClientBuilder`] with the given server URL.
    pub fn new(hub_url: Url, token: ClientToken) -> Self {
        Self {
            hub_url,
            token,
            identity: None,
            device_fingerprint: None,
            allow_plaintext: false,
            accept_invalid_certificates: false,
            register_connection: true,
            connection_limits: ConnectionLimits::default(),
            connection_info: Bytes::new(),
            organization: None,
        }
    }

    /// Restrict resource lookups to an organization for every channel on this connection.
    pub fn with_organization(mut self, organization: Option<OrganizationId>) -> Self {
        self.organization = organization;
        self
    }

    /// Configure multiplex connection resource limits.
    pub fn with_connection_limits(mut self, connection_limits: ConnectionLimits) -> Self {
        self.connection_limits = connection_limits;
        self
    }

    /// Set multiplex connection resource limits.
    pub fn set_connection_limits(&mut self, connection_limits: ConnectionLimits) {
        self.connection_limits = connection_limits;
    }

    /// Configure metadata sent in the multiplex Hello frame.
    pub fn with_connection_info(mut self, connection_info: impl Into<Bytes>) -> Self {
        self.connection_info = connection_info.into();
        self
    }

    /// Set metadata sent in the multiplex Hello frame.
    pub fn set_connection_info(&mut self, connection_info: impl Into<Bytes>) {
        self.connection_info = connection_info.into();
    }

    /// Set the client identity.
    pub fn with_identity(mut self, identity: Option<ClientIdentity>) -> Self {
        self.identity = identity;
        self
    }

    /// Set the client identity.
    pub fn set_identity(&mut self, identity: Option<ClientIdentity>) {
        self.identity = identity;
    }

    /// Set the device fingerprint.
    pub fn with_device_fingerprint(
        mut self,
        device_fingerprint: Option<DeviceFingerprint>,
    ) -> Self {
        self.device_fingerprint = device_fingerprint;
        self
    }

    /// Set the device fingerprint.
    pub fn set_device_fingerprint(&mut self, device_fingerprint: Option<DeviceFingerprint>) {
        self.device_fingerprint = device_fingerprint;
    }

    /// Allow credentials to be sent over a plaintext HTTP/WebSocket connection.
    ///
    /// This must only be used for explicitly trusted development networks. It does
    /// not affect certificate verification for TLS connections.
    pub fn dangerous_with_allow_plaintext(mut self, allow_plaintext: bool) -> Self {
        self.allow_plaintext = allow_plaintext;
        self
    }

    /// Set whether credentials may be sent over plaintext HTTP/WebSocket.
    pub fn dangerous_set_allow_plaintext(&mut self, allow_plaintext: bool) {
        self.allow_plaintext = allow_plaintext;
    }

    /// Accept an invalid TLS server certificate.
    ///
    /// The transport remains encrypted, but its peer is not authenticated. This
    /// option is independent from [`Self::dangerous_with_allow_plaintext`].
    pub fn dangerous_with_accept_invalid_certificates(
        mut self,
        accept_invalid_certificates: bool,
    ) -> Self {
        self.accept_invalid_certificates = accept_invalid_certificates;
        self
    }

    /// Set whether an invalid TLS server certificate should be accepted.
    pub fn dangerous_set_accept_invalid_certificates(&mut self, accept_invalid_certificates: bool) {
        self.accept_invalid_certificates = accept_invalid_certificates;
    }

    /// Set whether the connection should be registered.
    pub fn with_register_connection(mut self, register_connection: bool) -> Self {
        self.register_connection = register_connection;
        self
    }

    /// Set whether the connection should be registered.
    pub fn set_register_connection(&mut self, register_connection: bool) {
        self.register_connection = register_connection;
    }

    /// Connect to the Nexigon Hub server.
    #[tracing::instrument(level = tracing::Level::DEBUG, skip_all)]
    pub async fn connect(&self) -> Result<WebsocketConnection, ClientError> {
        self.connect_with_options(self.register_connection, None)
            .await
    }

    /// Open an authenticated connection without replacing the device's live
    /// session. When specified, bind the transport to the trial interface.
    #[cfg(target_os = "linux")]
    pub async fn connect_network_probe(
        &self,
        interface: Option<&str>,
    ) -> Result<WebsocketConnection, ClientError> {
        self.connect_with_options(false, interface).await
    }

    async fn connect_with_options(
        &self,
        register_connection: bool,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] interface: Option<&str>,
    ) -> Result<WebsocketConnection, ClientError> {
        let (ws_url, plaintext) = self.websocket_url()?;
        self.connect_at(&ws_url, plaintext, register_connection, interface)
            .await
    }

    async fn connect_at(
        &self,
        ws_url: &Url,
        plaintext: bool,
        register_connection: bool,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] interface: Option<&str>,
    ) -> Result<WebsocketConnection, ClientError> {
        info!("establishing websocket connection to Nexigon Hub");
        install_crypto_provider();
        debug!(ws_url = %ws_url, "websocket URL");
        let connector = if plaintext {
            debug!("explicitly using a plaintext WebSocket connection");
            tokio_tungstenite::Connector::Plain
        } else {
            tokio_tungstenite::Connector::Rustls(Arc::new(self.tls_config().await?))
        };
        let mut request = ws_url.as_str().into_client_request()?;
        self.apply_credentials(request.headers_mut(), plaintext);
        request.headers_mut().append(
            "X-Register-Connection",
            register_connection.to_string().try_into().unwrap(),
        );
        // Most agent connections are idle. Larger frames can grow this buffer
        // without reserving Tungstenite's 128 KiB default for every device.
        let websocket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .read_buffer_size(8 * 1024);
        #[cfg(target_os = "linux")]
        let (socket, _) = if let Some(interface) = interface {
            let host = ws_url.host_str().expect("a WebSocket URL has a host");
            let port = ws_url
                .port_or_known_default()
                .expect("a WebSocket URL has a port");
            let stream = connect_on_interface(host, port, interface).await?;
            tokio_tungstenite::client_async_tls_with_config(
                request,
                stream,
                Some(websocket_config),
                Some(connector),
            )
            .await?
        } else {
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(websocket_config),
                true,
                Some(connector),
            )
            .await?
        };
        #[cfg(not(target_os = "linux"))]
        let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(websocket_config),
            true,
            Some(connector),
        )
        .await?;
        let transport = WebSocketTransport::new(socket);
        let connection = Connection::with_limits_and_info(
            transport,
            self.connection_limits,
            self.connection_info.clone(),
        );
        Ok(WebsocketConnection { connection })
    }

    async fn tls_config(&self) -> Result<rustls::ClientConfig, ClientError> {
        let root_store = if self.accept_invalid_certificates {
            // The explicit development verifier does not consult trust roots. Avoid making
            // that mode depend on a native store that may not exist in minimal containers.
            rustls::RootCertStore::empty()
        } else {
            tokio::task::spawn_blocking(load_native_root_store)
                .await
                .map_err(|error| {
                    ClientError::Other(format!("loading TLS roots failed: {error}"))
                })??
        };
        let client_builder = rustls::ClientConfig::builder().with_root_certificates(root_store);
        let mut client_config = if let Some(identity) = &self.identity {
            debug!("TLS has been enabled, using client certificate");
            client_builder.with_client_cert_resolver(Arc::new(
                rustls::sign::SingleCertAndKey::from(identity.certified_key.clone()),
            ))
        } else {
            debug!("TLS has been enabled but no client certificate has been provided");
            client_builder.with_no_client_auth()
        };
        if self.accept_invalid_certificates {
            warn!("TLS server certificate verification has been disabled");
            let provider = rustls::crypto::CryptoProvider::get_default()
                .ok_or(ClientError::CryptoProviderUnavailable)?
                .clone();
            client_config
                .dangerous()
                .set_certificate_verifier(Arc::new(AcceptAnyServerCertificate(provider)));
        }
        Ok(client_config)
    }

    fn apply_credentials(&self, headers: &mut HeaderMap, plaintext: bool) {
        headers.append(
            "Authorization",
            format!("Bearer {}", self.token.stringify())
                .try_into()
                .unwrap(),
        );
        if let Some(organization) = &self.organization {
            headers.append(
                "X-Nexigon-Organization",
                organization
                    .stringify()
                    .try_into()
                    .expect("organization IDs are valid header values"),
            );
        }
        match &self.token {
            ClientToken::DeploymentToken(token) => {
                headers.append("X-Deployment-Token", token.stringify().try_into().unwrap());
            }
            ClientToken::OrganizationApiToken(_) => {}
            ClientToken::UserToken(token) => {
                headers.append("X-User-Token", token.stringify().try_into().unwrap());
            }
        }
        if let Some(device_fingerprint) = &self.device_fingerprint {
            headers.append(
                "X-Device-Fingerprint",
                device_fingerprint.stringify().try_into().unwrap(),
            );
        }
        if let Some(identity) = &self.identity
            && plaintext
        {
            warn!("sending the client certificate over an explicitly allowed plaintext channel");
            headers.append(
                "X-Client-Cert",
                urlencoding::encode_binary(identity.certificate_pem.as_bytes())
                    .into_owned()
                    .try_into()
                    .unwrap(),
            );
        }
    }

    fn endpoint_url(&self, path: &str) -> Url {
        let mut url = self.hub_url.clone();
        url.set_path(path);
        url.set_query(None);
        url.set_fragment(None);
        url
    }

    fn websocket_url(&self) -> Result<(Url, bool), ClientError> {
        let mut ws_url = self.endpoint_url("/api/v1/connect/ws");
        match ws_url.scheme() {
            "https" => {
                ws_url
                    .set_scheme("wss")
                    .map_err(|_| ClientError::UnsupportedUrlScheme("https".to_owned()))?;
                Ok((ws_url, false))
            }
            "http" if self.allow_plaintext => {
                ws_url
                    .set_scheme("ws")
                    .map_err(|_| ClientError::UnsupportedUrlScheme("http".to_owned()))?;
                Ok((ws_url, true))
            }
            "http" => Err(ClientError::PlaintextTransportDisabled),
            scheme => Err(ClientError::UnsupportedUrlScheme(scheme.to_owned())),
        }
    }
}

/// Certificate verifier for the explicit dangerous development option.
#[derive(Debug)]
struct AcceptAnyServerCertificate(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(target_os = "linux")]
async fn connect_on_interface(
    host: &str,
    port: u16,
    interface: &str,
) -> std::io::Result<TcpStream> {
    use std::io;
    use tokio::net::TcpSocket;

    let host = host.trim_start_matches('[').trim_end_matches(']');
    let mut last_error = io::Error::other("no addresses for the Hub hostname");
    for addr in tokio::net::lookup_host((host, port)).await? {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        socket.bind_device(Some(interface.as_bytes()))?;
        match tokio::time::timeout(Duration::from_secs(3), socket.connect(addr)).await {
            Ok(Ok(stream)) => {
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Ok(Err(error)) => last_error = error,
            Err(error) => last_error = io::Error::new(io::ErrorKind::TimedOut, error),
        }
    }
    Err(last_error)
}

/// Client connect error.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The Hub URL uses an unsupported scheme.
    #[error("unsupported Hub URL scheme `{0}`; expected https")]
    UnsupportedUrlScheme(String),
    /// A plaintext Hub URL was used without an explicit opt-in.
    #[error(
        "refusing to send Hub credentials over plaintext HTTP; enable the explicit dangerous plaintext option only for trusted development networks"
    )]
    PlaintextTransportDisabled,
    /// Native TLS root certificates could not be loaded.
    #[error("failed to load native TLS root certificates: {0}")]
    NativeRootLoad(String),
    /// No native TLS roots were available.
    #[error("the operating system provided no native TLS root certificates")]
    NoNativeRoots,
    /// A native TLS root certificate could not be parsed by rustls.
    #[error("native TLS root certificate #{index} is invalid: {source}")]
    InvalidNativeRootCertificate {
        /// One-based position in the native certificate result.
        index: usize,
        /// Certificate parsing error.
        #[source]
        source: rustls::Error,
    },
    /// No rustls cryptography provider is available.
    #[error("no rustls cryptography provider is available for TLS configuration")]
    CryptoProviderUnavailable,
    /// Invalid TLS configuration.
    #[error(transparent)]
    Tls(#[from] rustls::Error),
    /// Discovery failed before receiving a valid response.
    #[cfg(feature = "device-discovery")]
    #[error("device discovery failed: {0}")]
    DiscoveryRequest(#[source] reqwest::Error),
    /// The configured Hub rejected discovery before any WebSocket upgrade.
    #[cfg(feature = "device-discovery")]
    #[error("device server discovery returned HTTP {status}")]
    DiscoveryRejected {
        /// Status returned by the discovery endpoint.
        status: u16,
        /// Delay requested by the Hub.
        retry_after: Option<Duration>,
    },
    /// Websocket error.
    #[error(transparent)]
    Ws(Box<tokio_tungstenite::tungstenite::Error>),
    /// Connection error.
    #[error(transparent)]
    Connection(Box<ConnectionError<WebSocketTransport<MaybeTlsStream<TcpStream>>>>),
    /// IO error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Serialization.
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
    /// Open error.
    #[error(transparent)]
    Open(#[from] nexigon_multiplex::OpenError),
    /// Other error.
    #[error("{0}")]
    Other(String),
    /// Action error.
    #[error("action error: {}", _0.message)]
    ActionError(ActionError),
}

impl ClientError {
    /// Time the server asked the client to wait before connecting again.
    ///
    /// Read from the `Retry-After` header of a rejected discovery or WebSocket request.
    /// Only the delay-seconds form of the header is supported.
    pub fn retry_after(&self) -> Option<Duration> {
        #[cfg(feature = "device-discovery")]
        if let Self::DiscoveryRejected { retry_after, .. } = self {
            return *retry_after;
        }
        let Self::Ws(error) = self else {
            return None;
        };
        let tokio_tungstenite::tungstenite::Error::Http(response) = error.as_ref() else {
            return None;
        };
        retry_after_delay(response.headers())
    }
}

fn retry_after_delay(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse().ok().map(Duration::from_secs)
}

impl From<tokio_tungstenite::tungstenite::Error> for ClientError {
    fn from(error: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Ws(Box::new(error))
    }
}

impl From<ConnectionError<WebSocketTransport<MaybeTlsStream<TcpStream>>>> for ClientError {
    fn from(error: ConnectionError<WebSocketTransport<MaybeTlsStream<TcpStream>>>) -> Self {
        Self::Connection(Box::new(error))
    }
}

/// Websocket connection to a Nexigon Hub server.
///
/// This is a special type of [`nexigon_multiplex::Connection`].
#[derive(Debug)]
pub struct WebsocketConnection {
    /// Multiplexed transport shared by all channels.
    connection: nexigon_multiplex::Connection<WebSocketTransport<MaybeTlsStream<TcpStream>>>,
}

impl WebsocketConnection {
    /// Obtain a handle for opening channels and terminating the connection.
    pub fn make_ref(&self) -> ConnectionRef {
        self.connection.make_ref()
    }

    /// Drive outbound channels in a Tokio task. Incoming channel requests
    /// are rejected. Use [`ConnectionRef::terminate`] to stop the task.
    ///
    /// Dropping the returned join handle detaches the task.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if let Err(error) = self.drive().await {
                error!("connection error: {error}");
            }
        })
    }

    /// Drive outbound channels until the connection closes or fails.
    /// Like [`Self::spawn`], this rejects incoming channel requests.
    pub async fn drive(mut self) -> Result<(), ClientError> {
        while let Some(event) = self.next().await {
            if let ConnectionEvent::RequestChannel(request) = event? {
                request.reject(b"");
            }
        }
        Ok(())
    }
}

impl Stream for WebsocketConnection {
    type Item = Result<ConnectionEvent, ClientError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.connection.poll_next_unpin(cx) {
            std::task::Poll::Ready(Some(Ok(event))) => std::task::Poll::Ready(Some(Ok(event))),
            std::task::Poll::Ready(Some(Err(error))) => {
                std::task::Poll::Ready(Some(Err(error.into())))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// Connect an executor via the given [`ConnectionRef`].
pub async fn connect_executor(
    connection: &mut ConnectionRef,
) -> Result<ClientExecutor, ClientError> {
    let channel = connection.open(b"executor").await?;
    Ok(ClientExecutor::new(channel))
}

/// An executor for [`Action`]s on the Nexigon Hub server.
#[derive(Debug)]
pub struct ClientExecutor {
    /// Channel for sending and receiving data.
    channel: Channel,
}

impl ClientExecutor {
    /// Construct a new [`ClientExecutor`] from the given [`Channel`].
    fn new(channel: Channel) -> Self {
        Self { channel }
    }

    /// Execute the given [`Action`] on the Nexigon Hub server.
    pub async fn execute<A: Action>(&mut self, action: A) -> ExecutionResult<A::Output> {
        let (tx, rx) = self.channel.split_mut();
        nexigon_rpc::execute(&action, rx, tx).await
    }
}

impl Execute for ClientExecutor {
    async fn execute<A: Action>(&mut self, action: A) -> ExecutionResult<A::Output> {
        ClientExecutor::execute(self, action).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nexigon_cert::SignatureAlgorithm;
    use nexigon_ids::Generate;
    use nexigon_ids::Id;
    use nexigon_ids::ids::DeploymentToken;
    use nexigon_ids::ids::DeviceFingerprint;
    use nexigon_ids::ids::OrganizationApiToken;
    use nexigon_ids::ids::UserToken;
    use rcgen::BasicConstraints;
    use rcgen::CertificateParams;
    use rcgen::ExtendedKeyUsagePurpose;
    use rcgen::IsCa;
    use rcgen::Issuer;
    use rcgen::KeyPair;
    use rcgen::KeyUsagePurpose;
    use rcgen::PublicKeyData;
    use rustls::RootCertStore;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::pki_types::pem::PemObject;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::Request;
    use tokio_tungstenite::tungstenite::handshake::server::Response;
    use url::Url;

    use super::ClientBuilder;
    use super::ClientError;
    use super::ClientIdentity;
    use super::ClientToken;
    use super::InvalidPemError;
    use super::install_crypto_provider;
    use super::root_store_from_native_certificates;

    #[derive(Debug)]
    struct RecordedRequest {
        path: String,
        authorization: String,
        user_token: String,
        deployment_token: String,
        device_fingerprint: String,
        client_certificate: String,
    }

    fn builder(url: Url, token: UserToken) -> ClientBuilder {
        ClientBuilder::new(url, ClientToken::UserToken(token))
    }

    fn pem_fixture(label: &str, body: &str) -> String {
        format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
    }

    struct ClientCertificateChain {
        root: rcgen::Certificate,
        intermediate: rcgen::Certificate,
        leaf: rcgen::Certificate,
        leaf_key: KeyPair,
    }

    fn client_certificate_chain() -> ClientCertificateChain {
        let mut root_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        root_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        let root_key = KeyPair::generate().unwrap();
        let root = root_params.self_signed(&root_key).unwrap();
        let root_issuer = Issuer::from_params(&root_params, &root_key);

        let mut intermediate_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        intermediate_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        intermediate_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        let intermediate_key = KeyPair::generate().unwrap();
        let intermediate = intermediate_params
            .signed_by(&intermediate_key, &root_issuer)
            .unwrap();
        let intermediate_issuer = Issuer::from_params(&intermediate_params, &intermediate_key);

        let mut leaf_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = leaf_params
            .signed_by(&leaf_key, &intermediate_issuer)
            .unwrap();

        ClientCertificateChain {
            root,
            intermediate,
            leaf,
            leaf_key,
        }
    }

    // The callback error type is fixed by tungstenite's handshake API.
    #[allow(clippy::result_large_err)]
    fn record_request(
        sender: oneshot::Sender<RecordedRequest>,
    ) -> impl FnOnce(
        &Request,
        Response,
    ) -> Result<
        Response,
        tokio_tungstenite::tungstenite::http::Response<Option<String>>,
    > {
        move |request, response| {
            let recorded = RecordedRequest {
                path: request.uri().to_string(),
                authorization: request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
                user_token: request
                    .headers()
                    .get("x-user-token")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
                deployment_token: request
                    .headers()
                    .get("x-deployment-token")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
                device_fingerprint: request
                    .headers()
                    .get("x-device-fingerprint")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
                client_certificate: request
                    .headers()
                    .get("x-client-cert")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
            };
            let _ = sender.send(recorded);
            Ok(response)
        }
    }

    async fn plaintext_server() -> (
        std::net::SocketAddr,
        oneshot::Receiver<RecordedRequest>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(stream, record_request(sender)).await;
        });
        (address, receiver, task)
    }

    async fn tls_server(
        record: bool,
    ) -> (
        std::net::SocketAddr,
        Option<oneshot::Receiver<RecordedRequest>>,
        tokio::task::JoinHandle<()>,
    ) {
        install_crypto_provider();
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(
                    certificate.to_der(),
                )],
                PrivateKeyDer::from_pem_slice(private_key.as_bytes()).unwrap(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok(stream) = acceptor.accept(stream).await else {
                return;
            };
            if record {
                let _ = accept_hdr_async(stream, record_request(sender)).await;
            } else {
                drop(sender);
            }
        });
        (address, record.then_some(receiver), task)
    }

    async fn mtls_server(
        client_root: CertificateDer<'static>,
    ) -> (
        std::net::SocketAddr,
        oneshot::Receiver<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        install_crypto_provider();
        let mut client_roots = RootCertStore::empty();
        client_roots.add(client_root).unwrap();
        let client_verifier = rustls::server::WebPkiClientVerifier::builder(client_roots.into())
            .build()
            .unwrap();
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let server_config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(
                vec![CertificateDer::from(certificate.to_der())],
                PrivateKeyDer::from_pem_slice(private_key.as_bytes()).unwrap(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let accepted = async {
                let (stream, _) = listener.accept().await?;
                let stream = acceptor.accept(stream).await?;
                accept_async(stream)
                    .await
                    .map(|_| ())
                    .map_err(std::io::Error::other)
            }
            .await
            .is_ok();
            let _ = sender.send(accepted);
        });
        (address, receiver, task)
    }

    #[test]
    fn client_identity_accepts_a_valid_direct_self_signed_certificate() {
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let identity = ClientIdentity::from_pem(&certificate.to_pem(), &private_key).unwrap();

        assert_eq!(identity.certified_key.cert.len(), 1);
        assert_eq!(
            identity.certified_key.cert[0].as_ref(),
            certificate.to_der()
        );
    }

    #[test]
    fn client_identity_rejects_empty_and_malformed_certificates() {
        let (_, private_key) = nexigon_cert::generate_self_signed_certificate();
        assert!(matches!(
            ClientIdentity::from_pem("", &private_key),
            Err(InvalidPemError::EmptyCertificateChain)
        ));
        assert!(matches!(
            ClientIdentity::from_pem(
                "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
                &private_key,
            ),
            Err(InvalidPemError::CertificatePem(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pem(
                "-----BEGIN CERTIFICATE-----\nAAECAw==\n-----END CERTIFICATE-----\n",
                &private_key,
            ),
            Err(InvalidPemError::InvalidCertificate { index: 1, .. })
        ));
    }

    #[test]
    fn client_identity_requires_exactly_one_well_formed_private_key() {
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let malformed_key = pem_fixture("PRIVATE KEY", "not-base64");
        let invalid_key = pem_fixture("PRIVATE KEY", "AAECAw==");
        let encrypted_key = pem_fixture("ENCRYPTED PRIVATE KEY", "AAECAw==");
        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), ""),
            Err(InvalidPemError::PrivateKeyCount(0))
        ));
        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), &malformed_key),
            Err(InvalidPemError::PrivateKeyPem(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), &invalid_key),
            Err(InvalidPemError::InvalidPrivateKey(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), &encrypted_key),
            Err(InvalidPemError::PrivateKeyCount(0))
        ));

        let multiple_keys = format!("{private_key}{private_key}");
        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), &multiple_keys),
            Err(InvalidPemError::PrivateKeyCount(2))
        ));
    }

    #[test]
    fn client_identity_rejects_a_private_key_for_another_certificate() {
        let (certificate, _) = nexigon_cert::generate_self_signed_certificate();
        let (_, other_private_key) = nexigon_cert::generate_self_signed_certificate();

        assert!(matches!(
            ClientIdentity::from_pem(&certificate.to_pem(), &other_private_key),
            Err(InvalidPemError::InvalidPrivateKey(_))
        ));
    }

    #[test]
    fn native_root_failures_are_contextual_errors_without_panics() {
        let load_error = root_store_from_native_certificates(
            Vec::new(),
            ["cannot read test trust store".to_owned()],
        )
        .unwrap_err();
        assert!(matches!(
            load_error,
            ClientError::NativeRootLoad(message) if message.contains("test trust store")
        ));

        let malformed = root_store_from_native_certificates(
            vec![CertificateDer::from(vec![0, 1, 2, 3])],
            std::iter::empty(),
        )
        .unwrap_err();
        assert!(matches!(
            malformed,
            ClientError::InvalidNativeRootCertificate { index: 1, .. }
        ));

        assert!(matches!(
            root_store_from_native_certificates(Vec::new(), std::iter::empty()).unwrap_err(),
            ClientError::NoNativeRoots
        ));

        let (certificate, _) = nexigon_cert::generate_self_signed_certificate();
        let roots = root_store_from_native_certificates(
            vec![CertificateDer::from(certificate.to_der())],
            std::iter::empty(),
        )
        .unwrap();
        assert_eq!(roots.len(), 1);
    }

    #[tokio::test]
    async fn complete_leaf_and_intermediate_chain_is_presented_for_mtls() {
        let chain = client_certificate_chain();
        let certificate_pem = format!("{}{}", chain.leaf.pem(), chain.intermediate.pem());
        let identity =
            ClientIdentity::from_pem(&certificate_pem, &chain.leaf_key.serialize_pem()).unwrap();
        assert_eq!(identity.certified_key.cert.len(), 2);
        assert_eq!(
            identity.certified_key.cert[0].as_ref(),
            chain.leaf.der().as_ref()
        );
        assert_eq!(
            identity.certified_key.cert[1].as_ref(),
            chain.intermediate.der().as_ref()
        );

        let (address, accepted, server) =
            mtls_server(CertificateDer::from(chain.root.der().to_vec())).await;
        let connection = builder(
            Url::parse(&format!(
                "https://localhost:{address_port}",
                address_port = address.port()
            ))
            .unwrap(),
            UserToken::generate(),
        )
        .with_identity(Some(identity))
        .dangerous_with_accept_invalid_certificates(true)
        .connect()
        .await
        .unwrap();
        assert!(accepted.await.unwrap());
        drop(connection);
        server.await.unwrap();
    }

    /// Every supported algorithm of an external key signs its self-signed certificate
    /// and the TLS handshake, which a server verifying both accepts.
    #[tokio::test]
    async fn external_key_authenticates_with_its_self_signed_certificate_for_mtls() {
        for algorithm in ALL_ALGORITHMS {
            let key = software_external_key(algorithm);
            let certificate = nexigon_cert::generate_self_signed_certificate_for(&key).unwrap();
            let identity = ClientIdentity::from_external_key(&certificate.to_pem(), key).unwrap();
            assert!(
                authenticates_for_mtls(identity, certificate.to_der()).await,
                "{algorithm} key failed to authenticate",
            );
        }
    }

    /// Every supported algorithm of a generated key file authenticates with its
    /// self-signed certificate.
    #[tokio::test]
    async fn generated_key_authenticates_with_its_self_signed_certificate_for_mtls() {
        for algorithm in ALL_ALGORITHMS {
            let (certificate, private_key) =
                nexigon_cert::generate_self_signed_certificate_with(algorithm);
            let identity = ClientIdentity::from_pem(&certificate.to_pem(), &private_key).unwrap();
            assert!(
                authenticates_for_mtls(identity, certificate.to_der()).await,
                "{algorithm} key failed to authenticate",
            );
        }
    }

    /// A certificate for another key is rejected for an external key.
    #[test]
    fn external_key_rejects_a_certificate_for_another_key() {
        let (certificate, _) = nexigon_cert::generate_self_signed_certificate();

        assert!(matches!(
            ClientIdentity::from_external_key(
                &certificate.to_pem(),
                software_external_key(SignatureAlgorithm::EcdsaP256Sha256)
            ),
            Err(InvalidPemError::InvalidPrivateKey(_))
        ));
    }

    /// A signature by another key of the same algorithm fails instead of reaching the
    /// server.
    #[test]
    fn external_key_rejects_signatures_by_another_key() {
        let key = software_external_key(SignatureAlgorithm::MlDsa65);
        let other_key = software_external_key(SignatureAlgorithm::MlDsa65);
        let key = nexigon_cert::ExternalKey::new(
            key.public_key_der(),
            Arc::new(ExternalKeySigner(other_key)),
        )
        .unwrap();

        let error = key.sign(b"message").unwrap_err();
        assert!(
            error.is::<nexigon_cert::InvalidSignatureError>(),
            "unexpected error: {error}",
        );
    }

    const ALL_ALGORITHMS: [SignatureAlgorithm; 5] = [
        SignatureAlgorithm::EcdsaP256Sha256,
        SignatureAlgorithm::EcdsaP384Sha384,
        SignatureAlgorithm::MlDsa44,
        SignatureAlgorithm::MlDsa65,
        SignatureAlgorithm::MlDsa87,
    ];

    /// Connect with the identity to a server that trusts only the certificate.
    async fn authenticates_for_mtls(identity: ClientIdentity, certificate_der: Vec<u8>) -> bool {
        let (address, accepted, server) = mtls_server(CertificateDer::from(certificate_der)).await;
        let connection = builder(
            Url::parse(&format!("https://localhost:{}", address.port())).unwrap(),
            UserToken::generate(),
        )
        .with_identity(Some(identity))
        .dangerous_with_accept_invalid_certificates(true)
        .connect()
        .await
        .unwrap();
        let accepted = accepted.await.unwrap();
        drop(connection);
        server.await.unwrap();
        accepted
    }

    /// Signer backed by an in-memory key.
    #[derive(Debug)]
    struct SoftwareSigner {
        key: Arc<dyn rustls::sign::SigningKey>,
        scheme: rustls::SignatureScheme,
    }

    impl nexigon_cert::Signer for SoftwareSigner {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, nexigon_cert::SignError> {
            let signer = self.key.choose_scheme(&[self.scheme]).unwrap();
            Ok(signer.sign(message)?)
        }
    }

    /// Signer that signs with another external key.
    #[derive(Debug)]
    struct ExternalKeySigner(nexigon_cert::ExternalKey);

    impl nexigon_cert::Signer for ExternalKeySigner {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, nexigon_cert::SignError> {
            self.0.sign(message)
        }
    }

    fn software_external_key(algorithm: SignatureAlgorithm) -> nexigon_cert::ExternalKey {
        let (rcgen_algorithm, scheme) = match algorithm {
            SignatureAlgorithm::EcdsaP256Sha256 => (
                &rcgen::PKCS_ECDSA_P256_SHA256,
                rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            ),
            SignatureAlgorithm::EcdsaP384Sha384 => (
                &rcgen::PKCS_ECDSA_P384_SHA384,
                rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            ),
            SignatureAlgorithm::MlDsa44 => {
                (&rcgen::PKCS_ML_DSA_44, rustls::SignatureScheme::ML_DSA_44)
            }
            SignatureAlgorithm::MlDsa65 => {
                (&rcgen::PKCS_ML_DSA_65, rustls::SignatureScheme::ML_DSA_65)
            }
            SignatureAlgorithm::MlDsa87 => {
                (&rcgen::PKCS_ML_DSA_87, rustls::SignatureScheme::ML_DSA_87)
            }
        };
        let key_pair = KeyPair::generate_for(rcgen_algorithm).unwrap();
        let key = rustls::crypto::aws_lc_rs::sign::any_supported_type(
            &PrivateKeyDer::try_from(key_pair.serialize_der()).unwrap(),
        )
        .unwrap();
        nexigon_cert::ExternalKey::new(
            &key_pair.subject_public_key_info(),
            Arc::new(SoftwareSigner { key, scheme }),
        )
        .unwrap()
    }

    #[test]
    fn secure_url_policy_is_explicit() {
        let token = UserToken::generate();
        let secure = builder(Url::parse("https://hub.example").unwrap(), token.clone());
        let (url, plaintext) = secure.websocket_url().unwrap();
        assert_eq!(url.scheme(), "wss");
        assert!(!plaintext);

        let plaintext = builder(Url::parse("http://hub.example").unwrap(), token.clone());
        assert!(matches!(
            plaintext.websocket_url(),
            Err(ClientError::PlaintextTransportDisabled)
        ));

        let explicit_plaintext = plaintext.dangerous_with_allow_plaintext(true);
        let (url, plaintext) = explicit_plaintext.websocket_url().unwrap();
        assert_eq!(url.scheme(), "ws");
        assert!(plaintext);

        let invalid = builder(Url::parse("ftp://hub.example").unwrap(), token);
        assert!(matches!(
            invalid.websocket_url(),
            Err(ClientError::UnsupportedUrlScheme(scheme)) if scheme == "ftp"
        ));
    }

    #[tokio::test]
    async fn plaintext_credentials_require_the_explicit_opt_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let token = DeploymentToken::generate();
        let fingerprint = DeviceFingerprint::from_data(b"plaintext-policy-test");
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let identity = ClientIdentity::from_pem(&certificate.to_pem(), &private_key).unwrap();
        let error = ClientBuilder::new(
            Url::parse(&format!("http://{address}")).unwrap(),
            ClientToken::DeploymentToken(token),
        )
        .with_identity(Some(identity))
        .with_device_fingerprint(Some(fingerprint))
        .connect()
        .await
        .unwrap_err();
        assert!(matches!(error, ClientError::PlaintextTransportDisabled));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "the client connected before rejecting the plaintext URL",
        );
    }

    #[tokio::test]
    async fn explicit_plaintext_connection_sends_credentials() {
        let (address, request, server) = plaintext_server().await;
        let token = UserToken::generate();
        let expected = token.stringify();
        let connection = builder(Url::parse(&format!("http://{address}")).unwrap(), token)
            .dangerous_with_allow_plaintext(true)
            .connect()
            .await
            .unwrap();
        let request = request.await.unwrap();
        assert_eq!(request.path, "/api/v1/connect/ws");
        assert!(request.authorization.ends_with(&expected));
        assert_eq!(request.user_token, expected);
        assert!(request.deployment_token.is_empty());
        assert!(request.device_fingerprint.is_empty());
        assert!(request.client_certificate.is_empty());
        drop(connection);
        server.await.unwrap();
    }

    /// A rejected handshake exposes the delay that the server requested.
    #[tokio::test]
    // The callback error type is fixed by tungstenite's handshake API.
    #[allow(clippy::result_large_err)]
    async fn rejected_handshake_reports_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = accept_hdr_async(stream, |_: &Request, _: Response| {
                Err(tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(429)
                    .header("Retry-After", "7")
                    .body(None)
                    .unwrap())
            })
            .await;
        });
        let error = builder(
            Url::parse(&format!("http://{address}")).unwrap(),
            UserToken::generate(),
        )
        .dangerous_with_allow_plaintext(true)
        .connect()
        .await
        .unwrap_err();
        assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(7)));
        server.await.unwrap();
    }

    // Organization API tokens use standard bearer authentication without legacy headers.
    #[tokio::test]
    async fn organization_api_token_uses_bearer_authentication() {
        let (address, request, server) = plaintext_server().await;
        let token = OrganizationApiToken::generate();
        let expected = token.stringify();
        let connection = ClientBuilder::new(
            Url::parse(&format!("http://{address}")).unwrap(),
            ClientToken::OrganizationApiToken(token),
        )
        .dangerous_with_allow_plaintext(true)
        .connect()
        .await
        .unwrap();
        let request = request.await.unwrap();
        assert_eq!(request.authorization, format!("Bearer {expected}"));
        assert!(request.user_token.is_empty());
        assert!(request.deployment_token.is_empty());
        drop(connection);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn explicit_plaintext_device_connection_sends_all_authentication_headers() {
        let (address, request, server) = plaintext_server().await;
        let token = DeploymentToken::generate();
        let expected_token = token.stringify();
        let fingerprint = DeviceFingerprint::from_data(b"explicit-plaintext-test");
        let expected_fingerprint = fingerprint.stringify();
        let (certificate, private_key) = nexigon_cert::generate_self_signed_certificate();
        let certificate_pem = certificate.to_pem();
        let identity = ClientIdentity::from_pem(&certificate_pem, &private_key).unwrap();
        let connection = ClientBuilder::new(
            Url::parse(&format!("http://{address}")).unwrap(),
            ClientToken::DeploymentToken(token),
        )
        .with_identity(Some(identity))
        .with_device_fingerprint(Some(fingerprint))
        .dangerous_with_allow_plaintext(true)
        .connect()
        .await
        .unwrap();
        let request = request.await.unwrap();
        assert!(request.authorization.ends_with(&expected_token));
        assert_eq!(request.deployment_token, expected_token);
        assert_eq!(request.device_fingerprint, expected_fingerprint);
        assert_eq!(
            request.client_certificate,
            urlencoding::encode_binary(certificate_pem.as_bytes())
        );
        assert!(request.user_token.is_empty());
        drop(connection);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn invalid_tls_certificate_requires_its_separate_opt_in() {
        let (address, _, server) = tls_server(false).await;
        let token = UserToken::generate();
        let result = builder(
            Url::parse(&format!(
                "https://localhost:{address_port}",
                address_port = address.port()
            ))
            .unwrap(),
            token,
        )
        .connect()
        .await;
        assert!(matches!(result, Err(ClientError::Ws(_))));
        server.await.unwrap();

        let (address, request, server) = tls_server(true).await;
        let token = UserToken::generate();
        let expected = token.stringify();
        let connection = builder(
            Url::parse(&format!(
                "https://localhost:{address_port}",
                address_port = address.port()
            ))
            .unwrap(),
            token,
        )
        .dangerous_with_accept_invalid_certificates(true)
        .connect()
        .await
        .unwrap();
        let request = request.unwrap().await.unwrap();
        assert!(request.authorization.ends_with(&expected));
        assert_eq!(request.user_token, expected);
        drop(connection);
        server.await.unwrap();
    }
}
