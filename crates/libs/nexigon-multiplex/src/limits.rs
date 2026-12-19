//! Resource budgets and deadlines for a multiplex connection.

use std::time::Duration;

use crate::frames::FrameChannelData;

/// Factor for converting `KiB` to bytes.
pub(crate) const KIB: u64 = 1024;
/// Factor for converting `MiB` to bytes.
pub(crate) const MIB: u64 = KIB * 1024;

/// Maximum frame credits for a channel.
const CHANNEL_MAX_FRAME_CREDIT: u32 = 1024;
/// Maximum byte credits for a channel.
const CHANNEL_MAX_BYTE_CREDIT: u32 = MIB as u32;
/// Initial frame credits advertised for a channel.
pub(crate) const CHANNEL_INITIAL_FRAME_CREDIT: u32 = 128;
/// Initial byte credits advertised for a channel.
pub(crate) const CHANNEL_INITIAL_BYTE_CREDIT: u32 = (16 * KIB) as u32;

/// Resource limits for a multiplex connection.
///
/// The initial channel credits are fixed by the legacy protocol implementation. The
/// configurable receive-credit ceilings therefore apply only to subsequent window growth.
/// Requests beyond the channel and pending-request limits are rejected. Exceeding a hard
/// queue or frame-size limit terminates the connection instead of dropping protocol
/// frames. Excess channel-open requests are rejected without closing the connection.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionLimits {
    /// Maximum time allowed for the peer's initial Hello frame.
    pub handshake_timeout: Duration,
    /// Interval between connection liveness probes after the handshake.
    pub ping_interval: Duration,
    /// Maximum time for a queued Ping to be flushed to the transport.
    pub ping_write_timeout: Duration,
    /// Maximum time to wait for a Pong after the Ping is flushed.
    pub pong_timeout: Duration,
    /// Maximum number of simultaneously open channels.
    pub max_channels: usize,
    /// Maximum number of channel requests waiting for a response.
    pub max_pending_channel_requests: usize,
    /// Maximum number of commands queued by connection references.
    pub max_queued_commands: usize,
    /// Maximum number of frames waiting to be written to the transport.
    pub max_queued_frames: usize,
    /// Maximum encoded size of all frames waiting to be written to the transport.
    pub max_queued_frame_bytes: usize,
    /// Outgoing queue slots unavailable to data frames and reserved for control traffic.
    pub reserved_control_queue_frames: usize,
    /// Outgoing queue bytes unavailable to data frames and reserved for control traffic.
    pub reserved_control_queue_bytes: usize,
    /// Maximum size of one encoded frame.
    pub max_encoded_frame_size: usize,
    /// Maximum receive window for frames on one channel.
    pub max_receive_frame_credit: u32,
    /// Maximum receive window for bytes on one channel.
    pub max_receive_byte_credit: u32,
    /// Maximum number of multiplex ping frames accepted per second.
    pub max_peer_pings_per_second: u32,
    /// Maximum number of channel requests accepted per second.
    pub max_channel_requests_per_second: u32,
    /// Maximum number of non-data protocol frames accepted per second.
    pub max_control_frames_per_second: u32,
    /// Maximum variable-sized payload carried by a control frame.
    pub max_control_payload_size: usize,
    /// Maximum number of frames for unknown channels accepted per second.
    pub max_unknown_channel_frames_per_second: u32,
    /// Maximum number of recently closed channel IDs retained for late-frame handling.
    pub max_closed_channel_tombstones: usize,
    /// Maximum number of incoming frames processed in one poll.
    pub max_frames_processed_per_poll: usize,
}

impl ConnectionLimits {
    /// Bound aggregate receive byte credit across all configured channels.
    ///
    /// The bound must accommodate the fixed legacy initial window for every channel.
    /// A channel may advertise less than the current per-channel maximum after this call.
    ///
    /// # Panics
    ///
    /// Panics when `max_aggregate_byte_credit` cannot accommodate every channel's
    /// fixed initial byte credit or the channel count is zero.
    pub fn bound_aggregate_receive_byte_credit(&mut self, max_aggregate_byte_credit: usize) {
        assert!(self.max_channels > 0, "max_channels must not be zero");
        let per_channel = max_aggregate_byte_credit / self.max_channels;
        assert!(
            per_channel >= CHANNEL_INITIAL_BYTE_CREDIT as usize,
            "aggregate receive byte credit must accommodate every initial channel window"
        );
        let per_channel = u32::try_from(per_channel).unwrap_or(u32::MAX);
        self.max_receive_byte_credit = self.max_receive_byte_credit.min(per_channel);
    }

