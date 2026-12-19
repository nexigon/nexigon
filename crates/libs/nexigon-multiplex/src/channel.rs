//! Channel I/O, credit accounting and the connection driver's side of each channel.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic;
use std::sync::atomic::AtomicU64;
use std::task;
use std::task::Poll;
use std::task::Waker;
use std::time::Instant;

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use futures::AsyncRead;
use futures::AsyncWrite;
use futures::Stream;
use futures::ready;
use parking_lot::Mutex;
use pin_project::pin_project;
use tracing::Level;
use tracing::debug;
use tracing::error;
use tracing::trace;

use crate::ChannelId;
use crate::ChannelSendError;
use crate::ConnectionLimits;
use crate::ConnectionRef;
use crate::ProtocolViolation;
use crate::connection::QueueFrameFailure;
use crate::frames::Frame;
use crate::frames::FrameChannelAdjust;
use crate::frames::FrameChannelClose;
use crate::frames::FrameChannelClosed;
use crate::frames::FrameChannelData;
use crate::limits::CHANNEL_INITIAL_BYTE_CREDIT;
use crate::limits::CHANNEL_INITIAL_FRAME_CREDIT;

/// Channel statistics.
#[derive(Debug, Default)]
pub struct ChannelStatistics {
    /// Number of bytes sent over the channel.
    bytes_sent: AtomicU64,
    /// Number of bytes received over the channel.
    bytes_received: AtomicU64,
}

impl ChannelStatistics {
    /// Estimate the number of bytes sent over the channel.
    pub fn estimate_bytes_sent(&self) -> u64 {
        self.bytes_sent.load(atomic::Ordering::Relaxed)
    }

    /// Estimate the number of bytes received over the channel.
    pub fn estimate_bytes_received(&self) -> u64 {
        self.bytes_received.load(atomic::Ordering::Relaxed)
    }
}

/// Receive credit granted to the peer but not yet used, including data still in flight.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReceiveCredits {
    frames: u32,
    bytes: u32,
}

impl ReceiveCredits {
    pub(crate) const INITIAL: Self = Self {
        frames: CHANNEL_INITIAL_FRAME_CREDIT,
        bytes: CHANNEL_INITIAL_BYTE_CREDIT,
    };

    /// Charge a whole frame or leave both budgets unchanged.
    pub(crate) fn consume(&mut self, payload_bytes: u32) -> Result<(), ProtocolViolation> {
        if self.frames == 0 {
            return Err(ProtocolViolation("no frame credit remaining"));
        }
        if self.bytes < payload_bytes {
            return Err(ProtocolViolation("not enough byte credit"));
        }
        self.frames -= 1;
        self.bytes -= payload_bytes;
        Ok(())
    }
}

/// Channel handle to be stored in the connection.
#[derive(Debug)]
pub(crate) struct ChannelHandle {
    /// Shared sender state.
    sender_shared: Arc<Mutex<SenderShared>>,
    /// Shared receiver state.
    receiver_shared: Arc<Mutex<ReceiverShared>>,
    /// Shared channel statistics.
    statistics: Arc<ChannelStatistics>,
}

impl ChannelHandle {
    /// Wake writers when the peer stops accepting data.
    pub(crate) fn close_sender(&self) {
        let mut shared = self.sender_shared.lock();
        shared.closed = true;
        if let Some(waker) = shared.waker.take() {
            waker.wake();
        }
    }

    /// Wake readers so they can drain buffered data and observe EOF.
    pub(crate) fn close_receiver(&self) {
        let mut shared = self.receiver_shared.lock();
        shared.closed = true;
        if let Some(waker) = shared.waker.take() {
            waker.wake();
        }
    }

    /// Return outstanding credits once both local halves are gone.
    pub(crate) fn remaining_credits_if_dropped(&self) -> Option<ReceiveCredits> {
        if !self.sender_shared.lock().dropped {
            return None;
        }
        let receiver = self.receiver_shared.lock();
        receiver.dropped.then_some(receiver.remaining)
    }

