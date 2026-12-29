// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! WebSocket handling for real-time streaming.
//!
//! Provides:
//! - Message broadcasting to WebSocket clients via tokio::sync::broadcast
//! - Zenoh subscription integration
//! - yawc-based WebSocket connections with RFC 7692 compression
//! - Timing messages for point clouds on connections that ask for them

use axum::extract::State;
use axum::response::IntoResponse;

use futures::{Sink, SinkExt, StreamExt};
use log::{debug, error, info, warn};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

use crate::topics::BridgeObserver;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::std_msgs::Header;
use yawc::{
    close::CloseCode,
    frame::{Frame, OpCode},
    IncomingUpgrade, Options,
};

/// Timeout for sending a single WebSocket frame to a client.
/// If a client isn't reading within this window, the connection is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Interval between server-initiated WebSocket ping frames.
/// Detects dead connections when no data is flowing.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Longest text message from a client that is read, in bytes.
const MAX_CLIENT_TEXT: usize = 256;

/// Most pings answered on a connection within [`PONG_WINDOW`].
const MAX_PONGS: usize = 4;

/// Length of time over which [`MAX_PONGS`] applies.
const PONG_WINDOW: Duration = Duration::from_secs(1);

/// Schema named in the Zenoh encoding of a point cloud.
const POINT_CLOUD_SCHEMA: &str = "sensor_msgs/msg/PointCloud2";

// ============================================================================
// Message Types
// ============================================================================

/// WebSocket broadcast message - Binary for CDR data, Text for JSON, Scan for
/// a point cloud whose connection reports timing
#[derive(Clone)]
pub enum Broadcast {
    Binary(Vec<u8>),
    Text(String),
    Scan(Scan),
}

/// A point cloud and when it was taken and received.
#[derive(Clone)]
pub struct Scan {
    /// CDR `sensor_msgs/msg/PointCloud2`.
    pub data: Vec<u8>,
    /// `header.stamp` of the cloud.
    pub stamp: Time,
    /// Time the sample was received, in nanoseconds since the Unix epoch.
    pub received_ns: u64,
}

/// Text message sent after a scan.
#[derive(Serialize)]
struct TimingMessage {
    timing: Timing,
}

#[derive(Serialize)]
struct Timing {
    sec: i32,
    nanosec: u32,
    received_ns: u64,
    written_ns: u64,
}

/// Answer to a client's `ping`.
#[derive(Serialize)]
struct PongMessage<'a> {
    pong: &'a RawValue,
    device_ns: u64,
}

/// `CLOCK_REALTIME` in nanoseconds since the Unix epoch.
fn realtime_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64)
}

/// Returns the timing message of a scan written at `written_ns`.
fn timing_message(stamp: Time, received_ns: u64, written_ns: u64) -> String {
    let message = TimingMessage {
        timing: Timing {
            sec: stamp.sec,
            nanosec: stamp.nanosec,
            received_ns,
            written_ns: written_ns.max(received_ns),
        },
    };
    serde_json::to_string(&message).expect("a struct of integers serializes")
}

/// Returns the answer to `text`, or `None` if it is longer than
/// [`MAX_CLIENT_TEXT`] or is not an object with a number as its only member,
/// `ping`.
fn answer_ping(text: &[u8], device_ns: u64) -> Option<String> {
    if text.len() > MAX_CLIENT_TEXT {
        return None;
    }
    let message: HashMap<String, &RawValue> = serde_json::from_slice(text).ok()?;
    let ping = message.get("ping").filter(|_| message.len() == 1)?;
    if !ping
        .get()
        .starts_with(|c: char| c == '-' || c.is_ascii_digit())
    {
        return None;
    }
    serde_json::to_string(&PongMessage {
        pong: ping,
        device_ns,
    })
    .ok()
}

/// When the last pongs of a connection were sent.
#[derive(Default)]
struct PongLimit {
    sent: VecDeque<Instant>,
}

impl PongLimit {
    /// Returns whether another pong may be sent at `now`.
    fn allows(&self, now: Instant) -> bool {
        self.sent.len() < MAX_PONGS || now.duration_since(self.sent[0]) >= PONG_WINDOW
    }

    /// Records a pong sent at `now`.
    fn record(&mut self, now: Instant) {
        if self.sent.len() == MAX_PONGS {
            self.sent.pop_front();
        }
        self.sent.push_back(now);
    }
}

