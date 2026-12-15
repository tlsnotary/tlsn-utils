// Copyright (c) 2018-2019 Parity Technologies (UK) Ltd.
// Modifications Copyright (c) 2025 TLSNotary
//
// Licensed under the Apache License, Version 2.0 or MIT license, at your
// option.
//
// A copy of the Apache License, Version 2.0 is included in the software as
// LICENSE-APACHE and a copy of the MIT license is included in the software
// as LICENSE-MIT. You may also obtain a copy of the Apache License, Version 2.0
// at https://www.apache.org/licenses/LICENSE-2.0 and a copy of the MIT license
// at https://opensource.org/licenses/MIT.

use futures::{
    executor::LocalPool,
    future,
    future::join,
    prelude::*,
    task::{Spawn, SpawnExt},
    AsyncReadExt, AsyncWriteExt, FutureExt,
};
use quickcheck::QuickCheck;
use std::{panic::panic_any, pin::pin, task::Poll};
use test_harness::*;
use tlsn_mux::{Config, Connection, ConnectionError, StreamId, Traffic, DEFAULT_CREDIT};
use tokio::{net::TcpStream, task};
use tokio_util::compat::TokioAsyncReadCompatExt;

#[test]
fn prop_config_send_recv_multi() {
    let _ = env_logger::try_init();

    async fn run_test(msgs: Vec<Msg>, cfg1: Config, cfg2: Config) {
        let num_messages = msgs.len();
        if num_messages == 0 {
            return;
        }

        let (listener, address) = bind(None).await.expect("bind");

        let server = async {
            let socket = listener.accept().await.expect("accept").0.compat();
            let mut connection = Connection::new(socket, cfg1);

            // Pre-register streams
            let mut streams = Vec::new();
            for i in 0..num_messages {
                let id = format!("stream-{}", i);
                streams.push(connection.new_stream(id.as_bytes()).unwrap());
            }

            // Spawn connection poll loop
            task::spawn(async move {
                future::poll_fn(|cx| connection.poll(cx)).await.ok();
            });

            // Echo each stream
            let mut tasks = Vec::new();
            for mut stream in streams {
                tasks.push(task::spawn(async move {
                    {
                        let (mut r, mut w) = AsyncReadExt::split(&mut stream);
                        futures::io::copy(&mut r, &mut w).await?;
                    }
                    stream.close().await?;
                    Ok::<_, ConnectionError>(())
                }));
            }

            for task in tasks {
                task.await.unwrap().unwrap();
            }
        };

        let client = async {
            let socket = TcpStream::connect(address).await.expect("connect").compat();
            let mut connection = Connection::new(socket, cfg2);

            // Create streams
            let mut streams = Vec::new();
            for i in 0..num_messages {
                let id = format!("stream-{}", i);
                streams.push(connection.new_stream(id.as_bytes()).unwrap());
            }

            // Spawn connection poll loop
            task::spawn(async move {
                future::poll_fn(|cx| connection.poll(cx)).await.ok();
            });

            // Send/recv on each stream
            let mut tasks = Vec::new();
            for (stream, msg) in streams.into_iter().zip(msgs) {
                tasks.push(task::spawn(async move {
                    let mut stream = stream;
                    send_recv_message(&mut stream, &msg).await.unwrap();
                    stream.close().await.unwrap();
                }));
            }

            for task in tasks {
                task.await.unwrap();
            }
        };

        futures::future::join(server, client).await;
    }

    fn prop(msgs: Vec<Msg>, TestConfig(cfg): TestConfig) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_test(msgs, cfg.clone(), cfg));
    }

    QuickCheck::new().quickcheck(prop as fn(_, _) -> _)
}

#[test]
fn concurrent_streams() {
    let _ = env_logger::try_init();

    async fn run_test(tcp_buffer_sizes: Option<TcpBufferSizes>) {
        const PAYLOAD_SIZE: usize = 128 * 1024;

        let data = Msg(vec![0x42; PAYLOAD_SIZE]);
        let n_streams = 256;

        let cfg = Config::builder()
            .max_frame_size(PAYLOAD_SIZE)
            .max_num_streams(n_streams)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(cfg.clone(), cfg, tcp_buffer_sizes)
            .await
            .unwrap();

        // Pre-register streams on server
        let mut server_streams = Vec::new();
        for i in 0..n_streams {
            let id = format!("stream-{}", i);
            server_streams.push(server.new_stream(id.as_bytes()).unwrap());
        }

        // Create streams on client
        let mut client_streams = Vec::new();
        for i in 0..n_streams {
            let id = format!("stream-{}", i);
            client_streams.push(client.new_stream(id.as_bytes()).unwrap());
        }

        // Spawn connection poll loops
        task::spawn(async move {
            future::poll_fn(|cx| server.poll(cx)).await.ok();
        });
        task::spawn(async move {
            future::poll_fn(|cx| client.poll(cx)).await.ok();
        });

        // Server echoes
        let server_tasks: Vec<_> = server_streams
            .into_iter()
            .map(|mut stream| {
                task::spawn(async move {
                    {
                        let (mut r, mut w) = AsyncReadExt::split(&mut stream);
                        futures::io::copy(&mut r, &mut w).await?;
                    }
                    stream.close().await?;
                    Ok::<_, ConnectionError>(())
                })
            })
            .collect();

        // Client send/recv
        let client_tasks: Vec<_> = client_streams
            .into_iter()
            .map(|mut stream| {
                let msg = data.clone();
                task::spawn(async move {
                    send_recv_message(&mut stream, &msg).await.unwrap();
                    stream.close().await.unwrap();
                })
            })
            .collect();

        // Wait for all client tasks
        for task in client_tasks {
            task.await.unwrap();
        }

        // Wait for all server tasks
        for task in server_tasks {
            task.await.unwrap().unwrap();
        }
    }

    fn prop(tcp_buffer_sizes: Option<TcpBufferSizes>) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_test(tcp_buffer_sizes));
    }

    QuickCheck::new().tests(3).quickcheck(prop as fn(_) -> _)
}

/// `new_stream` no longer fails when the stream limit is reached: handles are
/// created locally without bound, and the limit only manifests as write
/// backpressure once streams become active on the wire.
#[test]
fn new_stream_never_errors_with_many_handles() {
    let _ = env_logger::try_init();

    let (server_endpoint, _client_endpoint) = futures_ringbuf::Endpoint::pair(1024, 1024);
    let cfg = Config::builder()
        .max_num_streams(2)
        .build()
        .expect("valid config");
    let mut conn = Connection::new(server_endpoint, cfg);

    // Far more handles than max_num_streams; every call succeeds.
    for i in 0..50 {
        let id = format!("stream-{}", i);
        assert!(conn.new_stream(id.as_bytes()).is_ok());
    }
}

/// Once `max_num_streams` streams are active on the wire, a further write
/// blocks with `Poll::Pending`, and becomes ready after an active stream is
/// dropped and its RST is flushed to the peer.
#[test]
fn write_gated_pending_at_limit_then_ready_after_slot_frees() {
    use std::pin::pin;

    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg.clone());
    // A peer to drain frames off the socket so writes can flush.
    let mut server = Connection::new(server_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut stream_a = client.new_stream(b"a").unwrap();
    let mut stream_b = client.new_stream(b"b").unwrap();

    // A claims the single slot.
    assert!(pin!(&mut stream_a).poll_write(&mut cx, b"x").is_ready());
    let _ = client.poll(&mut cx);

    // B cannot claim a slot: write is pending.
    assert!(pin!(&mut stream_b).poll_write(&mut cx, b"y").is_pending());

    // Drop A; drive both connections so A's RST is flushed and the slot frees.
    drop(stream_a);
    for _ in 0..50 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    // B can now claim the freed slot.
    assert!(pin!(&mut stream_b).poll_write(&mut cx, b"y").is_ready());
}

/// A peer cannot make us buffer for more than `max_num_streams` streams: when
/// the client activates more distinct stream ids than the server's limit, the
/// server terminates rather than buffering unbounded peer-driven streams.
#[test]
fn peer_cannot_exceed_max_streams() {
    let _ = env_logger::try_init();

    async fn run_test() -> Result<(), ConnectionError> {
        // The client may open many streams; the server's limit is small.
        let client_cfg = Config::builder()
            .max_num_streams(64)
            .build()
            .expect("valid config");
        let server_cfg = Config::builder()
            .max_num_streams(4)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(server_cfg, client_cfg, None).await?;

        // Open the streams up-front (always succeeds), then drive the client
        // poll loop while writing so frames reach the server.
        let mut streams = Vec::new();
        for i in 0..32 {
            let id = format!("peer-{}", i);
            streams.push(client.new_stream(id.as_bytes())?);
        }

        let client_task = task::spawn(async move {
            let drive = future::poll_fn(|cx| client.poll(cx));
            let write = async move {
                // Activation happens on first write; hold the handles so no
                // RST frees a slot. Ignore write errors once the server dies.
                for (i, mut s) in streams.into_iter().enumerate() {
                    let _ = s.write_all(&[i as u8]).await;
                    std::mem::forget(s);
                }
                future::pending::<()>().await;
            };
            futures::select_biased! {
                _ = drive.fuse() => {}
                _ = write.fuse() => {}
            }
        });

        // The server must terminate once its limit is exceeded rather than
        // hang buffering unbounded peer streams. Whether the poll resolves to
        // `Ok` or `Err` depends on how the socket teardown races after the
        // server sends its GoAway (clean EOF maps to `Ok(())`, a failed write
        // on the dead socket to `Err`); the property under test is that the
        // connection ends instead of timing out.
        let server_result = tokio::time::timeout(std::time::Duration::from_secs(5), async move {
            future::poll_fn(|cx| server.poll(cx)).await
        })
        .await;

        client_task.abort();

        assert!(
            server_result.is_ok(),
            "server should terminate on exceeding its stream limit, got {server_result:?}"
        );
        Ok(())
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_test())
        .unwrap();
}

