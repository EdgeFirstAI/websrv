// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of the timing, ping and pong messages of topic connections.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::routing::get;
use axum::Router;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use edgefirst_websrv::websocket::{
    websocket_handler, MessageStream, TopicRelays, WebSocketContext,
};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use zenoh::bytes::Encoding;

const RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIET_PERIOD: Duration = Duration::from_millis(300);
const SCAN_TOPIC: &str = "test/scan";
const CLOUD_SCHEMA: &str = "sensor_msgs/msg/PointCloud2";
/// Payload that shows the topic's subscriber is receiving.
const PROBE: &[u8] = b"probe";

struct TestContext {
    err_stream: Arc<MessageStream>,
    zenoh_session: zenoh::Session,
    topic_relays: Arc<TopicRelays>,
}

impl WebSocketContext for TestContext {
    fn err_stream(&self) -> &Arc<MessageStream> {
        &self.err_stream
    }

    fn zenoh_session(&self) -> &zenoh::Session {
        &self.zenoh_session
    }

    fn topic_relays(&self) -> &Arc<TopicRelays> {
        &self.topic_relays
    }

    fn shutdown_token(&self) -> Option<CancellationToken> {
        None
    }
}

/// Serves the topic route on a free loopback port. Returns its address and the
/// session it subscribes with.
async fn serve() -> (SocketAddr, zenoh::Session) {
    let mut config = zenoh::Config::default();
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .unwrap();
    config
        .insert_json5("listen/endpoints", r#"["tcp/127.0.0.1:0"]"#)
        .unwrap();
    let session = zenoh::open(config).await.expect("Failed to open Zenoh");

    let app = Router::new()
        .route("/api/rt/{*topic}", get(websocket_handler::<TestContext>))
        .with_state(Arc::new(TestContext {
            err_stream: Arc::new(MessageStream::new()),
            zenoh_session: session.clone(),
            topic_relays: Arc::new(TopicRelays::new()),
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, session)
}

/// A topic connection to a server and the session that publishes to it.
struct Connection {
    session: zenoh::Session,
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Connection {
    /// Connects to `topic_and_query` on a new server and returns once samples
    /// of the topic arrive.
    async fn open(topic_and_query: &str) -> Self {
        let (addr, session) = serve().await;
        let url = format!("ws://{addr}/api/rt/{topic_and_query}");
        let (ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("Failed to connect");
        let mut connection = Self { session, ws };

        let topic = topic_and_query.split('?').next().unwrap();
        let topic = topic.trim_end_matches('/');
        let deadline = tokio::time::Instant::now() + RECEIVE_TIMEOUT;
        loop {
            connection.session.put(topic, PROBE).await.unwrap();
            if let Ok(message) =
                tokio::time::timeout(Duration::from_millis(50), connection.ws.next()).await
            {
                assert_eq!(message.unwrap().unwrap(), Message::binary(PROBE));
                return connection;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the connection never received a sample"
            );
        }
    }

    async fn publish(&self, topic: &str, payload: &[u8], schema: &str) {
        self.session
            .put(topic, payload)
            .encoding(Encoding::APPLICATION_CDR.with_schema(schema))
            .await
            .unwrap();
    }

    async fn send_text(&mut self, text: &str) {
        self.ws.send(Message::text(text)).await.unwrap();
    }

    /// Returns the next message that is not a probe.
    async fn next(&mut self) -> Message {
        tokio::time::timeout(RECEIVE_TIMEOUT, async {
            loop {
                let message = self.ws.next().await.unwrap().unwrap();
                if message != Message::binary(PROBE) {
                    return message;
                }
            }
        })
        .await
        .expect("Timed out waiting for a message")
    }

    async fn next_json(&mut self) -> Value {
        match self.next().await {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected a text message, got {other:?}"),
        }
    }

    async fn assert_quiet(&mut self) {
        let deadline = tokio::time::Instant::now() + QUIET_PERIOD;
        while let Ok(message) = tokio::time::timeout_at(deadline, self.ws.next()).await {
            assert_eq!(message.unwrap().unwrap(), Message::binary(PROBE));
        }
    }
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

fn scan(sec: i32, nanosec: u32) -> Vec<u8> {
    scan_of(100, sec, nanosec)
}

fn scan_of(points: u32, sec: i32, nanosec: u32) -> Vec<u8> {
    let fields = [PointFieldView {
        name: "x",
        offset: 0,
        datatype: 7,
        count: 1,
    }];
    let data = vec![0u8; points as usize * 4];
    PointCloud2::builder()
        .stamp(Time { sec, nanosec })
        .frame_id("lidar")
        .height(1)
        .width(points)
        .fields(&fields)
        .point_step(4)
        .row_step(points * 4)
        .data(&data)
        .is_dense(true)
        .build()
        .unwrap()
        .into_cdr()
}

async fn assert_plain_connection(topic_and_query: &str) {
    let mut connection = Connection::open(topic_and_query).await;
    let scans: Vec<_> = (0..5).map(|i| scan(1_798_578_000 + i, 7)).collect();
    for payload in &scans {
        connection.send_text(r#"{"ping":1.5}"#).await;
        connection.publish(SCAN_TOPIC, payload, CLOUD_SCHEMA).await;
        assert_eq!(connection.next().await, Message::binary(payload.clone()));
    }
    connection.assert_quiet().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_timing_only_the_payloads_are_sent() {
    assert_plain_connection("test/scan/").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timing_values_other_than_true_are_ignored() {
    for query in ["timing=false", "timing=1", "timing=", "timing=TRUE"] {
        assert_plain_connection(&format!("test/scan/?{query}")).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_scan_is_followed_by_its_timing() {
    let mut connection = Connection::open("test/scan/?compress=false&timing=true").await;
    let before = now_ns();
    let stamps: Vec<_> = (0..10).map(|i| (1_798_578_000 + i, 999_999_990)).collect();
    for &(sec, nanosec) in &stamps {
        connection
            .publish(SCAN_TOPIC, &scan(sec, nanosec), CLOUD_SCHEMA)
            .await;
        assert_eq!(
            connection.next().await,
            Message::binary(scan(sec, nanosec)),
            "the payload is unchanged"
        );
        let message = connection.next_json().await;
        assert_eq!(message.as_object().unwrap().len(), 1);
        let timing = message["timing"].as_object().unwrap();
        assert_eq!(timing.len(), 4);
        assert_eq!(timing["sec"], sec);
        assert_eq!(timing["nanosec"], nanosec);
        let received = timing["received_ns"].as_u64().unwrap();
        let written = timing["written_ns"].as_u64().unwrap();
        assert!(before <= received);
        assert!(received <= written);
        assert!(written <= now_ns());
    }
    connection.assert_quiet().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_without_a_readable_stamp_gets_no_timing() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    connection
        .publish(SCAN_TOPIC, b"\x00\x01\x00\x00\x01", CLOUD_SCHEMA)
        .await;
    assert_eq!(
        connection.next().await,
        Message::binary(&b"\x00\x01\x00\x00\x01"[..])
    );
    connection.assert_quiet().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ping_is_answered_with_its_own_value() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    for value in ["1798578000123.4567", "1798578000123", "-0.1", "1e3"] {
        let before = now_ns();
        connection
            .send_text(&format!(r#"{{"ping":{value}}}"#))
            .await;
        let Message::Text(text) = connection.next().await else {
            panic!("expected a text message");
        };
        assert!(
            text.contains(&format!(r#""pong":{value},"#)),
            "{value} is not echoed in {text}"
        );
        let answer: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer.as_object().unwrap().len(), 2);
        let device = answer["device_ns"].as_u64().unwrap();
        assert!(before <= device && device <= now_ns());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_is_not_a_ping_gets_no_answer() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    for text in [
        r#"{"ping":"1"}"#,
        r#"{"ping":null}"#,
        r#"{"ping":true}"#,
        r#"{"ping":[1]}"#,
        r#"{"ping":{"a":1}}"#,
        r#"{"ping":1,"other":2}"#,
        r#"{"other":1}"#,
        "[1]",
        "1",
        "not json",
        "",
    ] {
        connection.send_text(text).await;
    }
    connection.assert_quiet().await;
    connection.send_text(r#"{"ping":2}"#).await;
    assert_eq!(connection.next_json().await["pong"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topic_that_is_not_a_cloud_gets_a_pong_and_no_timing() {
    let mut connection = Connection::open("test/odometry/?timing=true").await;
    let payload = scan(1_798_578_000, 5);
    connection
        .publish("test/odometry", &payload, "nav_msgs/msg/Odometry")
        .await;
    assert_eq!(connection.next().await, Message::binary(payload));
    connection.assert_quiet().await;
    connection.send_text(r#"{"ping":7.25}"#).await;
    assert_eq!(connection.next_json().await["pong"], 7.25);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_message_over_256_bytes_gets_no_answer() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    let ping = |length: usize| format!("{:<length$}", r#"{"ping":3}"#);
    connection.send_text(&ping(257)).await;
    connection.assert_quiet().await;
    connection.send_text(&ping(256)).await;
    assert_eq!(connection.next_json().await["pong"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_most_four_pings_a_second_are_answered() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    for value in 0..20 {
        connection
            .send_text(&format!(r#"{{"ping":{value}}}"#))
            .await;
    }
    for value in 0..4 {
        assert_eq!(connection.next_json().await["pong"], value);
    }
    connection.assert_quiet().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    connection.send_text(r#"{"ping":20}"#).await;
    assert_eq!(connection.next_json().await["pong"], 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_big_endian_cloud_is_sent_unchanged_without_timing() {
    let mut connection = Connection::open("test/scan/?timing=true").await;
    let mut payload = scan(1_798_578_000, 5);
    payload[1] = 0;
    connection.publish(SCAN_TOPIC, &payload, CLOUD_SCHEMA).await;
    assert_eq!(connection.next().await, Message::binary(payload));
    connection.assert_quiet().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_skipped_on_a_slow_connection_has_no_timing() {
    const SCANS: i32 = 200;
    let mut connection = Connection::open("test/scan/?compress=false&timing=true").await;
    for sec in 0..SCANS {
        let payload = scan_of(100_000, sec, 0);
        connection.publish(SCAN_TOPIC, &payload, CLOUD_SCHEMA).await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut sent = Vec::new();
    while sent.last() != Some(&(SCANS - 1)) {
        let Message::Binary(payload) = connection.next().await else {
            panic!("expected a scan");
        };
        let sec = i32::from_le_bytes(payload[4..8].try_into().unwrap());
        assert_eq!(connection.next_json().await["timing"]["sec"], sec);
        sent.push(sec);
    }
    assert!(sent.is_sorted_by(|a, b| a < b));
    assert!(sent.len() < SCANS as usize, "no scan was skipped");
    connection.assert_quiet().await;
}

/// Opens `path` with permessage-deflate offered and publishes `payloads` to
/// `topic` one by one. Returns the response head and the bytes received after
/// each payload, at most as many as an uncompressed frame of it takes.
async fn raw_exchange(path: &str, topic: &str, payloads: &[Vec<u8>]) -> (String, Vec<u8>) {
    let (addr, session) = serve().await;
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }

    let publisher = session.declare_publisher(topic.to_owned()).await.unwrap();
    tokio::time::timeout(RECEIVE_TIMEOUT, async {
        while !publisher.matching_status().await.unwrap().matching() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the topic was never subscribed to");
    let mut received = Vec::new();
    for payload in payloads {
        publisher
            .put(payload.clone())
            .encoding(Encoding::APPLICATION_CDR.with_schema(CLOUD_SCHEMA))
            .await
            .unwrap();
        let mut frame = vec![0; payload.len() + 4];
        let mut length = 0;
        while length < frame.len() {
            match tokio::time::timeout(QUIET_PERIOD, socket.read(&mut frame[length..])).await {
                Ok(Ok(count)) if count > 0 => length += count,
                _ => break,
            }
        }
        received.extend_from_slice(&frame[..length]);
    }
    (String::from_utf8(head).unwrap().to_lowercase(), received)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lidar_topic_is_sent_uncompressed_when_compression_is_offered() {
    let payloads = [scan(1, 0), scan(2, 0)];
    let (head, received) = raw_exchange("/api/rt/test/lidar/", "test/lidar", &payloads).await;
    assert!(!head.contains("sec-websocket-extensions"), "{head}");
    let mut expected = Vec::new();
    for payload in &payloads {
        expected.extend([0x82, 126]);
        expected.extend((payload.len() as u16).to_be_bytes());
        expected.extend(payload);
    }
    assert_eq!(received, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_topic_is_compressed_when_compression_is_offered() {
    let payload = scan(1, 0);
    let length = payload.len();
    let (head, received) = raw_exchange("/api/rt/test/scan/", SCAN_TOPIC, &[payload]).await;
    assert!(head.contains("permessage-deflate"), "{head}");
    assert_eq!(received[0], 0xC2);
    assert!(received.len() < length);
}
