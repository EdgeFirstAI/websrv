// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of several clients on one topic: the shared subscriber, clients that
//! stop reading, and the delivery of video.

use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use edgefirst_schemas::std_msgs::Header;
use edgefirst_websrv::websocket::{
    websocket_handler, MessageStream, TopicRelays, WebSocketContext,
};
use futures::StreamExt;
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;
use zenoh::bytes::Encoding;

const RECEIVE_TIMEOUT: Duration = Duration::from_secs(10);
const CLOUD_SCHEMA: &str = "sensor_msgs/msg/PointCloud2";
const VIDEO_SCHEMA: &str = "foxglove_msgs/msg/CompressedVideo";
/// Size asked for each socket's buffers. The kernel may give twice as much.
const SOCKET_BUFFER: u32 = 64 * 1024;
/// Payload that shows a client's subscriber is receiving.
const PROBE: &[u8] = b"probe";

struct TestContext {
    err_stream: Arc<MessageStream>,
    zenoh_session: zenoh::Session,
    topic_relays: Arc<TopicRelays>,
    shutdown: CancellationToken,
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
}

struct Server {
    addr: std::net::SocketAddr,
    ctx: Arc<TestContext>,
}

impl Server {
    /// Serves the topic route on a free loopback port.
    async fn start() -> Self {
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
        });
        let app = Router::new()
            .route("/api/rt/{*topic}", get(websocket_handler::<TestContext>))
            .with_state(ctx.clone());
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(SOCKET_BUFFER).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { addr, ctx }
    }

    async fn publish(&self, topic: &str, payload: &[u8], schema: &str) {
        self.ctx
            .zenoh_session
            .put(topic, payload)
            .encoding(Encoding::APPLICATION_CDR.with_schema(schema))
            .await
            .unwrap();
    }

    async fn has_subscriber(&self, topic: &str) -> bool {
        let publisher = self
            .ctx
            .zenoh_session
            .declare_publisher(topic)
            .await
            .unwrap();
        publisher.matching_status().await.unwrap().matching()
    }

    async fn wait_for_subscribers(&self, count: usize) {
        tokio::time::timeout(RECEIVE_TIMEOUT, async {
            while self.ctx.topic_relays.active_subscribers() != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the server never had {count} subscribers"));
    }

    /// Connects to `topic` and returns once samples of the topic arrive.
    async fn connect(&self, topic: &str) -> Client {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(SOCKET_BUFFER).unwrap();
        let stream = socket.connect(self.addr).await.unwrap();
        let url = format!("ws://{}/api/rt/{topic}/?compress=false", self.addr);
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
}

struct Client {
    ws: WebSocketStream<TcpStream>,
}

impl Client {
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

    /// Reads clouds up to the one stamped `last` and returns their stamps.
    async fn read_scans(&mut self, last: i32) -> Vec<i32> {
        let mut stamps = Vec::new();
        while stamps.last() != Some(&last) {
            let data = self.next().await.into_data();
            stamps.push(Header::from_cdr(&data[..]).unwrap().stamp().sec);
        }
        stamps
    }

    async fn close(mut self) {
        self.ws.close(None).await.unwrap();
        while let Some(Ok(_)) = self.ws.next().await {}
    }
}

fn scan(sec: i32, size: usize) -> Vec<u8> {
    let fields = [PointFieldView {
        name: "x",
        offset: 0,
        datatype: 7,
        count: 1,
    }];
    PointCloud2::builder()
        .stamp(Time { sec, nanosec: 0 })
        .frame_id("lidar")
        .height(1)
        .width(size as u32 / 4)
        .fields(&fields)
        .point_step(4)
        .row_step(size as u32)
        .data(&vec![0u8; size])
        .is_dense(true)
        .build()
        .unwrap()
        .into_cdr()
}

/// Publishes one cloud to each of `keys`, which all match `test/scan`, and
/// checks that a client of that topic that doesn't read gets the newest one.
async fn check_a_stalled_client_skips(keys: &[&str]) {
    const SCAN_SIZE: usize = 2 << 20;
    let server = Server::start().await;
    let mut stalled = server.connect("test/scan").await;
    let mut reading = server.connect("test/scan").await;
    assert_eq!(server.ctx.topic_relays.active_subscribers(), 1);

    let last = keys.len() as i32;
    for (key, sec) in keys.iter().zip(1..) {
        server
            .publish(key, &scan(sec, SCAN_SIZE), CLOUD_SCHEMA)
            .await;
        assert_eq!(reading.read_scans(sec).await, [sec]);
    }

    let stamps = stalled.read_scans(last).await;
    assert!(
        stamps.is_sorted_by(|a, b| a < b),
        "out of order: {stamps:?}"
    );
    assert!(
        stamps.len() <= 2,
        "more than one scan was sent before the newest: {stamps:?}"
    );

    server
        .publish("test/scan", &scan(last + 1, 400), CLOUD_SCHEMA)
        .await;
    assert_eq!(stalled.read_scans(last + 1).await, [last + 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_stops_reading_skips_to_the_newest_scan() {
    check_a_stalled_client_skips(&["test/scan"; 20]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clouds_published_to_wildcard_keys_replace_each_other() {
    check_a_stalled_client_skips(&[
        "test/*",
        "**",
        "*/scan",
        "*/*",
        "**/scan",
        "test/**",
        "t$*/scan",
        "te$*/scan",
        "tes$*/scan",
        "$*t/scan",
        "$*st/scan",
        "$*est/scan",
        "t$*t/scan",
        "te$*t/scan",
        "t$*st/scan",
        "test/scan/**",
        "test/s$*",
        "test/sc$*",
        "test/$*n",
        "test/$*an",
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_of_a_topic_share_a_subscriber_until_the_last_one_leaves() {
    let server = Server::start().await;
    let first = server.connect("test/shared").await;
    let mut second = server.connect("test/shared").await;
    let other = server.connect("test/other").await;
    assert_eq!(server.ctx.topic_relays.active_subscribers(), 2);
    other.close().await;
    server.wait_for_subscribers(1).await;

    first.close().await;
    for i in 0..20u8 {
        server.publish("test/shared", &[i], "test/msg/Byte").await;
        assert_eq!(second.next().await, Message::binary(vec![i]));
    }
    assert_eq!(server.ctx.topic_relays.active_subscribers(), 1);

    second.close().await;
    server.wait_for_subscribers(0).await;
    assert!(!server.has_subscriber("test/shared").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_disappears_releases_the_subscriber() {
    let server = Server::start().await;
    let client = server.connect("test/gone").await;
    drop(client);
    server.wait_for_subscribers(0).await;
    assert!(!server.has_subscriber("test/gone").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_arrives_complete_and_in_order_at_every_client() {
    const BURST: u32 = 60;
    let server = Server::start().await;
    let mut clients = [
        server.connect("camera/h264").await,
        server.connect("camera/h264").await,
    ];
    let frame = |i: u32| {
        let mut frame = i.to_le_bytes().to_vec();
        frame.resize(10_000 + i as usize, i as u8);
        frame
    };
    for burst in 0..5 {
        let numbers = burst * BURST..(burst + 1) * BURST;
        for i in numbers.clone() {
            server.publish("camera/h264", &frame(i), VIDEO_SCHEMA).await;
        }
        for client in &mut clients {
            for i in numbers.clone() {
                assert_eq!(client.next().await, Message::binary(frame(i)));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_client_is_closed_when_the_subscriber_ends() {
    let server = Server::start().await;
    let mut clients = [
        server.connect("test/ending").await,
        server.connect("test/ending").await,
    ];
    server.ctx.shutdown.cancel();
    for client in &mut clients {
        match client.next().await {
            Message::Close(Some(frame)) => assert_eq!(frame.code, CloseCode::Away),
            other => panic!("expected a Close frame with code 1001, got {other:?}"),
        }
    }
    server.wait_for_subscribers(0).await;
}
