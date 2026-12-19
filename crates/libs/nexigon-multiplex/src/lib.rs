//! Multiplex bidirectional [`Channel`]s over a single transport.
//!
//! Poll [`Connection`] as a stream to move frames and receive [`ConnectionEvent`]s.
//! Use [`Connection::make_ref`] to get a [`ConnectionRef`] that opens channels while
//! the connection runs. Accept or reject each incoming [`ChannelRequest`].
//!
//! A channel supports both Tokio and futures byte I/O. Use [`Channel::split`] to
//! operate its [`Sender`] and [`Receiver`] independently. The receiver can also
//! yield complete [`Chunk`]s. Each channel has separate frame and byte credits,
//! inspired by [SSH channels](https://datatracker.ietf.org/doc/html/rfc4254).
//! The sender needs both kinds of credit to send a frame. The receiver
//! replenishes them as it consumes data. If a reader falls behind, its sender
//! waits for credit while other channels can continue transferring data.
//! [`ConnectionLimits`] bounds the resources shared by all channels, including
//! those used for port forwarding and remote terminals.
//!
//! The [`ConnectionTransport`] delivers one binary frame at a time. A WebSocket
//! carries each frame as a binary message. Tests can use [`transport::InMemory`].
//!
//! # Handling a rejected channel request
//!
//! Both ends need a running connection driver while `open` waits for a reply.
//! Here the peer rejects an unknown endpoint. The caller can inspect the reason
//! and try another endpoint on the same connection.
//!
//! ```
//! use futures::StreamExt;
//! use nexigon_multiplex::{Connection, ConnectionEvent, OpenError, transport::InMemory};
//! use tokio::task::JoinSet;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let (local, remote) = InMemory::new();
//! let client = Connection::new(local);
//! let mut handle = client.make_ref();
//! let mut drivers = JoinSet::new();
//! for mut connection in [client, Connection::new(remote)] {
//!     drivers.spawn(async move {
//!         while let Some(event) = connection.next().await {
//!             match event.expect("in-memory connection failed") {
//!                 ConnectionEvent::Connected => {}
//!                 ConnectionEvent::Closed => break,
//!                 ConnectionEvent::RequestChannel(request) => {
//!                     request.reject(b"unknown endpoint");
//!                 }
//!             }
//!         }
//!     });
//! }
//!
//! match handle.open(b"example").await {
//!     Err(OpenError::Rejected(rejection)) => assert_eq!(rejection.reason(), b"unknown endpoint"),
//!     other => panic!("unexpected open result: {other:?}"),
//! }
//! drivers.shutdown().await;
//! # }
//! ```

use bytes::Bytes;

use self::transport::Transport;

mod channel;
mod connection;
mod errors;
mod frames;
mod limits;
mod liveness;
pub mod transport;

pub use self::channel::Channel;
pub use self::channel::ChannelStatistics;
pub use self::channel::Chunk;
pub use self::channel::Ema;
pub use self::channel::Receiver;
pub use self::channel::Sender;
pub use self::connection::ChannelRequest;
pub use self::connection::Connection;
pub use self::connection::ConnectionEvent;
pub use self::connection::ConnectionRef;
pub use self::errors::ChannelSendError;
pub use self::errors::ConnectionError;
pub use self::errors::DeadlineExceeded;
pub use self::errors::OpenError;
pub use self::errors::ProtocolViolation;
pub use self::errors::Rejection;
pub use self::errors::ResourceLimitExceeded;
pub use self::limits::ConnectionLimits;

/// Channel id used to identify a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChannelId(u64);

impl ChannelId {
    /// Size of the channel id.
    const SIZE: usize = 8;

    /// NULL channel id.
    const NULL: Self = Self(0);

    /// Convert the provided bytes to a channel id.
    fn from_bytes(bytes: [u8; Self::SIZE]) -> Self {
        Self(u64::from_be_bytes(bytes))
    }

    /// Convert the channel ID to bytes.
    fn to_bytes(self) -> [u8; Self::SIZE] {
        self.0.to_be_bytes()
    }
}

/// Frame exchanged over a connection.
pub type EncodedFrame = Bytes;

/// Transport usable for connections.
pub trait ConnectionTransport: Transport<EncodedFrame, EncodedFrame> + Unpin {}

impl<T: Transport<EncodedFrame, EncodedFrame> + Unpin> ConnectionTransport for T {}
