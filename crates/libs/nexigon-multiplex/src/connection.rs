//! Drive the transport, route frames and manage pending, open and recently closed
//! channels.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::task;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use futures::channel::oneshot;
use futures::task::AtomicWaker;
use parking_lot::Mutex;
use parking_lot::RwLock;
use tracing::Level;
use tracing::debug;
use tracing::error;
use tracing::trace;
use tracing::warn;

use crate::Channel;
use crate::ChannelId;
use crate::ConnectionError;
use crate::ConnectionLimits;
use crate::ConnectionTransport;
use crate::DeadlineExceeded;
use crate::OpenError;
use crate::ProtocolViolation;
use crate::Rejection;
use crate::ResourceLimitExceeded;
use crate::channel::ChannelHandle;
use crate::channel::ReceiveCredits;
use crate::frames::Frame;
use crate::frames::FrameChannelAccept;
use crate::frames::FrameChannelClose;
use crate::frames::FrameChannelClosed;
use crate::frames::FrameChannelReject;
use crate::frames::FrameChannelRequest;
use crate::frames::FrameHello;
use crate::frames::FramePing;
use crate::frames::FramePong;
use crate::frames::PROTOCOL_MAGIC;
use crate::limits::CHANNEL_INITIAL_BYTE_CREDIT;
use crate::limits::CHANNEL_INITIAL_FRAME_CREDIT;
use crate::liveness::Liveness;
use crate::transport::TransportError;

/// A reference to a connection through which channels can be opened.
#[derive(Debug, Clone)]
pub struct ConnectionRef {
    /// Shared connection state.
    shared: Arc<ConnectionShared>,
}

impl ConnectionRef {
    /// Two halves may only be merged when they use the same connection.
    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Let the driver reclaim a dropped channel.
    pub(crate) fn wake_driver(&self) {
        self.shared.connection_waker.wake();
    }

    /// Terminate after exceeding a hard queue or frame limit.
    pub(crate) fn mark_overloaded(&self) {
        self.shared.mark_overloaded();
    }

    /// Check whether the connection is currently closing or has been closed.
    pub fn is_closing(&self) -> bool {
        self.shared.is_closing()
    }

    /// Terminate the connection locally.
    ///
    /// This is intentionally a local lifecycle operation rather than a new wire-level
    /// message. The connection task is woken, drops its transport, and closes every
    /// channel. Existing peers therefore observe the same transport closure they already
    /// understand, including peers built against older protocol implementations.
    pub fn terminate(&self) {
        if !self.shared.closed.swap(true, atomic::Ordering::AcqRel) {
            self.shared.clear_queues();
        }
        self.shared.connection_waker.wake();
    }

    /// Obtain the estimated round-trip time of the connection.
    pub fn estimate_round_trip_time(&self) -> Option<Duration> {
        *self.shared.smoothened_rtt.read()
    }

    /// Return peer metadata received in the Hello frame after the handshake.
    pub fn peer_info(&self) -> Option<Bytes> {
        self.shared.peer_info.read().clone()
    }

    /// Obtain an estimate on the number of frames sent over the connection.
    pub fn estimate_frames_sent(&self) -> u64 {
        self.shared.frames_sent.load(atomic::Ordering::Relaxed)
    }

    /// Obtain an estimate on the number of frames received over the connection.
    pub fn estimate_frames_received(&self) -> u64 {
        self.shared.frames_received.load(atomic::Ordering::Relaxed)
    }

    /// Send a frame over the connection.
    ///
    /// Returns `true` if the frame has been successfully queued for sending.
    pub(crate) fn send_frame(&self, frame: Frame) -> bool {
        trace!(frame = %frame, "queuing frame for sending");
        match self.shared.try_queue_frame(frame, None) {
            Ok(()) => true,
            Err((QueueFrameFailure::Closed, _)) => false,
            Err((QueueFrameFailure::Full | QueueFrameFailure::TooLarge, _)) => {
                warn!("failed to queue control frame: connection overloaded");
                self.shared.mark_overloaded();
                false
            }
        }
    }

    /// Queue a channel data frame, applying backpressure if the outgoing queue is full.
    pub(crate) fn send_data_frame(
        &self,
        frame: Frame,
        waker: &Waker,
    ) -> Result<(), (QueueFrameFailure, Frame)> {
        self.shared.try_queue_frame(frame, Some(waker))
    }

    /// Send a connection command.
    ///
    /// Returns `true` if the command has been successfully queued.
    fn send_cmd(&self, cmd: ConnectionCmd) -> bool {
        self.shared.queue_cmd(cmd)
    }

    /// Open a new channel over the connection.
    pub async fn open(&mut self, endpoint: &[u8]) -> Result<Channel, OpenError> {
        debug!(
            endpoint = ?std::str::from_utf8(endpoint).ok(),
            "requesting channel open"
        );
        // Channel id will be assigned by the connection when processing the command.
        if self.is_closing() {
            return Err(OpenError::Closed);
        }
        if endpoint.len() > self.shared.limits.max_control_payload_size {
            return Err(OpenError::LimitReached);
        }
        let request = FrameChannelRequest::new(
            ChannelId::NULL,
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
            endpoint,
        );
        let (result_tx, result_rx) = oneshot::channel();
        if !self.send_cmd(ConnectionCmd::OpenChannel { request, result_tx }) {
            return Err(OpenError::Closed);
        }
        let mut cancellation = OpenCancellationGuard {
            shared: self.shared.clone(),
            armed: true,
        };
        let result = match result_rx.await {
            Ok(result) => result,
            Err(_) => Err(OpenError::Closed),
        };
        cancellation.armed = false;
        match &result {
            Ok(_) => debug!("channel opened successfully"),
            Err(e) => debug!(%e, "channel open failed"),
        }
        result
    }
}

/// Wakes the connection task when an outbound-open future is dropped. The connection
/// can then observe the cancelled oneshot sender and release the pending reservation.
struct OpenCancellationGuard {
    shared: Arc<ConnectionShared>,
    armed: bool,
}

impl Drop for OpenCancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.shared.connection_waker.wake();
        }
    }
}

/// A connection over which multiple channels can be multiplexed.
///
/// **The connection must be polled for events to make any progress!**
#[derive(Debug)]
#[must_use]
pub struct Connection<T> {
    /// Underlying transport layer pinned in memory.
    transport: T,
    /// Indicates that no more frames will arrive over the transport layer.
    exhausted: bool,
    /// Connection has been closed.
    closed: bool,
    /// A valid hello frame has been received.
    hello_received: bool,
    /// Deadline for receiving the peer's initial Hello frame.
    handshake_deadline: Pin<Box<tokio::time::Sleep>>,
    /// Id of the next channel.
    next_channel_id: u64,
    /// Pending requests for opening channels.
    pending_requests: HashMap<ChannelId, oneshot::Sender<Result<Channel, OpenError>>>,
    /// Channels opened over the connection.
    channels: HashMap<ChannelId, ChannelHandle>,
    /// Recently closed channels and their remaining valid receive-credit budget.
    closed_channels: VecDeque<ClosedChannelTombstone>,
    /// Cancelled outbound opens awaiting a late accept or reject.
    cancelled_open_tombstones: VecDeque<ChannelId>,
    liveness: Liveness,
    /// Rate counter for peer ping frames.
    peer_ping_rate: RateCounter,
    /// Rate counter for peer channel requests.
    channel_request_rate: RateCounter,
    /// Rate counter for all peer control frames.
    control_frame_rate: RateCounter,
    /// Rate counter for frames received for unknown channels.
    unknown_channel_rate: RateCounter,
    /// Reference to this connection.
    this_ref: ConnectionRef,
}

/// Shared connection state.
#[derive(Debug)]
struct ConnectionShared {
    /// Whether the connection is closing or closed.
    closed: AtomicBool,
    /// Whether an internal queue has exceeded its configured capacity.
    overloaded: AtomicBool,
    /// Waker for the connection event loop.
    connection_waker: AtomicWaker,
    /// Frames and commands waiting to be processed by the connection.
    queues: Mutex<ConnectionQueues>,
    /// Number of incoming channel requests held by callers.
    pending_incoming_requests: atomic::AtomicUsize,
    /// Resource limits for the connection.
    limits: ConnectionLimits,
    /// Smoothened estimated round-trip time.
    smoothened_rtt: RwLock<Option<Duration>>,
    /// Peer metadata received in the Hello frame.
    peer_info: RwLock<Option<Bytes>>,
    /// Frames sent over the connection.
    frames_sent: AtomicU64,
    /// Frames received over the connection.
    frames_received: AtomicU64,
}

/// Bounded queues shared between a connection and its references.
struct ConnectionQueues {
    /// Frames waiting to be written to the transport.
    frames: VecDeque<Frame>,
    /// Encoded size of all queued frames.
    frame_bytes: usize,
    /// Commands waiting to be handled by the connection.
    commands: VecDeque<ConnectionCmd>,
    /// Channel writers waiting for outgoing frame capacity.
    frame_waiters: Vec<Waker>,
}

impl std::fmt::Debug for ConnectionQueues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionQueues")
            .field("frames", &self.frames.len())
            .field("frame_bytes", &self.frame_bytes)
            .field("commands", &self.commands.len())
            .field("frame_waiters", &self.frame_waiters.len())
            .finish()
    }
}

impl ConnectionQueues {
    /// Create empty queues.
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            frame_bytes: 0,
            commands: VecDeque::new(),
            frame_waiters: Vec::new(),
        }
    }
}

/// Reason why an outgoing frame could not be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueFrameFailure {
    /// The connection has closed.
    Closed,
    /// The bounded outgoing queue currently has no capacity.
    Full,
    /// The frame exceeds the configured maximum encoded size.
    TooLarge,
}

impl ConnectionShared {
    /// Check under the queue lock before accepting a new frame or command.
    fn is_closing(&self) -> bool {
        self.closed.load(atomic::Ordering::Acquire)
            || self.overloaded.load(atomic::Ordering::Acquire)
    }

