// Copyright (c) 2018-2019 Parity Technologies (UK) Ltd.
// Modifications Copyright (c) 2026 TLSNotary
//
// Licensed under the Apache License, Version 2.0 or MIT license, at your
// option.
//
// A copy of the Apache License, Version 2.0 is included in the software as
// LICENSE-APACHE and a copy of the MIT license is included in the software
// as LICENSE-MIT. You may also obtain a copy of the Apache License, Version 2.0
// at https://www.apache.org/licenses/LICENSE-2.0 and a copy of the MIT license
// at https://opensource.org/licenses/MIT.

//! A multiplexing library for TLSNotary.
//!
//! It multiplexes independent I/O streams over reliable, ordered connections,
//! such as TCP/IP.
//!
//! The two primary objects, clients of this crate interact with, are:
//!
//! - [`Connection`], which wraps the underlying I/O resource, e.g. a socket,
//!   and provides methods for opening outbound or accepting inbound streams.
//! - [`Stream`], which implements [`futures::io::AsyncRead`] and
//!   [`futures::io::AsyncWrite`].

#![forbid(unsafe_code)]

mod chunks;
mod error;
mod frame;

pub(crate) mod connection;
mod tagged_stream;
mod traffic;

pub use crate::{
    connection::{Connection, Handle, Stream},
    error::ConnectionError,
    frame::{
        FrameDecodeError,
        header::{HeaderDecodeError, StreamId},
    },
    traffic::Traffic,
};

const KIB: usize = 1024;
const MIB: usize = KIB * 1024;

pub const DEFAULT_CREDIT: u32 = 256 * KIB as u32;

/// Default connection-wide receive budget, shared by all streams.
const DEFAULT_CONNECTION_RECEIVE_WINDOW: usize = 4 * MIB;

pub type Result<T> = std::result::Result<T, ConnectionError>;

/// Default maximum payload size of a data frame, on both send and receive.
/// Larger writes are split into multiple frames.
///
/// This implementation restricts the size to:
///
/// 1. Reduce delays sending time-sensitive frames, e.g. window updates.
/// 2. Minimize head-of-line blocking across streams.
/// 3. Enable better interleaving of send and receive operations, as each is
///    carried out atomically instead of concurrently with its respective
///    counterpart.
const DEFAULT_MAX_FRAME_SIZE: usize = 16 * KIB;

/// Global failsafe upper bound on the maximum data frame payload size.
///
/// This caps the per-frame allocation a receiver can be made to perform even if
/// misconfigured. It is the absolute ceiling for
/// [`ConfigBuilder::max_frame_size`].
pub const MAX_FRAME_SIZE: usize = MIB;

/// Multiplexer configuration.
///
/// The default configuration values are as follows:
///
/// - connection-wide receive window = 4 MiB
/// - stream receive window = auto-tuned from 256 KiB up to the connection window
/// - max. number of streams = 512
/// - read after close = true
/// - max frame size = 16 KiB
/// - close sync = false
/// - keep alive = false
#[derive(Debug, Clone)]
pub struct Config {
    max_connection_receive_window: Option<usize>,
    stream_receive_window: Option<usize>,
    max_num_streams: usize,
    read_after_close: bool,
    max_frame_size: usize,
    pub(crate) close_sync: bool,
    keep_alive: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_connection_receive_window: Some(DEFAULT_CONNECTION_RECEIVE_WINDOW),
            stream_receive_window: None,
            max_num_streams: 512,
            read_after_close: true,
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            close_sync: false,
            keep_alive: false,
        }
    }
}

