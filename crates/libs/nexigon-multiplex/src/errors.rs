//! Failures reported by the connection driver and individual channels.

use thiserror::Error;

use crate::ConnectionTransport;
use crate::frames::FrameChannelReject;
use crate::transport::TransportError;

/// Error opening a channel.
#[derive(Debug, Clone, Error)]
pub enum OpenError {
    /// The connection has been closed.
    #[error("the connection has been closed")]
    Closed,
    /// A configured connection resource limit has been reached.
    #[error("a connection resource limit has been reached")]
    LimitReached,
    /// The request has been rejected.
    #[error("the request to open a channel has been rejected")]
    Rejected(Rejection),
}

/// Channel rejection.
#[derive(Debug, Clone)]
pub struct Rejection {
    /// Frame containing the rejection.
    pub(crate) frame: FrameChannelReject,
}

impl Rejection {
    /// Reason why the channel has been rejected.
    pub fn reason(&self) -> &[u8] {
        self.frame.reason()
    }
}

/// Connection error.
#[derive(Debug, Error)]
pub enum ConnectionError<T: ConnectionTransport> {
    /// Error on the transport layer.
    #[error(transparent)]
    TransportError(#[from] TransportError<T::RecvError, T::SendError>),
    /// Protocol violation.
    #[error(transparent)]
    ProtocolViolation(#[from] ProtocolViolation),
    /// A configured connection resource limit has been exceeded.
    #[error(transparent)]
    ResourceLimitExceeded(#[from] ResourceLimitExceeded),
    /// A connection handshake or liveness deadline was exceeded.
    #[error(transparent)]
    DeadlineExceeded(#[from] DeadlineExceeded),
}

/// Protocol violation.
#[derive(Debug, Error)]
#[error("protocol violation: {0}")]
pub struct ProtocolViolation(pub(crate) &'static str);

/// A configured connection resource limit has been exceeded.
#[derive(Debug, Error)]
#[error("connection resource limit exceeded: {0}")]
pub struct ResourceLimitExceeded(pub(crate) &'static str);

/// A connection handshake or liveness deadline was exceeded.
#[derive(Debug, Error)]
#[error("connection deadline exceeded: {0}")]
pub struct DeadlineExceeded(pub(crate) &'static str);
/// Error sending a chunk over a channel.
#[derive(Debug)]
pub enum ChannelSendError {
    /// Chunk is too large.
    ChunkTooLarge,
    /// Channel has been closed.
    Closed,
}