/// Returns the `header.stamp` of `sample` if it is a point cloud.
fn point_cloud_stamp(sample: &zenoh::sample::Sample, data: &[u8]) -> Option<Time> {
    let encoding = sample.encoding().to_string();
    let (_, schema) = encoding.split_once(';')?;
    if schema != POINT_CLOUD_SCHEMA {
        return None;
    }
    Header::from_cdr(data).ok().map(|header| header.stamp())
}

/// WebSocket message for topic subscription
#[derive(Debug, Serialize, Deserialize)]
pub struct WebSocketMessage {
    pub action: String,
    pub topic: String,
}

// ============================================================================
// Message Stream
// ============================================================================

/// Manages WebSocket message broadcasting via tokio::sync::broadcast channels
pub struct MessageStream {
    tx: broadcast::Sender<Broadcast>,
}

impl Default for MessageStream {
    fn default() -> Self {
        Self::new()
    }
}

impl MessageStream {
    /// Create a new MessageStream with a broadcast channel
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(64);
        MessageStream { tx }
    }

    /// Subscribe to the broadcast channel
    pub fn subscribe(&self) -> broadcast::Receiver<Broadcast> {
        self.tx.subscribe()
    }

    /// Broadcast a message to all subscribers.
    ///
    /// Note: `broadcast::Sender::send` returns `Err` only when there are
    /// **no active receivers** (e.g., before any client subscribes).  This is
    /// not the same as a dropped/lagged message — that is signaled by
    /// `RecvError::Lagged(n)` on the receiver side.  We silently ignore the
    /// no-subscriber case since it is expected during startup.
    pub fn broadcast(&self, message: Broadcast) {
        let _ = self.tx.send(message);
    }
}

// ============================================================================
// Zenoh Integration
// ============================================================================

/// Zenoh subscriber that forwards messages to WebSocket clients.
///
/// # Arguments
/// * `video_stream` - The message stream to broadcast to
/// * `session` - The shared Zenoh session
/// * `shutdown_rx` - Per-connection shutdown signal (from WebSocket close)
/// * `global_shutdown` - Optional global shutdown token (for server-wide shutdown)
/// * `topic` - The Zenoh topic to subscribe to
/// * `observer` - Records each forwarded sample as a topic sighting
/// * `timing` - Forward point clouds as [`Broadcast::Scan`]
pub async fn zenoh_listener(
    video_stream: Arc<MessageStream>,
    session: zenoh::Session,
    mut shutdown_rx: oneshot::Receiver<()>,
    global_shutdown: Option<CancellationToken>,
    topic: String,
    observer: Option<BridgeObserver>,
    timing: bool,
) {
    let subscriber = match session.declare_subscriber(topic.clone()).await {
        Ok(sub) => sub,
        Err(e) => {
            error!("Failed to declare Zenoh subscriber for {}: {}", topic, e);
            return;
        }
    };

    debug!("Zenoh subscriber created for topic: {:?}", topic);

    loop {
        tokio::select! {
            // Check for per-connection shutdown signal
            _ = &mut shutdown_rx => {
                debug!("Connection shutdown signal received for topic: {:?}", topic);
                // Undeclare subscriber (session is shared, don't close it)
                if let Err(e) = subscriber.undeclare().await {
                    warn!("Failed to undeclare subscriber for {}: {}", topic, e);
                }
                return;
            }
            // Check for global shutdown signal (if provided)
            _ = async {
                if let Some(ref token) = global_shutdown {
                    token.cancelled().await;
                } else {
                    // If no global shutdown token, this future never completes
                    std::future::pending::<()>().await;
                }
            } => {
                debug!("Global shutdown signal received for topic: {:?}", topic);
                if let Err(e) = subscriber.undeclare().await {
                    warn!("Failed to undeclare subscriber for {}: {}", topic, e);
                }
                return;
            }
            // Wait for Zenoh messages
            sample = subscriber.recv_async() => {
                match sample {
                    Ok(sample) => {
                        let received_ns = timing.then(realtime_ns);
                        if let Some(observer) = &observer {
                            observer.observe();
                        }
                        let data = sample.payload().to_bytes().to_vec();
                        let timed = received_ns
                            .and_then(|ns| Some((ns, point_cloud_stamp(&sample, &data)?)));
                        video_stream.broadcast(match timed {
                            Some((received_ns, stamp)) => {
                                Broadcast::Scan(Scan { data, stamp, received_ns })
                            }
                            None => Broadcast::Binary(data),
                        });
                    }
                    Err(e) => {
                        debug!("Subscriber recv error for {}: {}", topic, e);
                        break;
                    }
                }
            }
        }
    }

    // Clean up subscriber on exit
    if let Err(e) = subscriber.undeclare().await {
        warn!("Failed to undeclare subscriber for {}: {}", topic, e);
    }
}

