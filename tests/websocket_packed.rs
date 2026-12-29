// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of connections that ask for packed point clouds: the messages, the
//! confirmations and the compression.

use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use edgefirst_websrv::packed_cloud;
use edgefirst_websrv::websocket::{
    websocket_handler, MessageStream, PackedCompression, TopicRelays, WebSocketContext,
};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;
use zenoh::bytes::Encoding;

const RECEIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client listens before it takes the connection to be silent.
const SILENCE: Duration = Duration::from_millis(300);
const CLOUD_SCHEMA: &str = "sensor_msgs/msg/PointCloud2";
/// Payload that shows a client's subscriber is receiving.
const PROBE: &[u8] = b"probe";
const FUSION_LIDAR: &[u8] = include_bytes!("fixtures/packed/fusion-lidar.cdr");
const FUSION_LIDAR_PACKED: &[u8] = include_bytes!("fixtures/packed/fusion-lidar.packed");

struct TestContext {
    err_stream: Arc<MessageStream>,
    zenoh_session: zenoh::Session,
    topic_relays: Arc<TopicRelays>,
    shutdown: CancellationToken,
    compression: PackedCompression,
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
        Some(self.shutdown.clone())
    }

    fn packed_compression(&self) -> PackedCompression {
        self.compression
    }
}

struct Server {
    addr: std::net::SocketAddr,
    ctx: Arc<TestContext>,
}

impl Server {
    async fn start() -> Self {
        Self::with_compression(PackedCompression::default()).await
    }

    /// Serves the topic route on a free loopback port.
    async fn with_compression(compression: PackedCompression) -> Self {
        let mut config = zenoh::Config::default();
        for (key, value) in [
            ("scouting/multicast/enabled", "false"),
            ("listen/endpoints", r#"["tcp/127.0.0.1:0"]"#),
        ] {
            config.insert_json5(key, value).unwrap();
        }
        let ctx = Arc::new(TestContext {
            err_stream: Arc::new(MessageStream::new()),
            zenoh_session: zenoh::open(config).await.expect("Failed to open Zenoh"),
            topic_relays: Arc::new(TopicRelays::new()),
            shutdown: CancellationToken::new(),
            compression,
        });
        let app = Router::new()
            .route("/api/rt/{*topic}", get(websocket_handler::<TestContext>))
            .with_state(ctx.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { addr, ctx }
    }

    async fn publish(&self, topic: &str, payload: &[u8]) {
        self.ctx
            .zenoh_session
            .put(topic, payload)
            .encoding(Encoding::APPLICATION_CDR.with_schema(CLOUD_SCHEMA))
            .await
            .unwrap();
    }

    /// Connects to `target`, a topic with its parameters, and returns once
    /// samples of `topic` arrive.
    async fn connect(&self, topic: &str, target: &str) -> Client {
        let stream = TcpStream::connect(self.addr).await.unwrap();
        let url = format!("ws://{}/api/rt/{target}", self.addr);
        let (ws, _) = tokio_tungstenite::client_async(&url, stream)
            .await
            .expect("Failed to connect");
        let mut client = Client { ws };
        tokio::time::timeout(RECEIVE_TIMEOUT, async {
            loop {
                self.ctx.zenoh_session.put(topic, PROBE).await.unwrap();
                let wait = Duration::from_millis(50);
                if let Ok(message) = tokio::time::timeout(wait, client.ws.next()).await {
                    assert_eq!(message.unwrap().unwrap(), Message::binary(PROBE));
                    return;
                }
            }
        })
        .await
        .expect("the connection never received a sample");
        client
    }

    /// Returns the head of the answer to a browser's handshake for `target`.
    async fn handshake(&self, target: &str) -> String {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!(
            "GET /api/rt/{target} HTTP/1.1\r\n\
             Host: {}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\r\n",
            self.addr
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        tokio::time::timeout(RECEIVE_TIMEOUT, async {
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.expect("the head ended early"));
            }
        })
        .await
        .expect("no answer to the handshake");
        String::from_utf8(head).unwrap().to_ascii_lowercase()
    }

    /// Returns the compression the server agrees to for `target`.
    async fn agreed_compression(&self, target: &str) -> Option<String> {
        let head = self.handshake(target).await;
        assert!(head.starts_with("http/1.1 101 "), "{head}");
        head.lines()
            .find_map(|line| line.strip_prefix("sec-websocket-extensions: "))
            .map(str::to_string)
    }
}

struct Client {
    ws: WebSocketStream<TcpStream>,
}

impl Client {
    /// Returns the next message that is not a probe.
    async fn next(&mut self) -> Message {
        tokio::time::timeout(RECEIVE_TIMEOUT, self.next_unlimited())
            .await
            .expect("Timed out waiting for a message")
    }

    async fn next_unlimited(&mut self) -> Message {
        loop {
            let message = self.ws.next().await.unwrap().unwrap();
            if message != Message::binary(PROBE) {
                return message;
            }
        }
    }

    /// Returns the seconds of the stamp of the next message, a packed cloud.
    async fn next_packed(&mut self) -> i32 {
        let message = self.next().await;
        let stamp = packed_cloud::stamp(&message.into_data());
        stamp.expect("the message is not a packed cloud").sec
    }