    /// Validate the limits.
    pub(crate) fn validate(self) {
        let minimum_frame_size =
            FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE + CHANNEL_INITIAL_BYTE_CREDIT as usize;
        assert!(
            !self.handshake_timeout.is_zero(),
            "handshake_timeout must not be zero"
        );
        assert!(
            !self.ping_interval.is_zero(),
            "ping_interval must not be zero"
        );
        assert!(
            !self.ping_write_timeout.is_zero(),
            "ping_write_timeout must not be zero"
        );
        assert!(
            !self.pong_timeout.is_zero(),
            "pong_timeout must not be zero"
        );
        assert!(self.max_channels > 0, "max_channels must not be zero");
        assert!(
            self.max_pending_channel_requests > 0,
            "max_pending_channel_requests must not be zero"
        );
        assert!(
            self.max_queued_commands > 0,
            "max_queued_commands must not be zero"
        );
        assert!(
            self.max_queued_frames > 0,
            "max_queued_frames must not be zero"
        );
        assert!(
            self.reserved_control_queue_frames < self.max_queued_frames,
            "reserved_control_queue_frames must leave room for channel data"
        );
        assert!(
            self.max_encoded_frame_size >= minimum_frame_size,
            "max_encoded_frame_size must accommodate the legacy initial window"
        );
        assert!(
            self.max_queued_frame_bytes >= self.max_encoded_frame_size,
            "max_queued_frame_bytes must accommodate one maximum-sized frame"
        );
        assert!(
            self.reserved_control_queue_bytes < self.max_queued_frame_bytes,
            "reserved_control_queue_bytes must leave room for channel data"
        );
        assert!(
            self.max_queued_frame_bytes - self.reserved_control_queue_bytes
                >= self.max_encoded_frame_size,
            "the data portion of the outgoing queue must accommodate one maximum-sized frame"
        );
        assert!(
            self.max_receive_frame_credit >= CHANNEL_INITIAL_FRAME_CREDIT,
            "max_receive_frame_credit must preserve the legacy initial window"
        );
        assert!(
            self.max_receive_byte_credit >= CHANNEL_INITIAL_BYTE_CREDIT,
            "max_receive_byte_credit must preserve the legacy initial window"
        );
        assert!(
            self.max_peer_pings_per_second > 0,
            "max_peer_pings_per_second must not be zero"
        );
        assert!(
            self.max_channel_requests_per_second > 0,
            "max_channel_requests_per_second must not be zero"
        );
        assert!(
            self.max_control_frames_per_second > 0,
            "max_control_frames_per_second must not be zero"
        );
        assert!(
            self.max_unknown_channel_frames_per_second > 0,
            "max_unknown_channel_frames_per_second must not be zero"
        );
        assert!(
            self.max_closed_channel_tombstones > 0,
            "max_closed_channel_tombstones must not be zero"
        );
        assert!(
            self.max_frames_processed_per_poll > 0,
            "max_frames_processed_per_poll must not be zero"
        );
        assert!(
            self.max_control_payload_size <= self.max_encoded_frame_size,
            "max_control_payload_size must not exceed max_encoded_frame_size"
        );
    }

    /// Maximum payload size emitted in one channel data frame.
    pub(crate) fn max_channel_payload_size(self) -> usize {
        self.max_encoded_frame_size - FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE
    }
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(5),
            ping_write_timeout: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(15),
            max_channels: 32,
            max_pending_channel_requests: 16,
            max_queued_commands: 256,
            max_queued_frames: 1024,
            max_queued_frame_bytes: (8 * MIB) as usize,
            reserved_control_queue_frames: 64,
            reserved_control_queue_bytes: (512 * KIB) as usize,
            max_encoded_frame_size: MIB as usize + FrameChannelData::<Vec<u8>>::MIN_FRAME_SIZE,
            max_receive_frame_credit: CHANNEL_MAX_FRAME_CREDIT,
            max_receive_byte_credit: CHANNEL_MAX_BYTE_CREDIT,
            max_peer_pings_per_second: 8,
            max_channel_requests_per_second: 64,
            max_control_frames_per_second: 8192,
            max_control_payload_size: 4 * KIB as usize,
            max_unknown_channel_frames_per_second: 128,
            max_closed_channel_tombstones: 256,
            max_frames_processed_per_poll: 256,
        }
    }
}