    /// Mark the connection as overloaded and wake its event loop.
    fn mark_overloaded(&self) {
        self.overloaded.store(true, atomic::Ordering::Release);
        self.wake_frame_waiters();
        self.connection_waker.wake();
    }

    /// Queue one outgoing frame if it fits within both queue limits.
    fn try_queue_frame(
        &self,
        frame: Frame,
        waiter: Option<&Waker>,
    ) -> Result<(), (QueueFrameFailure, Frame)> {
        let frame_len = frame.as_bytes().len();
        let mut queues = self.queues.lock();
        if self.is_closing() {
            return Err((QueueFrameFailure::Closed, frame));
        }
        let Some(new_frame_bytes) = queues.frame_bytes.checked_add(frame_len) else {
            return Err((QueueFrameFailure::TooLarge, frame));
        };
        if frame_len > self.limits.max_encoded_frame_size {
            return Err((QueueFrameFailure::TooLarge, frame));
        }
        let (frame_limit, byte_limit) = if matches!(frame, Frame::ChannelData(_)) {
            (
                self.limits.max_queued_frames - self.limits.reserved_control_queue_frames,
                self.limits.max_queued_frame_bytes - self.limits.reserved_control_queue_bytes,
            )
        } else {
            (
                self.limits.max_queued_frames,
                self.limits.max_queued_frame_bytes,
            )
        };
        if queues.frames.len() >= frame_limit || new_frame_bytes > byte_limit {
            if let Some(waiter) = waiter
                && !queues
                    .frame_waiters
                    .iter()
                    .any(|queued| queued.will_wake(waiter))
            {
                queues.frame_waiters.push(waiter.clone());
            }
            return Err((QueueFrameFailure::Full, frame));
        }
        queues.frame_bytes = new_frame_bytes;
        // Ping and Pong bypass queued data but can never overtake the initial Hello.
        if matches!(frame, Frame::Ping(_) | Frame::Pong(_)) {
            let after_hello = usize::from(matches!(queues.frames.front(), Some(Frame::Hello(_))));
            queues.frames.insert(after_hello, frame);
        } else {
            queues.frames.push_back(frame);
        }
        drop(queues);
        self.connection_waker.wake();
        Ok(())
    }

    /// Pop one outgoing frame and release its queue budget.
    fn pop_frame(&self) -> Option<Frame> {
        let mut queues = self.queues.lock();
        let frame = queues.frames.pop_front()?;
        queues.frame_bytes -= frame.as_bytes().len();
        let waiters = std::mem::take(&mut queues.frame_waiters);
        drop(queues);
        for waiter in waiters {
            waiter.wake();
        }
        Some(frame)
    }

    /// Wake channel writers waiting for outgoing queue capacity.
    fn wake_frame_waiters(&self) {
        let waiters = std::mem::take(&mut self.queues.lock().frame_waiters);
        for waiter in waiters {
            waiter.wake();
        }
    }

    /// Queue one connection command if it fits within the command limit.
    fn queue_cmd(&self, cmd: ConnectionCmd) -> bool {
        let mut queues = self.queues.lock();
        if self.is_closing() {
            return false;
        }
        if queues.commands.len() >= self.limits.max_queued_commands {
            drop(queues);
            self.mark_overloaded();
            return false;
        }
        queues.commands.push_back(cmd);
        drop(queues);
        self.connection_waker.wake();
        true
    }

    /// Pop one connection command.
    fn pop_cmd(&self) -> Option<ConnectionCmd> {
        self.queues.lock().commands.pop_front()
    }

    /// Drop all queued work.
    fn clear_queues(&self) {
        let mut queues = self.queues.lock();
        let frames = std::mem::take(&mut queues.frames);
        let commands = std::mem::take(&mut queues.commands);
        let waiters = std::mem::take(&mut queues.frame_waiters);
        queues.frame_bytes = 0;
        drop(queues);
        drop(frames);
        drop(commands);
        for waiter in waiters {
            waiter.wake();
        }
    }
}

/// Counter for a fixed one-second rate window.
#[derive(Debug)]
struct RateCounter {
    /// Beginning of the current window.
    started: Instant,
    /// Items observed in the current window.
    count: u32,
}

impl RateCounter {
    /// Create an empty rate counter.
    fn new() -> Self {
        Self {
            started: Instant::now(),
            count: 0,
        }
    }

    /// Record one item, returning whether it remains within the limit.
    fn record(&mut self, limit: u32) -> bool {
        if self.started.elapsed() >= Duration::from_secs(1) {
            self.started = Instant::now();
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.count <= limit
    }
}

impl<T> Connection<T> {
    /// Mark the connection and all of its channels as closed.
    fn close_state(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.this_ref
            .shared
            .closed
            .store(true, atomic::Ordering::Release);

        self.this_ref.shared.clear_queues();
        self.pending_requests.clear();

        for (channel, handle) in &self.channels {
            debug!(channel.local_id = channel.0, "closing channel");
            handle.close_sender();
            handle.close_receiver();
        }
        self.channels.clear();
        self.closed_channels.clear();
        self.cancelled_open_tombstones.clear();
    }

    /// Release outbound-open reservations whose caller dropped the result future.
    fn cleanup_cancelled_opens(&mut self) -> Result<(), ResourceLimitExceeded> {
        let cancelled = self
            .pending_requests
            .iter()
            .filter_map(|(&channel, result_tx)| result_tx.is_canceled().then_some(channel))
            .collect::<Vec<_>>();
        for channel in cancelled {
            self.pending_requests.remove(&channel);
            if self.cancelled_open_tombstones.len()
                >= self.this_ref.shared.limits.max_closed_channel_tombstones
            {
                return Err(ResourceLimitExceeded(
                    "too many cancelled channel opens are awaiting peer responses",
                ));
            }
            debug!(
                channel.local_id = channel.0,
                "cancelling pending channel open"
            );
            self.cancelled_open_tombstones.push_back(channel);
        }
        Ok(())
    }

    /// Consume a tombstone for a cancelled outbound channel request.
    fn take_cancelled_open(&mut self, local_id: ChannelId) -> bool {
        let Some(index) = self
            .cancelled_open_tombstones
            .iter()
            .position(|channel| *channel == local_id)
        else {
            return false;
        };
        self.cancelled_open_tombstones.remove(index);
        true
    }

    /// Remove channel handles after both local channel halves have been dropped.
    fn cleanup_channels(&mut self) {
        let dropped = self
            .channels
            .iter()
            .filter_map(|(&channel, handle)| {
                handle
                    .remaining_credits_if_dropped()
                    .map(|remaining| (channel, remaining))
            })
            .collect::<Vec<_>>();

        for (channel, remaining) in dropped {
            debug!(channel.local_id = channel.0, "removing closed channel");
            self.channels.remove(&channel);
            self.remember_closed(channel, remaining);
        }
    }

    /// Keep a bounded record of credit the peer may have spent before seeing the close.
    fn remember_closed(&mut self, local_id: ChannelId, remaining: ReceiveCredits) {
        self.closed_channels.push_back(ClosedChannelTombstone {
            local_id,
            remaining,
        });
        if self.closed_channels.len() > self.this_ref.shared.limits.max_closed_channel_tombstones {
            self.closed_channels.pop_front();
        }
    }

    /// Check whether a channel ID belongs to a recently closed channel.
    fn is_recently_closed_channel(&self, local_id: ChannelId) -> bool {
        self.closed_channels
            .iter()
            .any(|closed| closed.local_id == local_id)
    }

    /// Discard late data for a recently closed channel within its unused receive credits.
    fn discard_late_channel_data(
        &mut self,
        local_id: ChannelId,
        payload_credit: u32,
    ) -> Result<bool, ProtocolViolation> {
        let Some(closed) = self
            .closed_channels
            .iter_mut()
            .find(|closed| closed.local_id == local_id)
        else {
            return Ok(false);
        };
        if closed.remaining.consume(payload_credit).is_err() {
            error!(
                channel.local_id = local_id.0,
                payload_credit,
                remaining = ?closed.remaining,
                "protocol violation: late data exceeds closed channel credits"
            );
            return Err(ProtocolViolation(
                "late data exceeds closed channel receive credits",
            ));
        }
        trace!(
            channel.local_id = local_id.0,
            payload_credit,
            remaining = ?closed.remaining,
            "discarding in-flight data for a recently closed channel"
        );
        Ok(true)
    }
}

impl<T: ConnectionTransport> Connection<T> {
    /// Create a connection from the provided transport.
    pub fn new(transport: T) -> Self {
        Self::with_limits(transport, ConnectionLimits::default())
    }

    /// Create a connection with explicit resource limits.
    ///
    /// # Panics
    ///
    /// Panics when the limits cannot accommodate the legacy initial channel window or
    /// otherwise contain a zero-sized mandatory capacity.
    pub fn with_limits(transport: T, limits: ConnectionLimits) -> Self {
        Self::with_limits_and_info(transport, limits, Bytes::new())
    }

    /// Create a connection with explicit resource limits and local Hello metadata.
    ///
    /// # Panics
    ///
    /// Panics if the limits are invalid, the metadata exceeds `max_control_payload_size`,
    /// or the encoded Hello exceeds `max_encoded_frame_size`.
    pub fn with_limits_and_info(
        transport: T,
        limits: ConnectionLimits,
        hello_info: impl Into<Bytes>,
    ) -> Self {
        limits.validate();
        let hello_info = hello_info.into();
        assert!(
            hello_info.len() <= limits.max_control_payload_size,
            "hello_info must fit within max_control_payload_size"
        );
        debug!("creating new multiplex connection");
        let shared = Arc::new(ConnectionShared {
            closed: AtomicBool::new(false),
            overloaded: AtomicBool::new(false),
            connection_waker: AtomicWaker::new(),
            queues: Mutex::new(ConnectionQueues::new()),
            pending_incoming_requests: atomic::AtomicUsize::new(0),
            limits,
            smoothened_rtt: RwLock::new(None),
            peer_info: RwLock::new(None),
            frames_sent: AtomicU64::new(0),
            frames_received: AtomicU64::new(0),
        });
        let this_ref = ConnectionRef { shared };
        assert!(
            this_ref.send_frame(FrameHello::new(&PROTOCOL_MAGIC, &hello_info).into()),
            "validated connection limits must accommodate the hello frame"
        );
        Self {
            transport,
            exhausted: false,
            closed: false,
            hello_received: false,
            handshake_deadline: Box::pin(tokio::time::sleep(limits.handshake_timeout)),
            next_channel_id: 1,
            pending_requests: HashMap::new(),
            channels: HashMap::new(),
            closed_channels: VecDeque::new(),
            cancelled_open_tombstones: VecDeque::new(),
            liveness: Liveness::new(&limits),
            peer_ping_rate: RateCounter::new(),
            channel_request_rate: RateCounter::new(),
            control_frame_rate: RateCounter::new(),
            unknown_channel_rate: RateCounter::new(),
            this_ref,
        }
    }

