//! Track one outstanding Ping from queueing through receipt of its Pong.
//!
//! The write deadline covers both queueing and flushing. Only a successful
//! flush starts the response deadline. A peer can answer before the local
//! transport reports the flush, in which case neither deadline remains active.

use std::pin::Pin;
use std::task::Context;
use std::time::Duration;
use std::time::Instant;

use tokio::time;

use crate::ConnectionLimits;
use crate::DeadlineExceeded;
use crate::ProtocolViolation;

/// Ping schedule and the single deadline active for the outstanding exchange.
#[derive(Debug)]
pub(crate) struct Liveness {
    interval: time::Interval,
    state: State,
    timer: Pin<Box<time::Sleep>>,
    write_timeout: Duration,
    pong_timeout: Duration,
}

#[derive(Debug)]
enum State {
    Idle,
    Queued,
    Flushing(Instant),
    AwaitingPong(Instant),
}

/// The phase whose timeout fired before the driver polled the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deadline {
    Write,
    Pong,
}

impl Liveness {
    pub(crate) fn new(limits: &ConnectionLimits) -> Self {
        let mut interval = time::interval_at(
            time::Instant::now() + limits.ping_interval,
            limits.ping_interval,
        );
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        Self {
            interval,
            state: State::Idle,
            timer: Box::pin(time::sleep(limits.ping_write_timeout)),
            write_timeout: limits.ping_write_timeout,
            pong_timeout: limits.pong_timeout,
        }
    }

    /// Queue a Ping when due. A full priority queue terminates the connection.
    pub(crate) fn poll_ping(&mut self, cx: &mut Context<'_>, enqueue: impl FnOnce() -> bool) {
        if matches!(self.state, State::Idle) && self.interval.poll_tick(cx).is_ready() {
            self.interval.reset();
            if enqueue() {
                self.state = State::Queued;
                self.arm(cx, self.write_timeout);
            }
        }
    }

    /// Start measuring the round trip when the transport accepts the Ping.
    pub(crate) fn ping_sent(&mut self) {
        // Only a Ping queued by this timer owns its write deadline.
        if matches!(self.state, State::Queued) {
            self.state = State::Flushing(Instant::now());
        }
    }

    /// Switch to the response deadline unless the peer has already replied.
    pub(crate) fn transport_flushed(&mut self, cx: &mut Context<'_>) {
        if let State::Flushing(sent) = self.state {
            self.state = State::AwaitingPong(sent);
            self.arm(cx, self.pong_timeout);
        }
    }

    /// Return the round trip time measured from handoff to the transport.
    pub(crate) fn pong_received(&mut self) -> Result<Duration, ProtocolViolation> {
        let sent = match self.state {
            State::Flushing(sent) | State::AwaitingPong(sent) => sent,
            State::Idle | State::Queued => {
                return Err(ProtocolViolation("received pong but no ping has been sent"));
            }
        };
        self.state = State::Idle;
        Ok(sent.elapsed())
    }

    /// Register for a wakeup and capture the expired phase for the end of this poll.
    pub(crate) fn poll_expired(&mut self, cx: &mut Context<'_>) -> Option<Deadline> {
        let deadline = self.deadline()?;
        self.timer.as_mut().poll(cx).is_ready().then_some(deadline)
    }

    /// A flush or Pong in this poll can retire a previously expired deadline.
    pub(crate) fn check_deadline(&self, expired: Option<Deadline>) -> Result<(), DeadlineExceeded> {
        match expired.filter(|deadline| Some(*deadline) == self.deadline()) {
            Some(Deadline::Write) => Err(DeadlineExceeded(
                "transport did not flush ping before the deadline",
            )),
            Some(Deadline::Pong) => Err(DeadlineExceeded(
                "peer did not answer ping before the deadline",
            )),
            None => Ok(()),
        }
    }

    fn deadline(&self) -> Option<Deadline> {
        match self.state {
            State::Idle => None,
            State::Queued | State::Flushing(_) => Some(Deadline::Write),
            State::AwaitingPong(_) => Some(Deadline::Pong),
        }
    }

    fn arm(&mut self, cx: &mut Context<'_>, timeout: Duration) {
        self.timer.as_mut().reset(time::Instant::now() + timeout);
        let _ = self.timer.as_mut().poll(cx);
    }
}