// ============================================================================
// WebSocket Context Trait
// ============================================================================

/// Trait for accessing WebSocket context from application state
pub trait WebSocketContext: Send + Sync + 'static {
    fn err_stream(&self) -> &Arc<MessageStream>;
    fn zenoh_session(&self) -> &zenoh::Session;
    /// Get the global shutdown token for graceful shutdown coordination.
    /// Returns None if graceful shutdown is not configured.
    fn shutdown_token(&self) -> Option<CancellationToken> {
        None
    }
    /// Returns a sighting recorder for `topic` if its liveliness is tracked.
    fn bridge_observer(&self, _topic: &str) -> Option<BridgeObserver> {
        None
    }
}

// ============================================================================
// Query Parameters
// ============================================================================

/// Query parameters for WebSocket connections.
#[derive(Debug, Deserialize)]
pub struct WsParams {
    /// Enable permessage-deflate compression (default: true).
    /// Set to `false` for pre-compressed streams (e.g. H.264) to skip deflate.
    /// Note: topics matched by `is_incompressible_topic` never use compression
    /// regardless of this parameter.
    #[serde(default = "default_true")]
    pub compress: bool,
    /// Send a timing message after each point cloud and answer pings
    /// (default: false). Only the value `true` enables it.
    #[serde(default, deserialize_with = "is_true")]
    pub timing: bool,
}

fn is_true<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(String::deserialize(deserializer)? == "true")
}

fn default_true() -> bool {
    true
}

/// Returns true if the topic is sent without permessage-deflate: H.264 video,
/// JPEG images, and LiDAR and obstacle point clouds.
fn is_incompressible_topic(topic: &str) -> bool {
    topic.contains("h264")
        || topic.contains("jpeg")
        || topic.contains("lidar")
        || topic.contains("costmap/obstacles")
}

/// Maps `/api/rt/{*topic}` path remainder to a Zenoh application key.
pub(crate) fn zenoh_key_from_ws_path(topic: &str) -> String {
    topic
        .strip_prefix('/')
        .unwrap_or(topic)
        .trim_end_matches('/')
        .to_string()
}

// ============================================================================
// WebSocket Handlers
// ============================================================================

/// Writes `frame` to a client. Returns false if the connection failed or the
/// client did not take the frame within [`SEND_TIMEOUT`].
async fn send_frame<S>(sink: &mut S, frame: Frame) -> bool
where
    S: Sink<Frame> + Unpin,
{
    match tokio::time::timeout(SEND_TIMEOUT, sink.send(frame)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => {
            debug!("WebSocket sink error, closing");
            false
        }
        Err(_) => {
            info!("WebSocket send timeout, dropping slow client");
            false
        }
    }
}

/// Writes `scan` to a client, followed by its timing message if `timing` is
/// set. Returns false as [`send_frame`] does.
async fn send_scan<S>(sink: &mut S, scan: Scan, timing: bool) -> bool
where
    S: Sink<Frame> + Unpin,
{
    if !send_frame(sink, Frame::binary(scan.data)).await {
        return false;
    }
    if !timing {
        return true;
    }
    let message = timing_message(scan.stamp, scan.received_ns, realtime_ns());
    send_frame(sink, Frame::text(message)).await
}

