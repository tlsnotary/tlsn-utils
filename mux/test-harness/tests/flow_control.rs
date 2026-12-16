use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures::{future, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use test_harness::connected_peers;
use tlsn_mux::{Config, Connection, ConnectionError, Stream, StreamId};

const HEADER_SIZE: usize = 14;
const TAG_DATA: u8 = 0x00;
const TAG_WINDOW_UPDATE: u8 = 0x01;
const TAG_PING: u8 = 0x02;
const TAG_GO_AWAY: u8 = 0x03;
const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x04;
const FLAG_ACK: u8 = 0x08;
const SESSION_ID: [u8; 8] = [0u8; 8];

fn raw_frame(tag: u8, flags: u8, length: u32, stream_id: [u8; 8], body: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_SIZE + body.len());
    buf.push(tag);
    buf.push(flags);
    buf.extend_from_slice(&length.to_be_bytes());
    buf.extend_from_slice(&stream_id);
    buf.extend_from_slice(body);
    buf
}

fn raw_data(stream_id: StreamId, flags: u8, body: &[u8]) -> Vec<u8> {
    raw_frame(
        TAG_DATA,
        flags,
        body.len() as u32,
        *stream_id.as_bytes(),
        body,
    )
}

fn raw_session_update(credit: u32) -> Vec<u8> {
    raw_frame(TAG_WINDOW_UPDATE, 0, credit, SESSION_ID, &[])
}

fn raw_stream_update(stream_id: StreamId, credit: u32) -> Vec<u8> {
    raw_frame(TAG_WINDOW_UPDATE, 0, credit, *stream_id.as_bytes(), &[])
}

#[derive(Debug)]
struct RawFrame {
    tag: u8,
    flags: u8,
    length: u32,
    stream_id: [u8; 8],
    body: Vec<u8>,
}

fn parse_frames(mut bytes: &[u8]) -> Vec<RawFrame> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        assert!(
            bytes.len() >= HEADER_SIZE,
            "truncated frame header ({} bytes left)",
            bytes.len()
        );
        let tag = bytes[0];
        let flags = bytes[1];
        let length = u32::from_be_bytes(bytes[2..6].try_into().unwrap());
        let mut stream_id = [0u8; 8];
        stream_id.copy_from_slice(&bytes[6..14]);
        let body_len = if tag == TAG_DATA { length as usize } else { 0 };
        assert!(
            bytes.len() >= HEADER_SIZE + body_len,
            "truncated frame body ({} bytes needed, {} left)",
            body_len,
            bytes.len() - HEADER_SIZE
        );
        let body = bytes[HEADER_SIZE..HEADER_SIZE + body_len].to_vec();
        frames.push(RawFrame {
            tag,
            flags,
            length,
            stream_id,
            body,
        });
        bytes = &bytes[HEADER_SIZE + body_len..];
    }
    frames
}

fn drain_available<T: AsyncRead + Unpin>(peer: &mut T) -> Vec<u8> {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        match Pin::new(&mut *peer).poll_read(&mut cx, &mut buf) {
            Poll::Ready(Ok(0)) => break,
            Poll::Ready(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Poll::Ready(Err(e)) => panic!("peer read error: {e}"),
            Poll::Pending => break,
        }
    }
    out
}

fn go_away_code(bytes: &[u8]) -> Option<u32> {
    parse_frames(bytes)
        .into_iter()
        .find(|frame| frame.tag == TAG_GO_AWAY)
        .map(|frame| frame.length)
}

fn session_window_updates(bytes: &[u8]) -> Vec<u32> {
    parse_frames(bytes)
        .into_iter()
        .filter(|frame| frame.tag == TAG_WINDOW_UPDATE && frame.stream_id == SESSION_ID)
        .map(|frame| frame.length)
        .collect()
}

fn stream_window_updates(bytes: &[u8], stream_id: StreamId) -> Vec<u32> {
    let id = *stream_id.as_bytes();
    parse_frames(bytes)
        .into_iter()
        .filter(|frame| frame.tag == TAG_WINDOW_UPDATE && frame.stream_id == id)
        .map(|frame| frame.length)
        .collect()
}

fn raw_pong(nonce: u32) -> Vec<u8> {
    raw_frame(TAG_PING, FLAG_ACK, nonce, SESSION_ID, &[])
}

fn drive<IO: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<IO>,
    cx: &mut Context<'_>,
    iterations: usize,
) {
    for _ in 0..iterations {
        let _ = conn.poll(cx);
    }
}

fn settle<IO: AsyncRead + AsyncWrite + Unpin>(
    server: &mut Connection<IO>,
    client: &mut Connection<IO>,
    cx: &mut Context<'_>,
) {
    for _ in 0..100 {
        let s1 = server.poll(cx);
        if let Poll::Ready(Err(e)) = s1 {
            panic!("server connection error: {e}");
        }
        let c1 = client.poll(cx);
        if let Poll::Ready(Err(e)) = c1 {
            panic!("client connection error: {e}");
        }
        // Frames written by `client.poll` above may only be read by the
        // server on a subsequent poll, and any resulting control frame may
        // only be read by the client on another poll.
        let s2 = server.poll(cx);
        if let Poll::Ready(Err(e)) = s2 {
            panic!("server connection error: {e}");
        }
        let c2 = client.poll(cx);
        if let Poll::Ready(Err(e)) = c2 {
            panic!("client connection error: {e}");
        }

        if s1.is_pending() && c1.is_pending() && s2.is_pending() && c2.is_pending() {
            break;
        }
    }
}

