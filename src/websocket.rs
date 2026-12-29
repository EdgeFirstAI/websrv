// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! WebSocket handling for real-time streaming.
//!
//! Provides:
//! - Message broadcasting to WebSocket clients via tokio::sync::broadcast
//! - One Zenoh subscriber per topic, shared by the topic's connections
//! - Delivery of the newest point cloud to connections that fall behind
//! - yawc-based WebSocket connections with RFC 7692 compression
//! - Timing messages for point clouds on connections that ask for them

use axum::body::Bytes;
use axum::extract::State;
use axum::response::IntoResponse;

use futures::{Sink, SinkExt, Stream, StreamExt};
use log::{debug, error, info, warn};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::topics::BridgeObserver;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::std_msgs::Header;
use yawc::{
    close::CloseCode,
    frame::{Frame, OpCode},
    IncomingUpgrade, Options,
};
use zenoh::bytes::Encoding;

/// Timeout for sending a single WebSocket frame to a client.
/// If a client isn't reading within this window, the connection is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Interval between server-initiated WebSocket ping frames.
/// Detects dead connections when no data is flowing.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Messages held for a receiver that has not taken them yet.
const QUEUE_LENGTH: usize = 64;

/// Shortest time between two log messages about the point clouds a connection
/// skipped.
const SKIP_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Schema named in the Zenoh encoding of a point cloud.
const POINT_CLOUD_SCHEMA: &str = "sensor_msgs/msg/PointCloud2";

// ============================================================================
// Message Types
// ============================================================================

/// WebSocket broadcast message - Binary for CDR data, Text for JSON
#[derive(Clone)]
pub enum Broadcast {
    Binary(Vec<u8>),
    Text(String),
}

