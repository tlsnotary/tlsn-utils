use std::{
    cmp,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::task::AtomicWaker;

use crate::Config;

/// Connection-wide credit accounting.
///
/// The configured `max_connection_receive_window` bounds the total number of
/// bytes that may be in flight or buffered across all streams of one direction
/// of the connection. Per-stream windows remain caps for fairness, but a sender
/// must hold both stream and connection credit to send a data frame.
///
/// When the limit is `None`, connection-level flow control is disabled and all
/// operations are no-ops.
#[derive(Debug)]
pub(crate) struct ConnectionFlowController {
    enabled: bool,
    /// Upper bound on the send and receive windows (when `enabled`).
    limit: usize,
    /// Consumed bytes that must be returned before a connection update is sent.
    update_threshold: usize,
    /// Credit the peer has granted us for sending.
    send_window: AtomicUsize,
    /// Credit we have granted the peer for sending to us.
    receive_window: AtomicUsize,
    /// Bytes consumed by the application but not yet claimed for an update.
    uncredited: AtomicUsize,
    /// Credit already returned to `receive_window` and waiting to be announced
    /// to the peer in a session `WindowUpdate`.
    pending_update: AtomicUsize,
    driver_waker: Arc<AtomicWaker>,
}

impl ConnectionFlowController {
    pub(crate) fn new(config: &Config, driver_waker: Arc<AtomicWaker>) -> Self {
        let limit = config.max_connection_receive_window;
        let (enabled, limit, update_threshold) = match limit {
            Some(limit) => (true, limit, cmp::max(limit / 2, 1)),
            None => (false, 0, 0),
        };

        Self {
            enabled,
            limit,
            update_threshold,
            send_window: AtomicUsize::new(limit),
            receive_window: AtomicUsize::new(limit),
            uncredited: AtomicUsize::new(0),
            pending_update: AtomicUsize::new(0),
            driver_waker,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Reserve up to `max` bytes of connection send credit.
    ///
    /// Returns the number of bytes actually reserved, which may be smaller than
    /// `max`, or zero if no connection send credit is currently available.
    pub(crate) fn try_consume_send(&self, max: usize) -> usize {
        if !self.enabled {
            return max;
        }

        let mut current = self.send_window.load(Ordering::Acquire);
        loop {
            if current == 0 || max == 0 {
                return 0;
            }
            let take = cmp::min(current, max);
            match self.send_window.compare_exchange_weak(
                current,
                current - take,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return take,
                Err(actual) => current = actual,
            }
        }
    }

    /// Consume `n` bytes of connection receive credit, failing if the peer sent
    /// more than our connection receive window allows.
    pub(crate) fn try_consume_receive(&self, n: usize) -> bool {
        if !self.enabled || n == 0 {
            return true;
        }

        let mut current = self.receive_window.load(Ordering::Acquire);
        loop {
            if current < n {
                return false;
            }
            match self.receive_window.compare_exchange_weak(
                current,
                current - n,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Account for `n` bytes consumed by the application.
    ///
    /// Once enough bytes have been consumed, connection credit is returned to
    /// our receive window and staged for a session `WindowUpdate`.
    pub(crate) fn on_consumed(&self, n: usize) {
        if !self.enabled || n == 0 {
            return;
        }

        let prev = self.uncredited.fetch_add(n, Ordering::AcqRel);
        if prev.saturating_add(n) < self.update_threshold {
            return;
        }

        let credit = self.uncredited.swap(0, Ordering::AcqRel);
        if credit == 0 {
            return;
        }

        // Restore our advertised receive window before making the update
        // visible to the driver, so an update is never sent ahead of the
        // receive-side allowance it represents.
        let previous = self.receive_window.fetch_add(credit, Ordering::AcqRel);
        debug_assert!(
            previous + credit <= self.limit,
            "connection receive window exceeded configured limit"
        );
        self.pending_update.fetch_add(credit, Ordering::AcqRel);
        self.driver_waker.wake();
    }

    /// Add credit received from the peer to our connection send window.
    pub(crate) fn add_send_credit(&self, credit: usize) {
        if !self.enabled || credit == 0 {
            return;
        }

        let mut current = self.send_window.load(Ordering::Acquire);
        loop {
            let next = cmp::min(current.saturating_add(credit), self.limit);
            match self.send_window.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Take a chunk of pending connection credit to send as a session
    /// `WindowUpdate`.
    pub(crate) fn take_pending_update(&self) -> Option<u32> {
        if !self.enabled {
            return None;
        }

        let mut current = self.pending_update.load(Ordering::Acquire);
        while current != 0 {
            let take = cmp::min(current, u32::MAX as usize);
            match self.pending_update.compare_exchange_weak(
                current,
                current - take,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(take as u32),
                Err(actual) => current = actual,
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn send_window(&self) -> usize {
        self.send_window.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn receive_window(&self) -> usize {
        self.receive_window.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn pending_update(&self) -> usize {
        self.pending_update.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(limit: usize) -> ConnectionFlowController {
        let config = Config::builder()
            .max_connection_receive_window(Some(limit))
            .max_frame_size(limit)
            .build()
            .expect("valid config");
        ConnectionFlowController::new(&config, Arc::new(AtomicWaker::new()))
    }

    #[test]
    fn send_credit_is_shared_and_bounded() {
        let flow = controller(1000);
        assert_eq!(flow.try_consume_send(600), 600);
        assert_eq!(flow.send_window(), 400);
        assert_eq!(flow.try_consume_send(600), 400);
        assert_eq!(flow.try_consume_send(1), 0);

        // Updates are clamped to the configured limit.
        flow.add_send_credit(200);
        assert_eq!(flow.send_window(), 200);
        flow.add_send_credit(10_000);
        assert_eq!(flow.send_window(), 1000);
    }

    #[test]
    fn receive_credit_is_returned_after_half_window_consumed() {
        let flow = controller(1000);
        assert!(flow.try_consume_receive(600));
        assert_eq!(flow.receive_window(), 400);
        assert!(!flow.try_consume_receive(401));
        // Failed consumption must not alter the window.
        assert_eq!(flow.receive_window(), 400);

        flow.on_consumed(499);
        assert_eq!(flow.pending_update(), 0);
        flow.on_consumed(1);
        assert_eq!(flow.receive_window(), 900);
        assert_eq!(flow.pending_update(), 500);
        assert_eq!(flow.take_pending_update(), Some(500));
        assert_eq!(flow.pending_update(), 0);
        assert_eq!(flow.take_pending_update(), None);
    }

    #[test]
    fn disabled_connection_flow_control_is_a_noop() {
        let config = Config::builder()
            .max_connection_receive_window(None)
            .build()
            .expect("valid config");
        let flow = ConnectionFlowController::new(&config, Arc::new(AtomicWaker::new()));

        assert!(!flow.is_enabled());
        assert_eq!(flow.try_consume_send(1234), 1234);
        assert!(flow.try_consume_receive(usize::MAX));
        flow.on_consumed(usize::MAX);
        flow.add_send_credit(10);
        assert_eq!(flow.take_pending_update(), None);
    }
}