    /// Create a reference for the connection.
    pub fn make_ref(&self) -> ConnectionRef {
        self.this_ref.clone()
    }

    /// Reserve a channel id.
    fn reserve_channel_id(&mut self) -> ChannelId {
        let id = ChannelId(self.next_channel_id);
        self.next_channel_id += 1;
        id
    }

    /// Make a new channel based on the provided ids.
    fn make_channel(
        &mut self,
        local_id: ChannelId,
        remote_id: ChannelId,
        initial_frame_credit: u32,
        initial_byte_credit: u32,
    ) -> Channel {
        assert!(
            self.channels.len() < self.this_ref.shared.limits.max_channels,
            "channel limit must be checked before creating a channel"
        );
        let limits = self.this_ref.shared.limits;
        let (channel, handle) = Channel::new(
            local_id,
            remote_id,
            initial_frame_credit,
            initial_byte_credit,
            limits,
            self.this_ref.clone(),
        );
        self.channels.insert(local_id, handle);
        channel
    }

    /// Number of channel slots currently active or reserved by requests.
    fn occupied_channel_slots(&self) -> usize {
        self.channels.len()
            + self.pending_requests.len()
            + self
                .this_ref
                .shared
                .pending_incoming_requests
                .load(atomic::Ordering::Acquire)
    }

    /// Record a frame for an unknown channel, rejecting a sustained flood.
    fn record_unknown_channel_frame(
        &mut self,
        local_id: ChannelId,
    ) -> Result<(), ProtocolViolation> {
        if !self.unknown_channel_rate.record(
            self.this_ref
                .shared
                .limits
                .max_unknown_channel_frames_per_second,
        ) {
            error!("protocol violation: too many frames for unknown channels");
            return Err(ProtocolViolation("too many frames for unknown channels"));
        }
        if self.unknown_channel_rate.count == 1 {
            warn!(
                channel.local_id = local_id.0,
                "received a frame for an unknown channel"
            );
        } else {
            trace!(
                channel.local_id = local_id.0,
                "received a frame for an unknown channel"
            );
        }
        Ok(())
    }

    /// Handle a connection command.
    fn handle_cmd(&mut self, cmd: ConnectionCmd) {
        match cmd {
            ConnectionCmd::OpenChannel {
                mut request,
                result_tx,
            } => {
                if result_tx.is_canceled() {
                    debug!("discarding a channel open cancelled before dispatch");
                    return;
                }
                let limits = self.this_ref.shared.limits;
                if self.pending_requests.len() >= limits.max_pending_channel_requests
                    || self.occupied_channel_slots() >= limits.max_channels
                {
                    let _ = result_tx.send(Err(OpenError::LimitReached));
                    return;
                }
                let local_id = self.reserve_channel_id();
                debug!(
                    channel.local_id = local_id.0,
                    endpoint = ?std::str::from_utf8(request.endpoint()).ok(),
                    "cmd: opening channel"
                );
                request.set_sender_id(local_id);
                if self.this_ref.send_frame(request.into()) {
                    self.pending_requests.insert(local_id, result_tx);
                } else {
                    let _ = result_tx.send(Err(OpenError::Closed));
                }
            }
            ConnectionCmd::AcceptChannel {
                mut accept,
                initial_frame_credit,
                initial_byte_credit,
                callback,
                pending_slot,
            } => {
                // Convert the pending request into an active channel while the connection
                // exclusively processes commands, so the total slot count cannot race.
                drop(pending_slot);
                let remote_id = accept.receiver_id();
                if self.channels.len() >= self.this_ref.shared.limits.max_channels {
                    warn!(
                        channel.remote_id = remote_id.0,
                        "rejecting channel after reaching the connection channel limit"
                    );
                    self.this_ref.send_frame(
                        FrameChannelReject::new(remote_id, b"connection channel limit reached")
                            .into(),
                    );
                    return;
                }
                let local_id = self.reserve_channel_id();
                debug!(
                    channel.local_id = local_id.0,
                    channel.remote_id = remote_id.0,
                    "cmd: accepting channel"
                );
                accept.set_sender_id(local_id);
                if !self.this_ref.send_frame(accept.into()) {
                    return;
                }
                let channel = self.make_channel(
                    local_id,
                    remote_id,
                    initial_frame_credit,
                    initial_byte_credit,
                );
                callback(channel);
            }
        }
    }

    /// Rejections use the same bounded queue as other control frames.
    fn reject_request(&self, remote_id: ChannelId, reason: &[u8]) -> Result<(), ProtocolViolation> {
        if self
            .this_ref
            .send_frame(FrameChannelReject::new(remote_id, reason).into())
        {
            Ok(())
        } else {
            Err(ProtocolViolation("outgoing frame queue limit exceeded"))
        }
    }

    /// Reserve a slot before handing an incoming request to the application.
    fn handle_request(
        &mut self,
        frame: FrameChannelRequest,
    ) -> Result<Option<ConnectionEvent>, ProtocolViolation> {
        let limits = self.this_ref.shared.limits;
        let remote_id = frame.sender_id();
        if !self
            .channel_request_rate
            .record(limits.max_channel_requests_per_second)
        {
            warn!(
                channel.remote_id = remote_id.0,
                "rejecting channel after reaching the request rate limit"
            );
            self.reject_request(remote_id, b"channel request rate limit reached")?;
            return Ok(None);
        }
        let pending = &self.this_ref.shared.pending_incoming_requests;
        if pending.load(atomic::Ordering::Acquire) >= limits.max_pending_channel_requests
            || self.occupied_channel_slots() >= limits.max_channels
        {
            warn!(
                channel.remote_id = remote_id.0,
                "rejecting channel after reaching a connection limit"
            );
            self.reject_request(remote_id, b"connection channel limit reached")?;
            return Ok(None);
        }
        debug!(
            channel.sender_id = remote_id.0,
            channel.endpoint = frame.endpoint(),
            "channel requested"
        );
        pending.fetch_add(1, atomic::Ordering::AcqRel);
        Ok(Some(ConnectionEvent::RequestChannel(ChannelRequest::new(
            frame,
            self.make_ref(),
            true,
        ))))
    }

    /// Resolve a pending open or close both halves if its caller already cancelled.
    fn handle_accept(&mut self, frame: FrameChannelAccept) -> Result<(), ProtocolViolation> {
        let local_id = frame.receiver_id();
        let remote_id = frame.sender_id();
        debug!(
            channel.local_id = local_id.0,
            channel.remote_id = remote_id.0,
            "channel accepted"
        );
        let Some(result_tx) = self.pending_requests.remove(&local_id) else {
            if self.take_cancelled_open(local_id) {
                debug!(
                    channel.local_id = local_id.0,
                    channel.remote_id = remote_id.0,
                    "closing a channel accepted after its caller cancelled"
                );
                if !self
                    .this_ref
                    .send_frame(FrameChannelClose::new(remote_id, b"channel open cancelled").into())
                    || !self.this_ref.send_frame(
                        FrameChannelClosed::new(remote_id, b"channel open cancelled").into(),
                    )
                {
                    return Err(ProtocolViolation("outgoing frame queue limit exceeded"));
                }
                self.remember_closed(local_id, ReceiveCredits::INITIAL);
                return Ok(());
            }
            error!("protocol violation: channel request not found");
            return Err(ProtocolViolation("channel request not found"));
        };
        let channel = self.make_channel(
            local_id,
            remote_id,
            frame.frame_credit(),
            frame.byte_credit(),
        );
        let _ = result_tx.send(Ok(channel));
        Ok(())
    }

    /// Close and credit adjustments may race with a local close. Unlike data,
    /// these frames spend no credit and can be ignored for recently closed channels.
    fn handle_channel_control(
        &mut self,
        local_id: ChannelId,
        apply: impl FnOnce(&ChannelHandle) -> Result<(), ProtocolViolation>,
    ) -> Result<(), ProtocolViolation> {
        if let Some(handle) = self.channels.get(&local_id) {
            apply(handle)
        } else if self.is_recently_closed_channel(local_id) {
            Ok(())
        } else {
            self.record_unknown_channel_frame(local_id)
        }
    }

