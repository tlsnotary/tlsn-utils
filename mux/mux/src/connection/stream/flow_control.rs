use std::{cmp, sync::Arc};

use web_time::Instant;

use crate::{Config, connection::rtt::Rtt};

#[derive(Debug)]
pub(crate) struct FlowController {
    config: Arc<Config>,
    last_window_update: Instant,
    /// See [`Connection::rtt`].
    rtt: Rtt,
    receive_window: u32,
    max_receive_window: u32,
    send_window: u32,
}

impl FlowController {
    pub(crate) fn new(
        receive_window: u32,
        send_window: u32,
        rtt: Rtt,
        config: Arc<Config>,
    ) -> Self {
        let max_receive_window = config.stream_window();
        Self {
            receive_window,
            send_window,
            config,
            rtt,
            max_receive_window,
            last_window_update: Instant::now(),
        }
    }

    /// Calculate the number of additional window bytes the receiving side
    /// (local) should grant the sending side (remote) via a window update
    /// message.
    ///
    /// Returns `None` if too small to justify a window update message.
    pub(crate) fn next_window_update(&mut self, buffer_len: usize) -> Option<u32> {
        self.assert_invariants(buffer_len);

        let bytes_received = self.max_receive_window - self.receive_window;
        let mut next_window_update =
            bytes_received.saturating_sub(buffer_len.try_into().unwrap_or(u32::MAX));

        // Don't send an update in case half or more of the window is still available to
        // the sender.
        if next_window_update < self.max_receive_window / 2 {
            return None;
        }

        log::trace!(
            "received {} mb in {} seconds ({} mbit/s)",
            next_window_update as f64 / crate::MIB as f64,
            self.last_window_update.elapsed().as_secs_f64(),
            next_window_update as f64 / crate::MIB as f64 * 8.0
                / self.last_window_update.elapsed().as_secs_f64()
        );

        // Auto-tuning `max_receive_window`
        //
        // The ideal `max_receive_window` is equal to the bandwidth-delay-product (BDP),
        // thus allowing the remote sender to exhaust the entire available
        // bandwidth on a single stream. Choosing `max_receive_window` too small
        // prevents the remote sender from exhausting the available bandwidth.
        // Choosing `max_receive_window` to large is wasteful and delays
        // backpressure from the receiver to the sender on the stream.
        //
        // In case the remote sender has exhausted half or more of its credit in less
        // than 2 round-trips, try to double `max_receive_window`.
        //
        // For simplicity `max_receive_window` is never decreased.
        //
        // The connection-wide receive window is the hard memory bound; per-stream
        // windows are fairness caps, so a stream's maximum is bounded by the
        // configured connection window.
        //
        // This implementation is heavily influenced by QUIC. See document below for
        // rational on the above strategy.
        //
        // https://docs.google.com/document/d/1F2YfdDXKpy20WVKJueEf4abn_LVZHhMUMS5gX6Pgjl4/edit?usp=sharing
        if self.config.stream_receive_window.is_none()
            && self
                .rtt
                .get()
                .map(|rtt| self.last_window_update.elapsed() < rtt * 2)
                .unwrap_or(false)
        {
            // Ideally one can just double it:
            let doubled = self.max_receive_window.saturating_mul(2);

            // But one has to consider the configured connection limit, without
            // shrinking a window that already exceeds it (e.g. when the global
            // budget is smaller than the initial per-stream credit).
            let connection_limit = self
                .config
                .max_connection_receive_window
                .map(|n| cmp::min(n, u32::MAX as usize) as u32)
                .unwrap_or(u32::MAX);
            let new_max = cmp::min(doubled, cmp::max(connection_limit, self.max_receive_window));

            log::debug!(
                "old window_max: {} mb, new window_max: {} mb",
                self.max_receive_window as f64 / crate::MIB as f64,
                new_max as f64 / crate::MIB as f64
            );

            self.max_receive_window = new_max;

            // Recalculate `next_window_update` with the new `max_receive_window`.
            let bytes_received = self.max_receive_window - self.receive_window;
            next_window_update =
                bytes_received.saturating_sub(buffer_len.try_into().unwrap_or(u32::MAX));
        }

        self.last_window_update = Instant::now();
        self.receive_window += next_window_update;

        self.assert_invariants(buffer_len);

        Some(next_window_update)
    }