fn poll_write(
    stream: &mut Stream,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> Poll<std::io::Result<usize>> {
    Pin::new(stream).poll_write(cx, buf)
}

fn poll_read(
    stream: &mut Stream,
    cx: &mut Context<'_>,
    buf: &mut [u8],
) -> Poll<std::io::Result<usize>> {
    Pin::new(stream).poll_read(cx, buf)
}

struct CountingWake(AtomicUsize);

impl futures::task::ArcWake for CountingWake {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn cumulative_stream_data_cannot_exceed_connection_window() {
    let _ = env_logger::try_init();

    // Two streams each stay within the 256 KiB per-stream cap, but together
    // they exceed the shared connection budget.
    const BUDGET: usize = 384 * 1024;
    const STREAM_BODY: usize = 200 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .max_frame_size(256 * 1024)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let a = StreamId::new(b"a");
    let b = StreamId::new(b"b");
    let body_a = vec![0x11u8; STREAM_BODY];
    let body_b = vec![0x22u8; STREAM_BODY];

    futures::executor::block_on(peer.write_all(&raw_data(a, FLAG_SYN, &body_a))).unwrap();
    drive(&mut conn, &mut cx, 100);

    let first_out = drain_available(&mut peer);
    assert!(
        go_away_code(&first_out).is_none(),
        "first stream body is within the connection budget"
    );

    futures::executor::block_on(peer.write_all(&raw_data(b, FLAG_SYN, &body_b))).unwrap();
    drive(&mut conn, &mut cx, 200);

    let second_out = drain_available(&mut peer);
    assert_eq!(
        go_away_code(&second_out),
        Some(1),
        "combined data across streams exceeding the connection budget must be a protocol error"
    );
}

#[test]
fn opening_frame_exceeding_configured_stream_window_is_protocol_error() {
    let _ = env_logger::try_init();

    let stream_window = 64 * 1024;
    let cfg = Config::builder()
        .stream_receive_window(Some(stream_window))
        .max_connection_receive_window(Some(1024 * 1024))
        .max_frame_size(128 * 1024)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let body = vec![0u8; stream_window + 1];
    let frame = raw_data(StreamId::new(b"big"), FLAG_SYN, &body);
    futures::executor::block_on(peer.write_all(&frame)).unwrap();
    drive(&mut conn, &mut cx, 200);

    let out = drain_available(&mut peer);
    assert_eq!(
        go_away_code(&out),
        Some(1),
        "opening frame above the configured fixed stream window must be a protocol error"
    );
}

#[test]
fn bogus_session_updates_are_ignored_or_clamped() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut a = conn.new_stream(b"a").unwrap();
    let mut b = conn.new_stream(b"b").unwrap();

    let first = vec![0xAAu8; BUDGET];
    match poll_write(&mut a, &mut cx, &first) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET),
        other => panic!("expected initial connection credit write, got {other:?}"),
    }

    // A zero-credit update changes nothing: the shared send window stays empty
    // even though stream `a` still has per-stream credit.
    futures::executor::block_on(peer.write_all(&raw_session_update(0))).unwrap();
    drive(&mut conn, &mut cx, 100);
    assert!(
        matches!(poll_write(&mut a, &mut cx, b"x"), Poll::Pending),
        "zero session update must not grant connection credit"
    );

    // A huge update is clamped to the configured connection budget. Stream `b`
    // has 256 KiB of stream credit and asks to write 128 KiB, but can only get
    // the clamped 64 KiB from the connection window.
    futures::executor::block_on(peer.write_all(&raw_session_update(u32::MAX))).unwrap();
    drive(&mut conn, &mut cx, 100);

    let requested = vec![0xBBu8; 128 * 1024];
    match poll_write(&mut b, &mut cx, &requested) {
        Poll::Ready(Ok(n)) => assert_eq!(
            n, BUDGET,
            "session update must be clamped to the configured connection budget"
        ),
        other => panic!("expected clamped partial write, got {other:?}"),
    }
    assert!(
        matches!(poll_write(&mut b, &mut cx, b"x"), Poll::Pending),
        "connection credit must be exhausted again at the clamped budget"
    );
}

#[test]
fn accepts_exactly_budget_and_rejects_one_more_byte() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"exact");
    let body = vec![0x5Au8; BUDGET];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);

    let out = drain_available(&mut peer);
    assert!(
        go_away_code(&out).is_none(),
        "exactly the connection budget must be accepted"
    );
    assert!(
        session_window_updates(&out).is_empty(),
        "nothing consumed means no connection credit returned yet"
    );

    futures::executor::block_on(peer.write_all(&raw_data(id, 0, b"x"))).unwrap();
    drive(&mut conn, &mut cx, 200);
    let out = drain_available(&mut peer);
    assert_eq!(
        go_away_code(&out),
        Some(1),
        "one byte over the connection budget must be a protocol error"
    );
}

#[test]
fn connection_update_only_after_half_budget_consumed() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"half");
    let mut stream = conn.new_stream(b"half").unwrap();

    let body = vec![0x77u8; BUDGET / 2];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; BUDGET / 4];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET / 4),
        other => panic!("expected first partial read, got {other:?}"),
    }

    drive(&mut conn, &mut cx, 50);
    let out = drain_available(&mut peer);
    assert!(
        session_window_updates(&out).is_empty(),
        "no connection update should be sent below half the budget consumed"
    );

    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET / 4),
        other => panic!("expected second partial read, got {other:?}"),
    }

    drive(&mut conn, &mut cx, 50);
    let out = drain_available(&mut peer);
    assert_eq!(
        session_window_updates(&out),
        vec![(BUDGET / 2) as u32],
        "consuming exactly half the budget should return one batched connection update"
    );
}

#[test]
fn multiple_streams_aggregate_to_single_connection_update() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let a = StreamId::new(b"a");
    let b = StreamId::new(b"b");
    let mut stream_a = conn.new_stream(b"a").unwrap();
    let mut stream_b = conn.new_stream(b"b").unwrap();

    let body = vec![0x33u8; 16 * 1024];
    futures::executor::block_on(peer.write_all(&raw_data(a, FLAG_SYN, &body))).unwrap();
    futures::executor::block_on(peer.write_all(&raw_data(b, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; 16 * 1024];
    assert!(matches!(
        poll_read(&mut stream_a, &mut cx, &mut buf),
        Poll::Ready(Ok(n)) if n == 16 * 1024
    ));
    drive(&mut conn, &mut cx, 20);
    let out = drain_available(&mut peer);
    assert!(
        session_window_updates(&out).is_empty(),
        "half a stream from one stream is below the connection threshold"
    );

    assert!(matches!(
        poll_read(&mut stream_b, &mut cx, &mut buf),
        Poll::Ready(Ok(n)) if n == 16 * 1024
    ));
    drive(&mut conn, &mut cx, 50);
    let out = drain_available(&mut peer);
    assert_eq!(
        session_window_updates(&out),
        vec![32 * 1024],
        "consumed bytes across streams should aggregate into one connection update"
    );
}

#[test]
fn partial_read_then_drop_refunds_only_unread_bytes() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 128 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"partial");
    let mut stream = conn.new_stream(b"partial").unwrap();

    let body = vec![0x99u8; 96 * 1024];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; 32 * 1024];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, 32 * 1024),
        other => panic!("expected partial read, got {other:?}"),
    }

    // Drop the stream with 64 KiB still unread. Total credit returned must be
    // exactly the 96 KiB received (32 KiB read + 64 KiB discarded), never 128.
    drop(stream);
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);

    let updates = session_window_updates(&out);
    let total: u32 = updates.iter().sum();
    assert_eq!(
        total,
        96 * 1024,
        "connection update after partial read + drop must refund only unread bytes"
    );
}