    /// Account for in-flight frames even after the local receiver has closed.
    pub(crate) fn receive(
        &self,
        frame: FrameChannelData,
        payload_credit: u32,
    ) -> Result<(), ProtocolViolation> {
        let local_id = frame.receiver_id();
        let payload_len = frame.payload().len();
        let mut shared = self.receiver_shared.lock();
        if let Err(violation) = shared.remaining.consume(payload_credit) {
            error!(
                channel.local_id = local_id.0,
                remaining = ?shared.remaining,
                payload_len,
                %violation,
                "channel data exceeds receive credits"
            );
            return Err(violation);
        }
        if shared.closed {
            trace!(
                channel.local_id = local_id.0,
                remaining_frame_credit = shared.remaining.frames,
                remaining_byte_credit = shared.remaining.bytes,
                "discarding in-flight data for closed receiver"
            );
            return Ok(());
        }
        trace!(
            channel.local_id = local_id.0,
            remaining_frame_credit = shared.remaining.frames,
            remaining_byte_credit = shared.remaining.bytes,
            buffer_len = shared.buffer.len(),
            has_waker = shared.waker.is_some(),
            "buffering data frame"
        );
        shared.buffer.push_back(frame);
        self.statistics
            .bytes_received
            .fetch_add(payload_len as u64, atomic::Ordering::Relaxed);
        if let Some(waker) = shared.waker.take() {
            trace!(channel.local_id = local_id.0, "waking receiver");
            waker.wake();
        }
        Ok(())
    }

    /// Check both additions before modifying either send credit.
    pub(crate) fn adjust_send_credits(
        &self,
        frame: FrameChannelAdjust,
    ) -> Result<(), ProtocolViolation> {
        let local_id = frame.receiver_id();
        let add_frame_credit = frame.frame_credit();
        let add_byte_credit = frame.byte_credit();
        let mut shared = self.sender_shared.lock();
        trace!(
            channel.local_id = local_id.0,
            add_frame_credit,
            add_byte_credit,
            before_frame_credit = shared.remaining_frame_credit,
            before_byte_credit = shared.remaining_byte_credit,
            has_waker = shared.waker.is_some(),
            "adjusting sender credits"
        );
        let Some(remaining_frame_credit) =
            shared.remaining_frame_credit.checked_add(add_frame_credit)
        else {
            error!(
                channel.local_id = local_id.0,
                "protocol violation: frame credit overflow"
            );
            return Err(ProtocolViolation("frame credit overflow"));
        };
        let Some(remaining_byte_credit) = shared.remaining_byte_credit.checked_add(add_byte_credit)
        else {
            error!(
                channel.local_id = local_id.0,
                "protocol violation: byte credit overflow"
            );
            return Err(ProtocolViolation("byte credit overflow"));
        };
        shared.remaining_frame_credit = remaining_frame_credit;
        shared.remaining_byte_credit = remaining_byte_credit;
        let duration = shared.last_credit_update.elapsed().as_secs_f64();
        let used_byte_credit = shared.used_byte_credit;
        shared
            .bandwidth_bytes
            .update((used_byte_credit as f64) / duration);
        let used_frame_credit = shared.used_frame_credit;
        shared
            .bandwidth_frames
            .update((used_frame_credit as f64) / duration);
        shared.used_byte_credit = 0;
        shared.used_frame_credit = 0;
        shared.last_credit_update = Instant::now();
        if let Some(waker) = shared.waker.take() {
            trace!(
                channel.local_id = local_id.0,
                "waking sender after credit adjust"
            );
            waker.wake();
        }
        Ok(())
    }
}

/// Bi-directional channel.
#[derive(Debug)]
#[pin_project]
pub struct Channel {
    /// Sender.
    #[pin]
    sender: Sender,
    /// Receiver.
    #[pin]
    receiver: Receiver,
    /// Channel statistics.
    statistics: Arc<ChannelStatistics>,
}