    /// Handle a frame.
    #[tracing::instrument(level = Level::TRACE, skip_all)]
    fn handle_frame(&mut self, frame: Frame) -> Result<Option<ConnectionEvent>, ProtocolViolation> {
        if !self.hello_received && !matches!(&frame, Frame::Hello(_)) {
            error!("protocol violation: hello must be the first peer frame");
            return Err(ProtocolViolation("hello must be the first peer frame"));
        }
        let limits = self.this_ref.shared.limits;
        let control_payload_len = match &frame {
            Frame::Hello(frame) => Some(frame.info().len()),
            Frame::Close(frame) => Some(frame.reason().len()),
            Frame::ChannelRequest(frame) => Some(frame.endpoint().len()),
            Frame::ChannelReject(frame) => Some(frame.reason().len()),
            Frame::ChannelClose(frame) => Some(frame.reason().len()),
            Frame::ChannelClosed(frame) => Some(frame.reason().len()),
            Frame::ChannelAccept(_)
            | Frame::ChannelData(_)
            | Frame::ChannelAdjust(_)
            | Frame::Ping(_)
            | Frame::Pong(_) => None,
        };
        if control_payload_len.is_some_and(|len| len > limits.max_control_payload_size) {
            if let Frame::ChannelRequest(request) = frame {
                warn!(
                    channel.remote_id = request.sender_id().0,
                    "rejecting channel with an oversized endpoint"
                );
                self.reject_request(request.sender_id(), b"channel endpoint too large")?;
                return Ok(None);
            }
            error!("protocol violation: control frame payload is too large");
            return Err(ProtocolViolation("control frame payload is too large"));
        }
        if !matches!(&frame, Frame::ChannelData(_))
            && !self
                .control_frame_rate
                .record(limits.max_control_frames_per_second)
        {
            error!("protocol violation: control frame rate limit exceeded");
            return Err(ProtocolViolation("control frame rate limit exceeded"));
        }
        Ok(match frame {
            Frame::Hello(frame) => {
                if frame.magic() != &PROTOCOL_MAGIC {
                    error!("protocol violation: invalid protocol magic");
                    return Err(ProtocolViolation("invalid protocol magic"));
                }
                if self.hello_received {
                    error!("protocol violation: duplicate hello frame");
                    return Err(ProtocolViolation("duplicate hello frame"));
                }
                self.hello_received = true;
                *self.this_ref.shared.peer_info.write() =
                    Some(Bytes::copy_from_slice(frame.info()));
                debug!(info = frame.info(), "connection established");
                Some(ConnectionEvent::Connected)
            }
            Frame::Close(_) => {
                debug!("connection closed");
                self.close_state();
                Some(ConnectionEvent::Closed)
            }
            Frame::ChannelRequest(frame) => return self.handle_request(frame),
            Frame::ChannelAccept(frame) => {
                self.handle_accept(frame)?;
                None
            }
            Frame::ChannelReject(frame) => {
                let local_id = frame.receiver_id();
                debug!(
                    channel.local_id = local_id.0,
                    reason = frame.reason(),
                    "channel rejected"
                );
                let Some(result_tx) = self.pending_requests.remove(&local_id) else {
                    if self.take_cancelled_open(local_id) {
                        trace!(
                            channel.local_id = local_id.0,
                            "discarding rejection for a cancelled channel open"
                        );
                        return Ok(None);
                    }
                    error!("protocol violation: channel request not found");
                    return Err(ProtocolViolation("channel request not found"));
                };
                let _ = result_tx.send(Err(OpenError::Rejected(Rejection { frame })));
                None
            }
            Frame::ChannelData(frame) => {
                let local_id = frame.receiver_id();
                let payload_len = frame.payload().len();
                let Ok(payload_credit) = u32::try_from(payload_len) else {
                    error!(
                        channel.local_id = local_id.0,
                        payload_len, "protocol violation: channel data frame is too large"
                    );
                    return Err(ProtocolViolation("channel data frame is too large"));
                };
                trace!(channel.local_id = local_id.0, payload_len, "received data");
                if let Some(handle) = self.channels.get(&local_id) {
                    handle.receive(frame, payload_credit)?;
                } else if !self.discard_late_channel_data(local_id, payload_credit)? {
                    self.record_unknown_channel_frame(local_id)?;
                };
                None
            }
            Frame::ChannelAdjust(frame) => {
                let local_id = frame.receiver_id();
                if frame.frame_credit() == 0 && frame.byte_credit() == 0 {
                    error!("protocol violation: empty channel credit adjustment");
                    return Err(ProtocolViolation("empty channel credit adjustment"));
                }
                self.handle_channel_control(local_id, |handle| handle.adjust_send_credits(frame))?;
                None
            }
            Frame::ChannelClose(frame) => {
                let local_id = frame.receiver_id();
                debug!(
                    channel.local_id = local_id.0,
                    reason = ?std::str::from_utf8(frame.reason()).ok(),
                    "channel close received (sender side)"
                );
                self.handle_channel_control(local_id, |handle| {
                    handle.close_sender();
                    Ok(())
                })?;
                None
            }
            Frame::ChannelClosed(frame) => {
                let local_id = frame.receiver_id();
                debug!(
                    channel.local_id = local_id.0,
                    reason = frame.reason(),
                    "channel closed"
                );
                self.handle_channel_control(local_id, |handle| {
                    handle.close_receiver();
                    Ok(())
                })?;
                None
            }
            Frame::Ping(_) => {
                if !self
                    .peer_ping_rate
                    .record(self.this_ref.shared.limits.max_peer_pings_per_second)
                {
                    error!("protocol violation: ping rate limit exceeded");
                    return Err(ProtocolViolation("ping rate limit exceeded"));
                }
                if !self.this_ref.send_frame(FramePong::new().into()) {
                    return Err(ProtocolViolation("outgoing frame queue limit exceeded"));
                }
                None
            }
            Frame::Pong(_) => {
                let sample = self.liveness.pong_received()?;
                let mut rtt = self.this_ref.shared.smoothened_rtt.write();
                *rtt = Some(rtt.map_or(sample, |old| old * 7 / 8 + sample / 8));
                None
            }
        })
    }

    /// Poll the connection for events.
    fn poll_event(
        &mut self,
        cx: &mut task::Context<'_>,
    ) -> Poll<Result<Option<ConnectionEvent>, ConnectionError<T>>> {
        trace!("poll_event: enter");
        self.this_ref.shared.connection_waker.register(cx.waker());
        if self.closed
            || self.exhausted
            || self.this_ref.shared.closed.load(atomic::Ordering::Acquire)
        {
            return Poll::Ready(Ok(None));
        }
        if self
            .this_ref
            .shared
            .overloaded
            .load(atomic::Ordering::Acquire)
        {
            return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(
                ResourceLimitExceeded("an internal connection queue exceeded its limit"),
            )));
        }

        let handshake_expired =
            !self.hello_received && self.handshake_deadline.as_mut().poll(cx).is_ready();
        let expired = self.liveness.poll_expired(cx);
        self.cleanup_channels();
        if let Err(error) = self.cleanup_cancelled_opens() {
            return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(error)));
        }

        if self.hello_received {
            self.liveness
                .poll_ping(cx, || self.this_ref.send_frame(FramePing::new().into()));
        }
        if self
            .this_ref
            .shared
            .overloaded
            .load(atomic::Ordering::Acquire)
        {
            return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(
                ResourceLimitExceeded("the outgoing frame queue exceeded its limit"),
            )));
        }
        // Phase 1: Process incoming commands.
        let max_commands = self.this_ref.shared.limits.max_queued_commands;
        let mut commands_processed = 0;
        while commands_processed < max_commands {
            if let Err(error) = self.cleanup_cancelled_opens() {
                return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(error)));
            }
            let Some(cmd) = self.this_ref.shared.pop_cmd() else {
                break;
            };
            commands_processed += 1;
            self.handle_cmd(cmd);
        }
        if commands_processed == max_commands {
            self.this_ref.shared.connection_waker.wake();
        }
        if self
            .this_ref
            .shared
            .overloaded
            .load(atomic::Ordering::Acquire)
        {
            return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(
                ResourceLimitExceeded("an internal connection queue exceeded its limit"),
            )));
        }
        // Phase 2: Send pending frames over the transport.
        let mut frames_sent_phase2 = 0u32;
        while (frames_sent_phase2 as usize) < self.this_ref.shared.limits.max_queued_frames {
            match self.transport.poll_ready_unpin(cx) {
                Poll::Ready(Ok(())) => match self.this_ref.shared.pop_frame() {
                    Some(frame) => {
                        let is_ping = matches!(frame, Frame::Ping(_));
                        trace!(frame = %frame, "sending frame over transport");
                        frames_sent_phase2 += 1;
                        self.this_ref
                            .shared
                            .frames_sent
                            .fetch_add(1, atomic::Ordering::Relaxed);
                        if let Err(error) = self.transport.start_send_unpin(frame.into()) {
                            error!(%error, "transport send error");
                            return Poll::Ready(Err(ConnectionError::TransportError(
                                TransportError::SendError(error),
                            )));
                        }
                        if is_ping {
                            self.liveness.ping_sent();
                        }
                    }
                    None => {
                        trace!(frames_sent_phase2, "phase 2: no more frames to send");
                        break;
                    }
                },
                Poll::Ready(Err(error)) => {
                    error!(%error, "transport ready error");
                    return Poll::Ready(Err(ConnectionError::TransportError(
                        TransportError::SendError(error),
                    )));
                }
                Poll::Pending => {
                    trace!(
                        frames_sent_phase2,
                        "phase 2: transport not ready, skipping frame_rx poll"
                    );
                    break;
                }
            }
        }
        if (frames_sent_phase2 as usize) == self.this_ref.shared.limits.max_queued_frames {
            self.this_ref.shared.connection_waker.wake();
        }
        // Phase 3: Flush the transport.
        match self.transport.poll_flush_unpin(cx) {
            Poll::Ready(Ok(())) => {
                self.liveness.transport_flushed(cx);
            }
            Poll::Ready(Err(error)) => {
                error!(%error, "transport flush error");
                return Poll::Ready(Err(ConnectionError::TransportError(
                    TransportError::SendError(error),
                )));
            }
            Poll::Pending => {}
        }
        // Phase 4: Receive and process incoming frames.
        let mut frames_processed = 0;
        while !self.exhausted
            && frames_processed < self.this_ref.shared.limits.max_frames_processed_per_poll
        {
            match self.transport.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    frames_processed += 1;
                    if frame.len() > self.this_ref.shared.limits.max_encoded_frame_size {
                        error!(
                            frame_len = frame.len(),
                            "connection resource limit exceeded: incoming frame is too large"
                        );
                        return Poll::Ready(Err(ConnectionError::ResourceLimitExceeded(
                            ResourceLimitExceeded("an incoming frame exceeded the size limit"),
                        )));
                    }
                    match Frame::parse(frame) {
                        Ok(frame) => {
                            trace!(frame = %frame, "received frame from transport");
                            self.this_ref
                                .shared
                                .frames_received
                                .fetch_add(1, atomic::Ordering::Relaxed);
                            if handshake_expired
                                && !self.hello_received
                                && !matches!(&frame, Frame::Hello(_))
                            {
                                return Poll::Ready(Err(ConnectionError::DeadlineExceeded(
                                    DeadlineExceeded("peer did not send hello before the deadline"),
                                )));
                            }
                            if !matches!(&frame, Frame::Pong(_)) {
                                self.liveness.check_deadline(expired)?;
                            }
                            if let Some(event) = self.handle_frame(frame)? {
                                return Poll::Ready(Ok(Some(event)));
                            }
                        }
                        Err(error) => {
                            error!(%error, "received invalid frame");
                            return Poll::Ready(Err(ConnectionError::ProtocolViolation(
                                ProtocolViolation("invalid frame"),
                            )));
                        }
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    error!(%error, "transport recv error");
                    return Poll::Ready(Err(ConnectionError::TransportError(
                        TransportError::RecvError(error),
                    )));
                }
                Poll::Ready(None) => {
                    debug!("transport exhausted (no more frames)");
                    self.exhausted = true;
                    return Poll::Ready(Ok(None));
                }
                Poll::Pending => {
                    break;
                }
            }
        }
        if frames_processed == self.this_ref.shared.limits.max_frames_processed_per_poll {
            self.this_ref.shared.connection_waker.wake();
        }
        if handshake_expired && !self.hello_received {
            return Poll::Ready(Err(ConnectionError::DeadlineExceeded(DeadlineExceeded(
                "peer did not send hello before the deadline",
            ))));
        }
        self.liveness.check_deadline(expired)?;
        Poll::Pending
    }
}