/// A stalled unread stream only pins its fixed per-stream cap; the remaining
/// connection budget is still usable by other streams.
#[test]
fn unread_stream_does_not_starve_other_streams_under_budget() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 32 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(2 * STREAM_WINDOW))
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_frame_size(STREAM_WINDOW)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut client_a = client.new_stream(b"a").unwrap();
    let mut client_b = client.new_stream(b"b").unwrap();
    let mut server_a = server.new_stream(b"a").unwrap();
    let mut server_b = server.new_stream(b"b").unwrap();

    let payload_a = vec![0x12u8; STREAM_WINDOW];
    let payload_b = vec![0x34u8; STREAM_WINDOW];

    assert!(matches!(
        poll_write(&mut client_a, &mut cx, &payload_a),
        Poll::Ready(Ok(n)) if n == STREAM_WINDOW
    ));
    assert!(
        matches!(poll_write(&mut client_a, &mut cx, b"x"), Poll::Pending),
        "stream a should be capped at its fixed stream window"
    );

    // Stream a is full and unread, but only its 32 KiB cap is pinned, so stream
    // b can use the other 32 KiB of the connection budget.
    assert!(matches!(
        poll_write(&mut client_b, &mut cx, &payload_b),
        Poll::Ready(Ok(n)) if n == STREAM_WINDOW
    ));

    settle(&mut server, &mut client, &mut cx);

    let mut received = vec![0u8; STREAM_WINDOW];
    let mut read = 0;
    while read < STREAM_WINDOW {
        match poll_read(&mut server_b, &mut cx, &mut received[read..]) {
            Poll::Ready(Ok(0)) => panic!("unexpected EOF on stream b"),
            Poll::Ready(Ok(n)) => read += n,
            other => panic!("stream b should have data despite stalled stream a: {other:?}"),
        }
    }
    assert_eq!(received, payload_b);

    // Stream a's data is still intact and readable.
    let mut received_a = vec![0u8; STREAM_WINDOW];
    let mut read_a = 0;
    while read_a < STREAM_WINDOW {
        match poll_read(&mut server_a, &mut cx, &mut received_a[read_a..]) {
            Poll::Ready(Ok(0)) => panic!("unexpected EOF on stream a"),
            Poll::Ready(Ok(n)) => read_a += n,
            other => panic!("stream a data should still be readable: {other:?}"),
        }
    }
    assert_eq!(received_a, payload_a);
}

#[test]
fn bounded_budget_churn_does_not_leak_connection_credit() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 16 * 1024;
    const CHUNK: usize = 8 * 1024;
    const ITERATIONS: usize = 48;

    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_num_streams(256)
        .build()
        .expect("valid config");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);
    let server_handle = server.handle().unwrap();

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    for i in 0..ITERATIONS {
        let id = format!("churn-{i}");
        let server_stream = server.new_stream(id.as_bytes()).unwrap();
        let mut client_stream = client.new_stream(id.as_bytes()).unwrap();

        let payload = vec![(i % 251) as u8; CHUNK];
        match poll_write(&mut client_stream, &mut cx, &payload) {
            Poll::Ready(Ok(n)) => assert_eq!(
                n, CHUNK,
                "iteration {i}: write must succeed while unread streams refund their credit"
            ),
            other => panic!("iteration {i}: connection credit leaked, write returned {other:?}"),
        }

        let expected_total = ((i + 1) * CHUNK) as u64;
        for _ in 0..200 {
            let _ = server.poll(&mut cx);
            let _ = client.poll(&mut cx);
            if server_handle.traffic().data_bytes_in >= expected_total {
                break;
            }
        }
        assert!(
            server_handle.traffic().data_bytes_in >= expected_total,
            "iteration {i}: data was not delivered"
        );

        // Drop without reading: all CHUNK bytes must be refunded to the shared
        // budget, otherwise two iterations exhaust the 16 KiB window forever.
        drop(server_stream);
        for _ in 0..100 {
            let _ = server.poll(&mut cx);
            let _ = client.poll(&mut cx);
        }

        drop(client_stream);
        for _ in 0..100 {
            let _ = server.poll(&mut cx);
            let _ = client.poll(&mut cx);
        }
    }
}

#[test]
fn session_update_wakes_all_writers_blocked_on_connection_credit() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 16 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(16 * 1024)
        .max_num_streams(8)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let noop = Waker::noop();
    let mut noop_cx = Context::from_waker(noop);

    let counter_b = Arc::new(CountingWake(AtomicUsize::new(0)));
    let counter_c = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker_b = futures::task::waker(counter_b.clone());
    let waker_c = futures::task::waker(counter_c.clone());
    let mut cx_b = Context::from_waker(&waker_b);
    let mut cx_c = Context::from_waker(&waker_c);

    let mut a = conn.new_stream(b"a").unwrap();
    let mut b = conn.new_stream(b"b").unwrap();
    let mut c = conn.new_stream(b"c").unwrap();

    let payload = vec![0x44u8; BUDGET];
    match poll_write(&mut a, &mut noop_cx, &payload) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET),
        other => panic!("expected full connection-budget write, got {other:?}"),
    }

    assert!(matches!(poll_write(&mut b, &mut cx_b, b"b"), Poll::Pending));
    assert!(matches!(poll_write(&mut c, &mut cx_c, b"c"), Poll::Pending));
    assert_eq!(counter_b.0.load(Ordering::SeqCst), 0);
    assert_eq!(counter_c.0.load(Ordering::SeqCst), 0);

    futures::executor::block_on(peer.write_all(&raw_session_update(1024))).unwrap();
    drive(&mut conn, &mut noop_cx, 100);

    assert!(
        counter_b.0.load(Ordering::SeqCst) > 0,
        "first writer blocked on connection credit was not woken"
    );
    assert!(
        counter_c.0.load(Ordering::SeqCst) > 0,
        "second writer blocked on connection credit was not woken"
    );
    assert!(matches!(
        poll_write(&mut b, &mut cx_b, b"b"),
        Poll::Ready(Ok(1))
    ));
}