impl Channel {
    /// Create a new channel on the given connection with the given ids.
    pub(crate) fn new(
        local_id: ChannelId,
        remote_id: ChannelId,
        initial_frame_credit: u32,
        initial_byte_credit: u32,
        limits: ConnectionLimits,
        connection: ConnectionRef,
    ) -> (Self, ChannelHandle) {
        let statistics = Arc::new(ChannelStatistics::default());
        let channel = Self {
            sender: Sender {
                shared: Arc::new(Mutex::new(SenderShared::new(
                    initial_frame_credit,
                    initial_byte_credit,
                ))),
                remote_id,
                connection: connection.clone(),
                pending: None,
                statistics: statistics.clone(),
                closed_sent: false,
                max_chunk_size: limits.max_channel_payload_size(),
            },
            receiver: Receiver {
                shared: Arc::new(Mutex::new(ReceiverShared::new(
                    limits.max_receive_frame_credit,
                    limits.max_receive_byte_credit,
                ))),
                remote_id,
                local_id,
                connection,
                pending: None,
                offset: 0,
            },
            statistics: statistics.clone(),
        };
        let handle = ChannelHandle {
            receiver_shared: channel.receiver.shared.clone(),
            sender_shared: channel.sender.shared.clone(),
            statistics,
        };
        (channel, handle)
    }

    /// Merge the sender and receiver into a single channel.
    ///
    /// # Panics
    ///
    /// Panics in case the sender and receiver do not belong to the same channel.
    pub fn merge(sender: Sender, receiver: Receiver) -> Self {
        assert!(
            sender.connection.same_connection(&receiver.connection),
            "sender and receiver belong to different connections"
        );
        assert!(
            sender.remote_id == receiver.remote_id,
            "sender and receiver belong to different channels"
        );
        Self {
            statistics: sender.statistics.clone(),
            sender,
            receiver,
        }
    }

    /// Split the channel into sender and receiver.
    pub fn split(self) -> (Sender, Receiver) {
        (self.sender, self.receiver)
    }

    /// Split the channel into a mutable sender and a mutable receiver.
    pub fn split_mut(&mut self) -> (&mut Sender, &mut Receiver) {
        (&mut self.sender, &mut self.receiver)
    }

    /// Obtain the channel statistics.
    pub fn statistics(&self) -> Arc<ChannelStatistics> {
        self.statistics.clone()
    }
}

impl AsyncWrite for Channel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.project().sender.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        self.project().sender.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        self.project().sender.poll_close(cx)
    }
}

impl tokio::io::AsyncWrite for Channel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        AsyncWrite::poll_write(self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_flush(self, cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_close(self, cx)
    }
}

impl AsyncRead for Channel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.project().receiver.poll_read(cx, buf)
    }
}

impl tokio::io::AsyncRead for Channel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        tokio::io::AsyncRead::poll_read(self.project().receiver, cx, buf)
    }
}

/// Factor used to smoothing the bandwidth computations.
const BANDWIDTH_SMOOTHENING_FACTOR: f64 = 0.5;

/// Auxiliary macro for polling fallible futures.
macro_rules! try_ready {
    ($value:expr) => {
        match $value {
            Poll::Ready(Ok(value)) => value,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        }
    };
}

/// Chunk of received or to be send over a channel.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// Underlying data frame.
    frame: FrameChannelData<Bytes>,
}

impl Chunk {
    /// Construct a new chunk with the given capacity.
    fn with_capacity(capacity: usize) -> Self {
        let mut bytes =
            BytesMut::with_capacity(FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE + capacity);
        bytes.put_u8(FrameChannelData::<Vec<u8>>::FRAME_TAG);
        bytes.extend(ChannelId::NULL.to_bytes());
        Self {
            frame: FrameChannelData::from_raw_bytes(bytes.freeze()),
        }
    }

    /// Extend the chunk with the given bytes.
    fn extend(&mut self, bytes: &[u8]) {
        let mut frame_bytes = BytesMut::from(std::mem::take(&mut self.frame.bytes));
        frame_bytes.extend(bytes);
        self.frame.bytes = frame_bytes.freeze();
    }