/// A never-activated stream emits nothing on close or drop and consumes no
/// slot, so other streams can still be activated at the limit.
#[test]
fn never_activated_close_and_drop_emit_nothing() {
    use std::pin::pin;

    let _ = env_logger::try_init();

    let (_server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1024, 1024);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Create and drop a stream without ever writing; it consumed no slot.
    let unused = client.new_stream(b"unused").unwrap();
    drop(unused);

    // Close a never-written stream: returns Ready, sends no close command.
    let mut to_close = client.new_stream(b"to-close").unwrap();
    assert!(pin!(&mut to_close).poll_close(&mut cx).is_ready());
    drop(to_close);

    // Drive the driver; nothing was owed so it stays pending (no work).
    for _ in 0..10 {
        let _ = client.poll(&mut cx);
    }

    // The single slot is still free: a real stream can activate.
    let mut active = client.new_stream(b"active").unwrap();
    assert!(pin!(&mut active).poll_write(&mut cx, b"z").is_ready());
}

/// A local handle created before the peer opens the same stream id adopts the
/// peer-created entry, so inbound data is delivered without loss.
#[test]
fn split_brain_local_then_peer_data_delivers() {
    let _ = env_logger::try_init();
    let mut pool = LocalPool::new();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut server = Connection::new(server_endpoint, Config::default());
    let mut client = Connection::new(client_endpoint, Config::default());

    // Server creates a local handle but does not activate it yet.
    let mut server_stream = server.new_stream(b"shared-id").unwrap();
    let mut client_stream = client.new_stream(b"shared-id").unwrap();

    pool.spawner()
        .spawn_obj(
            async move {
                client_stream.write_all(b"hello").await.unwrap();
                client_stream.close().await.unwrap();
                loop {
                    if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    pool.spawner()
        .spawn_obj(
            async move {
                loop {
                    if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    pool.run_until(async {
        let mut buf = Vec::new();
        server_stream.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"hello");
    });
}

#[test]
fn prop_send_recv_half_closed() {
    async fn run_test(msg: Msg) -> Result<(), ConnectionError> {
        let msg_len = msg.0.len();
        let stream_id = b"test-stream";

        let (mut server, mut client) =
            connected_peers(Config::default(), Config::default(), None).await?;

        // Create streams before spawning connections
        let mut server_stream = server.new_stream(stream_id)?;
        let mut client_stream = client.new_stream(stream_id)?;

        // Spawn connection poll loops
        task::spawn(async move {
            future::poll_fn(|cx| server.poll(cx)).await.ok();
        });
        task::spawn(async move {
            future::poll_fn(|cx| client.poll(cx)).await.ok();
        });

        // Server echoes back
        let server_task = task::spawn(async move {
            let mut buf = vec![0; msg_len];
            server_stream.read_exact(&mut buf).await?;
            server_stream.write_all(&buf).await?;
            server_stream.close().await?;
            Ok::<_, ConnectionError>(())
        });

        // Client writes, closes, then reads response
        client_stream.write_all(&msg.0).await?;
        client_stream.close().await?;

        assert!(client_stream.is_write_closed());
        let mut buf = vec![0; msg_len];
        client_stream.read_exact(&mut buf).await?;

        assert_eq!(buf, msg.0);
        assert_eq!(Some(0), client_stream.read(&mut buf).await.ok());
        assert!(client_stream.is_closed());

        server_task.await.unwrap()?;

        Ok(())
    }

    fn prop(msg: Msg) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_test(msg))
            .unwrap();
    }

    QuickCheck::new().tests(7).quickcheck(prop as fn(_) -> _)
}

#[test]
fn prop_config_send_recv_single() {
    async fn run_test(
        mut msgs: Vec<Msg>,
        cfg1: Config,
        cfg2: Config,
    ) -> Result<(), ConnectionError> {
        msgs.insert(0, Msg(vec![1u8; tlsn_mux::DEFAULT_CREDIT as usize]));
        let stream_id = b"single-stream";

        let (mut server, mut client) = connected_peers(cfg1, cfg2, None).await?;

        // Create streams before spawning connections
        let mut server_stream = server.new_stream(stream_id)?;
        let client_stream = client.new_stream(stream_id)?;

        // Spawn connection poll loops
        task::spawn(async move {
            future::poll_fn(|cx| server.poll(cx)).await.ok();
        });
        task::spawn(async move {
            future::poll_fn(|cx| client.poll(cx)).await.ok();
        });

        // Server echoes
        let server_task = task::spawn(async move {
            {
                let (mut r, mut w) = AsyncReadExt::split(&mut server_stream);
                futures::io::copy(&mut r, &mut w).await?;
            }
            server_stream.close().await?;
            Ok::<_, ConnectionError>(())
        });

        // Client sends all messages
        send_on_single_stream(client_stream, msgs).await?;

        server_task.await.unwrap()?;

        Ok(())
    }

    fn prop(msgs: Vec<Msg>, TestConfig(cfg): TestConfig) {
        // Use multi-threaded runtime so task::spawn works. Both peers must use
        // the same connection/stream window configuration.
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_test(msgs, cfg.clone(), cfg))
            .unwrap();
    }

    QuickCheck::new()
        .tests(10)
        .quickcheck(prop as fn(_, _) -> _)
}

/// This test simulates two endpoints of a multiplexer connection which may be
/// unable to write simultaneously but can make progress by reading.
#[test]
fn write_deadlock() {
    let _ = env_logger::try_init();
    let mut pool = LocalPool::new();

    let msg = vec![1u8; 1024 * 1024];
    let capacity = 1024;
    let stream_id = b"deadlock-test";

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(capacity, capacity);

    // Create and spawn a "server" that echoes every message back to the client.
    let mut server = Connection::new(server_endpoint, Config::default());
    let server_stream = server.new_stream(stream_id).unwrap();
    pool.spawner()
        .spawn_obj(
            async move {
                let mut stream = server_stream;
                let conn_task = async {
                    loop {
                        if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                            break;
                        }
                    }
                };
                let echo_task = async {
                    {
                        let (mut r, mut w) = AsyncReadExt::split(&mut stream);
                        futures::io::copy(&mut r, &mut w).await.unwrap();
                    }
                    stream.close().await.unwrap();
                };
                futures::select_biased! {
                    _ = echo_task.fuse() => {},
                    _ = conn_task.fuse() => {},
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // Create and spawn a "client"
    let mut client = Connection::new(client_endpoint, Config::default());
    let stream = client.new_stream(stream_id).unwrap();

    // Continuously advance the multiplexer connection of the client
    pool.spawner()
        .spawn_obj(
            async move {
                loop {
                    if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // Send the message, expecting it to be echo'd.
    pool.run_until(
        pool.spawner()
            .spawn_with_handle(
                async move {
                    let (mut reader, mut writer) = AsyncReadExt::split(stream);
                    let mut b = vec![0; msg.len()];
                    let _ = join(
                        writer.write_all(msg.as_ref()).map_err(|e| panic_any(e)),
                        reader.read_exact(&mut b[..]).map_err(|e| panic_any(e)),
                    )
                    .await;
                    let mut stream = reader.reunite(writer).unwrap();
                    stream.close().await.unwrap();
                    log::debug!("C: Stream {:?} done.", stream.id());
                    assert_eq!(b, msg);
                }
                .boxed(),
            )
            .unwrap(),
    );
}

#[test]
fn close_through_drop_of_stream_propagates_to_remote() {
    let _ = env_logger::try_init();
    let mut pool = LocalPool::new();
    let stream_id = b"drop-test";

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1024, 1024);
    let mut server = Connection::new(server_endpoint, Config::default());
    let mut client = Connection::new(client_endpoint, Config::default());

    // Pre-register stream on server
    let mut stream_server_side = server.new_stream(stream_id).unwrap();

    // Spawn client, opening a stream, writing to the stream, dropping the stream
    let mut client_stream = client.new_stream(stream_id).unwrap();
    pool.spawner()
        .spawn_obj(
            async move {
                client_stream.write_all(&[42]).await.unwrap();
                drop(client_stream);

                loop {
                    if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // Spawn server connection state machine.
    pool.spawner()
        .spawn_obj(
            async move {
                loop {
                    if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // Expect to eventually receive close on stream.
    pool.run_until(async {
        let mut buf = Vec::new();
        stream_server_side.read_to_end(&mut buf).await?;
        assert_eq!(buf, vec![42]);
        Ok::<(), std::io::Error>(())
    })
    .unwrap();
}

#[test]
fn close_sync() {
    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1024, 1024);
    let config = Config::builder()
        .close_sync(true)
        .build()
        .expect("valid config");
    let mut server = Connection::new(server_endpoint, config.clone());
    let mut client = Connection::new(client_endpoint, config);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Create streams on both sides with same ID
    let stream_id = b"test";
    let client_stream = client.new_stream(stream_id).unwrap();
    let server_stream = server.new_stream(stream_id).unwrap();

    // Write from client (this sends StreamInit + Data)
    assert!(pin!(client_stream).poll_write(&mut cx, b"hello").is_ready());

    // Client initiates close
    client.close();

    // Poll client a bunch of times and ensure it doesn't finish closing yet.
    for _ in 0..10 {
        assert!(client.poll(&mut cx).is_pending());
    }

    // Server polls to receive StreamInit and transition the stream
    let _ = server.poll(&mut cx);
    let _ = server.poll(&mut cx);

    let mut buf = [0u8; 5];
    assert!(pin!(server_stream).poll_read(&mut cx, &mut buf).is_ready());
    assert_eq!(&buf, b"hello");

    // Server polls more to receive GoAway
    while server.poll(&mut cx).is_pending() {}

    // Now server closes
    server.close();
    let _ = server.poll(&mut cx);

    // Client should now be able to finish closing
    while client.poll(&mut cx).is_pending() {}
}

/// A writer blocked on the slot limit is woken when a slot frees, with no lost
/// wakeup: dropping the only active stream and flushing its RST wakes the
/// blocked writer's registered waker.
#[test]
fn blocked_writer_is_woken_on_slot_free() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg.clone());
    let mut server = Connection::new(server_endpoint, cfg);

    let noop = std::task::Waker::noop();
    let mut noop_cx = std::task::Context::from_waker(noop);

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut counted_cx = std::task::Context::from_waker(&waker);

    let mut stream_a = client.new_stream(b"a").unwrap();
    let mut stream_b = client.new_stream(b"b").unwrap();

    // A claims the only slot.
    assert!(pin!(&mut stream_a)
        .poll_write(&mut noop_cx, b"x")
        .is_ready());
    let _ = client.poll(&mut noop_cx);

    // B blocks, registering its counting waker.
    assert!(pin!(&mut stream_b)
        .poll_write(&mut counted_cx, b"y")
        .is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // Drop A and drive both sides so A's RST flushes and the slot frees.
    drop(stream_a);
    for _ in 0..50 {
        let _ = client.poll(&mut noop_cx);
        let _ = server.poll(&mut noop_cx);
    }

    // The blocked writer's waker must have fired.
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "blocked writer was not woken on slot free"
    );
    assert!(pin!(&mut stream_b)
        .poll_write(&mut counted_cx, b"y")
        .is_ready());
}

/// A writer parked on the slot limit when the connection is closed must be
/// woken (and surface an error) rather than hang forever.
#[test]
fn blocked_writer_is_woken_on_close() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (_server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg);

    let noop = std::task::Waker::noop();
    let mut noop_cx = std::task::Context::from_waker(noop);

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut counted_cx = std::task::Context::from_waker(&waker);

    let mut stream_a = client.new_stream(b"a").unwrap();
    let mut stream_b = client.new_stream(b"b").unwrap();

    // A claims the only slot; B blocks registering its counting waker.
    assert!(pin!(&mut stream_a)
        .poll_write(&mut noop_cx, b"x")
        .is_ready());
    let _ = client.poll(&mut noop_cx);
    assert!(pin!(&mut stream_b)
        .poll_write(&mut counted_cx, b"y")
        .is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // Closing the connection must wake the blocked writer.
    client.close();
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "blocked writer was not woken on close"
    );

    // Drive the close handshake so the stream channels are closed, then the
    // woken writer surfaces an error instead of parking again forever.
    for _ in 0..10 {
        let _ = client.poll(&mut counted_cx);
    }
    assert!(pin!(&mut stream_b)
        .poll_write(&mut counted_cx, b"y")
        .is_ready());
}

/// Reusing a user id after dropping its activated handle reopens a fresh stream
/// at the same slot: the new handle can re-activate (the dropped stream's owed
/// RST is committed to the wire before the slot frees, so it is never dropped)
/// and writes succeed.
#[test]
fn reopen_after_drop_at_limit_succeeds() {
    use std::pin::pin;

    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg.clone());
    let mut server = Connection::new(server_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Activate X (claims the only slot), then drop it.
    let mut x = client.new_stream(b"x").unwrap();
    assert!(pin!(&mut x).poll_write(&mut cx, b"first").is_ready());
    let _ = client.poll(&mut cx);
    drop(x);

    // Drive both sides so X's RST flushes and the slot frees.
    for _ in 0..50 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    // Reopen the same id: a fresh stream re-activates and writes successfully.
    let mut x2 = client.new_stream(b"x").unwrap();
    assert!(pin!(&mut x2).poll_write(&mut cx, b"second").is_ready());
}

/// Two local handles sharing one user id share one `Shared`; dropping one must
/// not reap the active stream while the sibling is alive (which would RST the
/// peer's side and break the survivor). The survivor keeps reading and writing.
#[test]
fn duplicate_handle_not_reaped_until_last_dropped() {
    let _ = env_logger::try_init();
    let mut pool = LocalPool::new();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut server = Connection::new(server_endpoint, Config::default());
    let mut client = Connection::new(client_endpoint, Config::default());

    let mut server_stream = server.new_stream(b"dup").unwrap();
    // Two client handles for the same user id share one canonical `Shared`.
    let mut client_a = client.new_stream(b"dup").unwrap();
    let client_b = client.new_stream(b"dup").unwrap();

    // Server connection poll loop, kept alive for the whole test.
    pool.spawner()
        .spawn_obj(
            async move {
                loop {
                    if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // Server echoes whatever it reads back on the same stream.
    pool.spawner()
        .spawn_obj(
            async move {
                let mut buf = [0u8; 3];
                server_stream.read_exact(&mut buf).await.unwrap();
                server_stream.write_all(&buf).await.unwrap();
                server_stream.close().await.unwrap();
                future::pending::<()>().await;
            }
            .boxed()
            .into(),
        )
        .unwrap();

    pool.spawner()
        .spawn_obj(
            async move {
                loop {
                    if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    pool.run_until(async {
        // Activate via A, then drop A while B is still alive. If the drop
        // reaped the stream it would RST the peer, and the echo read below
        // would never complete.
        client_a.write_all(b"abc").await.unwrap();
        drop(client_a);

        let mut client_b = client_b;
        let mut buf = [0u8; 3];
        client_b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"abc");
    });
}

/// A peer opening a brand-new stream is not rejected merely because we hold
/// owed-but-unflushed close frames: the peer's buffering demand is bounded by
/// the number of streams active on the wire, not by close frames we still owe.
/// The server reaches its `max_num_streams` in owed RSTs yet still accepts and
/// delivers data on a fresh peer-opened stream.
#[test]
fn owed_close_does_not_block_peer_stream_creation() {
    let _ = env_logger::try_init();
    let mut pool = LocalPool::new();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let server_cfg = Config::builder()
        .max_num_streams(2)
        .build()
        .expect("valid config");
    let mut server = Connection::new(server_endpoint, server_cfg);
    let mut client = Connection::new(client_endpoint, Config::default());

    // Server activates two local-only streams then drops them, leaving up to
    // two owed RSTs (its full slot budget) staged.
    let mut s1 = server.new_stream(b"s1").unwrap();
    let mut s2 = server.new_stream(b"s2").unwrap();
    // Server's handle for the fresh id, adopting the peer-created entry.
    let mut server_fresh = server.new_stream(b"fresh").unwrap();
    let mut client_stream = client.new_stream(b"fresh").unwrap();

    pool.spawner()
        .spawn_obj(
            async move {
                client_stream.write_all(b"hello").await.unwrap();
                client_stream.close().await.unwrap();
                loop {
                    if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    pool.spawner()
        .spawn_obj(
            async move {
                s1.write_all(b"a").await.unwrap();
                s2.write_all(b"b").await.unwrap();
                drop(s1);
                drop(s2);
                loop {
                    if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                        break;
                    }
                }
            }
            .boxed()
            .into(),
        )
        .unwrap();

    // The server delivers the fresh stream's bytes; if it had terminated on the
    // (incorrect) owed-close gate, this read would never complete.
    pool.run_until(async {
        let mut buf = Vec::new();
        server_fresh.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"hello");
    });
}

/// Data and EOF from a peer that writes to a stream and drops it (RST) before
/// the local side opens the matching id must be retained: the late local
/// opener reads the data and observes EOF instead of hanging forever.
#[test]
fn peer_writes_and_closes_before_local_open() {
    let _ = env_logger::try_init();

    fn spawn_driver<T>(mut conn: Connection<T>)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        task::spawn(async move {
            loop {
                if future::poll_fn(|cx| conn.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
    }

    async fn run_test() {
        let (a, b) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let conn_a = Connection::new(a, Config::default());
        let conn_b = Connection::new(b, Config::default());
        let (ha, hb) = (conn_a.handle().unwrap(), conn_b.handle().unwrap());
        spawn_driver(conn_a);
        spawn_driver(conn_b);

        // Peer B writes to "x" and drops it — fully, before A ever opens "x".
        {
            let mut s = hb.new_stream(b"x").unwrap();
            s.write_all(b"hello").await.unwrap();
            drop(s); // sends DATA("x") then RST("x")
        }

        // Let B's frames be processed on A before A opens the id.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // A opens "x" and reads: the data and EOF must have been retained.
        let mut s = ha.new_stream(b"x").unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), run_test())
                .await
                .expect("read hung: peer's data/close was lost before local open");
        });
}

/// Same as above but with a graceful close (FIN) instead of a reset: the late
/// local opener reads the data and observes EOF.
#[test]
fn peer_writes_and_closes_gracefully_before_local_open() {
    let _ = env_logger::try_init();

    fn spawn_driver<T>(mut conn: Connection<T>)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        task::spawn(async move {
            loop {
                if future::poll_fn(|cx| conn.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
    }

    async fn run_test() {
        let (a, b) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let conn_a = Connection::new(a, Config::default());
        let conn_b = Connection::new(b, Config::default());
        let (ha, hb) = (conn_a.handle().unwrap(), conn_b.handle().unwrap());
        spawn_driver(conn_a);
        spawn_driver(conn_b);

        {
            let mut s = hb.new_stream(b"x").unwrap();
            s.write_all(b"hello").await.unwrap();
            s.close().await.unwrap(); // sends DATA("x") then FIN("x")
            drop(s);
        }

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut s = ha.new_stream(b"x").unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), run_test())
                .await
                .expect("read hung: peer's data/close was lost before local open");
        });
}

/// Peer-leads stream churn: the peer completes (writes + drops) many streams
/// before the local side opens any of them. Every completed stream waits in
/// its slot until claimed, so every id the local side later opens must
/// deliver the peer's data and EOF (200 ids stay under the default
/// `max_num_streams` budget).
#[test]
fn peer_leads_stream_churn_data_delivered() {
    let _ = env_logger::try_init();

    const N: usize = 200;

    fn spawn_driver<T>(mut conn: Connection<T>)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        task::spawn(async move {
            loop {
                if future::poll_fn(|cx| conn.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
    }

    async fn run_test() {
        let (a, b) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let conn_a = Connection::new(a, Config::default());
        let conn_b = Connection::new(b, Config::default());
        let (ha, hb) = (conn_a.handle().unwrap(), conn_b.handle().unwrap());
        spawn_driver(conn_a);
        spawn_driver(conn_b);

        // B completes every stream before A opens a single one.
        for k in 0..N {
            let id = format!("churn-{k}");
            let mut s = hb.new_stream(id.as_bytes()).unwrap();
            s.write_all(id.as_bytes()).await.unwrap();
            drop(s);
        }

        // A opens each id late and must observe the data and EOF.
        for k in 0..N {
            let id = format!("churn-{k}");
            let mut s = ha.new_stream(id.as_bytes()).unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            assert_eq!(buf, id.as_bytes(), "stream {id} lost its data");
        }
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(15), run_test())
                .await
                .expect("peer-leads churn deadlocked: completed streams were not retained");
        });
}

/// Paced concurrent churn: many short request/response round-trips on fresh ids
/// with bounded concurrency, both peers opening the same ids (so they merge).
/// Each request awaits its response, so the load is self-paced (no unbounded
/// flooding). Exercises implicit-create + merge + close delivery under churn —
/// the load shape of tlsn's MPC-TLS usage.
#[test]
fn concurrent_churn_request_response() {
    use tlsn_mux::Handle;

    let _ = env_logger::try_init();

    const N: usize = 6000;
    const CONC: usize = 64;

    fn spawn_driver<T>(mut conn: Connection<T>)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        task::spawn(async move {
            loop {
                if future::poll_fn(|cx| conn.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
    }

    // Requester: open id, send a byte, read the echo, close.
    async fn requester(handle: Handle, n: usize, conc: usize) {
        futures::stream::iter(0..n)
            .for_each_concurrent(conc, |i| {
                let handle = handle.clone();
                async move {
                    let id = (i as u64).to_le_bytes();
                    let mut s = handle.new_stream(&id).unwrap();
                    s.write_all(&[0xAB]).await.unwrap();
                    let mut buf = [0u8; 1];
                    s.read_exact(&mut buf).await.unwrap();
                    assert_eq!(buf[0], 0xAB);
                    drop(s);
                }
            })
            .await;
    }

    // Responder: open the same id, read the byte, echo it, close.
    async fn responder(handle: Handle, n: usize, conc: usize) {
        futures::stream::iter(0..n)
            .for_each_concurrent(conc, |i| {
                let handle = handle.clone();
                async move {
                    let id = (i as u64).to_le_bytes();
                    let mut s = handle.new_stream(&id).unwrap();
                    let mut buf = [0u8; 1];
                    if s.read_exact(&mut buf).await.is_ok() {
                        let _ = s.write_all(&buf).await;
                    }
                    drop(s);
                }
            })
            .await;
    }

    async fn run_test() {
        let (a, b) = futures_ringbuf::Endpoint::pair(1 << 22, 1 << 22);
        let conn_a = Connection::new(a, Config::default());
        let conn_b = Connection::new(b, Config::default());
        let (ha, hb) = (conn_a.handle().unwrap(), conn_b.handle().unwrap());
        spawn_driver(conn_a);
        spawn_driver(conn_b);

        future::join(requester(ha, N, CONC), responder(hb, N, CONC)).await;
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(30), run_test())
                .await
                .expect("churn did not complete within 30s (deadlock/regression)");
        });
}

/// Open a stream on `client`, write its id and drop it (RST), then drive both
/// connections so the frames are fully processed.
fn complete_stream<T: AsyncRead + AsyncWrite + Unpin>(
    id: &[u8],
    client: &mut Connection<T>,
    server: &mut Connection<T>,
    cx: &mut std::task::Context<'_>,
) {
    use std::pin::pin;

    let mut s = client.new_stream(id).unwrap();
    assert!(pin!(&mut s).poll_write(cx, id).is_ready());
    drop(s);
    for _ in 0..50 {
        let _ = client.poll(cx);
        let _ = server.poll(cx);
    }
}

/// Peer-completed streams that no local handle has claimed sit in their slots
/// — data intact — until they are claimed; claiming and dropping one frees its
/// slot, and a peer exceeding the unclaimed budget terminates the connection
/// loudly rather than having data discarded silently.
#[test]
fn unclaimed_peer_streams_hold_slots_until_claimed() {
    use std::{pin::pin, task::Poll};

    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let server_cfg = Config::builder()
        .max_num_streams(2)
        .build()
        .expect("valid config");
    let mut server = Connection::new(server_endpoint, server_cfg);
    let mut client = Connection::new(client_endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // The client completes two streams the server has not claimed yet; they
    // fill the server's entire slot budget and wait there.
    complete_stream(b"a", &mut client, &mut server, &mut cx);
    complete_stream(b"b", &mut client, &mut server, &mut cx);
    assert!(server.poll(&mut cx).is_pending());

    // Claiming one and dropping it frees its slot; the data was retained.
    {
        let mut s = server.new_stream(b"a").unwrap();
        let mut buf = [0u8; 16];
        match pin!(&mut s).poll_read(&mut cx, &mut buf) {
            Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"a"),
            other => panic!("expected retained data, got {other:?}"),
        }
        match pin!(&mut s).poll_read(&mut cx, &mut buf) {
            Poll::Ready(Ok(0)) => {}
            other => panic!("expected EOF, got {other:?}"),
        }
    }
    for _ in 0..50 {
        let _ = server.poll(&mut cx);
        let _ = client.poll(&mut cx);
    }

    // The freed slot admits another peer stream...
    complete_stream(b"c", &mut client, &mut server, &mut cx);
    assert!(server.poll(&mut cx).is_pending());

    // ...but exceeding the unclaimed budget terminates the connection: data
    // is never silently discarded to make room.
    complete_stream(b"d", &mut client, &mut server, &mut cx);
    assert!(matches!(server.poll(&mut cx), Poll::Ready(_)));
}

/// The receive-side slot limit bounds *concurrent* peer streams, not the
/// number seen over the connection's life: claiming a peer-completed stream
/// and dropping it must return its slot every time, not just the first.
///
/// One unclaimed stream is parked for the whole test, so with a budget of two
/// exactly one slot is ever free. A single lost reclamation is therefore fatal
/// on the very next iteration — the server terminates instead of admitting the
/// next peer stream — and the loop pins where it happened.
#[test]
fn peer_slots_recycle_across_many_claim_drop_cycles() {
    use std::{pin::pin, task::Poll};

    let _ = env_logger::try_init();

    const CYCLES: usize = 300;

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let server_cfg = Config::builder()
        .max_num_streams(2)
        .build()
        .expect("valid config");
    let mut server = Connection::new(server_endpoint, server_cfg);
    let mut client = Connection::new(client_endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Occupies one of the two slots for the duration: it is never claimed, so
    // the churn below has a single slot to recycle through.
    complete_stream(b"keep", &mut client, &mut server, &mut cx);

    for k in 0..CYCLES {
        let id = format!("cycle-{k}");
        complete_stream(id.as_bytes(), &mut client, &mut server, &mut cx);
        assert!(
            server.poll(&mut cx).is_pending(),
            "server terminated at cycle {k}: an earlier claim/drop did not return its slot"
        );

        // Claim it, drain the retained data and EOF, then drop it: the slot
        // must be free again for the next cycle.
        {
            let mut s = server.new_stream(id.as_bytes()).unwrap();
            let mut buf = [0u8; 32];
            match pin!(&mut s).poll_read(&mut cx, &mut buf) {
                Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], id.as_bytes()),
                other => panic!("cycle {k}: expected retained data, got {other:?}"),
            }
            match pin!(&mut s).poll_read(&mut cx, &mut buf) {
                Poll::Ready(Ok(0)) => {}
                other => panic!("cycle {k}: expected EOF, got {other:?}"),
            }
        }
        for _ in 0..50 {
            let _ = server.poll(&mut cx);
            let _ = client.poll(&mut cx);
        }
    }

    // The parked stream was never disturbed by the churn beside it.
    let mut s = server.new_stream(b"keep").unwrap();
    let mut buf = [0u8; 32];
    match pin!(&mut s).poll_read(&mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"keep"),
        other => panic!("the unclaimed stream lost its data during churn, got {other:?}"),
    }
}

/// A reader parked on a never-activated stream must be woken with EOF when the
/// connection is dropped, instead of hanging forever.
#[test]
fn parked_reader_on_inactive_stream_woken_on_drop() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::Poll,
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (_server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let client = Connection::new(client_endpoint, Config::default());

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut cx = std::task::Context::from_waker(&waker);

    // Read a stream that was never written: it is inactive and the peer never
    // sends to it, so the read parks.
    let mut stream = client
        .handle()
        .unwrap()
        .new_stream(b"never-written")
        .unwrap();
    let mut buf = [0u8; 8];
    assert!(pin!(&mut stream).poll_read(&mut cx, &mut buf).is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // Dropping the connection must wake the parked reader with EOF.
    drop(client);
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "parked reader was not woken on connection drop"
    );
    assert!(matches!(
        pin!(&mut stream).poll_read(&mut cx, &mut buf),
        Poll::Ready(Ok(0))
    ));
}

/// A reader parked on a never-activated stream must be woken with EOF when the
/// connection is gracefully closed, instead of hanging forever.
#[test]
fn parked_reader_on_inactive_stream_woken_on_close() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::Poll,
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (_server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut client = Connection::new(client_endpoint, Config::default());

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut cx = std::task::Context::from_waker(&waker);

    let mut stream = client.new_stream(b"never-written").unwrap();
    let mut buf = [0u8; 8];
    assert!(pin!(&mut stream).poll_read(&mut cx, &mut buf).is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // Initiating a graceful close must wake the parked reader with EOF.
    client.close();
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "parked reader was not woken on connection close"
    );
    assert!(matches!(
        pin!(&mut stream).poll_read(&mut cx, &mut buf),
        Poll::Ready(Ok(0))
    ));
}

/// A reader parked on an active stream must also be woken with EOF on a
/// graceful close: once the connection leaves the active state nothing is
/// delivered to streams anymore.
#[test]
fn parked_reader_on_active_stream_woken_on_close() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::Poll,
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (_server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut client = Connection::new(client_endpoint, Config::default());

    let noop = std::task::Waker::noop();
    let mut noop_cx = std::task::Context::from_waker(noop);

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut cx = std::task::Context::from_waker(&waker);

    // Activate the stream with a write, then park a read on it.
    let mut stream = client.new_stream(b"active").unwrap();
    assert!(pin!(&mut stream).poll_write(&mut noop_cx, b"x").is_ready());
    let _ = client.poll(&mut noop_cx);

    let mut buf = [0u8; 8];
    assert!(pin!(&mut stream).poll_read(&mut cx, &mut buf).is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    client.close();
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "parked reader was not woken on connection close"
    );
    assert!(matches!(
        pin!(&mut stream).poll_read(&mut cx, &mut buf),
        Poll::Ready(Ok(0))
    ));
}

/// A writer parked on the slot limit when the connection errors out must be
/// woken and surface an error on its next poll — not re-park on a slot that
/// will never free.
///
/// Note: the precise multi-threaded race this guards (a woken writer
/// re-polling between `drop_all_streams`'s slot wake and the receivers being
/// closed, then re-parking forever) cannot be reproduced deterministically
/// through the public API; it is prevented structurally by `drop_all_streams`
/// closing the receivers before waking slot waiters. This test pins the
/// observable contract: the parked writer is woken and errors out.
#[test]
fn blocked_writer_is_woken_on_connection_error() {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    let _ = env_logger::try_init();

    struct CountingWake(AtomicUsize);
    impl futures::task::ArcWake for CountingWake {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let (mut server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut client = Connection::new(client_endpoint, cfg);

    let noop = std::task::Waker::noop();
    let mut noop_cx = std::task::Context::from_waker(noop);

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut counted_cx = std::task::Context::from_waker(&waker);

    // A claims the only slot; B parks on the limit.
    let mut stream_a = client.new_stream(b"a").unwrap();
    let mut stream_b = client.new_stream(b"b").unwrap();
    assert!(pin!(&mut stream_a)
        .poll_write(&mut noop_cx, b"x")
        .is_ready());
    let _ = client.poll(&mut noop_cx);
    assert!(pin!(&mut stream_b)
        .poll_write(&mut counted_cx, b"y")
        .is_pending());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // Feed garbage into the socket so the connection errors into cleanup.
    assert!(pin!(&mut server_endpoint)
        .poll_write(&mut noop_cx, &[0xFF; 64])
        .is_ready());
    assert!(matches!(
        client.poll(&mut noop_cx),
        std::task::Poll::Ready(Err(_))
    ));

    // The parked writer must have been woken, and must observe the closed
    // channel (an error) instead of re-parking forever or writing into the
    // void.
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "blocked writer was not woken on connection error"
    );
    assert!(matches!(
        pin!(&mut stream_b).poll_write(&mut counted_cx, b"y"),
        std::task::Poll::Ready(Err(_))
    ));
}

/// High-load stress test for the write-gated stream limit.
///
/// Drives far more concurrent streams than the client's slot limit through a
/// real multi-threaded runtime, so the great majority of writes must park on
/// `poll_write` (`Poll::Pending`) and be woken when a slot frees (after the
/// previous stream's RST is flushed). A lost waker or a deadlock would leave
/// some stream tasks parked forever; the whole run is wrapped in a timeout so
/// that surfaces as a failure rather than a hang. Each exchange also verifies
/// its echo, so the data plane is checked under contention.
#[test]
fn high_load_write_gating_no_lost_wakers_or_deadlock() {
    let _ = env_logger::try_init();

    // Far more streams than the client's limit -> heavy slot churn.
    const TOTAL_STREAMS: usize = 256;
    const CLIENT_MAX_STREAMS: usize = 8;
    // Two frames per stream (max_frame_size is 16 KiB), kept under the
    // 128 KiB window-update threshold so no window updates (and thus no late
    // frames for an already-reaped stream) are emitted.
    const PAYLOAD: usize = 32 * 1024;

    async fn run_test() {
        // The client is tightly slot-limited to force backpressure. The server
        // has ample slots so it can echo every stream without ever reaching its
        // own limit (there are only TOTAL_STREAMS distinct ids).
        let client_cfg = Config::builder()
            .max_num_streams(CLIENT_MAX_STREAMS)
            .build()
            .expect("valid config");
        let server_cfg = Config::builder()
            .max_num_streams(TOTAL_STREAMS + 8)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(server_cfg, client_cfg, None)
            .await
            .expect("connect peers");

        // Pre-register a handle per id on both sides so the ids merge.
        let mut server_streams = Vec::with_capacity(TOTAL_STREAMS);
        let mut client_streams = Vec::with_capacity(TOTAL_STREAMS);
        for i in 0..TOTAL_STREAMS {
            let id = format!("stream-{i}");
            server_streams.push(server.new_stream(id.as_bytes()).unwrap());
            client_streams.push(client.new_stream(id.as_bytes()).unwrap());
        }

        // Drive both connection state machines.
        task::spawn(async move {
            future::poll_fn(|cx| server.poll(cx)).await.ok();
        });
        task::spawn(async move {
            future::poll_fn(|cx| client.poll(cx)).await.ok();
        });

        // Server echoes each stream until the client closes/resets it.
        let server_tasks: Vec<_> = server_streams
            .into_iter()
            .map(|mut stream| {
                task::spawn(async move {
                    {
                        let (mut r, mut w) = AsyncReadExt::split(&mut stream);
                        futures::io::copy(&mut r, &mut w).await.ok();
                    }
                    stream.close().await.ok();
                })
            })
            .collect();

        // Every client stream writes its payload and reads back the echo
        // concurrently. Only CLIENT_MAX_STREAMS can be active at once; the rest
        // block in `poll_write` until a slot frees. Dropping the stream (no
        // graceful close) exercises the owed-RST path: the slot is released
        // only once that RST is flushed.
        let payload = vec![0xABu8; PAYLOAD];
        let client_tasks: Vec<_> = client_streams
            .into_iter()
            .map(|mut stream| {
                let msg = Msg(payload.clone());
                task::spawn(async move {
                    send_recv_message(&mut stream, &msg).await.unwrap();
                    drop(stream);
                })
            })
            .collect();

        for t in client_tasks {
            t.await.expect("client stream task should complete");
        }
        for t in server_tasks {
            t.await.expect("server stream task should complete");
        }
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(15), run_test())
                .await
                .expect("high-load run timed out: a waker was lost or the mux deadlocked");
        });
}

/// High-churn stress test for slot reclamation.
///
/// Many worker tasks repeatedly open a stream, write to it, and drop it,
/// contending for far fewer slots than there are workers. Every drop must
/// reclaim its slot (flushing the owed RST) and wake a blocked writer; if a
/// single reclamation is lost the limited slots are permanently leaked and the
/// workers wedge. Tens of thousands of drops make a reap/wakeup regression
/// overwhelmingly likely to be caught within the timeout.
#[test]
fn high_load_stream_churn_no_slot_leak_or_deadlock() {
    let _ = env_logger::try_init();

    // A single slot makes a leaked reclamation fatal: if any drop fails to free
    // its slot, the one slot is gone and every worker wedges on the next
    // activation, so the bug surfaces as a hang rather than merely slowing down.
    const CLIENT_MAX_STREAMS: usize = 1;
    const WORKERS: usize = 16;
    const PER_WORKER: usize = 8000;

    async fn run_test() {
        let client_cfg = Config::builder()
            .max_num_streams(CLIENT_MAX_STREAMS)
            .build()
            .expect("valid config");
        // The server never claims the peer-completed streams, so every one of
        // them sits in a slot — data retained — until the connection ends.
        // Its budget must therefore cover the full churn volume (and the
        // window limit, which is asserted against the slot count, is lifted).
        let server_cfg = Config::builder()
            .max_connection_receive_window(None)
            .max_num_streams(WORKERS * PER_WORKER + 8)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(server_cfg, client_cfg, None)
            .await
            .expect("connect peers");
        let handle = client.handle().expect("client handle");

        task::spawn(async move {
            future::poll_fn(|cx| server.poll(cx)).await.ok();
        });
        task::spawn(async move {
            future::poll_fn(|cx| client.poll(cx)).await.ok();
        });

        // Many workers contend for the single slot, each opening/writing/
        // dropping a fresh stream thousands of times. Every drop must reclaim
        // the slot and wake the next waiter.
        let mut workers = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let handle = handle.clone();
            workers.push(task::spawn(async move {
                for k in 0..PER_WORKER {
                    // Unique id per stream so every open is a fresh activation.
                    let id = format!("w{w}-{k}");
                    let mut stream = handle.new_stream(id.as_bytes()).unwrap();
                    // First write activates the stream (blocking until the slot
                    // is free); dropping it then owes an RST and frees the slot.
                    stream.write_all(&[0xAB]).await.unwrap();
                    drop(stream);
                }
            }));
        }

        for w in workers {
            w.await.expect("worker should complete all iterations");
        }
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(15), run_test())
                .await
                .expect(
                    "stream churn timed out: a slot was leaked (reap race) or the mux deadlocked",
                );
        });
}

// ---------------------------------------------------------------------------
// SYN: only an opening frame creates a stream
// ---------------------------------------------------------------------------
//
// These tests hand-encode frames a conforming peer cannot produce: frames for a
// stream id the peer has already released, and an opening frame that is too
// large. The layout matches `frame::header::encode` — tag, flags, a big-endian
// length, then the eight raw id bytes.

const TAG_DATA: u8 = 0x00;
const TAG_WINDOW_UPDATE: u8 = 0x01;
const TAG_PING: u8 = 0x02;
const TAG_GO_AWAY: u8 = 0x03;
const FLAG_FIN: u8 = 0x01;
const FLAG_RST: u8 = 0x02;
const FLAG_SYN: u8 = 0x04;
const HEADER_SIZE: usize = 14;

fn raw_frame(tag: u8, flags: u8, length: u32, id: StreamId, body: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_SIZE + body.len());
    buf.push(tag);
    buf.push(flags);
    buf.extend_from_slice(&length.to_be_bytes());
    buf.extend_from_slice(id.as_bytes());
    buf.extend_from_slice(body);
    buf
}

/// A GoAway is the only frame carrying its tag with the zero stream id, which
/// makes it recognisable without decoding the whole byte stream.
fn contains_go_away(bytes: &[u8]) -> bool {
    bytes
        .windows(HEADER_SIZE)
        .any(|w| w[0] == TAG_GO_AWAY && w[6..HEADER_SIZE] == [0u8; 8])
}

/// The code a GoAway carries, read from the header's length field.
fn go_away_code(bytes: &[u8]) -> Option<u32> {
    bytes
        .windows(HEADER_SIZE)
        .find(|w| w[0] == TAG_GO_AWAY && w[6..HEADER_SIZE] == [0u8; 8])
        .map(|w| u32::from_be_bytes([w[2], w[3], w[4], w[5]]))
}

/// A GoAway for the session id, carrying `code`.
fn raw_go_away(code: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_SIZE);
    buf.push(TAG_GO_AWAY);
    buf.push(0);
    buf.extend_from_slice(&code.to_be_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf
}

/// Deliver a GoAway carrying `code` and return what the connection's poll
/// resolves to: `Ok(())` for a graceful shutdown, otherwise the error.
fn outcome_for_go_away_code(code: u32) -> Result<(), ConnectionError> {
    use std::task::Poll;

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let mut conn = Connection::new(endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    futures::executor::block_on(peer.write_all(&raw_go_away(code))).unwrap();
    for _ in 0..200 {
        if let Poll::Ready(outcome) = conn.poll(&mut cx) {
            return outcome;
        }
    }
    panic!("a GoAway with code {code} was not reported at all");
}

/// A GoAway states why the peer hung up, in the header's length field. Report
/// each code distinctly: a connection killed for cause must not look like an
/// ordinary shutdown to the side that caused it.
#[test]
fn go_away_code_is_reported() {
    let _ = env_logger::try_init();

    assert!(
        outcome_for_go_away_code(0).is_ok(),
        "code 0 is a graceful shutdown"
    );
    assert!(
        matches!(
            outcome_for_go_away_code(1),
            Err(ConnectionError::PeerProtocolError)
        ),
        "code 1 is the peer reporting a protocol error"
    );
    assert!(
        matches!(
            outcome_for_go_away_code(2),
            Err(ConnectionError::PeerInternalError)
        ),
        "code 2 is the peer reporting an internal error"
    );
    // A code we cannot name is still not code 0, so it must not pass for a
    // clean close; it is reported with its raw value.
    assert!(
        matches!(
            outcome_for_go_away_code(9),
            Err(ConnectionError::PeerError(9))
        ),
        "an unknown code is reported as an error carrying the code"
    );
}

/// A peer opening more streams than we admit sends nothing malformed, but it
/// exceeds what this side allows: that is the peer's doing, so it is reported
/// as a protocol error rather than an internal one.
#[test]
fn exceeding_the_stream_limit_sends_protocol_error() {
    let _ = env_logger::try_init();

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut conn = Connection::new(endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Our own stream takes the only slot.
    let mut x = conn.new_stream(b"x").unwrap();
    assert!(pin!(&mut x).poll_write(&mut cx, b"hi").is_ready());
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }

    // The peer opens a second one.
    let frame = raw_frame(TAG_DATA, FLAG_SYN, 2, StreamId::new(b"y"), b"hi");
    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    for _ in 0..200 {
        let _ = conn.poll(&mut cx);
    }

    let mut out = vec![0u8; 4096];
    let n = futures::executor::block_on(peer.read(&mut out)).unwrap();
    assert_eq!(
        go_away_code(&out[..n]),
        Some(1),
        "exceeding the stream limit should report a protocol error"
    );
}

/// A ping request for the session id, carrying `nonce`.
fn raw_ping(nonce: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_SIZE);
    buf.push(TAG_PING);
    buf.push(FLAG_SYN);
    buf.extend_from_slice(&nonce.to_be_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf
}

/// Payload arriving from the peer moves the inbound counter, and nothing
/// else does: a bodyless open or close is activity but not progress, and
/// control traffic keeps a connection alive without carrying anything the
/// application can read. Both must leave the counter still, or a stalled
/// connection looks busy to a caller watching it.
#[test]
fn traffic_counts_inbound_payload() {
    let _ = env_logger::try_init();

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let mut conn = Connection::new(endpoint, Config::default());
    let handle = conn.handle().unwrap();

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let drive = |conn: &mut Connection<_>, cx: &mut std::task::Context<'_>| {
        for _ in 0..50 {
            let _ = conn.poll(cx);
        }
    };

    assert_eq!(
        handle.traffic(),
        Traffic::default(),
        "a fresh connection has carried nothing"
    );

    // The peer opens a stream and sends a body.
    let frame = raw_frame(TAG_DATA, FLAG_SYN, 7, StreamId::new(b"x"), b"payload");
    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    drive(&mut conn, &mut cx);
    assert_eq!(handle.traffic().data_bytes_in, 7);

    // A bodyless close carries no payload.
    let frame = raw_frame(TAG_DATA, FLAG_FIN, 0, StreamId::new(b"x"), &[]);
    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    drive(&mut conn, &mut cx);
    assert_eq!(handle.traffic().data_bytes_in, 7, "a close is not payload");

    // Control frames keep a connection alive without advancing anything the
    // application can read, which is exactly the case a watchdog must catch.
    let update = raw_frame(TAG_WINDOW_UPDATE, 0, 1024, StreamId::new(b"x"), &[]);
    futures::executor::block_on(peer.write_all(&update)).unwrap();
    futures::executor::block_on(peer.write_all(&raw_ping(42))).unwrap();
    drive(&mut conn, &mut cx);
    let t = handle.traffic();
    assert_eq!(t.data_bytes_in, 7, "a window update or ping is not payload");
    assert_eq!(t.data_bytes_out, 0, "answering a ping sends no payload");
}

/// The same on the way out, so a caller can tell "we have stopped sending
/// too" from "we are sending and nothing comes back".
#[test]
fn traffic_counts_outbound_payload() {
    let _ = env_logger::try_init();

    let (_peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let mut conn = Connection::new(endpoint, Config::default());
    let handle = conn.handle().unwrap();

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut x = conn.new_stream(b"x").unwrap();
    assert!(pin!(&mut x).poll_write(&mut cx, b"four").is_ready());
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }
    assert_eq!(handle.traffic().data_bytes_out, 4);

    // Closing sends a bodyless frame: activity, no payload.
    assert!(pin!(&mut x).poll_close(&mut cx).is_ready());
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }
    let t = handle.traffic();
    assert_eq!(t.data_bytes_out, 4, "a close carries no payload");
    assert_eq!(t.data_bytes_in, 0, "nothing was received");
}

/// Open `x`, close it and let the driver reap it, then deliver `frame` — a
/// frame for that now-unknown id — and require that it changed nothing. A
/// single slot makes the check sharp: had the frame created an entry, the slot
/// would be gone and no other stream could ever activate.
fn assert_ignored_after_reap(frame: Vec<u8>, what: &str) {
    use std::task::Poll;

    let _ = env_logger::try_init();

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let cfg = Config::builder()
        .max_num_streams(1)
        .build()
        .expect("valid config");
    let mut conn = Connection::new(endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Closing before dropping means the drop owes no RST, so the slot is free
    // as soon as the driver reaps the stream.
    let mut x = conn.new_stream(b"x").unwrap();
    assert!(pin!(&mut x).poll_write(&mut cx, b"hi").is_ready());
    assert!(pin!(&mut x).poll_close(&mut cx).is_ready());
    drop(x);
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }

    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    for _ in 0..50 {
        assert!(
            !matches!(conn.poll(&mut cx), Poll::Ready(Err(_))),
            "{what} for a reaped id tore down the connection"
        );
    }

    let mut y = conn.new_stream(b"y").unwrap();
    assert!(
        pin!(&mut y).poll_write(&mut cx, b"z").is_ready(),
        "{what} for a reaped id consumed the only slot"
    );
}

/// A peer that wrote after we released the stream. Indistinguishable on the
/// wire from a peer opening a stream we have not opened yet — except for SYN.
#[test]
fn trailing_data_for_reaped_stream_is_ignored() {
    let frame = raw_frame(TAG_DATA, 0, 2, StreamId::new(b"x"), b"no");
    assert_ignored_after_reap(frame, "a data frame");
}

/// The common case: the peer closes its half after we have already finished.
#[test]
fn trailing_fin_for_reaped_stream_is_ignored() {
    let frame = raw_frame(TAG_DATA, FLAG_FIN, 0, StreamId::new(b"x"), &[]);
    assert_ignored_after_reap(frame, "a FIN");
}

/// A peer draining its buffer keeps granting credit until it learns we are
/// done, so a window update can outlive the stream it belongs to.
#[test]
fn trailing_window_update_for_reaped_stream_is_ignored() {
    let frame = raw_frame(TAG_WINDOW_UPDATE, 0, 1024, StreamId::new(b"x"), &[]);
    assert_ignored_after_reap(frame, "a window update");
}

/// Both peers derive the same id and open it independently, so each receives a
/// SYN for a stream it already holds. Under deterministic ids that is
/// convergence, not a duplicate: the halves become one stream carrying data
/// both ways.
#[test]
fn simultaneous_open_converges() {
    use std::task::Poll;

    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut server = Connection::new(server_endpoint, Config::default());
    let mut client = Connection::new(client_endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut s = server.new_stream(b"sim").unwrap();
    let mut c = client.new_stream(b"sim").unwrap();

    // Both open before either has seen the other's opening frame.
    assert!(pin!(&mut s).poll_write(&mut cx, b"from-server").is_ready());
    assert!(pin!(&mut c).poll_write(&mut cx, b"from-client").is_ready());

    for _ in 0..100 {
        let _ = server.poll(&mut cx);
        let _ = client.poll(&mut cx);
    }

    let mut buf = [0u8; 32];
    match pin!(&mut c).poll_read(&mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"from-server"),
        other => panic!("client should have the server's bytes, got {other:?}"),
    }
    match pin!(&mut s).poll_read(&mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"from-client"),
        other => panic!("server should have the client's bytes, got {other:?}"),
    }
}

/// `write(b"")` emits a zero-length data frame, which is still the frame that
/// opens the stream and so must carry SYN. If it did not, the peer would
/// discard it and every frame after it, since only a SYN creates a stream.
#[test]
fn zero_length_first_write_opens_stream() {
    use std::task::Poll;

    let _ = env_logger::try_init();

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(8192, 8192);
    let mut server = Connection::new(server_endpoint, Config::default());
    let mut client = Connection::new(client_endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut c = client.new_stream(b"empty").unwrap();
    assert!(pin!(&mut c).poll_write(&mut cx, b"").is_ready());
    // The second write carries no SYN, so it arrives only if the empty frame
    // opened the stream.
    assert!(pin!(&mut c).poll_write(&mut cx, b"payload").is_ready());

    for _ in 0..100 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    let mut s = server.new_stream(b"empty").unwrap();
    let mut buf = [0u8; 32];
    match pin!(&mut s).poll_read(&mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"payload"),
        other => panic!("empty first write did not open the stream, got {other:?}"),
    }
}

/// A window update carries credit and nothing else: opening, half-closing and
/// resetting a stream are all Data frames. FIN, RST and SYN mean nothing here,
/// so a receiver ignores them rather than faulting the connection -- the
/// update still applies, and the stream is left open in both directions.
#[test]
fn redundant_flags_on_window_update_are_ignored() {
    use std::task::Poll;

    let _ = env_logger::try_init();

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(64 * 1024, 64 * 1024);
    let mut conn = Connection::new(endpoint, Config::default());

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    // Put the stream on the wire first, so the frame reaches the update path
    // for a stream we hold rather than being discarded as a leftover.
    let mut x = conn.new_stream(b"x").unwrap();
    assert!(pin!(&mut x).poll_write(&mut cx, b"hi").is_ready());
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }

    let frame = raw_frame(
        TAG_WINDOW_UPDATE,
        FLAG_FIN | FLAG_RST | FLAG_SYN,
        1024,
        StreamId::new(b"x"),
        &[],
    );
    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    for _ in 0..200 {
        assert!(
            !matches!(conn.poll(&mut cx), Poll::Ready(Err(_))),
            "flags on a window update tore down the connection"
        );
    }

    let mut out = vec![0u8; 4096];
    let n = futures::executor::block_on(peer.read(&mut out)).unwrap();
    assert!(
        !contains_go_away(&out[..n]),
        "flags on a window update should not be answered with GoAway"
    );

    // The RST did not reset the stream: we can still write to it.
    assert!(
        matches!(
            pin!(&mut x).poll_write(&mut cx, b"more"),
            Poll::Ready(Ok(_))
        ),
        "an RST on a window update reset the stream"
    );

    // Nor did the FIN half-close it: data the peer sends afterwards arrives.
    let data = raw_frame(TAG_DATA, 0, 7, StreamId::new(b"x"), b"payload");
    futures::executor::block_on(peer.write_all(&data)).unwrap();
    for _ in 0..50 {
        let _ = conn.poll(&mut cx);
    }
    let mut buf = [0u8; 32];
    match pin!(&mut x).poll_read(&mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(&buf[..n], b"payload"),
        other => panic!("a FIN on a window update closed the read half, got {other:?}"),
    }
}

/// An opening frame arrives before any window negotiation, so its body cannot
/// exceed the default credit. A larger one is a protocol violation, answered
/// with GoAway rather than silently buffered.
#[test]
fn oversized_opening_frame_is_protocol_error() {
    let _ = env_logger::try_init();

    let cap = DEFAULT_CREDIT as usize + 64 * 1024;
    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(cap, cap);
    let cfg = Config::builder()
        .max_frame_size(512 * 1024)
        .build()
        .expect("valid config");
    let mut conn = Connection::new(endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let body = vec![0u8; DEFAULT_CREDIT as usize + 1];
    let frame = raw_frame(
        TAG_DATA,
        FLAG_SYN,
        body.len() as u32,
        StreamId::new(b"big"),
        &body,
    );
    futures::executor::block_on(peer.write_all(&frame)).unwrap();

    for _ in 0..200 {
        let _ = conn.poll(&mut cx);
    }

    let mut out = vec![0u8; 4096];
    let n = futures::executor::block_on(peer.read(&mut out)).unwrap();
    assert!(
        contains_go_away(&out[..n]),
        "an oversized opening frame should be answered with GoAway"
    );
}

/// All streams share one connection-wide send/receive budget. Even though each
/// stream's own 256 KiB cap could hold much more, the combined bytes in flight
/// and buffered across all streams cannot exceed the configured connection
/// window. Reading returns connection credit via a session WindowUpdate and
/// unblocks a writer waiting on that shared budget.
#[test]
fn connection_window_bounds_all_streams_and_reads_replenish_it() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 128 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .max_num_streams(8)
        .build()
        .expect("connection budget may be smaller than the per-stream cap");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut s1 = client.new_stream(b"s1").unwrap();
    let mut s2 = client.new_stream(b"s2").unwrap();
    let mut s3 = client.new_stream(b"s3").unwrap();

    let mut server_s1 = server.new_stream(b"s1").unwrap();
    let mut server_s2 = server.new_stream(b"s2").unwrap();
    let _server_s3 = server.new_stream(b"s3").unwrap();

    fn write_all_ready(
        stream: &mut tlsn_mux::Stream,
        mut data: &[u8],
        cx: &mut std::task::Context<'_>,
    ) {
        while !data.is_empty() {
            match pin!(&mut *stream).poll_write(cx, data) {
                std::task::Poll::Ready(Ok(0)) => panic!("zero-length write progress"),
                std::task::Poll::Ready(Ok(n)) => data = &data[n..],
                other => panic!("expected ready write, got {other:?}"),
            }
        }
    }

    // Each stream is well under its 256 KiB per-stream cap, but together they
    // consume the entire 128 KiB connection budget.
    let half = vec![0xA5u8; BUDGET / 2];
    write_all_ready(&mut s1, &half, &mut cx);
    write_all_ready(&mut s2, &half, &mut cx);

    // The third stream has plenty of stream credit but no shared connection
    // credit left.
    assert!(
        matches!(pin!(&mut s3).poll_write(&mut cx, b"blocked"), Poll::Pending),
        "connection budget must block writes once exhausted across streams"
    );

    // Deliver everything to the server buffers, then read one stream dry.
    for _ in 0..500 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    let mut buf = vec![0u8; 16 * 1024];
    let mut read_total = 0;
    while read_total < BUDGET / 2 {
        match pin!(&mut server_s1).poll_read(&mut cx, &mut buf) {
            Poll::Ready(Ok(0)) => panic!("unexpected EOF"),
            Poll::Ready(Ok(n)) => read_total += n,
            other => panic!("expected buffered data, got {other:?}"),
        }
    }
    assert_eq!(read_total, BUDGET / 2);

    // Consuming half the connection budget returns credit via a session
    // WindowUpdate; drive both peers so it reaches the sender and wakes the
    // blocked third stream. The second stream remains unread, so only the
    // consumed half is refunded.
    for _ in 0..500 {
        let _ = server.poll(&mut cx);
        let _ = client.poll(&mut cx);
    }

    match pin!(&mut s3).poll_write(&mut cx, b"ok") {
        Poll::Ready(Ok(2)) => {}
        other => panic!("connection credit should have been replenished, got {other:?}"),
    }
    // Only the refunded half is available again: after the two bytes just sent,
    // the rest of a half-budget write must block on the remaining half held by
    // the unread first stream.
    let payload = vec![0u8; BUDGET / 2];
    let mut sent = 0usize;
    while sent < payload.len() {
        match pin!(&mut s3).poll_write(&mut cx, &payload[sent..]) {
            Poll::Ready(Ok(n)) if n > 0 => sent += n,
            Poll::Pending => break,
            other => panic!("unexpected write outcome: {other:?}"),
        }
    }
    assert_eq!(
        sent,
        BUDGET / 2 - 2,
        "refund must be limited to the consumed half of the connection budget"
    );

    // The unread second stream still holds the other half.
    let mut buf = vec![0u8; 4096];
    assert!(matches!(
        pin!(&mut server_s2).poll_read(&mut cx, &mut buf),
        Poll::Ready(Ok(n)) if n > 0
    ));
}

/// Dropping an unread stream frees its buffered bytes, so the connection
/// receive credit for those bytes must be returned rather than permanently
/// leaked from the shared budget.
#[test]
fn dropping_unread_stream_returns_connection_credit() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 128 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .max_num_streams(8)
        .build()
        .expect("valid config");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut a = client.new_stream(b"a").unwrap();
    let mut b = client.new_stream(b"b").unwrap();
    let mut c = client.new_stream(b"c").unwrap();

    let server_a = server.new_stream(b"a").unwrap();
    let _server_b = server.new_stream(b"b").unwrap();
    let _server_c = server.new_stream(b"c").unwrap();

    fn write_all_ready(
        stream: &mut tlsn_mux::Stream,
        mut data: &[u8],
        cx: &mut std::task::Context<'_>,
    ) {
        while !data.is_empty() {
            match pin!(&mut *stream).poll_write(cx, data) {
                Poll::Ready(Ok(n)) if n > 0 => data = &data[n..],
                other => panic!("expected ready write, got {other:?}"),
            }
        }
    }

    let half = vec![0x5Au8; BUDGET / 2];
    write_all_ready(&mut a, &half, &mut cx);
    write_all_ready(&mut b, &half, &mut cx);
    assert!(matches!(
        pin!(&mut c).poll_write(&mut cx, b"wait"),
        Poll::Pending
    ));

    // Deliver both halves to the server without reading either stream.
    for _ in 0..500 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    // Dropping the unread stream frees half the connection budget.
    drop(server_a);
    for _ in 0..500 {
        let _ = server.poll(&mut cx);
        let _ = client.poll(&mut cx);
    }

    match pin!(&mut c).poll_write(&mut cx, b"done") {
        Poll::Ready(Ok(4)) => {}
        other => panic!("dropping an unread stream should return connection credit, got {other:?}"),
    }
}

/// The initial per-stream window is configurable at connection creation and
/// applies to both send and receive directions. Setting it larger than the
/// default lets a single stream burst without waiting for auto-tuning; setting
/// it smaller caps that stream even when the shared connection budget is larger.
#[test]
fn configured_stream_window_sets_initial_per_stream_credit() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 512 * 1024;
    let cfg = Config::builder()
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_connection_receive_window(Some(2 * STREAM_WINDOW))
        .max_frame_size(STREAM_WINDOW)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(2 << 20, 2 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let mut client_stream = client.new_stream(b"configured").unwrap();
    let mut server_stream = server.new_stream(b"configured").unwrap();

    let payload = vec![0x3Cu8; STREAM_WINDOW];
    match pin!(&mut client_stream).poll_write(&mut cx, &payload) {
        Poll::Ready(Ok(n)) => assert_eq!(n, STREAM_WINDOW),
        other => panic!("configured initial window should allow the burst, got {other:?}"),
    }
    assert!(
        matches!(
            pin!(&mut client_stream).poll_write(&mut cx, b"x"),
            Poll::Pending
        ),
        "configured fixed stream window should cap the stream despite spare connection budget"
    );

    for _ in 0..200 {
        let _ = client.poll(&mut cx);
        let _ = server.poll(&mut cx);
    }

    let mut received = vec![0u8; STREAM_WINDOW];
    let mut total = 0;
    while total < STREAM_WINDOW {
        match pin!(&mut server_stream).poll_read(&mut cx, &mut received[total..]) {
            Poll::Ready(Ok(0)) => panic!("unexpected EOF"),
            Poll::Ready(Ok(n)) => total += n,
            other => panic!("expected configured-window payload, got {other:?}"),
        }
    }
    assert_eq!(total, STREAM_WINDOW);
    assert_eq!(received, payload);
}

/// A frame that exceeds the remaining connection receive window is a protocol
/// violation even when it fits within the stream's own 256 KiB window and the
/// configured max frame size.
#[test]
fn data_exceeding_connection_window_is_protocol_error() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");
    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);

    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);

    let first = vec![0u8; BUDGET / 2];
    let first = raw_frame(
        TAG_DATA,
        FLAG_SYN,
        first.len() as u32,
        StreamId::new(b"bigconn-a"),
        &first,
    );
    let second = vec![0u8; BUDGET / 2 + 1];
    let second = raw_frame(
        TAG_DATA,
        FLAG_SYN,
        second.len() as u32,
        StreamId::new(b"bigconn-b"),
        &second,
    );
    futures::executor::block_on(peer.write_all(&first)).unwrap();
    futures::executor::block_on(peer.write_all(&second)).unwrap();

    for _ in 0..200 {
        let _ = conn.poll(&mut cx);
    }

    let mut out = vec![0u8; 4096];
    let n = futures::executor::block_on(peer.read(&mut out)).unwrap();
    assert_eq!(
        go_away_code(&out[..n]),
        Some(1),
        "exceeding the connection receive window should report a protocol error"
    );
}