#[test]
fn stream_update_wakes_stream_credit_writer_after_session_update() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 16 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(1024 * 1024))
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_frame_size(STREAM_WINDOW)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let noop = Waker::noop();
    let mut noop_cx = Context::from_waker(noop);

    let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
    let waker = futures::task::waker(counter.clone());
    let mut counted_cx = Context::from_waker(&waker);

    let id = StreamId::new(b"stream-credit");
    let mut stream = conn.new_stream(b"stream-credit").unwrap();
    let payload = vec![0x66u8; STREAM_WINDOW];
    match poll_write(&mut stream, &mut noop_cx, &payload) {
        Poll::Ready(Ok(n)) => assert_eq!(n, STREAM_WINDOW),
        other => panic!("expected full stream-window write, got {other:?}"),
    }

    // The stream window is empty even though connection credit remains.
    assert!(matches!(
        poll_write(&mut stream, &mut counted_cx, b"x"),
        Poll::Pending
    ));
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);

    // A session update wakes all writer wakers (spuriously for this stream),
    // but cannot make the stream-credit-blocked writer proceed.
    futures::executor::block_on(peer.write_all(&raw_session_update(64 * 1024))).unwrap();
    drive(&mut conn, &mut noop_cx, 100);
    assert!(
        counter.0.load(Ordering::SeqCst) > 0,
        "session update should wake writer wakers"
    );
    let wakes_after_session = counter.0.load(Ordering::SeqCst);
    assert!(
        matches!(
            poll_write(&mut stream, &mut counted_cx, b"x"),
            Poll::Pending
        ),
        "connection credit alone must not unblock a stream-credit-blocked writer"
    );

    // Only the stream's own update lets it proceed.
    futures::executor::block_on(peer.write_all(&raw_stream_update(id, STREAM_WINDOW as u32)))
        .unwrap();
    drive(&mut conn, &mut noop_cx, 100);
    assert!(
        counter.0.load(Ordering::SeqCst) > wakes_after_session,
        "stream update should wake the stream-credit-blocked writer"
    );
    assert!(matches!(
        poll_write(&mut stream, &mut counted_cx, b"x"),
        Poll::Ready(Ok(1))
    ));
}

#[test]
fn pending_connection_update_is_flushed_during_graceful_close() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"closing");
    let mut stream = conn.new_stream(b"closing").unwrap();

    let body = vec![0xCCu8; BUDGET / 2];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; BUDGET / 2];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET / 2),
        other => panic!("expected read crossing update threshold, got {other:?}"),
    }

    // Close before polling the connection again: the staged session update
    // must be carried through Closing's pending-frame flush.
    conn.close();
    let mut done = false;
    for _ in 0..200 {
        match conn.poll(&mut cx) {
            Poll::Ready(Ok(())) => {
                done = true;
                break;
            }
            Poll::Ready(Err(ConnectionError::Closed)) => {
                done = true;
                break;
            }
            Poll::Ready(Err(e)) => panic!("graceful close failed: {e}"),
            Poll::Pending => {}
        }
    }
    assert!(
        done || conn.is_complete(),
        "connection did not finish closing"
    );

    let out = drain_available(&mut peer);
    let frames = parse_frames(&out);
    assert!(
        frames.iter().any(|frame| frame.tag == TAG_WINDOW_UPDATE
            && frame.stream_id == SESSION_ID
            && frame.length == (BUDGET / 2) as u32),
        "pending session WindowUpdate was not flushed during close: {frames:?}"
    );
    assert_eq!(
        go_away_code(&out),
        Some(0),
        "graceful close should flush GoAway after pending frames"
    );
}

#[test]
fn randomized_flow_control_model_preserves_budget_and_windows() {
    let _ = env_logger::try_init();

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 32) as u32) % bound
        }
    }

    const BUDGET: usize = 32 * 1024;
    const STREAM_WINDOW: usize = 8 * 1024;
    const STREAMS: usize = 4;
    const OPS: usize = 300;

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    for seed in 1..=5u64 {
        let cfg = Config::builder()
            .max_connection_receive_window(Some(BUDGET))
            .stream_receive_window(Some(STREAM_WINDOW))
            .max_frame_size(4 * 1024)
            .max_num_streams(8)
            .build()
            .expect("valid config");

        let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let mut server = Connection::new(server_endpoint, cfg.clone());
        let mut client = Connection::new(client_endpoint, cfg);

        let mut server_streams: Vec<_> = (0..STREAMS)
            .map(|i| server.new_stream(format!("model-{i}").as_bytes()).unwrap())
            .collect();
        let mut client_streams: Vec<_> = (0..STREAMS)
            .map(|i| client.new_stream(format!("model-{i}").as_bytes()).unwrap())
            .collect();

        let mut expected: Vec<Vec<u8>> = vec![Vec::new(); STREAMS];
        let mut read_pos = [0usize; STREAMS];
        let mut rng = Lcg(seed);

        for step in 0..OPS {
            if rng.next(2) == 0 {
                let idx = rng.next(STREAMS as u32) as usize;
                let len = (rng.next(4096) + 1) as usize;
                let start = expected[idx].len();
                let payload: Vec<u8> = (0..len)
                    .map(|j| ((idx * 31 + start + j) % 251) as u8)
                    .collect();
                match poll_write(&mut client_streams[idx], &mut cx, &payload) {
                    Poll::Ready(Ok(n)) => expected[idx].extend_from_slice(&payload[..n]),
                    Poll::Ready(Err(e)) => panic!("seed {seed} step {step}: write error {e}"),
                    Poll::Pending => {}
                }
            } else {
                let idx = rng.next(STREAMS as u32) as usize;
                let len = (rng.next(4096) + 1) as usize;
                let mut buf = vec![0u8; len];
                match poll_read(&mut server_streams[idx], &mut cx, &mut buf) {
                    Poll::Ready(Ok(n)) => {
                        let pos = read_pos[idx];
                        assert!(
                            pos + n <= expected[idx].len(),
                            "seed {seed} step {step}: read more bytes than were written"
                        );
                        assert_eq!(
                            &buf[..n],
                            &expected[idx][pos..pos + n],
                            "seed {seed} step {step}: payload corruption"
                        );
                        read_pos[idx] += n;
                    }
                    Poll::Ready(Err(e)) => panic!("seed {seed} step {step}: read error {e}"),
                    Poll::Pending => {}
                }
            }

            settle(&mut server, &mut client, &mut cx);

            let buffered_total: usize = expected
                .iter()
                .zip(read_pos.iter())
                .map(|(bytes, read)| bytes.len() - read)
                .sum();
            assert!(
                buffered_total <= BUDGET,
                "seed {seed} step {step}: {buffered_total} buffered bytes exceed connection budget {BUDGET}"
            );
            for i in 0..STREAMS {
                let buffered = expected[i].len() - read_pos[i];
                assert!(
                    buffered <= STREAM_WINDOW,
                    "seed {seed} step {step}: stream {i} buffered {buffered} exceeds its window {STREAM_WINDOW}"
                );
            }
        }

        // Drain everything accepted during the random operations.
        for _ in 0..200 {
            for idx in 0..STREAMS {
                while read_pos[idx] < expected[idx].len() {
                    let remaining = expected[idx].len() - read_pos[idx];
                    let take = remaining.min(2048);
                    let mut buf = vec![0u8; take];
                    match poll_read(&mut server_streams[idx], &mut cx, &mut buf) {
                        Poll::Ready(Ok(0)) => panic!("seed {seed}: unexpected EOF during drain"),
                        Poll::Ready(Ok(n)) => {
                            let pos = read_pos[idx];
                            assert_eq!(
                                &buf[..n],
                                &expected[idx][pos..pos + n],
                                "seed {seed}: final drain payload corruption"
                            );
                            read_pos[idx] += n;
                        }
                        Poll::Ready(Err(e)) => panic!("seed {seed}: final read error {e}"),
                        Poll::Pending => break,
                    }
                }
            }
            settle(&mut server, &mut client, &mut cx);
            let all_read = (0..STREAMS).all(|i| read_pos[i] == expected[i].len());
            if all_read {
                break;
            }
        }

        for i in 0..STREAMS {
            assert_eq!(
                read_pos[i],
                expected[i].len(),
                "seed {seed}: stream {i} did not drain all accepted bytes"
            );
        }
    }
}