    /// Extract the chunk data as [`Bytes`].
    ///
    /// This is typically a `O(1)` operation.
    pub fn to_bytes(&self) -> Bytes {
        self.frame
            .bytes
            .clone()
            .split_off(FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE)
    }
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        self.frame.payload()
    }
}

impl From<Chunk> for Bytes {
    fn from(value: Chunk) -> Self {
        value.to_bytes()
    }
}

/// Shared state of the sending end of a channel.
#[derive(Debug)]
struct SenderShared {
    /// Indicates whether the channel is closed for sending.
    closed: bool,
    /// Whether the local sender has been dropped.
    dropped: bool,
    /// Optional waker to wake up the sender when something changed.
    waker: Option<Waker>,
    /// Remaining frame credit.
    remaining_frame_credit: u32,
    /// Remaining byte credit.
    remaining_byte_credit: u32,
    /// Time of last credit update.
    last_credit_update: Instant,
    /// Used frame credit since last credit update.
    used_frame_credit: u32,
    /// Used byte credit since last credit update.
    used_byte_credit: u32,
    /// Estimation of the used bandwidth in bytes per second.
    bandwidth_bytes: Ema,
    /// Estimation of the used bandwidth in frames per second.
    bandwidth_frames: Ema,
}

impl SenderShared {
    /// Create a new shared sender state.
    fn new(initial_frame_credit: u32, initial_byte_credit: u32) -> Self {
        Self {
            closed: false,
            dropped: false,
            waker: None,
            remaining_frame_credit: initial_frame_credit,
            remaining_byte_credit: initial_byte_credit,
            last_credit_update: Instant::now(),
            used_frame_credit: 0,
            used_byte_credit: 0,
            bandwidth_bytes: Ema::new(BANDWIDTH_SMOOTHENING_FACTOR),
            bandwidth_frames: Ema::new(BANDWIDTH_SMOOTHENING_FACTOR),
        }
    }
}

/// Sending end of a channel.
///
/// Implements [`AsyncWrite`] to send data over the channel.
#[derive(Debug)]
pub struct Sender {
    /// Remote id of the channel.
    remote_id: ChannelId,
    /// Shared sender state.
    shared: Arc<Mutex<SenderShared>>,
    /// Connection.
    connection: ConnectionRef,
    /// Pending chunk.
    pending: Option<Chunk>,
    /// Channel statistics.
    statistics: Arc<ChannelStatistics>,
    /// Whether `ChannelClosed` has already been sent (via explicit close).
    closed_sent: bool,
    /// Maximum payload emitted in one channel data frame.
    max_chunk_size: usize,
}

impl Sender {
    /// Estimated currently used bandwidth in bytes per second.
    pub fn used_bandwidth_bytes(&self) -> f64 {
        self.shared
            .lock()
            .bandwidth_bytes
            .value()
            .unwrap_or_default()
    }

    /// Estimated currently used bandwidth in frames per second.
    pub fn used_bandwidth_frames(&self) -> f64 {
        self.shared
            .lock()
            .bandwidth_frames
            .value()
            .unwrap_or_default()
    }