/// WebSocket handler for `/api/rt/{*topic}` routes.
///
/// Creates a per-connection MessageStream, spawns a zenoh_listener, and
/// manages the WebSocket connection loop forwarding broadcast messages to
/// the client.
///
/// Supports an optional `?compress=false` query parameter to disable
/// permessage-deflate compression for pre-compressed streams like H.264.
///
/// With `?timing=true`, each point cloud is followed by a text message with
/// its stamp and the times it was received and written, and a `ping` text
/// message is answered with a `pong` that carries the device's time. Text
/// over 256 bytes is ignored, and so are pings beyond four a second.
pub async fn websocket_handler<T: WebSocketContext>(
    ws: IncomingUpgrade,
    State(ctx): State<Arc<T>>,
    axum::extract::Path(topic): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<WsParams>,
) -> impl IntoResponse {
    // `/api/rt/` is the HTTP path, not a Zenoh prefix. Path remainder
    // `camera/h264` is the application key; the session namespace adds
    // `{hostname}/` on the wire.
    let topic = zenoh_key_from_ws_path(&topic);
    let use_compression = params.compress && !is_incompressible_topic(&topic);
    let options = if use_compression {
        Options::default().with_compression_level(yawc::CompressionLevel::fast())
    } else {
        Options::default().without_compression()
    };

    info!(
        "WebSocket {topic} — compression {}",
        if use_compression { "on" } else { "off" }
    );

    let (response, ws_future) = match ws.upgrade(options) {
        Ok(pair) => pair,
        Err(e) => {
            error!("WebSocket upgrade failed for {topic}: {e}");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("WebSocket upgrade failed: {e}"),
            )
                .into_response();
        }
    };

    let zenoh_session = ctx.zenoh_session().clone();
    let global_shutdown = ctx.shutdown_token();
    let timing = params.timing;
    let observer = ctx.bridge_observer(&topic);

    // The listener holds the only sender, so the receiver sees `Closed` when
    // the listener ends and the connection is closed for the client to
    // reconnect with a new subscriber.
    let video_stream = Arc::new(MessageStream::new());
    let mut rx = video_stream.subscribe();

    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    tokio::spawn(async move {
        zenoh_listener(
            video_stream,
            zenoh_session,
            shutdown_rx,
            global_shutdown,
            topic,
            observer,
            timing,
        )
        .await;
    });

    tokio::spawn(async move {
        let ws = match ws_future.await {
            Ok(ws) => ws,
            Err(e) => {
                error!("WebSocket upgrade failed: {e}");
                return;
            }
        };
        let (mut sink, mut stream) = ws.split();
        let mut ping_interval = tokio::time::interval(PING_INTERVAL);
        ping_interval.tick().await; // consume immediate first tick
        let mut pong_limit = PongLimit::default();

        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Ok(Broadcast::Binary(data)) => {
                            if !send_frame(&mut sink, Frame::binary(data)).await { break; }
                        }
                        Ok(Broadcast::Text(text)) => {
                            if !send_frame(&mut sink, Frame::text(text)).await { break; }
                        }
                        Ok(Broadcast::Scan(scan)) => {
                            if !send_scan(&mut sink, scan, timing).await { break; }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("WebSocket subscriber lagged by {n} messages, skipping to latest");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            warn!("Zenoh subscriber ended, closing WebSocket");
                            let close = Frame::close(CloseCode::Away, b"subscriber ended");
                            let _ = tokio::time::timeout(SEND_TIMEOUT, sink.send(close)).await;
                            break;
                        }
                    }
                }
                frame = stream.next() => {
                    match frame {
                        Some(frame) if frame.opcode() == OpCode::Close => {
                            debug!("WebSocket close frame received");
                            break;
                        }
                        None => {
                            debug!("WebSocket stream ended (None)");
                            break;
                        }
                        Some(frame) if timing && frame.opcode() == OpCode::Text => {
                            let now = Instant::now();
                            if !pong_limit.allows(now) {
                                continue;
                            }
                            if let Some(pong) = answer_ping(frame.payload(), realtime_ns()) {
                                pong_limit.record(now);
                                if !send_frame(&mut sink, Frame::text(pong)).await { break; }
                            }
                        }
                        Some(_) => {}
                    }
                }
                _ = ping_interval.tick() => {
                    let ping = Frame::ping(&[][..]);
                    match tokio::time::timeout(SEND_TIMEOUT, sink.send(ping)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => { debug!("Ping send error, closing"); break; }
                        Err(_) => { info!("Ping timeout, dropping unresponsive client"); break; }
                    }
                }
            }
        }
        let _ = shutdown_tx.send(());
    });

    response.into_response()
}