impl Config {
    /// Creates a new [`ConfigBuilder`], initialized with the default
    /// configuration.
    ///
    /// The builder validates cross-field invariants at [`ConfigBuilder::build`]
    /// time and returns a [`ConfigError`] instead of panicking.
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder::default()
    }

    /// Returns the initial per-stream window size.
    ///
    /// When [`ConfigBuilder::stream_receive_window`] is set, every stream starts
    /// with that fixed window and auto-tuning is disabled. Otherwise streams
    /// start at [`DEFAULT_CREDIT`] capped by the connection window and
    /// auto-tune up to the connection budget.
    pub(crate) fn stream_window(&self) -> u32 {
        self.stream_receive_window
            .map(|n| n as u32)
            .unwrap_or_else(|| {
                let default = match self.max_connection_receive_window {
                    Some(window) => window.min(u32::MAX as usize) as u32,
                    None => u32::MAX,
                };
                DEFAULT_CREDIT.min(default)
            })
    }
}

/// The error returned when a [`Config`] cannot be built.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The configured `max_connection_receive_window` is zero, which would
    /// permanently block any received data.
    ReceiveWindowZero,
    /// The configured `max_connection_receive_window` does not fit in the
    /// 32-bit credit field of a `WindowUpdate` frame.
    ReceiveWindowTooLarge {
        /// The configured connection receive window, in bytes.
        max_connection_receive_window: usize,
        /// The maximum supported connection receive window, in bytes.
        max_supported: usize,
    },
    /// The configured `stream_receive_window` is zero, which would permanently
    /// block any received data on every stream.
    StreamReceiveWindowZero,
    /// The configured `stream_receive_window` does not fit in the 32-bit
    /// credit field of a `WindowUpdate` frame.
    StreamReceiveWindowTooLarge {
        /// The configured stream receive window, in bytes.
        stream_receive_window: usize,
        /// The maximum supported stream receive window, in bytes.
        max_supported: usize,
    },
    /// The configured `max_frame_size` is zero, which would reject all
    /// non-empty data frames.
    MaxFrameSizeZero,
    /// The configured `max_frame_size` exceeds the global failsafe limit.
    MaxFrameSizeTooLarge {
        /// The configured maximum frame payload size, in bytes.
        max_frame_size: usize,
        /// The maximum supported frame payload size, in bytes.
        max_supported: usize,
    },
    /// The configured `max_frame_size` exceeds the connection receive window.
    MaxFrameSizeExceedsConnectionWindow {
        /// The configured maximum frame payload size, in bytes.
        max_frame_size: usize,
        /// The configured connection receive window, in bytes.
        max_connection_receive_window: usize,
    },
    /// The configured `stream_receive_window` exceeds the connection receive
    /// window.
    StreamReceiveWindowExceedsConnectionWindow {
        /// The configured stream receive window, in bytes.
        stream_receive_window: usize,
        /// The configured connection receive window, in bytes.
        max_connection_receive_window: usize,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::ReceiveWindowZero => {
                write!(
                    f,
                    "`max_connection_receive_window` must be greater than zero"
                )
            }
            ConfigError::ReceiveWindowTooLarge {
                max_connection_receive_window,
                max_supported,
            } => write!(
                f,
                "`max_connection_receive_window` ({max_connection_receive_window} bytes) exceeds \
                 the maximum supported window of {max_supported} bytes"
            ),
            ConfigError::StreamReceiveWindowZero => {
                write!(f, "`stream_receive_window` must be greater than zero")
            }
            ConfigError::StreamReceiveWindowTooLarge {
                stream_receive_window,
                max_supported,
            } => write!(
                f,
                "`stream_receive_window` ({stream_receive_window} bytes) exceeds \
                 the maximum supported window of {max_supported} bytes"
            ),
            ConfigError::MaxFrameSizeZero => {
                write!(f, "`max_frame_size` must be greater than zero")
            }
            ConfigError::MaxFrameSizeTooLarge {
                max_frame_size,
                max_supported,
            } => write!(
                f,
                "`max_frame_size` ({max_frame_size} bytes) exceeds \
                 the maximum supported frame size of {max_supported} bytes"
            ),
            ConfigError::MaxFrameSizeExceedsConnectionWindow {
                max_frame_size,
                max_connection_receive_window,
            } => write!(
                f,
                "`max_frame_size` ({max_frame_size} bytes) exceeds \
                 `max_connection_receive_window` ({max_connection_receive_window} bytes)"
            ),
            ConfigError::StreamReceiveWindowExceedsConnectionWindow {
                stream_receive_window,
                max_connection_receive_window,
            } => write!(
                f,
                "`stream_receive_window` ({stream_receive_window} bytes) exceeds \
                 `max_connection_receive_window` ({max_connection_receive_window} bytes)"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// A builder for [`Config`].
#[derive(Debug, Clone, Default)]
pub struct ConfigBuilder {
    config: Config,
}

impl ConfigBuilder {
    /// Set the connection-wide receive window shared by all streams.
    ///
    /// This is the hard bound on the total number of bytes that may be in
    /// flight or buffered for this connection: every `DATA` frame consumes
    /// both its stream's window and this connection window, and application
    /// reads replenish both. Per-stream windows remain fairness caps: each
    /// stream window is capped at this budget, while the sum of stream windows
    /// may exceed it without increasing memory usage.
    ///
    /// The window of a stream starts at 256 KiB and is increased (auto-tuned)
    /// based on the connection's round-trip time and the stream's bandwidth
    /// (striving for the bandwidth-delay-product), bounded by this connection
    /// budget.
    ///
    /// Both peers must configure the same value: a peer uses its local value as
    /// its initial connection send window. A mismatch can cause protocol errors.
    ///
    /// Must be greater than zero, at most `u32::MAX`, and at least
    /// [`max_frame_size`](Self::max_frame_size); otherwise
    /// [`build`](Self::build) fails. Set to `None` to disable the
    /// connection-level limit entirely (per-stream windows still apply).
    ///
    /// ## DOS attack mitigation
    ///
    /// A remote node (attacker) might open many streams or send large bursts
    /// trying to make the local node run out of memory. Because every stream's
    /// data draws from this single connection-wide budget, the attacker cannot
    /// multiply the receiver's buffering by opening more streams. Choose a
    /// value consistent with the local memory budget.
    pub fn max_connection_receive_window(mut self, n: Option<usize>) -> Self {
        self.config.max_connection_receive_window = n;
        self
    }

    /// Set a fixed per-stream receive window shared by every stream.
    ///
    /// When set, each stream starts with this receive and send window and
    /// per-stream auto-tuning is disabled. The connection-wide window still
    /// bounds the total bytes in flight or buffered across all streams, so the
    /// sum of per-stream windows may exceed the connection budget, but no
    /// individual stream window may exceed it.
    ///
    /// Both peers must configure the same value. Must be greater than zero,
    /// at most `u32::MAX`, and no larger than a configured
    /// `max_connection_receive_window`; otherwise [`build`](Self::build)
    /// fails. Set to `None` (the default) to start at 256 KiB (capped by the
    /// connection window) and auto-tune up to the connection budget.
    pub fn stream_receive_window(mut self, n: Option<usize>) -> Self {
        self.config.stream_receive_window = n;
        self
    }

    /// Set the max. number of streams per connection.
    ///
    /// Clamped to at least 1: a stream becomes active on the wire only after
    /// claiming one of these slots, so a limit of 0 would make every write
    /// block forever.
    ///
    /// The limit is enforced as write backpressure: a write to a stream that
    /// is not yet active on the wire blocks until a slot frees. An application
    /// that holds more than this many streams active concurrently — and needs
    /// progress on all of them to make progress at all — will therefore
    /// deadlock; size the limit above the application's maximum number of
    /// mutually-dependent concurrent streams.
    ///
    /// Streams the peer opens implicitly — including ones the peer has already
    /// closed — hold a slot until a local handle claims them and is dropped;
    /// their data is never discarded. It is the application's responsibility
    /// to open streams deterministically on both sides so every peer-opened
    /// stream is eventually claimed.
    pub fn max_num_streams(mut self, n: usize) -> Self {
        self.config.max_num_streams = n.max(1);
        self
    }

    /// Allow or disallow streams to read from buffered data after
    /// the connection has been closed.
    pub fn read_after_close(mut self, b: bool) -> Self {
        self.config.read_after_close = b;
        self
    }

    /// Set the maximum payload size of a data frame, in bytes.
    ///
    /// Writes larger than this are split into multiple frames, and inbound
    /// data frames larger than this are rejected before their body is
    /// allocated.
    ///
    /// Both peers must configure the same value: a frame exceeding the
    /// receiver's configured limit is rejected as a protocol error, and the
    /// value is not negotiated on the wire.
    ///
    /// Defaults to 16 KiB. Must be greater than zero, at most
    /// [`MAX_FRAME_SIZE`] (1 MiB), and no larger than a configured
    /// `max_connection_receive_window`; otherwise [`build`](Self::build)
    /// fails.
    pub fn max_frame_size(mut self, n: usize) -> Self {
        self.config.max_frame_size = n;
        self
    }

    /// Enable or disable synchronized close.
    ///
    /// When enabled, the initiating side will wait for a GoAway reply before
    /// completing the close. The receiving side will send a GoAway reply before
    /// closing.
    pub fn close_sync(mut self, b: bool) -> Self {
        self.config.close_sync = b;
        self
    }

    /// Enable or disable keep-alive pings.
    ///
    /// Note: This is currently a placeholder and has no effect.
    pub fn keep_alive(mut self, b: bool) -> Self {
        self.config.keep_alive = b;
        self
    }

    /// Builds the [`Config`], validating it.
    ///
    /// Returns a [`ConfigError`] if either receive window is zero or exceeds
    /// the 32-bit `WindowUpdate` credit range, if `max_frame_size` is zero or
    /// exceeds [`MAX_FRAME_SIZE`], or if `max_frame_size` or
    /// `stream_receive_window` exceeds a configured connection receive window.
    pub fn build(self) -> std::result::Result<Config, ConfigError> {
        if let Some(window) = self.config.max_connection_receive_window {
            if window == 0 {
                return Err(ConfigError::ReceiveWindowZero);
            }
            let max_supported = u32::MAX as usize;
            if window > max_supported {
                return Err(ConfigError::ReceiveWindowTooLarge {
                    max_connection_receive_window: window,
                    max_supported,
                });
            }
        }

        if let Some(window) = self.config.stream_receive_window {
            if window == 0 {
                return Err(ConfigError::StreamReceiveWindowZero);
            }
            let max_supported = u32::MAX as usize;
            if window > max_supported {
                return Err(ConfigError::StreamReceiveWindowTooLarge {
                    stream_receive_window: window,
                    max_supported,
                });
            }
        }

        if self.config.max_frame_size == 0 {
            return Err(ConfigError::MaxFrameSizeZero);
        }
        if self.config.max_frame_size > MAX_FRAME_SIZE {
            return Err(ConfigError::MaxFrameSizeTooLarge {
                max_frame_size: self.config.max_frame_size,
                max_supported: MAX_FRAME_SIZE,
            });
        }
        if let Some(window) = self.config.max_connection_receive_window {
            if self.config.max_frame_size > window {
                return Err(ConfigError::MaxFrameSizeExceedsConnectionWindow {
                    max_frame_size: self.config.max_frame_size,
                    max_connection_receive_window: window,
                });
            }
            if let Some(stream_window) = self.config.stream_receive_window
                && stream_window > window
            {
                return Err(ConfigError::StreamReceiveWindowExceedsConnectionWindow {
                    stream_receive_window: stream_window,
                    max_connection_receive_window: window,
                });
            }
        }

        Ok(self.config)
    }
}

// Check that we can safely cast a `usize` to a `u64`.
static_assertions::const_assert! {
    std::mem::size_of::<usize>() <= std::mem::size_of::<u64>()
}

// Check that we can safely cast a `u32` to a `usize`.
static_assertions::const_assert! {
    std::mem::size_of::<u32>() <= std::mem::size_of::<usize>()
}

#[cfg(test)]
impl quickcheck::Arbitrary for Config {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        use quickcheck::GenRange;

        let max_num_streams = g.gen_range(0..u16::MAX as usize);
        // Keep generated windows within the 32-bit WindowUpdate range.
        let max_receive_window = (16 * MIB).min(u32::MAX as usize);
        let max_connection_receive_window = if bool::arbitrary(g) {
            Some(g.gen_range(1..max_receive_window))
        } else {
            None
        };
        // Keep the generated config valid: the connection cap must fit at
        // least one maximum-size frame.
        let max_frame_size = match max_connection_receive_window {
            Some(window) => g.gen_range(1..(window.min(MAX_FRAME_SIZE) + 1)),
            None => g.gen_range(1..MAX_FRAME_SIZE),
        };
        let stream_receive_window = if bool::arbitrary(g) {
            let upper = (4 * MIB).min(u32::MAX as usize);
            let upper = match max_connection_receive_window {
                Some(window) => upper.min(window),
                None => upper,
            };
            Some(g.gen_range(1..(upper + 1)))
        } else {
            None
        };

        Config {
            max_connection_receive_window,
            stream_receive_window,
            max_num_streams,
            read_after_close: bool::arbitrary(g),
            max_frame_size,
            close_sync: bool::arbitrary(g),
            keep_alive: bool::arbitrary(g),
        }
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    const CREDIT: usize = DEFAULT_CREDIT as usize;

    #[test]
    fn builder_default_equals_config_default() {
        let built = Config::builder().build().expect("default config is valid");
        let default = Config::default();

        assert_eq!(
            built.max_connection_receive_window,
            default.max_connection_receive_window
        );
        assert_eq!(built.stream_receive_window, default.stream_receive_window);
        assert_eq!(built.max_num_streams, default.max_num_streams);
        assert_eq!(built.read_after_close, default.read_after_close);
        assert_eq!(built.max_frame_size, default.max_frame_size);
        assert_eq!(built.close_sync, default.close_sync);
        assert_eq!(built.keep_alive, default.keep_alive);
    }

    #[test]
    fn max_frame_size_is_configurable_and_validated() {
        let cfg = Config::builder()
            .max_frame_size(32 * KIB)
            .build()
            .expect("valid config");
        assert_eq!(cfg.max_frame_size, 32 * KIB);

        assert_eq!(
            Config::builder()
                .max_frame_size(MAX_FRAME_SIZE)
                .build()
                .expect("global failsafe is valid")
                .max_frame_size,
            MAX_FRAME_SIZE
        );

        assert_eq!(
            Config::builder()
                .max_frame_size(0)
                .build()
                .expect_err("zero frame size must fail"),
            ConfigError::MaxFrameSizeZero
        );

        assert_eq!(
            Config::builder()
                .max_frame_size(MAX_FRAME_SIZE + 1)
                .build()
                .expect_err("frame size above failsafe must fail"),
            ConfigError::MaxFrameSizeTooLarge {
                max_frame_size: MAX_FRAME_SIZE + 1,
                max_supported: MAX_FRAME_SIZE,
            }
        );
    }

    #[test]
    fn max_frame_size_cannot_exceed_connection_window() {
        let cfg = Config::builder()
            .max_connection_receive_window(Some(16 * KIB))
            .max_frame_size(16 * KIB)
            .build()
            .expect("frame size equal to connection window is valid");
        assert_eq!(cfg.max_frame_size, 16 * KIB);
        assert_eq!(cfg.max_connection_receive_window, Some(16 * KIB));

        assert_eq!(
            Config::builder()
                .max_connection_receive_window(Some(8 * KIB))
                .max_frame_size(16 * KIB)
                .build()
                .expect_err("frame size above connection window must fail"),
            ConfigError::MaxFrameSizeExceedsConnectionWindow {
                max_frame_size: 16 * KIB,
                max_connection_receive_window: 8 * KIB,
            }
        );

        Config::builder()
            .max_connection_receive_window(None)
            .max_frame_size(MAX_FRAME_SIZE)
            .build()
            .expect("disabled connection window is always valid");
    }

    #[test]
    fn connection_window_may_be_smaller_than_sum_of_stream_windows() {
        let cfg = Config::builder()
            .max_num_streams(512)
            .max_connection_receive_window(Some(2 * CREDIT))
            .build()
            .expect("connection budget is independent of max_num_streams");

        assert_eq!(cfg.max_num_streams, 512);
        assert_eq!(cfg.max_connection_receive_window, Some(2 * CREDIT));
    }

    #[test]
    fn zero_connection_window_is_an_error() {
        let err = Config::builder()
            .max_connection_receive_window(Some(0))
            .build()
            .expect_err("zero connection window must fail");

        assert_eq!(err, ConfigError::ReceiveWindowZero);
    }

    #[test]
    fn oversized_connection_window_is_an_error() {
        if usize::MAX <= u32::MAX as usize {
            return;
        }
        let too_large = u32::MAX as usize + 1;
        let err = Config::builder()
            .max_connection_receive_window(Some(too_large))
            .build()
            .expect_err("window above u32::MAX must fail");

        assert_eq!(
            err,
            ConfigError::ReceiveWindowTooLarge {
                max_connection_receive_window: too_large,
                max_supported: u32::MAX as usize,
            }
        );
    }

    #[test]
    fn unlimited_window_is_always_valid() {
        Config::builder()
            .max_num_streams(usize::MAX)
            .max_connection_receive_window(None)
            .build()
            .expect("`None` disables the limit and is valid for any stream count");
    }

    #[test]
    fn zero_streams_is_clamped_to_one() {
        let cfg = Config::builder()
            .max_num_streams(0)
            .build()
            .expect("valid config");

        assert_eq!(cfg.max_num_streams, 1);
    }

    #[test]
    fn stream_window_is_configurable_and_validated() {
        let window = 10 * MIB;
        let cfg = Config::builder()
            .max_connection_receive_window(Some(window))
            .stream_receive_window(Some(window))
            .build()
            .expect("valid config");
        assert_eq!(cfg.stream_window(), window as u32);

        assert_eq!(
            Config::builder()
                .stream_receive_window(Some(0))
                .build()
                .expect_err("zero stream window must fail"),
            ConfigError::StreamReceiveWindowZero
        );

        if usize::MAX > u32::MAX as usize {
            let too_large = u32::MAX as usize + 1;
            assert_eq!(
                Config::builder()
                    .stream_receive_window(Some(too_large))
                    .build()
                    .expect_err("oversized stream window must fail"),
                ConfigError::StreamReceiveWindowTooLarge {
                    stream_receive_window: too_large,
                    max_supported: u32::MAX as usize,
                }
            );
        }
    }

    #[test]
    fn stream_window_cannot_exceed_connection_window() {
        let cfg = Config::builder()
            .max_connection_receive_window(Some(64 * KIB))
            .stream_receive_window(Some(64 * KIB))
            .build()
            .expect("stream window equal to connection window is valid");
        assert_eq!(cfg.stream_window(), 64 * KIB as u32);

        assert_eq!(
            Config::builder()
                .max_connection_receive_window(Some(32 * KIB))
                .stream_receive_window(Some(64 * KIB))
                .build()
                .expect_err("stream window above connection window must fail"),
            ConfigError::StreamReceiveWindowExceedsConnectionWindow {
                stream_receive_window: 64 * KIB,
                max_connection_receive_window: 32 * KIB,
            }
        );

        let cfg = Config::builder()
            .max_connection_receive_window(Some(64 * KIB))
            .build()
            .expect("default stream window is capped by connection window");
        assert_eq!(cfg.stream_window(), 64 * KIB as u32);

        Config::builder()
            .max_connection_receive_window(None)
            .stream_receive_window(Some(10 * MIB))
            .build()
            .expect("disabled connection window is always valid");
    }
}