    /// Send the current chunk, if any.
    fn poll_send_chunk(&mut self, cx: &mut task::Context) -> Poll<Result<(), ChannelSendError>> {
        let mut shared = self.shared.lock();
        if shared.closed || self.connection.is_closing() {
            shared.closed = true;
            trace!(
                channel.remote_id = self.remote_id.0,
                "poll_send_chunk: channel closed"
            );
            return Poll::Ready(Err(ChannelSendError::Closed));
        }
        let Some(chunk) = &self.pending else {
            return Poll::Ready(Ok(()));
        };
        let byte_credit = chunk.frame.payload().len() as u32;
        assert!(shared.remaining_byte_credit >= byte_credit);
        if shared.remaining_frame_credit > 0 {
            let mut frame = self.pending.take().unwrap().frame;
            frame.set_receiver_id(self.remote_id);
            let payload_len = frame.payload().len() as u64;
            match self.connection.send_data_frame(frame.into(), cx.waker()) {
                Ok(()) => {
                    shared.remaining_frame_credit -= 1;
                    shared.remaining_byte_credit -= byte_credit;
                    shared.used_frame_credit += 1;
                    shared.used_byte_credit += byte_credit;
                    trace!(
                        channel.remote_id = self.remote_id.0,
                        payload_len = byte_credit,
                        remaining_frame_credit = shared.remaining_frame_credit,
                        remaining_byte_credit = shared.remaining_byte_credit,
                        "poll_send_chunk: sending chunk"
                    );
                    self.statistics
                        .bytes_sent
                        .fetch_add(payload_len, atomic::Ordering::Relaxed);
                    Poll::Ready(Ok(()))
                }
                Err((QueueFrameFailure::Full, Frame::ChannelData(frame))) => {
                    self.pending = Some(Chunk { frame });
                    trace!(
                        channel.remote_id = self.remote_id.0,
                        "poll_send_chunk: outgoing queue full"
                    );
                    Poll::Pending
                }
                Err((QueueFrameFailure::Full, _)) => unreachable!("queued channel data frame"),
                Err((QueueFrameFailure::TooLarge, _)) => {
                    self.connection.mark_overloaded();
                    shared.closed = true;
                    Poll::Ready(Err(ChannelSendError::ChunkTooLarge))
                }
                Err((QueueFrameFailure::Closed, _)) => {
                    shared.closed = true;
                    Poll::Ready(Err(ChannelSendError::Closed))
                }
            }
        } else {
            trace!(
                channel.remote_id = self.remote_id.0,
                pending_bytes = byte_credit,
                remaining_byte_credit = shared.remaining_byte_credit,
                "poll_send_chunk: no frame credit, pending"
            );
            shared.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

impl AsyncWrite for Sender {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        try_ready!(AsyncWrite::poll_flush(self.as_mut(), cx));
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut shared = self.shared.lock();
        if shared.remaining_byte_credit == 0 {
            trace!(
                channel.remote_id = self.remote_id.0,
                remaining_byte_credit = shared.remaining_byte_credit,
                buf_len = buf.len(),
                "poll_write: insufficient byte credit, pending"
            );
            shared.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let chunk_size = (shared.remaining_byte_credit as usize)
            .min(buf.len())
            .min(self.max_chunk_size);
        trace!(
            channel.remote_id = self.remote_id.0,
            buf_len = buf.len(),
            chunk_size,
            remaining_byte_credit = shared.remaining_byte_credit,
            remaining_frame_credit = shared.remaining_frame_credit,
            "poll_write: creating chunk"
        );
        let mut chunk = Chunk::with_capacity(chunk_size);
        chunk.extend(&buf[..chunk_size]);
        drop(shared);
        self.pending = Some(chunk);
        Poll::Ready(Ok(chunk_size))
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match ready!(self.poll_send_chunk(cx)) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(_) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection has been closed",
            ))),
        }
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.closed_sent {
            return Poll::Ready(Ok(()));
        }
        try_ready!(self.as_mut().poll_flush(cx));
        self.closed_sent = true;
        if !self
            .connection
            .send_frame(FrameChannelClosed::new(self.remote_id, b"").into())
        {
            self.shared.lock().closed = true;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection has been closed",
            )));
        }
        self.shared.lock().closed = true;
        Poll::Ready(Ok(()))
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        {
            let mut shared = self.shared.lock();
            shared.closed = true;
            shared.dropped = true;
        }
        if !self.closed_sent && !self.connection.is_closing() {
            debug!(
                channel.remote_id = self.remote_id.0,
                "dropping sender, sending ChannelClosed"
            );
            self.connection
                .send_frame(FrameChannelClosed::new(self.remote_id, b"").into());
        }
        self.connection.wake_driver();
    }
}

