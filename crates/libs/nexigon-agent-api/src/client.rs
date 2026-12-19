//! Use the agent's Unix socket to query its status or call Nexigon Hub.
//!
//! Pass the agent's socket path (by default [`crate::DEFAULT_SOCKET_PATH`])
//! to [`fetch_status`] to check its connection to Nexigon Hub. Status remains
//! available while the agent is disconnected.
//!
//! With an active Hub connection, [`connect_local_executor`] returns a
//! [`LocalExecutor`] that implements
//! [`nexigon_rpc::Execute`]. The agent forwards actions over its existing
//! Hub connection using the device's identity.

use std::io;
use std::path::Path;

use nexigon_api::Action;
use nexigon_rpc::Execute;
use nexigon_rpc::ExecutionResult;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::ReadHalf;
use tokio::io::WriteHalf;
use tokio::net::UnixStream;

use crate::MAGIC;
use crate::MAX_HANDSHAKE_LEN;
use crate::VERSION;
use crate::types::handshake::ClientHello;
use crate::types::handshake::ServerError;
use crate::types::handshake::ServerHello;
use crate::types::status::AgentStatus;

/// Connect to the agent's local API and request the `executor` endpoint.
///
/// Performs the handshake defined by [the local API](crate) and returns a
/// [`LocalExecutor`] that speaks `nexigon-rpc` over the resulting stream.
pub async fn connect_local_executor(
    socket_path: &Path,
) -> Result<LocalExecutor, LocalConnectError> {
    let stream = connect(socket_path, "executor").await?;
    let (rx, tx) = tokio::io::split(stream);
    Ok(LocalExecutor { rx, tx })
}

/// Query the agent's status through its local API.
pub async fn fetch_status(socket_path: &Path) -> Result<AgentStatus, LocalConnectError> {
    let mut stream = connect(socket_path, "status").await?;
    let body = read_message(&mut stream).await?;
    serde_json::from_slice(&body).map_err(LocalConnectError::MalformedStatus)
}

/// Executor that runs hub actions over the agent local API.
pub struct LocalExecutor {
    rx: ReadHalf<UnixStream>,
    tx: WriteHalf<UnixStream>,
}

impl LocalExecutor {
    /// Execute an [`Action`] and return its result.
    ///
    /// [`ExecutionResult`] distinguishes a failed exchange from an
    /// action error returned by the endpoint.
    pub async fn execute<A: Action>(&mut self, action: A) -> ExecutionResult<A::Output> {
        nexigon_rpc::execute(&action, &mut self.rx, &mut self.tx).await
    }
}

impl Execute for LocalExecutor {
    async fn execute<A: Action>(&mut self, action: A) -> ExecutionResult<A::Output> {
        LocalExecutor::execute(self, action).await
    }
}

/// Error connecting to an endpoint of the agent's local API.
#[derive(Debug, Error)]
pub enum LocalConnectError {
    /// I/O error on the underlying Unix socket.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Server returned a non-matching magic prefix.
    #[error("magic mismatch: expected {expected:?}, got {actual:?}")]
    MagicMismatch {
        /// Magic the agent should have sent.
        expected: [u8; 4],
        /// Magic actually received.
        actual: [u8; 4],
    },
    /// Server replied with a message exceeding [`MAX_HANDSHAKE_LEN`].
    #[error("server message exceeds maximum size: {len} > {max}", max = MAX_HANDSHAKE_LEN)]
    HelloTooLarge {
        /// Length the server announced.
        len: u32,
    },
    /// Server hello could not be parsed as JSON.
    #[error("malformed server hello: {0}")]
    MalformedHello(#[source] serde_json::Error),
    /// Agent status could not be parsed as JSON.
    #[error("malformed agent status: {0}")]
    MalformedStatus(#[source] serde_json::Error),
    /// Agent rejected the handshake (returned a [`ServerHello::Error`]).
    #[error("agent rejected handshake: {} ({:?})", _0.message, _0.code)]
    Rejected(ServerError),
}

/// Connect to the local API and complete the handshake for `endpoint`.
async fn connect(socket_path: &Path, endpoint: &str) -> Result<UnixStream, LocalConnectError> {
    let mut stream = UnixStream::connect(socket_path).await?;
    let hello = ClientHello {
        version: VERSION,
        endpoint: endpoint.into(),
        options: None,
    };
    write_hello(&mut stream, &hello).await?;
    let body = read_message(&mut stream).await?;
    match serde_json::from_slice(&body).map_err(LocalConnectError::MalformedHello)? {
        ServerHello::Ok(_) => Ok(stream),
        ServerHello::Error(error) => Err(LocalConnectError::Rejected(error)),
    }
}

async fn write_hello(stream: &mut UnixStream, hello: &ClientHello) -> io::Result<()> {
    let body = serde_json::to_vec(hello).expect("ClientHello serialization is infallible");
    stream.write_all(&MAGIC).await?;
    stream.write_all(&(body.len() as u32).to_be_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

/// Read the JSON payload of one framed message.
async fn read_message(stream: &mut UnixStream) -> Result<Vec<u8>, LocalConnectError> {
    let mut magic = [0u8; 4];
    stream.read_exact(&mut magic).await?;
    if magic != MAGIC {
        return Err(LocalConnectError::MagicMismatch {
            expected: MAGIC,
            actual: magic,
        });
    }
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_HANDSHAKE_LEN {
        return Err(LocalConnectError::HelloTooLarge { len });
    }
    let mut body = vec![0u8; len as usize];
    stream.read_exact(&mut body).await?;
    Ok(body)
}