/// A point cloud and when it was taken and received.
#[derive(Clone)]
struct Scan {
    /// CDR `sensor_msgs/msg/PointCloud2`.
    data: Bytes,
    /// `header.stamp` of the cloud, or `None` if its header cannot be read.
    stamp: Option<Time>,
    /// Time the sample was received, in nanoseconds since the Unix epoch.
    received_ns: u64,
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

/// Returns the answer to `text`, or `None` if it is not an object with a
/// number as its only member, `ping`.
fn answer_ping(text: &[u8], device_ns: u64) -> Option<String> {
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

/// Returns true if `encoding` names the schema of a point cloud.
fn is_point_cloud(encoding: &Encoding) -> bool {
    encoding
        .to_string()
        .split_once(';')
        .is_some_and(|(_, schema)| schema == POINT_CLOUD_SCHEMA)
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
        let (tx, _) = broadcast::channel(QUEUE_LENGTH);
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
// Topic Relays
// ============================================================================

/// The newest point cloud of a topic and how many came before it.
#[derive(Default)]
struct LatestScan {
    sequence: u64,
    scan: Option<Scan>,
}

/// Hands the samples of one topic to the topic's viewers.
struct Relay {
    queue: broadcast::Sender<Bytes>,
    scans: watch::Sender<LatestScan>,
    observer: Mutex<Option<BridgeObserver>>,
}

impl Relay {
    fn new() -> Self {
        Self {
            queue: broadcast::Sender::new(QUEUE_LENGTH),
            scans: watch::Sender::default(),
            observer: Mutex::new(None),
        }
    }

    /// Returns a viewer of the messages sent from now on.
    fn viewer(&self) -> Viewer {
        let mut scans = self.scans.subscribe();
        let sequence = scans.borrow_and_update().sequence;
        Viewer {
            queue: self.queue.subscribe(),
            scans: ScanSlot {
                latest: scans,
                sequence,
                skipped: 0,
            },
        }
    }

    /// Records samples with `observer` from now on, if there is one.
    fn set_observer(&self, observer: Option<BridgeObserver>) {
        if observer.is_some() {
            *self.lock_observer() = observer;
        }
    }

    fn lock_observer(&self) -> MutexGuard<'_, Option<BridgeObserver>> {
        self.observer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a sighting of the topic and hands `sample` to every viewer.
    fn forward(&self, sample: &zenoh::sample::Sample) {
        let received_ns = realtime_ns();
        if let Some(observer) = self.lock_observer().as_ref() {
            observer.observe();
        }
        let data = Bytes::from(sample.payload().to_bytes().into_owned());
        if is_point_cloud(sample.encoding()) {
            self.send_scan(data, received_ns);
        } else {
            self.send(data);
        }
    }

    /// Queues `data` for every viewer.
    fn send(&self, data: Bytes) {
        let _ = self.queue.send(data);
    }

    /// Puts a point cloud in every viewer's waiting place.
    fn send_scan(&self, data: Bytes, received_ns: u64) {
        let stamp = Header::from_cdr(&data[..])
            .ok()
            .map(|header| header.stamp());
        let mut scan = Some(Scan {
            data,
            stamp,
            received_ns,
        });
        self.scans.send_modify(|latest| {
            latest.sequence += 1;
            std::mem::swap(&mut latest.scan, &mut scan);
        });
    }
}

/// One connection's view of a topic.
struct Viewer {
    /// Every message that is not a point cloud, in order. Closes when the
    /// topic's subscriber ends.
    queue: broadcast::Receiver<Bytes>,
    /// The point cloud waiting to be sent.
    scans: ScanSlot,
}

/// A place for one waiting point cloud, in which a newer cloud replaces an
/// older one.
struct ScanSlot {
    latest: watch::Receiver<LatestScan>,
    /// Sequence number of the last cloud taken.
    sequence: u64,
    /// Clouds replaced before they were taken.
    skipped: u64,
}

impl ScanSlot {
    /// Takes the waiting cloud, if there is one.
    fn take(&mut self) -> Option<Scan> {
        let latest = self.latest.borrow_and_update();
        if latest.sequence == self.sequence {
            return None;
        }
        self.skipped += latest.sequence - self.sequence - 1;
        self.sequence = latest.sequence;
        latest.scan.clone()
    }

    /// Waits for a cloud and takes it. Never returns once the topic's
    /// subscriber has ended and no cloud is waiting. A cloud stays in its place
    /// if the future is dropped before it completes.
    async fn next(&mut self) -> Scan {
        loop {
            if let Some(scan) = self.take() {
                return scan;
            }
            if self.latest.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

struct RelayEntry {
    /// Dead once the topic's subscriber has ended.
    relay: Weak<Relay>,
    viewers: usize,
    /// Ends the subscriber.
    stop: CancellationToken,
}

/// The relays of the topics that have viewers.
///
/// A topic's first viewer declares its Zenoh subscriber and the last one to
/// leave undeclares it.
#[derive(Default)]
pub struct TopicRelays {
    entries: Mutex<HashMap<String, RelayEntry>>,
    active_subscribers: AtomicUsize,
}

impl TopicRelays {
    /// Creates a set without relays.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of Zenoh subscribers currently declared for viewers.
    pub fn active_subscribers(&self) -> usize {
        self.active_subscribers.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, RelayEntry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a viewer to `topic`, starting the topic's relay if none is running.
    /// The viewer is counted until the returned [`Membership`] is dropped.
    ///
    /// Must be called within a Tokio runtime. `shutdown` ends a relay started
    /// here, and `observer` records the relay's samples.
    fn join(
        self: &Arc<Self>,
        topic: &str,
        session: &zenoh::Session,
        shutdown: Option<CancellationToken>,
        observer: Option<BridgeObserver>,
    ) -> (Viewer, Membership) {
        let mut entries = self.lock();
        let running = entries.get_mut(topic).and_then(|entry| {
            let relay = entry.relay.upgrade()?;
            entry.viewers += 1;
            Some(relay)
        });
        let relay = running.unwrap_or_else(|| {
            let relay = Arc::new(Relay::new());
            let stop = shutdown.map_or_else(CancellationToken::new, |token| token.child_token());
            entries.insert(
                topic.to_string(),
                RelayEntry {
                    relay: Arc::downgrade(&relay),
                    viewers: 1,
                    stop: stop.clone(),
                },
            );
            tokio::spawn(run_relay(
                self.clone(),
                relay.clone(),
                session.clone(),
                topic.to_string(),
                stop,
            ));
            relay
        });
        relay.set_observer(observer);
        let membership = Membership {
            relays: self.clone(),
            topic: topic.to_string(),
            relay: Arc::downgrade(&relay),
        };
        (relay.viewer(), membership)
    }
}

/// Counts a viewer of a topic until it is dropped.
struct Membership {
    relays: Arc<TopicRelays>,
    topic: String,
    relay: Weak<Relay>,
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut entries = self.relays.lock();
        let Some(entry) = entries.get_mut(&self.topic) else {
            return;
        };
        if !Weak::ptr_eq(&entry.relay, &self.relay) {
            return;
        }
        entry.viewers -= 1;
        if entry.viewers == 0 {
            entry.stop.cancel();
            entries.remove(&self.topic);
        }
    }
}

/// Forwards the samples of `topic` to the viewers of `relay` until `stop` is
/// cancelled or the subscriber fails. The viewers' queues close on return.
async fn run_relay(
    relays: Arc<TopicRelays>,
    relay: Arc<Relay>,
    session: zenoh::Session,
    topic: String,
    stop: CancellationToken,
) {
    let subscriber = match session.declare_subscriber(topic.clone()).await {
        Ok(sub) => sub,
        Err(e) => {
            error!("Failed to declare Zenoh subscriber for {}: {}", topic, e);
            return;
        }
    };
    relays.active_subscribers.fetch_add(1, Ordering::Relaxed);
    debug!("Zenoh subscriber created for topic: {:?}", topic);

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                debug!("Stop signal received for topic: {:?}", topic);
                break;
            }
            sample = subscriber.recv_async() => {
                match sample {
                    Ok(sample) => relay.forward(&sample),
                    Err(e) => {
                        debug!("Subscriber recv error for {}: {}", topic, e);
                        break;
                    }
                }
            }
        }
    }

    // The session is shared and stays open.
    if let Err(e) = subscriber.undeclare().await {
        warn!("Failed to undeclare subscriber for {}: {}", topic, e);
    }
    relays.active_subscribers.fetch_sub(1, Ordering::Relaxed);
}

// ============================================================================
// WebSocket Context Trait
// ============================================================================

/// Trait for accessing WebSocket context from application state
pub trait WebSocketContext: Send + Sync + 'static {
    fn err_stream(&self) -> &Arc<MessageStream>;
    fn zenoh_session(&self) -> &zenoh::Session;
    /// Returns the relays shared by all topic connections.
    fn topic_relays(&self) -> &Arc<TopicRelays>;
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

/// Writes a point cloud and, if `timing` is set and its stamp is known, its
/// timing message. Returns false if a write failed.
async fn send_scan<S>(sink: &mut S, scan: Scan, timing: bool) -> bool
where
    S: Sink<Frame> + Unpin,
{
    if !send_frame(sink, Frame::binary(scan.data)).await {
        return false;
    }
    match scan.stamp.filter(|_| timing) {
        Some(stamp) => {
            let message = timing_message(stamp, scan.received_ns, realtime_ns());
            send_frame(sink, Frame::text(message)).await
        }
        None => true,
    }
}

/// Decides when a connection's skipped point clouds are logged.
struct SkipLog {
    logged: u64,
    logged_at: Instant,
}

impl SkipLog {
    fn new(now: Instant) -> Self {
        Self {
            logged: 0,
            logged_at: now,
        }
    }

    /// Returns how many of `skipped` clouds have not been logged, if there are
    /// any and [`SKIP_LOG_INTERVAL`] has passed, and counts them as logged.
    fn due(&mut self, skipped: u64, now: Instant) -> Option<u64> {
        if now.duration_since(self.logged_at) < SKIP_LOG_INTERVAL {
            return None;
        }
        self.rest(skipped).inspect(|_| self.logged_at = now)
    }

    /// Returns how many of `skipped` clouds have not been logged, if there are
    /// any, and counts them as logged.
    fn rest(&mut self, skipped: u64) -> Option<u64> {
        let count = skipped - self.logged;
        self.logged = skipped;
        (count > 0).then_some(count)
    }
}

fn log_skipped(topic: &str, count: u64, total: u64) {
    warn!(
        "WebSocket {topic} lagged by {count} messages, replaced by newer point clouds \
         ({total} since it opened)"
    );
}

/// Forwards the messages of `viewer` to a client until the client leaves, a
/// write fails or the topic's subscriber ends.
///
/// With `timing`, point clouds are followed by timing messages and pings in
/// `stream` are answered.
async fn serve_viewer<S, C>(
    mut viewer: Viewer,
    topic: &str,
    timing: bool,
    sink: &mut S,
    stream: &mut C,
) where
    S: Sink<Frame> + Unpin,
    C: Stream<Item = Frame> + Unpin,
{
    let mut skip_log = SkipLog::new(Instant::now());
    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);

    loop {
        tokio::select! {
            message = viewer.queue.recv() => {
                match message {
                    Ok(data) => {
                        if !send_frame(sink, Frame::binary(data)).await { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("WebSocket {topic} lagged by {n} messages, resuming with the oldest still queued");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        if let Some(scan) = viewer.scans.take() {
                            if !send_scan(sink, scan, timing).await { break; }
                        }
                        warn!("Zenoh subscriber ended, closing WebSocket");
                        let close = Frame::close(CloseCode::Away, b"subscriber ended");
                        let _ = tokio::time::timeout(SEND_TIMEOUT, sink.send(close)).await;
                        break;
                    }
                }
            }
            scan = viewer.scans.next() => {
                if let Some(count) = skip_log.due(viewer.scans.skipped, Instant::now()) {
                    log_skipped(topic, count, viewer.scans.skipped);
                }
                if !send_scan(sink, scan, timing).await { break; }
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
                        if let Some(pong) = answer_ping(frame.payload(), realtime_ns()) {
                            if !send_frame(sink, Frame::text(pong)).await { break; }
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

    if let Some(count) = skip_log.rest(viewer.scans.skipped) {
        log_skipped(topic, count, viewer.scans.skipped);
    }
}

/// WebSocket handler for `/api/rt/{*topic}` routes.
///
/// Joins the topic's relay, which all connections to the topic share, and
/// forwards its messages to the client. A client that falls behind on a point
/// cloud topic skips to the newest cloud.
///
/// Supports an optional `?compress=false` query parameter to disable
/// permessage-deflate compression for pre-compressed streams like H.264.
///
/// With `?timing=true`, each point cloud is followed by a text message with
/// its stamp and the times it was received and written, and a `ping` text
/// message is answered with a `pong` that carries the device's time.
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

    let (viewer, membership) = ctx.topic_relays().join(
        &topic,
        ctx.zenoh_session(),
        ctx.shutdown_token(),
        ctx.bridge_observer(&topic),
    );

    tokio::spawn(async move {
        let _membership = membership;
        let ws = match ws_future.await {
            Ok(ws) => ws,
            Err(e) => {
                error!("WebSocket upgrade failed: {e}");
                return;
            }
        };
        let (mut sink, mut stream) = ws.split();
        serve_viewer(viewer, &topic, params.timing, &mut sink, &mut stream).await;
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
                        Ok(Broadcast::Binary(data)) => {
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
    use futures::channel::mpsc;
    use futures::future::{BoxFuture, FutureExt};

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

    /// CDR of a header, with `sec` as its stamp, and the start of a cloud.
    fn cloud(sec: i32) -> Bytes {
        let stamp = Time { sec, nanosec: 5 };
        Header::builder()
            .stamp(stamp)
            .frame_id("lidar")
            .build()
            .unwrap()
            .into_cdr()
            .into()
    }

    /// A client whose connection takes one frame at a time, when it is read.
    struct Client {
        frames: mpsc::Receiver<Frame>,
        /// Ends the connection when dropped.
        _to_server: mpsc::UnboundedSender<Frame>,
    }

    impl Client {
        /// Returns the next frame if one has been written.
        fn read(&mut self) -> Option<Frame> {
            self.frames.next().now_or_never().flatten()
        }
    }

    /// Returns a client and the future that serves it as a viewer of `relay`.
    fn connect(relay: &Relay, timing: bool) -> (Client, BoxFuture<'static, ()>) {
        let viewer = relay.viewer();
        let (mut sink, frames) = mpsc::channel(0);
        let (to_server, mut stream) = mpsc::unbounded();
        let serving = async move {
            serve_viewer(viewer, "test", timing, &mut sink, &mut stream).await;
        };
        let client = Client {
            frames,
            _to_server: to_server,
        };
        (client, serving.boxed())
    }

    /// Runs `serving` until it waits.
    async fn run(serving: &mut BoxFuture<'static, ()>) {
        assert!(futures::poll!(serving).is_pending());
    }

    /// Reads and serves until nothing more is written.
    async fn read_all(client: &mut Client, serving: &mut BoxFuture<'static, ()>) -> Vec<Frame> {
        let mut frames = Vec::new();
        run(serving).await;
        while let Some(frame) = client.read() {
            frames.push(frame);
            run(serving).await;
        }
        frames
    }

    fn payloads(frames: &[Frame]) -> Vec<Bytes> {
        frames.iter().map(|frame| frame.payload().clone()).collect()
    }

    #[tokio::test]
    async fn a_client_that_resumes_gets_the_newest_scan_next() {
        let relay = Relay::new();
        let (mut client, mut serving) = connect(&relay, false);
        relay.send_scan(cloud(1), 0);
        run(&mut serving).await;
        for sec in 2..=9 {
            relay.send_scan(cloud(sec), 0);
            run(&mut serving).await;
        }
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), [cloud(1), cloud(9)]);

        relay.send_scan(cloud(10), 0);
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), [cloud(10)]);
    }

    #[tokio::test]
    async fn a_skipped_scan_gets_no_timing() {
        let relay = Relay::new();
        let (mut client, mut serving) = connect(&relay, true);
        relay.send_scan(cloud(1), 11);
        run(&mut serving).await;
        relay.send_scan(cloud(2), 12);
        relay.send_scan(cloud(3), 13);
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(frames.len(), 4);
        for (pair, (sec, received_ns)) in frames.chunks(2).zip([(1, 11), (3, 13)]) {
            assert_eq!(pair[0].opcode(), OpCode::Binary);
            assert_eq!(pair[0].payload(), &cloud(sec));
            assert_eq!(pair[1].opcode(), OpCode::Text);
            let message: serde_json::Value = serde_json::from_slice(pair[1].payload()).unwrap();
            assert_eq!(message["timing"]["sec"], sec);
            assert_eq!(message["timing"]["received_ns"], received_ns);
        }
    }

    #[tokio::test]
    async fn a_scan_without_a_readable_stamp_is_replaced_like_any_other() {
        let relay = Relay::new();
        let (mut client, mut serving) = connect(&relay, true);
        relay.send_scan(Bytes::from_static(b"old"), 0);
        relay.send_scan(Bytes::from_static(b"new"), 0);
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), ["new"]);
    }

    #[tokio::test]
    async fn a_stalled_viewer_does_not_delay_another() {
        let relay = Relay::new();
        let (mut stalled, mut stalled_serving) = connect(&relay, false);
        let (mut reading, mut reading_serving) = connect(&relay, false);
        for sec in 1..=5 {
            relay.send_scan(cloud(sec), 0);
            run(&mut stalled_serving).await;
            let frames = read_all(&mut reading, &mut reading_serving).await;
            assert_eq!(payloads(&frames), [cloud(sec)]);
        }
        let frames = read_all(&mut stalled, &mut stalled_serving).await;
        assert_eq!(payloads(&frames), [cloud(1), cloud(5)]);
    }

    #[tokio::test]
    async fn viewers_share_the_payload() {
        let relay = Relay::new();
        let (mut a, mut a_serving) = connect(&relay, false);
        let (mut b, mut b_serving) = connect(&relay, false);
        let scan = cloud(1);
        let video = Bytes::from_static(b"frame");
        relay.send_scan(scan.clone(), 0);
        relay.send(video.clone());
        for (client, serving) in [(&mut a, &mut a_serving), (&mut b, &mut b_serving)] {
            let mut sent: Vec<_> = payloads(&read_all(client, serving).await)
                .iter()
                .map(|payload| payload.as_ptr())
                .collect();
            let mut expected = vec![scan.as_ptr(), video.as_ptr()];
            sent.sort();
            expected.sort();
            assert_eq!(sent, expected);
        }
    }

    #[tokio::test]
    async fn a_client_that_resumes_gets_every_queued_message_in_order() {
        let relay = Relay::new();
        let (mut client, mut serving) = connect(&relay, false);
        let messages: Vec<_> = (0..=QUEUE_LENGTH as u32)
            .map(|i| Bytes::copy_from_slice(&i.to_le_bytes()))
            .collect();
        relay.send(messages[0].clone());
        run(&mut serving).await;
        for message in &messages[1..] {
            relay.send(message.clone());
        }
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), messages);
    }

    #[tokio::test]
    async fn a_waiting_scan_is_sent_before_the_connection_closes() {
        let relay = Relay::new();
        let (mut client, mut serving) = connect(&relay, false);
        relay.send_scan(cloud(1), 0);
        run(&mut serving).await;
        relay.send_scan(cloud(2), 0);
        drop(relay);
        for sec in [1, 2] {
            assert_eq!(client.read().unwrap().payload(), &cloud(sec));
            run(&mut serving).await;
        }
        let close = client.read().unwrap();
        assert_eq!(close.opcode(), OpCode::Close);
        assert_eq!(close.payload()[..2], 1001u16.to_be_bytes());
        assert!(futures::poll!(serving.as_mut()).is_ready());
    }

    #[test]
    fn a_viewer_counts_the_scans_it_skipped() {
        let relay = Relay::new();
        relay.send_scan(cloud(1), 0);
        let mut viewer = relay.viewer();
        assert!(viewer.scans.take().is_none());
        for sec in 2..=5 {
            relay.send_scan(cloud(sec), 0);
        }
        assert_eq!(viewer.scans.take().unwrap().data, cloud(5));
        assert_eq!(viewer.scans.skipped, 3);
        relay.send_scan(cloud(6), 0);
        assert_eq!(viewer.scans.take().unwrap().data, cloud(6));
        assert_eq!(viewer.scans.skipped, 3);
        assert!(viewer.scans.take().is_none());
    }

    #[test]
    fn skipped_scans_are_logged_at_intervals() {
        let start = Instant::now();
        let mut log = SkipLog::new(start);
        assert_eq!(log.due(3, start + SKIP_LOG_INTERVAL / 2), None);
        assert_eq!(log.due(5, start + SKIP_LOG_INTERVAL), Some(5));
        assert_eq!(log.due(7, start + SKIP_LOG_INTERVAL * 3 / 2), None);
        assert_eq!(log.due(7, start + SKIP_LOG_INTERVAL * 2), Some(2));
        assert_eq!(log.due(7, start + SKIP_LOG_INTERVAL * 3), None);
        assert_eq!(log.rest(8), Some(1));
        assert_eq!(log.rest(8), None);
    }

    #[test]
    fn a_point_cloud_is_recognized_by_its_schema() {
        let cdr = Encoding::APPLICATION_CDR;
        assert!(is_point_cloud(
            &cdr.clone().with_schema("sensor_msgs/msg/PointCloud2")
        ));
        assert!(!is_point_cloud(
            &cdr.clone().with_schema("sensor_msgs/msg/PointCloud")
        ));
        assert!(!is_point_cloud(
            &cdr.clone().with_schema("foxglove_msgs/msg/CompressedVideo")
        ));
        assert!(!is_point_cloud(&cdr));
        assert!(!is_point_cloud(&Encoding::default()));
    }

    async fn local_session() -> zenoh::Session {
        let mut config = zenoh::Config::default();
        for (key, value) in [
            ("scouting/multicast/enabled", "false"),
            ("listen/endpoints", r#"["tcp/127.0.0.1:0"]"#),
        ] {
            config.insert_json5(key, value).unwrap();
        }
        zenoh::open(config).await.expect("Failed to open Zenoh")
    }

    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// Publishes on `topic` until `viewer` receives a sample.
    async fn receive(session: &zenoh::Session, topic: &str, viewer: &mut Viewer) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                session.put(topic, b"sample".as_slice()).await.unwrap();
                tokio::select! {
                    message = viewer.queue.recv() => {
                        assert_eq!(message.unwrap(), "sample");
                        return;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("the viewer received nothing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_subscriber_ends_with_the_last_viewer() {
        let session = local_session().await;
        let publisher = session.declare_publisher("test/shared").await.unwrap();
        let relays = Arc::new(TopicRelays::new());
        let (mut first, first_membership) = relays.join("test/shared", &session, None, None);
        let (mut second, second_membership) = relays.join("test/shared", &session, None, None);
        receive(&session, "test/shared", &mut first).await;
        receive(&session, "test/shared", &mut second).await;
        assert_eq!(relays.active_subscribers(), 1);

        drop(first_membership);
        drop(first);
        assert!(!relays.lock()["test/shared"].stop.is_cancelled());
        receive(&session, "test/shared", &mut second).await;
        assert_eq!(relays.active_subscribers(), 1);

        drop(second_membership);
        assert!(relays.lock().is_empty());
        wait_until("the subscriber to end", || relays.active_subscribers() == 0).await;
        assert!(!publisher.matching_status().await.unwrap().matching());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_that_joins_as_the_last_one_leaves_gets_data() {
        let session = local_session().await;
        let relays = Arc::new(TopicRelays::new());
        let (mut viewer, mut membership) = relays.join("test/handover", &session, None, None);
        for _ in 0..20 {
            receive(&session, "test/handover", &mut viewer).await;
            drop(membership);
            (viewer, membership) = relays.join("test/handover", &session, None, None);
        }
        receive(&session, "test/handover", &mut viewer).await;
        wait_until("one subscriber", || relays.active_subscribers() == 1).await;
        drop(membership);
        wait_until("no subscriber", || relays.active_subscribers() == 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_that_joins_after_the_subscriber_ended_gets_a_new_one() {
        let session = local_session().await;
        let relays = Arc::new(TopicRelays::new());
        let shutdown = CancellationToken::new();
        let (mut old, old_membership) =
            relays.join("test/ended", &session, Some(shutdown.clone()), None);
        receive(&session, "test/ended", &mut old).await;
        shutdown.cancel();
        while !matches!(
            old.queue.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ) {}

        let (mut new, new_membership) = relays.join("test/ended", &session, None, None);
        drop(old_membership);
        receive(&session, "test/ended", &mut new).await;
        assert_eq!(relays.active_subscribers(), 1);
        drop(new_membership);
        assert!(relays.lock().is_empty());
        wait_until("no subscriber", || relays.active_subscribers() == 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn viewers_joining_and_leaving_at_once_leave_no_subscriber() {
        const VIEWERS: usize = 32;
        const ROUNDS: usize = 25;
        let session = local_session().await;
        let publisher = session.declare_publisher("test/race").await.unwrap();
        let relays = Arc::new(TopicRelays::new());
        let start = Arc::new(tokio::sync::Barrier::new(VIEWERS));
        let viewers: Vec<_> = (0..VIEWERS)
            .map(|i| {
                let (session, relays, start) = (session.clone(), relays.clone(), start.clone());
                tokio::spawn(async move {
                    for round in 0..ROUNDS {
                        start.wait().await;
                        let (mut viewer, membership) =
                            relays.join("test/race", &session, None, None);
                        if (i + round) % 4 == 0 {
                            receive(&session, "test/race", &mut viewer).await;
                        }
                        drop(membership);
                    }
                })
            })
            .collect();
        for viewer in viewers {
            viewer.await.unwrap();
        }
        assert!(relays.lock().is_empty());
        wait_until("the relays to end", || Arc::strong_count(&relays) == 1).await;
        assert_eq!(relays.active_subscribers(), 0);
        assert!(!publisher.matching_status().await.unwrap().matching());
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