impl tokio::io::AsyncWrite for Sender {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        AsyncWrite::poll_write(self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_flush(self, cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        AsyncWrite::poll_close(self, cx)
    }
}

/// Shared state of the receiving end of a channel.
#[derive(Debug)]
struct ReceiverShared {
    /// Buffered frames.
    buffer: VecDeque<FrameChannelData>,
    /// Indicates whether the channel is closed for receiving.
    closed: bool,
    /// Whether the local receiver has been dropped.
    dropped: bool,
    /// Optional waker to wake up the receiver when something changed.
    waker: Option<Waker>,
    /// Maximum frame credit.
    max_frame_credit: u32,
    /// Maximum byte credit.
    max_byte_credit: u32,
    /// Configured ceiling for maximum frame credit.
    max_frame_credit_limit: u32,
    /// Configured ceiling for maximum byte credit.
    max_byte_credit_limit: u32,
    /// Credits the peer can still spend.
    remaining: ReceiveCredits,
    /// Consumed frame credit not yet returned to the sender.
    pending_frame_credit: u32,
    /// Consumed byte credit not yet returned to the sender.
    pending_byte_credit: u32,
    /// Last time a credit update was sent.
    last_credit_update: Instant,
    /// Estimation of the used bandwidth in bytes per second.
    bandwidth_bytes: Ema,
    /// Estimation of the used bandwidth in frames per second.
    bandwidth_frames: Ema,
}

impl ReceiverShared {
    /// Create a new receiver shared state.
    pub fn new(max_frame_credit_limit: u32, max_byte_credit_limit: u32) -> Self {
        Self {
            buffer: VecDeque::new(),
            closed: false,
            dropped: false,
            waker: None,
            max_frame_credit: CHANNEL_INITIAL_FRAME_CREDIT,
            max_byte_credit: CHANNEL_INITIAL_BYTE_CREDIT,
            max_frame_credit_limit,
            max_byte_credit_limit,
            remaining: ReceiveCredits::INITIAL,
            pending_frame_credit: 0,
            pending_byte_credit: 0,
            last_credit_update: Instant::now(),
            bandwidth_bytes: Ema::new(BANDWIDTH_SMOOTHENING_FACTOR),
            bandwidth_frames: Ema::new(BANDWIDTH_SMOOTHENING_FACTOR),
        }
    }
}

/// Receiving end of a channel.
///
/// Implements [`AsyncRead`] to read data from the channel.
#[derive(Debug)]
pub struct Receiver {
    /// Local id of the channel.
    local_id: ChannelId,
    /// Remote id of the channel.
    remote_id: ChannelId,
    /// Shared receiver state.
    shared: Arc<Mutex<ReceiverShared>>,
    /// Connection.
    connection: ConnectionRef,
    /// Pending chunk.
    pending: Option<Bytes>,
    /// Offset into the pending chunk.
    offset: usize,
}

impl Receiver {
    /// Estimated currently used bandwidth in bytes per second.
    pub fn used_bandwidth_bytes(&self) -> f64 {
        self.shared
            .lock()
            .bandwidth_bytes
            .value()
            .unwrap_or_default()
    }

    /// Estimated currently used bandwidth in frames per second.
    pub fn bandwidth_frames(&self) -> f64 {
        self.shared
            .lock()
            .bandwidth_frames
            .value()
            .unwrap_or_default()
    }