impl<T: ConnectionTransport> Stream for Connection<T> {
    type Item = Result<ConnectionEvent, ConnectionError<T>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<Self::Item>> {
        match self.poll_event(cx) {
            Poll::Ready(Ok(Some(event))) => Poll::Ready(Some(Ok(event))),
            Poll::Ready(Ok(None)) => {
                self.close_state();
                Poll::Ready(None)
            }
            Poll::Ready(Err(error)) => {
                self.close_state();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> Drop for Connection<T> {
    fn drop(&mut self) {
        debug!("dropping connection");
        self.close_state();
    }
}

/// Connection event.
#[derive(Debug)]
pub enum ConnectionEvent {
    /// Connection has been initialized.
    Connected,
    /// Connection should be closed.
    Closed,
    /// Request a channel to be opened.
    RequestChannel(ChannelRequest),
}

/// A command to control the connection.
enum ConnectionCmd {
    /// Open a new channel.
    OpenChannel {
        request: FrameChannelRequest,
        result_tx: oneshot::Sender<Result<Channel, OpenError>>,
    },
    /// Accept a channel request.
    AcceptChannel {
        accept: FrameChannelAccept,
        initial_frame_credit: u32,
        initial_byte_credit: u32,
        callback: Box<dyn Send + FnOnce(Channel)>,
        pending_slot: Option<PendingIncomingSlot>,
    },
}

/// Reservation for one incoming channel request.
#[derive(Debug)]
struct PendingIncomingSlot {
    /// Shared connection state containing the reservation counter.
    shared: Arc<ConnectionShared>,
}

impl Drop for PendingIncomingSlot {
    fn drop(&mut self) {
        let previous = self
            .shared
            .pending_incoming_requests
            .fetch_sub(1, atomic::Ordering::AcqRel);
        debug_assert!(previous > 0);
        self.shared.connection_waker.wake();
    }
}

/// Request to open a channel.
#[must_use]
#[derive(Debug)]
pub struct ChannelRequest {
    /// Frame.
    request: FrameChannelRequest,
    /// Connection.
    connection: ConnectionRef,
    /// Indicates whether the request has been handled.
    handled: bool,
    /// Reservation held until the request is accepted or rejected.
    pending_slot: Option<PendingIncomingSlot>,
}

impl ChannelRequest {
    /// Create a new channel request.
    fn new(
        request: FrameChannelRequest,
        connection: ConnectionRef,
        occupies_pending_slot: bool,
    ) -> Self {
        Self {
            request,
            pending_slot: occupies_pending_slot.then(|| PendingIncomingSlot {
                shared: connection.shared.clone(),
            }),
            connection,
            handled: false,
        }
    }

    /// Mark the request handled.
    fn mark_handled(&mut self) {
        self.handled = true;
    }

    /// Endpoint of the request.
    pub fn endpoint(&self) -> &[u8] {
        self.request.endpoint()
    }

    /// Reject the request.
    fn mut_reject(&mut self, reason: &[u8]) {
        assert!(!self.handled, "request must not be rejected twice");
        self.mark_handled();
        drop(self.pending_slot.take());
        let reject = FrameChannelReject::new(self.request.sender_id(), reason);
        self.connection.send_frame(reject.into());
    }

    /// Reject the request.
    pub fn reject(mut self, reason: &[u8]) {
        self.mut_reject(reason);
    }

    /// Accept the request.
    ///
    /// When the channel has been accepted, the provided callback is called with the
    /// channel.
    pub fn accept(mut self, callback: impl 'static + Send + FnOnce(Channel)) {
        self.mark_handled();
        let accept = FrameChannelAccept::new(
            self.request.sender_id(),
            ChannelId::NULL,
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        self.connection.send_cmd(ConnectionCmd::AcceptChannel {
            accept,
            initial_frame_credit: self.request.frame_credit(),
            initial_byte_credit: self.request.byte_credit(),
            callback: Box::new(callback),
            pending_slot: self.pending_slot.take(),
        });
    }
}

impl Drop for ChannelRequest {
    fn drop(&mut self) {
        if !self.handled {
            warn!("channel request has been dropped without being handled");
            self.mut_reject(b"");
        }
    }
}

/// Bounded state used to distinguish valid late frames from frames for unknown channels.
#[derive(Debug)]
struct ClosedChannelTombstone {
    /// Local ID of the closed channel.
    local_id: ChannelId,
    /// Credits the peer may have spent before seeing the close.
    remaining: ReceiveCredits,
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::io;

    use futures::Sink;
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::EncodedFrame;
    use crate::frames::FrameChannelAdjust;
    use crate::frames::FrameChannelData;
    use crate::limits::KIB;
    use crate::limits::MIB;
    use crate::transport::InMemory;

    #[derive(Debug)]
    struct EofTransport;

    impl Stream for EofTransport {
        type Item = Result<EncodedFrame, Infallible>;

        fn poll_next(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            Poll::Ready(None)
        }
    }

    impl Sink<EncodedFrame> for EofTransport {
        type Error = Infallible;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: EncodedFrame) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct ControlledFlushTransport {
        incoming: VecDeque<EncodedFrame>,
        sent: Arc<Mutex<Vec<EncodedFrame>>>,
        write_ready: Arc<AtomicBool>,
        flush_ready: Arc<AtomicBool>,
    }

    impl Stream for ControlledFlushTransport {
        type Item = Result<EncodedFrame, Infallible>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            self.incoming
                .pop_front()
                .map_or(Poll::Pending, |frame| Poll::Ready(Some(Ok(frame))))
        }
    }

    impl Sink<EncodedFrame> for ControlledFlushTransport {
        type Error = Infallible;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.write_ready.load(atomic::Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: EncodedFrame) -> Result<(), Self::Error> {
            self.sent.lock().push(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.flush_ready.load(atomic::Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn in_memory_connection() -> (
        Connection<InMemory<EncodedFrame, EncodedFrame>>,
        InMemory<EncodedFrame, EncodedFrame>,
    ) {
        in_memory_connection_with_limits(ConnectionLimits::default())
    }

    fn in_memory_connection_with_limits(
        limits: ConnectionLimits,
    ) -> (
        Connection<InMemory<EncodedFrame, EncodedFrame>>,
        InMemory<EncodedFrame, EncodedFrame>,
    ) {
        let (mut connection, peer) = raw_in_memory_connection_with_limits(limits);
        connection.hello_received = true;
        (connection, peer)
    }

    fn raw_in_memory_connection_with_limits(
        limits: ConnectionLimits,
    ) -> (
        Connection<InMemory<EncodedFrame, EncodedFrame>>,
        InMemory<EncodedFrame, EncodedFrame>,
    ) {
        let (transport, peer) = InMemory::new_buffered(512);
        (Connection::with_limits(transport, limits), peer)
    }

    async fn receive_peer_frame(peer: &mut InMemory<EncodedFrame, EncodedFrame>) -> Frame {
        let encoded = peer
            .next()
            .await
            .expect("connection dropped its outgoing transport")
            .expect("in-memory transport cannot fail");
        Frame::parse(encoded).expect("connection emitted a malformed frame")
    }

    async fn send_peer_frame(peer: &mut InMemory<EncodedFrame, EncodedFrame>, frame: Frame) {
        peer.send(frame.into())
            .await
            .expect("connection dropped its incoming transport");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_peer_is_closed_at_the_hello_deadline() {
        let limits = ConnectionLimits {
            handshake_timeout: Duration::from_secs(3),
            ping_interval: Duration::from_secs(60),
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = raw_in_memory_connection_with_limits(limits);
        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());

        tokio::time::advance(limits.handshake_timeout).await;
        let error = next
            .await
            .expect("connection ended without reporting the hello deadline")
            .expect_err("silent peer survived the hello deadline");
        assert!(matches!(error, ConnectionError::DeadlineExceeded(_)));
    }

    #[tokio::test]
    async fn channel_request_before_hello_is_a_protocol_violation() {
        let limits = ConnectionLimits::default();
        let (mut connection, mut peer) = raw_in_memory_connection_with_limits(limits);
        send_peer_frame(
            &mut peer,
            FrameChannelRequest::new(ChannelId(9), 1, 1, b"executor").into(),
        )
        .await;

        let error = connection
            .next()
            .await
            .expect("connection ended without reporting the pre-hello request")
            .expect_err("pre-hello channel request was accepted");
        let ConnectionError::ProtocolViolation(error) = error else {
            panic!("unexpected error: {error}");
        };
        assert_eq!(error.0, "hello must be the first peer frame");
    }

    /// Hello metadata is sent unchanged and retained for the connection owner.
    #[tokio::test]
    async fn hello_metadata_is_exchanged() {
        let limits = ConnectionLimits::default();
        let (transport_a, transport_b) = InMemory::new_buffered(8);
        let mut connection_a =
            Connection::with_limits_and_info(transport_a, limits, Bytes::from_static(b"agent"));
        let mut connection_b = Connection::with_limits(transport_b, limits);

        let (event_a, event_b) = tokio::join!(connection_a.next(), connection_b.next());
        assert!(matches!(event_a, Some(Ok(ConnectionEvent::Connected))));
        assert!(matches!(event_b, Some(Ok(ConnectionEvent::Connected))));
        assert_eq!(
            connection_b.make_ref().peer_info().as_deref(),
            Some(b"agent".as_slice())
        );
        assert_eq!(
            connection_a.make_ref().peer_info().as_deref(),
            Some(b"".as_slice())
        );
    }

    /// Aggregate receive-credit bounds scale the per-channel window without changing its
    /// floor.
    #[test]
    fn aggregate_receive_byte_credit_is_bounded() {
        let mut limits = ConnectionLimits {
            max_channels: 512,
            ..ConnectionLimits::default()
        };

        limits.bound_aggregate_receive_byte_credit(64 * MIB as usize);

        assert_eq!(limits.max_receive_byte_credit, 128 * KIB as u32);
        limits.validate();
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_ping_closes_an_established_connection() {
        let limits = ConnectionLimits {
            handshake_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(2),
            pong_timeout: Duration::from_secs(3),
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = raw_in_memory_connection_with_limits(limits);
        send_peer_frame(&mut peer, FrameHello::new(&PROTOCOL_MAGIC, b"peer").into()).await;
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Hello(_)
        ));

        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.ping_interval).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Ping(_)
        ));

        tokio::time::advance(limits.pong_timeout).await;
        let error = next
            .await
            .expect("connection ended without reporting the pong deadline")
            .expect_err("peer survived without answering ping");
        assert!(matches!(error, ConnectionError::DeadlineExceeded(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_hello_and_pong_keep_normal_traffic_working() {
        let limits = ConnectionLimits {
            handshake_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(2),
            pong_timeout: Duration::from_secs(3),
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = raw_in_memory_connection_with_limits(limits);
        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(9)).await;
        send_peer_frame(
            &mut peer,
            FrameHello::new(&PROTOCOL_MAGIC, b"delayed peer").into(),
        )
        .await;
        assert!(matches!(next.await, Some(Ok(ConnectionEvent::Connected))));
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Hello(_)
        ));

        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Ping(_)
        ));
        tokio::time::advance(limits.pong_timeout - Duration::from_millis(1)).await;
        send_peer_frame(&mut peer, FramePong::new().into()).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(next);

        send_peer_frame(
            &mut peer,
            FrameChannelRequest::new(ChannelId(41), 1, 1, b"executor").into(),
        )
        .await;
        let Some(Ok(ConnectionEvent::RequestChannel(request))) = connection.next().await else {
            panic!("normal traffic did not resume after delayed pong");
        };
        request.reject(b"test complete");
    }

    #[tokio::test(start_paused = true)]
    async fn priority_ping_never_overtakes_a_backpressured_hello() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(1),
            ping_write_timeout: Duration::from_secs(10),
            ..ConnectionLimits::default()
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let write_ready = Arc::new(AtomicBool::new(false));
        let transport = ControlledFlushTransport {
            incoming: VecDeque::from([EncodedFrame::from(Frame::from(FrameHello::new(
                &PROTOCOL_MAGIC,
                b"peer",
            )))]),
            sent: Arc::clone(&sent),
            write_ready: Arc::clone(&write_ready),
            flush_ready: Arc::new(AtomicBool::new(true)),
        };
        let mut connection = Connection::with_limits(transport, limits);
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));

        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.ping_interval).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert!(sent.lock().is_empty());

        write_ready.store(true, atomic::Ordering::Release);
        assert!(futures::poll!(next.as_mut()).is_pending());
        let frames = sent
            .lock()
            .iter()
            .cloned()
            .map(Frame::parse)
            .collect::<Result<Vec<_>, _>>()
            .expect("connection emitted a malformed frame");
        assert!(matches!(frames.first(), Some(Frame::Hello(_))));
        assert!(frames.iter().any(|frame| matches!(frame, Frame::Ping(_))));
    }

    /// The peer may see the Ping before our sink reports a successful flush.
    #[tokio::test(start_paused = true)]
    async fn early_pong_retires_the_write_deadline() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(1),
            ping_write_timeout: Duration::from_secs(10),
            pong_timeout: Duration::from_secs(2),
            ..ConnectionLimits::default()
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let write_ready = Arc::new(AtomicBool::new(true));
        let flush_ready = Arc::new(AtomicBool::new(true));
        let transport = ControlledFlushTransport {
            incoming: VecDeque::from([EncodedFrame::from(Frame::from(FrameHello::new(
                &PROTOCOL_MAGIC,
                b"peer",
            )))]),
            sent: Arc::clone(&sent),
            write_ready,
            flush_ready: Arc::clone(&flush_ready),
        };
        let mut connection = Connection::with_limits(transport, limits);
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));
        flush_ready.store(false, atomic::Ordering::Release);