    fn assert_invariants(&self, buffer_len: usize) {
        if !cfg!(debug_assertions) {
            return;
        }

        let rtt = self.rtt.get();
        let stream_window = self.config.stream_window();
        let connection_limit = self
            .config
            .max_connection_receive_window
            .map(|n| cmp::min(n, u32::MAX as usize) as u32)
            .unwrap_or(u32::MAX);

        assert!(
            buffer_len <= self.max_receive_window as usize,
            "The current buffer size never exceeds the maximum stream receive window."
        );
        assert!(
            self.receive_window <= self.max_receive_window,
            "The current window never exceeds the maximum."
        );
        assert!(
            self.max_receive_window <= cmp::max(stream_window, connection_limit),
            "The per-stream maximum never exceeds the configured window limit."
        );
        if rtt.is_none() {
            assert_eq!(
                self.max_receive_window, stream_window,
                "The maximum is only increased iff an rtt measurement is available."
            );
        }
    }

    pub(crate) fn send_window(&self) -> u32 {
        self.send_window
    }

    pub(crate) fn consume_send_window(&mut self, i: u32) {
        self.send_window = self
            .send_window
            .checked_sub(i)
            .expect("not exceed send window");
    }

    pub(crate) fn increase_send_window_by(&mut self, i: u32) -> bool {
        let Some(next) = self.send_window.checked_add(i) else {
            return false;
        };
        self.send_window = next;
        true
    }

    pub(crate) fn receive_window(&self) -> u32 {
        self.receive_window
    }

    pub(crate) fn consume_receive_window(&mut self, i: u32) {
        self.receive_window = self
            .receive_window
            .checked_sub(i)
            .expect("not exceed receive window");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quickcheck::{GenRange, QuickCheck};
    use web_time::Duration;

    #[derive(Debug)]
    struct Input {
        controller: FlowController,
        buffer_len: usize,
    }

    #[cfg(test)]
    impl Clone for Input {
        fn clone(&self) -> Self {
            Self {
                controller: FlowController {
                    config: self.controller.config.clone(),
                    rtt: self.controller.rtt.clone(),
                    last_window_update: self.controller.last_window_update,
                    receive_window: self.controller.receive_window,
                    max_receive_window: self.controller.max_receive_window,
                    send_window: self.controller.send_window,
                },
                buffer_len: self.buffer_len,
            }
        }
    }

    impl quickcheck::Arbitrary for Input {
        fn arbitrary(g: &mut quickcheck::Gen) -> Self {
            let config = Arc::new(Config::arbitrary(g));
            let rtt = Rtt::arbitrary(g);

            let initial_window = config.stream_window();
            let connection_limit = config
                .max_connection_receive_window
                .map(|n| cmp::min(n, u32::MAX as usize) as u32)
                .unwrap_or(u32::MAX);
            let max_receive_window =
                if rtt.get().is_none() || config.stream_receive_window.is_some() {
                    initial_window
                } else {
                    let upper = cmp::max(initial_window, connection_limit);
                    if upper == initial_window {
                        initial_window
                    } else if upper == u32::MAX {
                        g.gen_range(initial_window..u32::MAX)
                    } else {
                        g.gen_range(initial_window..(upper + 1))
                    }
                };
            let receive_window = g.gen_range(0..max_receive_window);
            let buffer_len = g.gen_range(0..max_receive_window as usize);
            let last_window_update =
                Instant::now() - Duration::from_secs(g.gen_range(0..(60 * 60 * 24)));
            let send_window = g.gen_range(0..u32::MAX);

            Self {
                controller: FlowController {
                    rtt,
                    last_window_update,
                    config,
                    receive_window,
                    max_receive_window,
                    send_window,
                },
                buffer_len,
            }
        }
    }

    #[test]
    fn next_window_update() {
        fn property(
            Input {
                mut controller,
                buffer_len,
            }: Input,
        ) {
            controller.next_window_update(buffer_len);
        }

        QuickCheck::new().quickcheck(property as fn(_))
    }
}