    /// Poll the next chunk.
    fn poll_next_chunk(&mut self, cx: &mut task::Context) -> Poll<Option<Chunk>> {
        let mut shared = self.shared.lock();
        // Important: check the buffer BEFORE checking closed, so that any data
        // received before the close frame is still delivered to the reader.
        if let Some(frame) = shared.buffer.pop_front() {
            let payload_len = u32::try_from(frame.payload().len())
                .expect("accepted channel data fits into a u32");
            shared.pending_frame_credit += 1;
            shared.pending_byte_credit += payload_len;
            trace!(
                channel.local_id = self.local_id.0,
                payload_len,
                remaining_frame_credit = shared.remaining.frames,
                remaining_byte_credit = shared.remaining.bytes,
                pending_frame_credit = shared.pending_frame_credit,
                pending_byte_credit = shared.pending_byte_credit,
                max_frame_credit = shared.max_frame_credit,
                max_byte_credit = shared.max_byte_credit,
                buffer_remaining = shared.buffer.len(),
                "poll_next_chunk: consumed frame"
            );
            let frame_credit_low = shared.remaining.frames < shared.max_frame_credit / 2;
            let byte_credit_low = shared.remaining.bytes < shared.max_byte_credit / 2;
            let grow_window = self
                .connection
                .estimate_round_trip_time()
                .is_some_and(|rtt| shared.last_credit_update.elapsed() < 2 * rtt);
            let old_max_frame_credit = shared.max_frame_credit;
            let old_max_byte_credit = shared.max_byte_credit;
            if frame_credit_low && grow_window {
                shared.max_frame_credit = shared
                    .max_frame_credit
                    .saturating_mul(2)
                    .min(shared.max_frame_credit_limit);
                trace!(
                    channel.local_id = self.local_id.0,
                    old_max = old_max_frame_credit,
                    new_max = shared.max_frame_credit,
                    "scaling up max frame credit"
                );
            }
            if byte_credit_low && grow_window {
                shared.max_byte_credit = shared
                    .max_byte_credit
                    .saturating_mul(2)
                    .min(shared.max_byte_credit_limit);
                trace!(
                    channel.local_id = self.local_id.0,
                    old_max = old_max_byte_credit,
                    new_max = shared.max_byte_credit,
                    "scaling up max byte credit"
                );
            }
            let window_grew = shared.max_frame_credit != old_max_frame_credit
                || shared.max_byte_credit != old_max_byte_credit;
            let update_frame_credit =
                frame_credit_low && shared.pending_frame_credit >= shared.max_frame_credit / 2;
            let update_byte_credit =
                byte_credit_low && shared.pending_byte_credit >= shared.max_byte_credit / 2;
            let update_credit = window_grew || update_frame_credit || update_byte_credit;
            if update_credit {
                let consumed_frame_credit = shared.pending_frame_credit;
                let consumed_byte_credit = shared.pending_byte_credit;
                let add_frame_credit =
                    consumed_frame_credit + (shared.max_frame_credit - old_max_frame_credit);
                let add_byte_credit =
                    consumed_byte_credit + (shared.max_byte_credit - old_max_byte_credit);
                trace!(
                    channel.local_id = self.local_id.0,
                    add_frame_credit, add_byte_credit, "sending credit adjustment"
                );
                if self.connection.send_frame(
                    FrameChannelAdjust::new(self.remote_id, add_frame_credit, add_byte_credit)
                        .into(),
                ) {
                    let duration = shared.last_credit_update.elapsed().as_secs_f64();
                    if duration > 0.0 {
                        shared
                            .bandwidth_bytes
                            .update((consumed_byte_credit as f64) / duration);
                        shared
                            .bandwidth_frames
                            .update((consumed_frame_credit as f64) / duration);
                    }
                    shared.last_credit_update = Instant::now();
                    shared.remaining.frames += add_frame_credit;
                    shared.remaining.bytes += add_byte_credit;
                    shared.pending_frame_credit = 0;
                    shared.pending_byte_credit = 0;
                    debug_assert!(shared.remaining.frames <= shared.max_frame_credit);
                    debug_assert!(shared.remaining.bytes <= shared.max_byte_credit);
                }
            }
            return Poll::Ready(Some(Chunk { frame }));
        }
        if shared.closed {
            trace!(
                channel.local_id = self.local_id.0,
                "poll_next_chunk: channel closed, buffer empty"
            );
            return Poll::Ready(None);
        }
        trace!(
            channel.local_id = self.local_id.0,
            "poll_next_chunk: buffer empty, pending"
        );
        shared.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        {
            let mut shared = self.shared.lock();
            shared.closed = true;
            shared.dropped = true;
            shared.buffer.clear();
            shared.waker = None;
        }
        if self.connection.is_closing() {
            return;
        }
        debug!(
            channel.local_id = self.local_id.0,
            channel.remote_id = self.remote_id.0,
            "dropping receiver, sending ChannelClose"
        );
        self.connection
            .send_frame(FrameChannelClose::new(self.remote_id, b"").into());
        self.connection.wake_driver();
    }
}

impl AsyncRead for Receiver {
    #[tracing::instrument(level = Level::TRACE, skip_all, fields(channel.local_id = self.local_id.0))]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        trace!("poll_read");
        loop {
            if let Some(pending) = &self.pending {
                let bytes = (pending.len() - self.offset).min(buf.len());
                buf[..bytes].copy_from_slice(&pending[self.offset..self.offset + bytes]);
                let pending_len = pending.len();
                self.offset += bytes;
                if self.offset >= pending_len {
                    self.pending = None;
                }
                trace!("returning {bytes} bytes");
                return Poll::Ready(Ok(bytes));
            }
            match self.as_mut().poll_next(cx) {
                Poll::Ready(Some(chunk)) => {
                    trace!("new chunk available");
                    self.pending = Some(chunk.frame.bytes);
                    self.offset = FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE;
                }
                Poll::Ready(None) => {
                    trace!("channel closed");
                    return Poll::Ready(Ok(0));
                }
                Poll::Pending => {
                    trace!("waiting for new chunk");
                    return Poll::Pending;
                }
            }
        }
    }
}