/// WebSocket handler for `/ws/dropped` error stream.
///
/// Forwards messages from the global error stream to connected clients.
/// No zenoh subscription is created.
pub async fn websocket_handler_errors<T: WebSocketContext>(
    ws: IncomingUpgrade,
    State(ctx): State<Arc<T>>,
) -> impl IntoResponse {
    let options = Options::default().with_compression_level(yawc::CompressionLevel::fast());

    let (response, ws_future) = match ws.upgrade(options) {
        Ok(pair) => pair,
        Err(e) => {
            error!("WebSocket upgrade failed for /ws/dropped: {e}");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("WebSocket upgrade failed: {e}"),
            )
                .into_response();
        }
    };
    let err_stream = ctx.err_stream().clone();

    tokio::spawn(async move {
        let Ok(ws) = ws_future.await else { return };
        let (mut sink, mut stream) = ws.split();
        let mut rx = err_stream.subscribe();
        let mut ping_interval = tokio::time::interval(PING_INTERVAL);
        ping_interval.tick().await;

        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Ok(Broadcast::Binary(data) | Broadcast::Scan(Scan { data, .. })) => {
                            match tokio::time::timeout(SEND_TIMEOUT, sink.send(Frame::binary(data))).await {
                                Ok(Ok(())) => {}
                                _ => break,
                            }
                        }
                        Ok(Broadcast::Text(text)) => {
                            match tokio::time::timeout(SEND_TIMEOUT, sink.send(Frame::text(text))).await {
                                Ok(Ok(())) => {}
                                _ => break,
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
                frame = stream.next() => {
                    match frame {
                        Some(frame) if frame.opcode() == OpCode::Close => break,
                        None => break,
                        _ => {}
                    }
                }
                _ = ping_interval.tick() => {
                    let ping = Frame::ping(&[][..]);
                    if tokio::time::timeout(SEND_TIMEOUT, sink.send(ping)).await.is_err() { break; }
                }
            }
        }
    });

    response.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_websocket_message_serialization() {
        let msg = WebSocketMessage {
            action: "subscribe".to_string(),
            topic: "test/topic".to_string(),
        };
        let json = serde_json::to_string(&msg).expect("Failed to serialize");
        assert!(json.contains("\"action\":\"subscribe\""));
        assert!(json.contains("\"topic\":\"test/topic\""));
    }

    #[test]
    fn test_websocket_message_deserialization() {
        let json = r#"{"action":"subscribe","topic":"camera"}"#;
        let msg: WebSocketMessage = serde_json::from_str(json).expect("Failed to deserialize");
        assert_eq!(msg.action, "subscribe");
        assert_eq!(msg.topic, "camera");
    }

    #[test]
    fn zenoh_key_from_ws_path_strips_slashes_not_rt() {
        assert_eq!(zenoh_key_from_ws_path("/camera/h264/"), "camera/h264");
        assert_eq!(zenoh_key_from_ws_path("camera/h264"), "camera/h264");
        assert_eq!(zenoh_key_from_ws_path("/tf_static"), "tf_static");
        assert!(!zenoh_key_from_ws_path("/camera/h264").starts_with("rt/"));
    }

    #[test]
    fn incompressible_topics_skip_deflate() {
        assert!(is_incompressible_topic("camera/h264"));
        assert!(is_incompressible_topic("camera/jpeg"));
        assert!(is_incompressible_topic("lidar/points"));
        assert!(is_incompressible_topic("lidar/clusters"));
        assert!(is_incompressible_topic("fusion/lidar"));
        assert!(is_incompressible_topic("costmap/obstacles"));
        assert!(is_incompressible_topic("costmap/obstacles/dynamic"));
        assert!(!is_incompressible_topic("costmap/costmap"));
        assert!(!is_incompressible_topic("radar/targets"));
        assert!(!is_incompressible_topic("model/info"));
    }

    #[test]
    fn written_time_is_never_before_received_time() {
        let stamp = Time {
            sec: -1,
            nanosec: 5,
        };
        assert_eq!(
            timing_message(stamp, 20, 10),
            r#"{"timing":{"sec":-1,"nanosec":5,"received_ns":20,"written_ns":20}}"#
        );
    }

    #[tokio::test]
    async fn a_scan_has_a_timing_message_only_on_a_timed_connection() {
        for (timing, expected) in [
            (false, vec![OpCode::Binary]),
            (true, vec![OpCode::Binary, OpCode::Text]),
        ] {
            let (mut sink, frames) = futures::channel::mpsc::unbounded();
            let scan = Scan {
                data: vec![1, 2, 3],
                stamp: Time { sec: 1, nanosec: 2 },
                received_ns: 3,
            };
            assert!(send_scan(&mut sink, scan, timing).await);
            drop(sink);
            let frames: Vec<Frame> = frames.collect().await;
            let opcodes: Vec<_> = frames.iter().map(|frame| frame.opcode()).collect();
            assert_eq!(opcodes, expected);
            assert_eq!(&frames[0].payload()[..], [1, 2, 3]);
        }
    }

    #[test]
    fn test_broadcast_clone() {
        let msg = Broadcast::Binary(vec![1, 2, 3]);
        let cloned = msg.clone();
        match cloned {
            Broadcast::Binary(data) => assert_eq!(data, vec![1, 2, 3]),
            _ => panic!("Expected Binary"),
        }
    }

    #[test]
    fn test_message_stream_broadcast() {
        let stream = MessageStream::new();
        let mut rx = stream.subscribe();
        stream.broadcast(Broadcast::Text("test".to_string()));
        let msg = rx.try_recv().unwrap();
        match msg {
            Broadcast::Text(s) => assert_eq!(s, "test"),
            _ => panic!("Expected Text"),
        }
    }
}