        assert!(futures::poll!(connection.next()).is_pending());
        tokio::time::advance(limits.ping_interval).await;
        assert!(futures::poll!(connection.next()).is_pending());
        connection
            .transport
            .incoming
            .push_back(EncodedFrame::from(Frame::from(FramePong::new())));
        assert!(futures::poll!(connection.next()).is_pending());
        assert!(connection.make_ref().estimate_round_trip_time().is_some());
        tokio::time::advance(limits.ping_write_timeout).await;
        assert!(futures::poll!(connection.next()).is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn pong_deadline_starts_only_after_ping_flush() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(1),
            ping_write_timeout: Duration::from_secs(10),
            pong_timeout: Duration::from_secs(2),
            ..ConnectionLimits::default()
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let write_ready = Arc::new(AtomicBool::new(true));
        let flush_ready = Arc::new(AtomicBool::new(true));
        let transport = ControlledFlushTransport {
            incoming: VecDeque::from([EncodedFrame::from(Frame::from(FrameHello::new(
                &PROTOCOL_MAGIC,
                b"peer",
            )))]),
            sent: Arc::clone(&sent),
            write_ready,
            flush_ready: Arc::clone(&flush_ready),
        };
        let mut connection = Connection::with_limits(transport, limits);
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));
        flush_ready.store(false, atomic::Ordering::Release);

        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.ping_interval).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert!(
            sent.lock()
                .iter()
                .any(|frame| matches!(Frame::parse(frame.clone()), Ok(Frame::Ping(_))))
        );

        tokio::time::advance(limits.pong_timeout + Duration::from_secs(1)).await;
        assert!(
            futures::poll!(next.as_mut()).is_pending(),
            "Pong timeout ran while the Ping was still unflushed"
        );

        flush_ready.store(true, atomic::Ordering::Release);
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.pong_timeout).await;
        let error = next
            .await
            .expect("connection ended without reporting the Pong deadline")
            .expect_err("unanswered flushed Ping did not expire");
        assert!(matches!(error, ConnectionError::DeadlineExceeded(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn unflushed_ping_hits_distinct_write_deadline() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(1),
            ping_write_timeout: Duration::from_secs(4),
            pong_timeout: Duration::from_secs(2),
            ..ConnectionLimits::default()
        };
        let flush_ready = Arc::new(AtomicBool::new(true));
        let transport = ControlledFlushTransport {
            incoming: VecDeque::from([EncodedFrame::from(Frame::from(FrameHello::new(
                &PROTOCOL_MAGIC,
                b"peer",
            )))]),
            sent: Arc::new(Mutex::new(Vec::new())),
            write_ready: Arc::new(AtomicBool::new(true)),
            flush_ready: Arc::clone(&flush_ready),
        };
        let mut connection = Connection::with_limits(transport, limits);
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));
        flush_ready.store(false, atomic::Ordering::Release);

        let mut next = Box::pin(connection.next());
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.ping_interval).await;
        assert!(futures::poll!(next.as_mut()).is_pending());
        tokio::time::advance(limits.ping_write_timeout).await;
        let error = next
            .await
            .expect("connection ended without reporting the write deadline")
            .expect_err("unflushed Ping survived the write deadline");
        let ConnectionError::DeadlineExceeded(error) = error else {
            panic!("unexpected error: {error}");
        };
        assert_eq!(error.0, "transport did not flush ping before the deadline");
    }

    #[tokio::test]
    async fn cancelling_pending_limit_allows_next_open_and_late_reject() {
        let limits = ConnectionLimits {
            max_channels: 4,
            max_pending_channel_requests: 1,
            ping_interval: Duration::from_secs(3600),
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = in_memory_connection_with_limits(limits);
        let mut first_ref = connection.make_ref();
        let mut first_open = Box::pin(first_ref.open(b"first"));
        assert!(futures::poll!(first_open.as_mut()).is_pending());
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Hello(_)
        ));
        let Frame::ChannelRequest(first_request) = receive_peer_frame(&mut peer).await else {
            panic!("first channel request was not sent");
        };
        drop(first_open);

        let mut second_ref = connection.make_ref();
        let mut second_open = Box::pin(second_ref.open(b"second"));
        assert!(futures::poll!(second_open.as_mut()).is_pending());
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        let Frame::ChannelRequest(second_request) = receive_peer_frame(&mut peer).await else {
            panic!("second channel request was not sent after cancellation");
        };

        send_peer_frame(
            &mut peer,
            FrameChannelAccept::new(
                second_request.sender_id(),
                ChannelId(70),
                CHANNEL_INITIAL_FRAME_CREDIT,
                CHANNEL_INITIAL_BYTE_CREDIT,
            )
            .into(),
        )
        .await;
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        let channel = second_open
            .await
            .expect("second open did not complete successfully");

        send_peer_frame(
            &mut peer,
            FrameChannelReject::new(first_request.sender_id(), b"late rejection").into(),
        )
        .await;
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        assert!(!connection.make_ref().is_closing());
        drop(channel);
    }

    #[tokio::test]
    async fn late_accept_for_cancelled_open_is_closed_without_killing_connection() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(3600),
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = in_memory_connection_with_limits(limits);
        let mut connection_ref = connection.make_ref();
        let mut open = Box::pin(connection_ref.open(b"cancelled"));
        assert!(futures::poll!(open.as_mut()).is_pending());
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Hello(_)
        ));
        let Frame::ChannelRequest(request) = receive_peer_frame(&mut peer).await else {
            panic!("channel request was not sent");
        };
        drop(open);
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }

        let remote_id = ChannelId(88);
        send_peer_frame(
            &mut peer,
            FrameChannelAccept::new(
                request.sender_id(),
                remote_id,
                CHANNEL_INITIAL_FRAME_CREDIT,
                CHANNEL_INITIAL_BYTE_CREDIT,
            )
            .into(),
        )
        .await;
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }

        let first = receive_peer_frame(&mut peer).await;
        let second = receive_peer_frame(&mut peer).await;
        assert!(
            matches!(first, Frame::ChannelClose(ref frame) if frame.receiver_id() == remote_id)
        );
        assert!(
            matches!(second, Frame::ChannelClosed(ref frame) if frame.receiver_id() == remote_id)
        );
        assert!(!connection.make_ref().is_closing());
    }

    #[tokio::test]
    async fn hello_then_channel_open_completes_normally() {
        let limits = ConnectionLimits {
            ping_interval: Duration::from_secs(3600),
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = raw_in_memory_connection_with_limits(limits);

        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        assert!(matches!(
            receive_peer_frame(&mut peer).await,
            Frame::Hello(_)
        ));
        send_peer_frame(&mut peer, FrameHello::new(&PROTOCOL_MAGIC, b"peer").into()).await;
        assert!(matches!(
            connection.next().await,
            Some(Ok(ConnectionEvent::Connected))
        ));

        let mut connection_ref = connection.make_ref();
        let mut open = Box::pin(connection_ref.open(b"executor"));
        assert!(futures::poll!(open.as_mut()).is_pending());
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        let Frame::ChannelRequest(request) = receive_peer_frame(&mut peer).await else {
            panic!("peer did not receive the channel request");
        };
        send_peer_frame(
            &mut peer,
            FrameChannelAccept::new(
                request.sender_id(),
                ChannelId(101),
                CHANNEL_INITIAL_FRAME_CREDIT,
                CHANNEL_INITIAL_BYTE_CREDIT,
            )
            .into(),
        )
        .await;
        {
            let mut event = Box::pin(connection.next());
            assert!(futures::poll!(event.as_mut()).is_pending());
        }
        assert!(open.await.is_ok());
    }

    #[tokio::test]
    async fn transport_eof_terminates_connection_and_pending_open() {
        let mut connection = Connection::new(EofTransport);
        let mut connection_ref = connection.make_ref();
        let (pending_tx, pending_rx) = oneshot::channel();
        connection.pending_requests.insert(ChannelId(1), pending_tx);

        let result = tokio::time::timeout(Duration::from_secs(1), connection.next())
            .await
            .expect("connection did not terminate after transport EOF");

        assert!(result.is_none());
        assert!(pending_rx.await.is_err());
        assert!(connection_ref.is_closing());
        assert!(matches!(
            connection_ref.open(b"endpoint").await,
            Err(OpenError::Closed)
        ));
    }

    #[tokio::test]
    async fn external_termination_wakes_and_closes_the_connection() {
        let (mut connection, _peer) = in_memory_connection();
        let mut connection_ref = connection.make_ref();
        let (pending_tx, pending_rx) = oneshot::channel();
        connection.pending_requests.insert(ChannelId(1), pending_tx);

        connection_ref.terminate();
        connection_ref.terminate();

        let result = tokio::time::timeout(Duration::from_secs(1), connection.next())
            .await
            .expect("terminated connection was not woken");
        assert!(result.is_none());
        assert!(pending_rx.await.is_err());
        assert!(connection_ref.is_closing());
        assert!(matches!(
            connection_ref.open(b"endpoint").await,
            Err(OpenError::Closed)
        ));
    }

    #[tokio::test]
    async fn buffered_frames_consume_the_receive_window() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let _channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );

        for _ in 0..CHANNEL_INITIAL_FRAME_CREDIT {
            let frame = FrameChannelData::new(local_id, b"").into();
            assert!(connection.handle_frame(frame).is_ok());
        }
        let extra_frame = FrameChannelData::new(local_id, b"").into();
        assert!(connection.handle_frame(extra_frame).is_err());
    }

    #[tokio::test]
    async fn buffered_bytes_consume_the_receive_window() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let _channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        let half_window = vec![0; (CHANNEL_INITIAL_BYTE_CREDIT / 2) as usize];

        for _ in 0..2 {
            let frame = FrameChannelData::new(local_id, &half_window).into();
            assert!(connection.handle_frame(frame).is_ok());
        }
        let extra_frame = FrameChannelData::new(local_id, b"x").into();
        assert!(connection.handle_frame(extra_frame).is_err());
    }

    #[tokio::test]
    async fn overflowing_credit_adjust_is_a_protocol_violation() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let _channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );

        let adjust = FrameChannelAdjust::new(local_id, u32::MAX, 0).into();
        assert!(connection.handle_frame(adjust).is_err());
    }

    #[tokio::test]
    async fn channel_accept_uses_peer_advertised_credits() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let (result_tx, result_rx) = oneshot::channel();
        connection.pending_requests.insert(local_id, result_tx);

        let accept = FrameChannelAccept::new(local_id, ChannelId(9), 3, 7).into();
        assert!(connection.handle_frame(accept).is_ok());
        let channel = result_rx
            .await
            .expect("result sender dropped")
            .expect("channel rejected");
        assert_eq!(channel.send_credits(), (3, 7));
    }

    #[tokio::test]
    async fn channel_request_uses_peer_advertised_credits() {
        let (mut connection, _peer) = in_memory_connection();
        let request = ChannelRequest::new(
            FrameChannelRequest::new(ChannelId(42), 5, 11, b"endpoint"),
            connection.make_ref(),
            false,
        );
        let (channel_tx, channel_rx) = oneshot::channel();
        request.accept(move |channel| {
            let _ = channel_tx.send(channel);
        });

        let cmd = connection
            .this_ref
            .shared
            .pop_cmd()
            .expect("accept command was not queued");
        connection.handle_cmd(cmd);
        let channel = channel_rx.await.expect("accept callback was not called");
        assert_eq!(channel.send_credits(), (5, 11));
    }

    #[tokio::test]
    async fn dropped_channels_are_removed_from_the_connection() {
        let (mut connection, _peer) = in_memory_connection();
        let channel = connection.make_channel(
            ChannelId(1),
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        drop(channel);

        connection.cleanup_channels();
        assert!(connection.channels.is_empty());
        assert_eq!(connection.closed_channels.len(), 1);
    }

    #[tokio::test]
    async fn closed_receiver_still_enforces_receive_credits() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        let (sender, receiver) = channel.split();
        drop(receiver);

        for _ in 0..CHANNEL_INITIAL_FRAME_CREDIT {
            assert!(
                connection
                    .handle_frame(FrameChannelData::new(local_id, b"").into())
                    .is_ok()
            );
        }
        assert!(
            connection
                .handle_frame(FrameChannelData::new(local_id, b"").into())
                .is_err()
        );
        drop(sender);
    }

    #[tokio::test]
    async fn valid_late_data_for_a_cleaned_up_channel_is_not_unknown() {
        let (mut connection, _peer) = in_memory_connection();
        let local_id = ChannelId(1);
        let channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        channel.set_receive_window(256, 256);
        drop(channel);
        connection.cleanup_channels();

        for _ in 0..256 {
            assert!(
                connection
                    .handle_frame(FrameChannelData::new(local_id, b"x").into())
                    .is_ok()
            );
        }
        assert_eq!(connection.unknown_channel_rate.count, 0);
        assert!(
            connection
                .handle_frame(FrameChannelData::new(local_id, b"x").into())
                .is_err()
        );
    }

    #[tokio::test]
    async fn sender_fails_after_connection_is_dropped() {
        let (mut connection, _peer) = in_memory_connection();
        let mut channel = connection.make_channel(
            ChannelId(1),
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        drop(connection);

        let error = channel
            .write_all(b"lost data")
            .await
            .expect_err("write unexpectedly succeeded");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn sender_makes_progress_with_a_small_advertised_window() {
        let (mut connection, _peer) = in_memory_connection();
        let mut channel = connection.make_channel(ChannelId(1), ChannelId(2), 1, 1);

        channel.write_all(b"x").await.expect("write failed");
        channel.flush().await.expect("flush failed");

        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        let data = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("data frame was not queued");
        assert!(matches!(data, Frame::ChannelData(_)));
    }

    #[tokio::test]
    async fn sender_shutdown_is_idempotent_and_prevents_more_writes() {
        let (mut connection, _peer) = in_memory_connection();
        let mut channel = connection.make_channel(
            ChannelId(1),
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );

        channel.shutdown().await.expect("first shutdown failed");
        channel.shutdown().await.expect("second shutdown failed");
        let error = channel
            .write_all(b"after shutdown")
            .await
            .expect_err("write after shutdown unexpectedly succeeded");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn outgoing_queue_limit_closes_the_connection() {
        let limits = ConnectionLimits {
            max_queued_frames: 1,
            reserved_control_queue_frames: 0,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let connection_ref = connection.make_ref();

        assert!(!connection_ref.send_frame(FramePing::new().into()));
        assert!(connection_ref.is_closing());
        let error = connection
            .next()
            .await
            .expect("connection ended without reporting queue overload")
            .expect_err("queue overload was not reported");
        assert!(matches!(error, ConnectionError::ResourceLimitExceeded(_)));
    }

    #[tokio::test]
    async fn full_outgoing_queue_applies_backpressure_to_channel_data() {
        let limits = ConnectionLimits {
            max_queued_frames: 1,
            reserved_control_queue_frames: 0,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let connection_ref = connection.make_ref();
        let mut channel = connection.make_channel(ChannelId(1), ChannelId(2), 2, 2);
        channel.write_all(b"x").await.expect("write failed");

        let mut flush = Box::pin(channel.flush());
        assert!(futures::poll!(flush.as_mut()).is_pending());
        assert!(!connection_ref.is_closing());

        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        assert!(futures::poll!(flush.as_mut()).is_ready());
        assert!(!connection_ref.is_closing());
        assert!(matches!(
            connection.this_ref.shared.pop_frame(),
            Some(Frame::ChannelData(_))
        ));
    }

    #[tokio::test]
    async fn outgoing_queue_reserves_capacity_for_control_frames() {
        let limits = ConnectionLimits {
            max_queued_frames: 2,
            reserved_control_queue_frames: 1,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let connection_ref = connection.make_ref();
        // A data frame without a waiter still cannot consume the control reservation.
        let data = FrameChannelData::new(ChannelId(2), b"x").into();
        assert!(matches!(
            connection_ref.shared.try_queue_frame(data, None),
            Err((QueueFrameFailure::Full, _))
        ));
        let mut channel = connection.make_channel(ChannelId(1), ChannelId(2), 2, 2);
        channel.write_all(b"x").await.expect("write failed");

        let mut flush = Box::pin(channel.flush());
        assert!(futures::poll!(flush.as_mut()).is_pending());
        assert!(connection_ref.send_frame(FramePing::new().into()));
        assert!(!connection_ref.is_closing());

        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        assert!(futures::poll!(flush.as_mut()).is_pending());
        assert!(matches!(
            connection.this_ref.shared.pop_frame(),
            Some(Frame::Ping(_))
        ));
        assert!(futures::poll!(flush.as_mut()).is_ready());
    }

    #[tokio::test]
    async fn command_queue_limit_closes_the_connection() {
        let limits = ConnectionLimits {
            max_queued_commands: 1,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let connection_ref = connection.make_ref();
        let (first_result_tx, _first_result_rx) = oneshot::channel();
        let (second_result_tx, _second_result_rx) = oneshot::channel();

        assert!(connection_ref.send_cmd(ConnectionCmd::OpenChannel {
            request: FrameChannelRequest::new(ChannelId::NULL, 1, 1, b"first"),
            result_tx: first_result_tx,
        }));
        assert!(!connection_ref.send_cmd(ConnectionCmd::OpenChannel {
            request: FrameChannelRequest::new(ChannelId::NULL, 1, 1, b"second"),
            result_tx: second_result_tx,
        }));
        let error = connection
            .next()
            .await
            .expect("connection ended without reporting queue overload")
            .expect_err("queue overload was not reported");
        assert!(matches!(error, ConnectionError::ResourceLimitExceeded(_)));
    }

    #[tokio::test]
    async fn excess_pending_channel_requests_are_rejected() {
        let limits = ConnectionLimits {
            max_channels: 2,
            max_pending_channel_requests: 1,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);

        let first = FrameChannelRequest::new(ChannelId(10), 1, 1, b"first").into();
        let event = connection
            .handle_frame(first)
            .expect("first request failed")
            .expect("first request was unexpectedly rejected");
        let ConnectionEvent::RequestChannel(first_request) = event else {
            panic!("expected a channel request");
        };

        let second = FrameChannelRequest::new(ChannelId(11), 1, 1, b"second").into();
        assert!(
            connection
                .handle_frame(second)
                .expect("second request caused a protocol error")
                .is_none()
        );
        assert_eq!(
            connection
                .this_ref
                .shared
                .pending_incoming_requests
                .load(atomic::Ordering::Acquire),
            1
        );

        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        let reject = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("excess request was not rejected");
        let Frame::ChannelReject(reject) = reject else {
            panic!("expected a channel rejection");
        };
        assert_eq!(reject.receiver_id(), ChannelId(11));

        drop(first_request);
        assert_eq!(
            connection
                .this_ref
                .shared
                .pending_incoming_requests
                .load(atomic::Ordering::Acquire),
            0
        );
    }

    /// Excess channel opens are rejected without terminating an otherwise healthy
    /// connection.
    #[tokio::test]
    async fn channel_request_rate_limit_is_non_fatal() {
        let limits = ConnectionLimits {
            max_channels: 2,
            max_pending_channel_requests: 2,
            max_channel_requests_per_second: 1,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);

        let first = connection
            .handle_frame(FrameChannelRequest::new(ChannelId(10), 1, 1, b"first").into())
            .expect("first request caused a protocol error")
            .expect("first request was rejected");
        assert!(matches!(first, ConnectionEvent::RequestChannel(_)));
        assert!(
            connection
                .handle_frame(FrameChannelRequest::new(ChannelId(11), 1, 1, b"second").into())
                .expect("rate-limited request caused a protocol error")
                .is_none()
        );
        assert!(!connection.closed);

        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        assert!(matches!(
            connection.this_ref.shared.pop_frame(),
            Some(Frame::ChannelReject(_))
        ));
    }

    #[tokio::test]
    async fn channel_requests_are_rejected_at_the_active_channel_limit() {
        let limits = ConnectionLimits {
            max_channels: 1,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let _channel = connection.make_channel(
            ChannelId(1),
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );

        let request = FrameChannelRequest::new(ChannelId(10), 1, 1, b"excess").into();
        assert!(
            connection
                .handle_frame(request)
                .expect("excess request caused a protocol error")
                .is_none()
        );
        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        assert!(matches!(
            connection.this_ref.shared.pop_frame(),
            Some(Frame::ChannelReject(_))
        ));
    }

    #[tokio::test]
    async fn peer_ping_rate_is_limited() {
        let limits = ConnectionLimits {
            max_peer_pings_per_second: 2,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);

        assert!(connection.handle_frame(FramePing::new().into()).is_ok());
        assert!(connection.handle_frame(FramePing::new().into()).is_ok());
        let error = connection
            .handle_frame(FramePing::new().into())
            .expect_err("excess ping was accepted");
        assert_eq!(error.0, "ping rate limit exceeded");
    }

    #[tokio::test]
    async fn oversized_channel_endpoint_is_rejected() {
        let limits = ConnectionLimits {
            max_control_payload_size: 4,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let request = FrameChannelRequest::new(ChannelId(10), 1, 1, b"12345").into();

        assert!(
            connection
                .handle_frame(request)
                .expect("oversized endpoint caused a protocol error")
                .is_none()
        );
        let _hello = connection
            .this_ref
            .shared
            .pop_frame()
            .expect("hello frame was not queued");
        assert!(matches!(
            connection.this_ref.shared.pop_frame(),
            Some(Frame::ChannelReject(_))
        ));
    }

    #[tokio::test]
    async fn oversized_incoming_frame_is_rejected_before_parsing() {
        let limits = ConnectionLimits {
            max_encoded_frame_size: FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE
                + CHANNEL_INITIAL_BYTE_CREDIT as usize,
            ..ConnectionLimits::default()
        };
        let (mut connection, mut peer) = in_memory_connection_with_limits(limits);
        peer.send(Bytes::from(vec![0; limits.max_encoded_frame_size + 1]))
            .await
            .expect("failed to send oversized frame");

        let error = connection
            .next()
            .await
            .expect("connection ended without reporting oversized frame")
            .expect_err("oversized frame was accepted");
        assert!(matches!(error, ConnectionError::ResourceLimitExceeded(_)));
    }

    #[tokio::test]
    async fn adaptive_receive_window_stops_at_configured_limit() {
        let limits = ConnectionLimits {
            max_receive_frame_credit: CHANNEL_INITIAL_FRAME_CREDIT,
            max_receive_byte_credit: 2 * CHANNEL_INITIAL_BYTE_CREDIT,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let local_id = ChannelId(1);
        let mut channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        *connection.this_ref.shared.smoothened_rtt.write() = Some(Duration::from_secs(1));

        let first_payload = vec![0; CHANNEL_INITIAL_BYTE_CREDIT as usize];
        connection
            .handle_frame(FrameChannelData::new(local_id, &first_payload).into())
            .expect("first data frame was rejected");
        channel
            .split_mut()
            .1
            .next()
            .await
            .expect("first chunk was not delivered");
        assert_eq!(channel.receive_window().1, 2 * CHANNEL_INITIAL_BYTE_CREDIT);

        let second_payload = vec![0; (2 * CHANNEL_INITIAL_BYTE_CREDIT) as usize];
        connection
            .handle_frame(FrameChannelData::new(local_id, &second_payload).into())
            .expect("second data frame was rejected");
        channel
            .split_mut()
            .1
            .next()
            .await
            .expect("second chunk was not delivered");
        assert_eq!(channel.receive_window().1, 2 * CHANNEL_INITIAL_BYTE_CREDIT);
    }

    #[tokio::test]
    async fn adaptive_receive_window_growth_saturates() {
        let limits = ConnectionLimits {
            max_receive_frame_credit: u32::MAX,
            max_receive_byte_credit: u32::MAX,
            ..ConnectionLimits::default()
        };
        let (mut connection, _peer) = in_memory_connection_with_limits(limits);
        let local_id = ChannelId(1);
        let mut channel = connection.make_channel(
            local_id,
            ChannelId(2),
            CHANNEL_INITIAL_FRAME_CREDIT,
            CHANNEL_INITIAL_BYTE_CREDIT,
        );
        *connection.this_ref.shared.smoothened_rtt.write() = Some(Duration::from_secs(1));
        channel.set_receive_window(u32::MAX / 2 + 1, 1);
        connection
            .handle_frame(FrameChannelData::new(local_id, b"x").into())
            .unwrap();
        channel
            .split_mut()
            .1
            .next()
            .await
            .expect("chunk was not delivered");
        assert_eq!(channel.receive_window(), (u32::MAX, u32::MAX));
    }
}