#[test]
fn streams_multiple_megabytes_with_tiny_windows() {
    let _ = env_logger::try_init();

    async fn run() {
        let cfg = Config::builder()
            .max_connection_receive_window(Some(128 * 1024))
            .stream_receive_window(Some(64 * 1024))
            .max_num_streams(4)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(cfg.clone(), cfg, None)
            .await
            .expect("connect");
        let mut server_stream = server.new_stream(b"streaming").unwrap();
        let mut client_stream = client.new_stream(b"streaming").unwrap();

        tokio::task::spawn(async move {
            loop {
                if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
        tokio::task::spawn(async move {
            loop {
                if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });

        const SIZE: usize = 2 * 1024 * 1024;
        let payload: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        let write_payload = payload.clone();
        let writer = tokio::task::spawn(async move {
            client_stream.write_all(&write_payload).await.unwrap();
            client_stream.close().await.unwrap();
        });

        let mut received = vec![0u8; SIZE];
        let mut offset = 0;
        while offset < SIZE {
            let end = (offset + 4096).min(SIZE);
            let n = server_stream
                .read(&mut received[offset..end])
                .await
                .unwrap();
            assert!(n > 0, "unexpected EOF after {offset} bytes");
            offset += n;
            if offset % (256 * 1024) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        let mut eof = [0u8; 1];
        assert_eq!(server_stream.read(&mut eof).await.unwrap(), 0);
        assert_eq!(received, payload);
        writer.await.unwrap();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(20), run())
                .await
                .expect("streaming with tiny windows timed out");
        });
}

#[test]
fn unknown_session_update_does_not_tear_down_and_other_streams_still_work() {
    let _ = env_logger::try_init();

    let cfg = Config::builder()
        .max_connection_receive_window(Some(64 * 1024))
        .stream_receive_window(Some(64 * 1024))
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut stream = conn.new_stream(b"live").unwrap();
    assert!(matches!(
        poll_write(&mut stream, &mut cx, b"hello"),
        Poll::Ready(Ok(5))
    ));

    // Interleave updates for an unknown stream and the session, then verify
    // the connection is still alive and the stream can still be used.
    let unknown = raw_stream_update(StreamId::new(b"never-opened"), 1024);
    futures::executor::block_on(peer.write_all(&unknown)).unwrap();
    futures::executor::block_on(peer.write_all(&raw_stream_update(StreamId::new(b"live"), 1024)))
        .unwrap();
    futures::executor::block_on(peer.write_all(&raw_session_update(1024))).unwrap();
    drive(&mut conn, &mut cx, 100);

    let out = drain_available(&mut peer);
    assert!(
        go_away_code(&out).is_none(),
        "updates must not tear down connection"
    );
    assert!(matches!(
        poll_write(&mut stream, &mut cx, b"world"),
        Poll::Ready(Ok(5))
    ));
}

// Re-export check: Ping frames emitted by the RTT task are tolerated by the
// parser and ignored by the assertions above.
#[test]
fn overflowing_stream_window_update_is_protocol_error() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(1024 * 1024))
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"overflow");
    let mut stream = conn.new_stream(b"overflow").unwrap();
    // Activate the stream and consume 2 bytes of its send window.
    assert!(matches!(
        poll_write(&mut stream, &mut cx, b"hi"),
        Poll::Ready(Ok(2))
    ));
    let current_send_window = (STREAM_WINDOW - 2) as u32;

    // A first update can reach u32::MAX exactly without overflowing.
    let max_credit = u32::MAX - current_send_window;
    futures::executor::block_on(peer.write_all(&raw_stream_update(id, max_credit))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    assert!(
        go_away_code(&out).is_none(),
        "an update reaching u32::MAX exactly must not overflow"
    );

    // One more byte of credit would exceed u32::MAX: this must terminate with
    // a protocol error rather than panicking.
    futures::executor::block_on(peer.write_all(&raw_stream_update(id, 1))).unwrap();
    drive(&mut conn, &mut cx, 200);
    let out = drain_available(&mut peer);
    assert_eq!(
        go_away_code(&out),
        Some(1),
        "overflowing stream window update must be a protocol error"
    );
}

#[test]
fn fixed_stream_window_smaller_than_max_frame_size_chunks_writes() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 4 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(64 * 1024))
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_frame_size(16 * 1024)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut server = Connection::new(server_endpoint, cfg.clone());
    let mut client = Connection::new(client_endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut client_stream = client.new_stream(b"small-window").unwrap();
    let mut server_stream = server.new_stream(b"small-window").unwrap();

    let payload: Vec<u8> = (0..20 * 1024).map(|i| (i % 251) as u8).collect();
    let mut sent = 0;
    let mut read = 0;
    let mut writes = 0;
    let mut received = vec![0u8; payload.len()];

    for _ in 0..10_000 {
        if sent < payload.len() {
            match poll_write(&mut client_stream, &mut cx, &payload[sent..]) {
                Poll::Ready(Ok(0)) => panic!("zero-progress write"),
                Poll::Ready(Ok(n)) => {
                    assert!(
                        n <= STREAM_WINDOW,
                        "write of {n} bytes exceeded fixed stream window {STREAM_WINDOW}"
                    );
                    sent += n;
                    writes += 1;
                }
                Poll::Ready(Err(e)) => panic!("write error: {e}"),
                Poll::Pending => {}
            }
        }
        if read < payload.len() {
            match poll_read(
                &mut server_stream,
                &mut cx,
                &mut received[read..(read + 2048).min(payload.len())],
            ) {
                Poll::Ready(Ok(0)) => panic!("unexpected EOF"),
                Poll::Ready(Ok(n)) => read += n,
                Poll::Ready(Err(e)) => panic!("read error: {e}"),
                Poll::Pending => {}
            }
        }
        settle(&mut server, &mut client, &mut cx);
        if sent == payload.len() && read == payload.len() {
            break;
        }
    }

    assert_eq!(sent, payload.len(), "did not finish writing");
    assert_eq!(read, payload.len(), "did not finish reading");
    assert!(
        writes >= 5,
        "small window should force multiple frames/writes"
    );
    assert_eq!(&received[..], &payload[..]);
}