impl tokio::io::AsyncRead for Receiver {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if let Some(pending) = &self.pending {
                let bytes = (pending.len() - self.offset).min(buf.remaining());
                buf.put_slice(&pending[self.offset..self.offset + bytes]);
                let pending_len = pending.len();
                self.offset += bytes;
                if self.offset >= pending_len {
                    self.pending = None;
                }
                return Poll::Ready(Ok(()));
            }
            match self.as_mut().poll_next(cx) {
                Poll::Ready(Some(chunk)) => {
                    trace!("new chunk available");
                    self.pending = Some(chunk.frame.bytes);
                    self.offset = FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE;
                }
                Poll::Ready(None) => {
                    trace!("channel closed");
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => {
                    trace!("waiting for new chunk");
                    return Poll::Pending;
                }
            }
        }
    }
}

impl Stream for Receiver {
    type Item = Chunk;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut task::Context) -> Poll<Option<Self::Item>> {
        self.poll_next_chunk(cx)
    }
}

/// Exponential moving average of the observed transfer rate.
#[derive(Debug)]
pub struct Ema {
    /// Current value.
    value: Option<f64>,
    /// Smoothening factor.
    factor: f64,
}

impl Ema {
    /// Create a new exponential moving average filter.
    pub fn new(factor: f64) -> Self {
        Self {
            value: None,
            factor,
        }
    }

    /// Obtain the current value.
    pub fn value(&self) -> Option<f64> {
        self.value
    }

    /// Update the filter with the given value.
    pub fn update(&mut self, value: f64) {
        match self.value {
            Some(last_value) => {
                self.value = Some(value * self.factor + last_value * (1.0 - self.factor));
            }
            None => {
                self.value = Some(value);
            }
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::Channel;

    impl Channel {
        pub(crate) fn send_credits(&self) -> (u32, u32) {
            let tx = self.sender.shared.lock();
            (tx.remaining_frame_credit, tx.remaining_byte_credit)
        }

        pub(crate) fn receive_window(&self) -> (u32, u32) {
            let rx = self.receiver.shared.lock();
            (rx.max_frame_credit, rx.max_byte_credit)
        }

        /// Set equal frame and byte limits to exercise growth near integer bounds.
        pub(crate) fn set_receive_window(&self, limit: u32, remaining: u32) {
            let mut rx = self.receiver.shared.lock();
            rx.max_frame_credit = limit;
            rx.max_byte_credit = limit;
            rx.remaining.frames = remaining;
            rx.remaining.bytes = remaining;
        }
    }
}