    async fn expect_silence(&mut self) {
        if let Ok(message) = tokio::time::timeout(SILENCE, self.next_unlimited()).await {
            panic!("expected no message, got {} bytes", message.len());
        }
    }

    async fn send(&mut self, text: impl Into<String>) {
        self.ws.send(Message::text(text.into())).await.unwrap();
    }

    async fn confirm(&mut self, sec: i32) {
        self.send(format!(r#"{{"ack":{{"sec":{sec},"nanosec":0}}}}"#))
            .await;
    }
}

fn cloud_of(axes: &[&str], sec: i32) -> Vec<u8> {
    let fields: Vec<_> = axes
        .iter()
        .zip((0..).step_by(4))
        .map(|(name, offset)| PointFieldView {
            name,
            offset,
            datatype: 7,
            count: 1,
        })
        .collect();
    let step = 4 * fields.len() as u32;
    PointCloud2::builder()
        .stamp(Time { sec, nanosec: 0 })
        .frame_id("lidar")
        .height(1)
        .width(100)
        .fields(&fields)
        .point_step(step)
        .row_step(100 * step)
        .data(&vec![0u8; 100 * step as usize])
        .is_dense(true)
        .build()
        .unwrap()
        .into_cdr()
}

fn cloud(sec: i32) -> Vec<u8> {
    cloud_of(&["x", "y", "z"], sec)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_connection_gets_the_form_it_asked_for() {
    let server = Server::start().await;
    let mut packed = server.connect("test/a", "test/a/?format=packed").await;
    let mut plain = server.connect("test/a", "test/a/").await;
    let mut unknown = server.connect("test/a", "test/a/?format=zipped").await;
    server.publish("test/a", FUSION_LIDAR).await;
    assert_eq!(packed.next().await, Message::binary(FUSION_LIDAR_PACKED));
    assert_eq!(plain.next().await, Message::binary(FUSION_LIDAR));
    assert_eq!(unknown.next().await, Message::binary(FUSION_LIDAR));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_stops_confirming_gets_two_scans_and_then_the_newest() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/a/?format=packed").await;
    for sec in 1..=2 {
        server.publish("test/a", &cloud(sec)).await;
        assert_eq!(client.next_packed().await, sec);
    }
    for sec in 3..=9 {
        server.publish("test/a", &cloud(sec)).await;
    }
    client.expect_silence().await;
    client.confirm(99).await;
    client.expect_silence().await;

    client.confirm(1).await;
    assert_eq!(client.next_packed().await, 9);
    server.publish("test/a", &cloud(10)).await;
    client.expect_silence().await;

    client.confirm(9).await;
    assert_eq!(client.next_packed().await, 10);
    server.publish("test/a", &cloud(11)).await;
    assert_eq!(client.next_packed().await, 11);
    server.publish("test/a", &cloud(12)).await;
    client.expect_silence().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_never_confirms_does_not_hold_back_another() {
    let server = Server::start().await;
    let mut silent = server.connect("test/a", "test/a/?format=packed").await;
    let mut confirming = server.connect("test/a", "test/a/?format=packed").await;
    let mut plain = server.connect("test/a", "test/a/").await;
    for sec in 1..=20 {
        let data = cloud(sec);
        server.publish("test/a", &data).await;
        assert_eq!(confirming.next_packed().await, sec);
        confirming.confirm(sec).await;
        assert_eq!(plain.next().await, Message::binary(data));
    }
    assert_eq!(silent.next_packed().await, 1);
    let second = silent.next_packed().await;
    assert!(second > 1);
    silent.expect_silence().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmation_counts_while_the_ping_limit_is_reached() {
    let server = Server::start().await;
    let mut client = server
        .connect("test/a", "test/a/?format=packed&timing=true")
        .await;
    for sec in 1..=2 {
        server.publish("test/a", &cloud(sec)).await;
        assert_eq!(client.next_packed().await, sec);
        assert!(client.next().await.is_text());
    }
    server.publish("test/a", &cloud(3)).await;
    client.expect_silence().await;

    for number in 0..20 {
        client.send(format!(r#"{{"ping":{number}}}"#)).await;
    }
    client.confirm(2).await;
    for number in 0..4 {
        let pong = client.next().await.into_text().unwrap();
        assert!(
            pong.starts_with(&format!(r#"{{"pong":{number},"#)),
            "{pong}"
        );
    }
    assert_eq!(client.next_packed().await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packed_scan_is_followed_by_its_timing() {
    let server = Server::start().await;
    let mut client = server
        .connect("test/a", "test/a/?format=packed&timing=true")
        .await;
    server.publish("test/a", FUSION_LIDAR).await;
    assert_eq!(client.next().await, Message::binary(FUSION_LIDAR_PACKED));
    let text = client.next().await.into_text().unwrap();
    let message: serde_json::Value = serde_json::from_str(&text).unwrap();
    let stamp = packed_cloud::stamp(FUSION_LIDAR_PACKED).unwrap();
    assert_eq!(message["timing"]["sec"], stamp.sec);
    assert_eq!(message["timing"]["nanosec"], stamp.nanosec);
    let time = |name: &str| message["timing"][name].as_u64().unwrap();
    assert!(time("received_ns") <= time("written_ns"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_that_cannot_be_packed_is_sent_as_published_and_needs_no_confirmation() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/a/?format=packed").await;
    for sec in 1..=5 {
        let data = cloud_of(&["x", "y"], sec);
        server.publish("test/a", &data).await;
        assert_eq!(client.next().await, Message::binary(data));
    }
    server.publish("test/a", &cloud(6)).await;
    assert_eq!(client.next_packed().await, 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_that_are_not_clouds_pass_while_scans_wait() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/a/?format=packed").await;
    for sec in 1..=2 {
        server.publish("test/a", &cloud(sec)).await;
        assert_eq!(client.next_packed().await, sec);
    }
    server.publish("test/a", &cloud(3)).await;
    for number in 0..5u8 {
        server
            .ctx
            .zenoh_session
            .put("test/a", [number])
            .await
            .unwrap();
        assert_eq!(client.next().await, Message::binary(vec![number]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wildcard_connection_gets_plain_scans() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/*/?format=packed").await;
    for sec in 1..=20 {
        let data = cloud(sec);
        server.publish(&format!("test/{sec}"), &data).await;
        assert_eq!(client.next().await, Message::binary(data));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clouds_published_to_wildcard_keys_share_the_limit() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/a/?format=packed").await;
    let keys = [
        "test/*",
        "**",
        "*/a",
        "*/*",
        "**/a",
        "test/**",
        "t$*/a",
        "te$*/a",
        "tes$*/a",
        "$*t/a",
        "$*st/a",
        "$*est/a",
        "t$*t/a",
        "te$*t/a",
        "t$*st/a",
        "test/a/**",
        "test/a",
        "t$*/*",
        "te$*/*",
        "tes$*/*",
    ];
    for (key, sec) in keys.iter().zip(1..) {
        server.publish(key, &cloud(sec)).await;
        if sec <= 2 {
            assert_eq!(client.next_packed().await, sec);
        }
    }
    client.expect_silence().await;
    client.confirm(1).await;
    assert_eq!(client.next_packed().await, keys.len() as i32);
    client.expect_silence().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_connection_ignores_confirmations() {
    let server = Server::start().await;
    let mut client = server.connect("test/a", "test/a/").await;
    client.confirm(1).await;
    client.send("{").await;
    for sec in 1..=5 {
        let data = cloud(sec);
        server.publish("test/a", &data).await;
        assert_eq!(client.next().await, Message::binary(data));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packed_connection_is_compressed_unless_the_client_declines() {
    let server = Server::start().await;
    let on = Some("permessage-deflate".to_string());
    for (target, expected) in [
        ("fusion/lidar/?format=packed", &on),
        ("costmap/obstacles/?format=packed", &on),
        ("fusion/lidar/?format=packed&compress=true", &on),
        ("fusion/lidar/?format=packed&compress=false", &None),
        ("fusion/lidar/", &None),
        ("fusion/lidar/?format=zipped", &None),
        ("lidar/*/?format=packed", &None),
        ("camera/h264/?format=packed", &None),
        ("camera/jpeg/?format=packed", &None),
        ("costmap/costmap/", &on),
        ("costmap/costmap/?compress=false", &None),
    ] {
        assert_eq!(
            &server.agreed_compression(target).await,
            expected,
            "{target}"
        );
    }
    let head = server.handshake("fusion/lidar/?compress=packed").await;
    assert!(head.starts_with("http/1.1 400 "), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_window_setting_applies_to_packed_connections_only() {
    let server = Server::with_compression(PackedCompression {
        level: 2,
        window_bits: 12,
    })
    .await;
    let packed = server.agreed_compression("test/a/?format=packed").await;
    assert_eq!(
        packed.as_deref(),
        Some("permessage-deflate; server_max_window_bits=12")
    );
    let plain = server.agreed_compression("test/a/").await;
    assert_eq!(plain.as_deref(), Some("permessage-deflate"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compressed_scans_arrive_intact_with_every_setting() {
    for (level, window_bits) in [(1, 15), (1, 9), (2, 12), (9, 15)] {
        let server = Server::with_compression(PackedCompression { level, window_bits }).await;
        let url = format!("ws://{}/api/rt/test/a/?format=packed", server.addr);
        let stream = TcpStream::connect(server.addr).await.unwrap();
        let mut ws =
            yawc::WebSocket::handshake(url.parse().unwrap(), stream, yawc::Options::default())
                .await
                .unwrap();
        tokio::time::timeout(RECEIVE_TIMEOUT, async {
            while server.ctx.topic_relays.active_subscribers() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let ack = r#"{"ack":{"sec":1798578000,"nanosec":250000000}}"#;
        for _ in 0..5 {
            server.publish("test/a", FUSION_LIDAR).await;
            let frame = tokio::time::timeout(RECEIVE_TIMEOUT, ws.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&frame.payload()[..], FUSION_LIDAR_PACKED);
            ws.send(yawc::frame::Frame::text(ack)).await.unwrap();
        }
    }
}