#[test]
fn randomized_shared_fixed_config_transfers_exactly() {
    let _ = env_logger::try_init();

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 32) as u32) % bound
        }
    }

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    for seed in 1..=8u64 {
        let mut rng = Lcg(seed);
        let stream_window = 1024 + rng.next(32 * 1024) as usize;
        let conn_window = stream_window + rng.next((3 * stream_window) as u32 + 1) as usize;
        let max_frame_size = (512 + rng.next(16 * 1024) as usize).min(conn_window);

        let cfg = Config::builder()
            .max_connection_receive_window(Some(conn_window))
            .stream_receive_window(Some(stream_window))
            .max_frame_size(max_frame_size)
            .max_num_streams(4)
            .build()
            .expect("valid config");

        let (server_endpoint, client_endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let mut server = Connection::new(server_endpoint, cfg.clone());
        let mut client = Connection::new(client_endpoint, cfg);
        let mut server_stream = server.new_stream(b"random-config").unwrap();
        let mut client_stream = client.new_stream(b"random-config").unwrap();

        let payload_len = stream_window * 2 + rng.next(1024) as usize + 17;
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| ((i.wrapping_mul(37) + seed as usize) % 251) as u8)
            .collect();
        let mut sent = 0;
        let mut read = 0;
        let mut received = vec![0u8; payload_len];

        for _ in 0..50_000 {
            if sent < payload_len {
                match poll_write(&mut client_stream, &mut cx, &payload[sent..]) {
                    Poll::Ready(Ok(0)) => panic!("seed {seed}: zero-progress write"),
                    Poll::Ready(Ok(n)) => sent += n,
                    Poll::Ready(Err(e)) => panic!("seed {seed}: write error {e}"),
                    Poll::Pending => {}
                }
            }
            if read < payload_len {
                let end = (read + 3072).min(payload_len);
                match poll_read(&mut server_stream, &mut cx, &mut received[read..end]) {
                    Poll::Ready(Ok(0)) => panic!("seed {seed}: unexpected EOF"),
                    Poll::Ready(Ok(n)) => read += n,
                    Poll::Ready(Err(e)) => panic!("seed {seed}: read error {e}"),
                    Poll::Pending => {}
                }
            }
            settle(&mut server, &mut client, &mut cx);
            assert!(
                sent.saturating_sub(read) <= stream_window,
                "seed {seed}: unread bytes {} exceed stream window {stream_window}",
                sent.saturating_sub(read)
            );
            if sent == payload_len && read == payload_len {
                break;
            }
        }

        assert_eq!(sent, payload_len, "seed {seed}: incomplete write");
        assert_eq!(read, payload_len, "seed {seed}: incomplete read");
        assert_eq!(&received[..], &payload[..], "seed {seed}: payload mismatch");
    }
}

#[test]
fn fin_and_rst_unread_streams_refund_connection_credit() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 16 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(2 * STREAM_WINDOW))
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    // FIN + unread body.
    let fin_id = StreamId::new(b"fin-unread");
    let fin_stream = conn.new_stream(b"fin-unread").unwrap();
    let body = vec![0x21u8; STREAM_WINDOW];
    futures::executor::block_on(peer.write_all(&raw_data(fin_id, FLAG_SYN | FLAG_FIN, &body)))
        .unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    drop(fin_stream);
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    let refunded: u32 = session_window_updates(&out).iter().sum();
    assert_eq!(
        refunded, STREAM_WINDOW as u32,
        "dropping a FIN-closed unread stream should refund all its buffered bytes"
    );

    // RST + unread body: the reset retains buffered data until the handle is
    // dropped, and the drop must refund it.
    let rst_id = StreamId::new(b"rst-unread");
    let rst_stream = conn.new_stream(b"rst-unread").unwrap();
    futures::executor::block_on(peer.write_all(&raw_data(rst_id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);
    let rst = raw_data(rst_id, 0x02, &[]);
    futures::executor::block_on(peer.write_all(&rst)).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    drop(rst_stream);
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    let refunded: u32 = session_window_updates(&out).iter().sum();
    assert_eq!(
        refunded, STREAM_WINDOW as u32,
        "dropping an RST-closed unread stream should refund all its buffered bytes"
    );
}

#[test]
fn unclaimed_peer_closed_stream_pins_budget_until_claimed_then_refunds() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 16 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let x = StreamId::new(b"unclaimed");
    let y = StreamId::new(b"other");
    let half = vec![0x42u8; BUDGET / 2];

    // Peer opens and closes stream x before we ever claim it; its unread data
    // stays held, consuming half the connection budget.
    futures::executor::block_on(peer.write_all(&raw_data(x, FLAG_SYN | FLAG_FIN, &half))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    // Another stream uses the remaining half.
    futures::executor::block_on(peer.write_all(&raw_data(y, FLAG_SYN, &half))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    // Claiming then dropping the held stream frees its half of the budget.
    let x_handle = conn.new_stream(b"unclaimed").unwrap();
    drop(x_handle);
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    let refunded: u32 = session_window_updates(&out).iter().sum();
    assert_eq!(
        refunded,
        (BUDGET / 2) as u32,
        "claiming and dropping an unclaimed held stream should refund its unread bytes"
    );

    // The refunded credit permits one more byte on the still-open stream y.
    futures::executor::block_on(peer.write_all(&raw_data(y, 0, b"z"))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    assert!(
        go_away_code(&out).is_none(),
        "refunded credit should allow additional data on another stream"
    );
}

#[test]
fn auto_tuning_cannot_grow_past_connection_budget() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 384 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .max_frame_size(256 * 1024)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    // Let the connection emit its RTT ping, then delay the pong so the
    // measured RTT is large enough to make the fast-consumption window
    // doubling condition reliably true.
    drive(&mut conn, &mut cx, 5);
    let ping_out = drain_available(&mut peer);
    let nonce = parse_frames(&ping_out)
        .into_iter()
        .find(|frame| frame.tag == TAG_PING && frame.flags == FLAG_SYN)
        .map(|frame| frame.length)
        .expect("connection should emit an RTT ping request");
    std::thread::sleep(Duration::from_millis(50));
    futures::executor::block_on(peer.write_all(&raw_pong(nonce))).unwrap();
    drive(&mut conn, &mut cx, 50);
    let _ = drain_available(&mut peer);

    let id = StreamId::new(b"autotune");
    let mut stream = conn.new_stream(b"autotune").unwrap();
    let initial_window = 256 * 1024usize;
    let body = vec![0x55u8; initial_window / 2];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; initial_window / 2];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, initial_window / 2),
        other => panic!("expected full initial half-window read, got {other:?}"),
    }
    // Next read triggers the stream window update (and auto-tuning check).
    let mut empty = [0u8; 1];
    assert!(matches!(
        poll_read(&mut stream, &mut cx, &mut empty),
        Poll::Pending
    ));
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);

    // Without the connection cap the window would double to 512 KiB. Capped at
    // the 384 KiB connection budget, the returned credit is 384 - 128 = 256 KiB.
    assert_eq!(
        stream_window_updates(&out, id),
        vec![256 * 1024],
        "auto-tuned stream window update must be bounded by the connection budget"
    );
    assert!(
        session_window_updates(&out).is_empty(),
        "only half the stream window was read, below the connection update threshold"
    );
}

#[test]
fn close_sync_flushes_pending_connection_update_before_completing() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .close_sync(true)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"close-sync");
    let mut stream = conn.new_stream(b"close-sync").unwrap();
    let body = vec![0xD5u8; BUDGET / 2];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; BUDGET / 2];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET / 2),
        other => panic!("expected read crossing connection threshold, got {other:?}"),
    }

    conn.close();
    match conn.poll(&mut cx) {
        Poll::Pending => {}
        Poll::Ready(Ok(())) => panic!("close_sync completed before peer GoAway"),
        Poll::Ready(Err(e)) => panic!("close_sync failed before peer GoAway: {e}"),
    }

    let out = drain_available(&mut peer);
    assert!(
        session_window_updates(&out).contains(&((BUDGET / 2) as u32)),
        "pending session update must flush before waiting for the GoAway reply"
    );
    assert_eq!(
        go_away_code(&out),
        Some(0),
        "close_sync should send GoAway and wait for the reply"
    );

    let go_away = raw_frame(TAG_GO_AWAY, 0, 0, SESSION_ID, &[]);
    futures::executor::block_on(peer.write_all(&go_away)).unwrap();
    let mut done = false;
    for _ in 0..200 {
        match conn.poll(&mut cx) {
            Poll::Ready(Ok(())) => {
                done = true;
                break;
            }
            Poll::Ready(Err(ConnectionError::Closed)) => {
                done = true;
                break;
            }
            Poll::Ready(Err(e)) => panic!("close_sync failed after GoAway reply: {e}"),
            Poll::Pending => {}
        }
    }
    assert!(done || conn.is_complete(), "close_sync did not complete");
}

#[test]
fn malformed_frame_sequences_do_not_panic_or_hang() {
    let _ = env_logger::try_init();

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 32) as u32) % bound
        }
    }

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let ids = [
        StreamId::new(b"fz-a"),
        StreamId::new(b"fz-b"),
        StreamId::new(b"fz-unknown"),
    ];

    for seed in 1..=8u64 {
        let cfg = Config::builder()
            .max_connection_receive_window(Some(16 * 1024))
            .stream_receive_window(Some(8 * 1024))
            .max_num_streams(8)
            .build()
            .expect("valid config");
        let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
        let mut conn = Connection::new(endpoint, cfg);
        let mut rng = Lcg(seed);

        for step in 0..80 {
            let frame = match rng.next(5) {
                0 => {
                    let id = ids[rng.next(ids.len() as u32) as usize];
                    let len = rng.next(1024) as usize;
                    let body = vec![(step % 251) as u8; len];
                    let flags = FLAG_SYN
                        | if rng.next(4) == 0 { FLAG_FIN } else { 0 }
                        | if rng.next(8) == 0 { 0x02 } else { 0 };
                    raw_data(id, flags, &body)
                }
                1 => {
                    let id = ids[rng.next(ids.len() as u32) as usize];
                    let len = rng.next(512) as usize;
                    let body = vec![0u8; len];
                    let flags = [0u8, FLAG_FIN, 0x02, FLAG_SYN | FLAG_FIN][rng.next(4) as usize];
                    raw_data(id, flags, &body)
                }
                2 => {
                    let id = ids[rng.next(ids.len() as u32) as usize];
                    let credit = match rng.next(4) {
                        0 => 0,
                        1 => 1,
                        2 => 1024,
                        _ => u32::MAX,
                    };
                    raw_stream_update(id, credit)
                }
                3 => {
                    let credit = match rng.next(4) {
                        0 => 0,
                        1 => 1,
                        2 => 1024,
                        _ => u32::MAX,
                    };
                    raw_session_update(credit)
                }
                _ => raw_frame(TAG_PING, FLAG_SYN, rng.next(10_000), SESSION_ID, &[]),
            };
            futures::executor::block_on(peer.write_all(&frame)).unwrap();
            let mut errored = false;
            for _ in 0..20 {
                match conn.poll(&mut cx) {
                    Poll::Ready(Err(_)) => {
                        errored = true;
                        break;
                    }
                    Poll::Ready(Ok(())) => {
                        errored = true;
                        break;
                    }
                    Poll::Pending => {}
                }
            }
            if errored {
                break;
            }
        }
        let _ = drain_available(&mut peer);
    }
}

#[test]
fn control_frames_do_not_count_as_outbound_payload_traffic() {
    let _ = env_logger::try_init();

    const BUDGET: usize = 64 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(Some(BUDGET))
        .stream_receive_window(Some(BUDGET))
        .max_frame_size(BUDGET)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let handle = conn.handle().unwrap();
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let id = StreamId::new(b"traffic-control");
    let mut stream = conn.new_stream(b"traffic-control").unwrap();
    let body = vec![0x71u8; BUDGET / 2];
    futures::executor::block_on(peer.write_all(&raw_data(id, FLAG_SYN, &body))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let _ = drain_available(&mut peer);

    let mut buf = vec![0u8; BUDGET / 2];
    match poll_read(&mut stream, &mut cx, &mut buf) {
        Poll::Ready(Ok(n)) => assert_eq!(n, BUDGET / 2),
        other => panic!("expected read, got {other:?}"),
    }
    // Trigger stream-window update emission too.
    let mut empty = [0u8; 1];
    let _ = poll_read(&mut stream, &mut cx, &mut empty);
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    assert!(
        !session_window_updates(&out).is_empty(),
        "control update should have been emitted"
    );

    let traffic = handle.traffic();
    assert_eq!(traffic.data_bytes_in, (BUDGET / 2) as u64);
    assert_eq!(
        traffic.data_bytes_out, 0,
        "control frames must not increment outbound payload traffic"
    );
}

#[test]
fn disabled_connection_window_ignores_session_updates() {
    let _ = env_logger::try_init();

    const STREAM_WINDOW: usize = 16 * 1024;
    let cfg = Config::builder()
        .max_connection_receive_window(None)
        .stream_receive_window(Some(STREAM_WINDOW))
        .max_frame_size(STREAM_WINDOW)
        .max_num_streams(4)
        .build()
        .expect("valid config");

    let (mut peer, endpoint) = futures_ringbuf::Endpoint::pair(1 << 20, 1 << 20);
    let mut conn = Connection::new(endpoint, cfg);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    let mut stream = conn.new_stream(b"no-limit").unwrap();
    futures::executor::block_on(peer.write_all(&raw_session_update(u32::MAX))).unwrap();
    futures::executor::block_on(peer.write_all(&raw_session_update(0))).unwrap();
    drive(&mut conn, &mut cx, 100);
    let out = drain_available(&mut peer);
    assert!(go_away_code(&out).is_none(), "session updates are harmless");

    let payload = vec![0x88u8; STREAM_WINDOW];
    assert!(matches!(
        poll_write(&mut stream, &mut cx, &payload),
        Poll::Ready(Ok(n)) if n == STREAM_WINDOW
    ));
    assert!(
        matches!(poll_write(&mut stream, &mut cx, b"x"), Poll::Pending),
        "fixed stream cap still applies when connection flow control is disabled"
    );
}

#[test]
fn concurrent_multithreaded_streams_respect_shared_budget() {
    let _ = env_logger::try_init();

    async fn run() {
        const STREAMS: usize = 8;
        const PER_STREAM: usize = 128 * 1024;

        let cfg = Config::builder()
            .max_connection_receive_window(Some(64 * 1024))
            .stream_receive_window(Some(16 * 1024))
            .max_frame_size(8 * 1024)
            .max_num_streams(STREAMS + 2)
            .build()
            .expect("valid config");

        let (mut server, mut client) = connected_peers(cfg.clone(), cfg, None)
            .await
            .expect("connect");
        let mut server_streams = Vec::with_capacity(STREAMS);
        let mut client_streams = Vec::with_capacity(STREAMS);
        for i in 0..STREAMS {
            let id = format!("multithread-{i}");
            server_streams.push(server.new_stream(id.as_bytes()).unwrap());
            client_streams.push(client.new_stream(id.as_bytes()).unwrap());
        }

        let server_driver = tokio::task::spawn(async move {
            loop {
                if future::poll_fn(|cx| server.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });
        let client_driver = tokio::task::spawn(async move {
            loop {
                if future::poll_fn(|cx| client.poll(cx)).await.is_ok() {
                    break;
                }
            }
        });

        let mut writers = Vec::new();
        for (i, mut stream) in client_streams.into_iter().enumerate() {
            writers.push(tokio::task::spawn(async move {
                let payload = vec![i as u8; PER_STREAM];
                stream.write_all(&payload).await.unwrap();
                stream.close().await.unwrap();
            }));
        }

        let mut readers = Vec::new();
        for (i, mut stream) in server_streams.into_iter().enumerate() {
            readers.push(tokio::task::spawn(async move {
                let expected = i as u8;
                let mut buf = vec![0u8; 4096];
                let mut total = 0usize;
                while total < PER_STREAM {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0, "stream {i}: unexpected EOF at {total}");
                    assert!(
                        buf[..n].iter().all(|&b| b == expected),
                        "stream {i}: payload corruption"
                    );
                    total += n;
                    if total.is_multiple_of(16 * 1024) {
                        tokio::task::yield_now().await;
                    }
                }
                let mut eof = [0u8; 1];
                assert_eq!(
                    stream.read(&mut eof).await.unwrap(),
                    0,
                    "stream {i}: expected EOF"
                );
            }));
        }

        for writer in writers {
            writer.await.unwrap();
        }
        for reader in readers {
            reader.await.unwrap();
        }

        server_driver.abort();
        client_driver.abort();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(20), run())
                .await
                .expect("concurrent multithreaded streams timed out");
        });
}

#[test]
fn raw_parser_tolerates_control_frames() {
    let mut bytes = raw_frame(TAG_PING, FLAG_SYN, 7, SESSION_ID, &[]);
    bytes.extend_from_slice(&raw_session_update(1234));
    let frames = parse_frames(&bytes);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].tag, TAG_PING);
    assert_eq!(frames[0].flags, FLAG_SYN);
    assert!(frames[0].body.is_empty());
    assert_eq!(frames[1].length, 1234);
    assert_eq!(session_window_updates(&bytes), vec![1234]);
}
