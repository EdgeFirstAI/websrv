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
//! - Packed point clouds, which the client confirms, on connections that ask
//!   for them

use axum::body::Bytes;
use axum::extract::State;
use axum::response::IntoResponse;

use futures::{FutureExt, Sink, SinkExt, Stream, StreamExt};
use log::{debug, error, info, warn};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, watch, OnceCell};
use tokio_util::sync::CancellationToken;

use crate::packed_cloud;
use crate::topics::BridgeObserver;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::std_msgs::Header;
use yawc::{
    close::CloseCode,
    frame::{Frame, OpCode},
    IncomingUpgrade, Options,
};
use zenoh::bytes::{Encoding, ZBytes};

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

/// Messages held for a receiver that has not taken them yet.
const QUEUE_LENGTH: usize = 64;

/// Zenoh keys of one relay whose point clouds have a waiting place.
const MAX_SCAN_KEYS: usize = 16;

/// Shortest time between two log messages about the point clouds a connection
/// skipped.
const SKIP_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Most packed point clouds written to a connection that the client has not
/// confirmed.
const MAX_UNCONFIRMED: usize = 2;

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

/// How a connection gets the body of packed point clouds.
#[derive(Clone, Copy)]
enum PackedBody {
    Plain,
    /// Compressed with this deflate level.
    Compressed(u8),
}

/// A point cloud on its way to the viewers.
#[derive(Clone)]
struct Scan {
    /// CDR `sensor_msgs/msg/PointCloud2`.
    data: Bytes,
    /// The packed form, made when a viewer first asks for it. Holds `None` if
    /// the cloud can't be packed.
    packed: Arc<OnceCell<Option<Bytes>>>,
    /// The packed form with a compressed body, made when a viewer first asks
    /// for it. Holds `None` if it can't be made.
    compressed: Arc<OnceCell<Option<Bytes>>>,
    /// Number of times the body was compressed.
    #[cfg(test)]
    compressions: Arc<AtomicUsize>,
    /// `None` if no viewer asked for timing or the header cannot be read.
    receipt: Option<Receipt>,
}

impl Scan {
    fn new(data: Bytes, receipt: Option<Receipt>) -> Self {
        Self {
            data,
            packed: Arc::default(),
            compressed: Arc::default(),
            #[cfg(test)]
            compressions: Arc::default(),
            receipt,
        }
    }

    /// Returns the packed form of the cloud, or `None` if it can't be packed.
    /// Every viewer that asks for the same `body` gets the same bytes. If
    /// compressing fails, the body is plain.
    async fn packed(&self, body: PackedBody) -> Option<Bytes> {
        let data = self.data.clone();
        let packed = self
            .packed
            .get_or_init(|| off_runtime(move || packed_cloud::pack(&data)))
            .await
            .clone()?;
        let PackedBody::Compressed(level) = body else {
            return Some(packed);
        };
        let plain = packed.clone();
        self.compressed
            .get_or_init(|| {
                #[cfg(test)]
                self.compressions.fetch_add(1, Ordering::Relaxed);
                off_runtime(move || packed_cloud::compress(&plain, level))
            })
            .await
            .clone()
            .or(Some(packed))
    }
}

/// Runs `make` on a thread for blocking work. Returns `None` if it panics.
async fn off_runtime(make: impl FnOnce() -> Option<Vec<u8>> + Send + 'static) -> Option<Bytes> {
    let made = tokio::task::spawn_blocking(make).await;
    made.ok().flatten().map(Bytes::from)
}

/// When a point cloud was taken and received.
#[derive(Clone, Copy)]
struct Receipt {
    /// `header.stamp` of the cloud.
    stamp: Time,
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

/// A text message from a client.
#[derive(Debug)]
enum ClientMessage {
    /// Asks for a pong with the same number.
    Ping(Box<RawValue>),
    /// Confirms the packed point cloud with this stamp.
    Ack(Time),
}

/// Stamp in a client's `ack`.
#[derive(Deserialize)]
struct Stamp {
    sec: i32,
    nanosec: u32,
}

/// Returns the message in `text`, or `None` if it is longer than
/// [`MAX_CLIENT_TEXT`] or is not an object with a valid `ping` or `ack` as its
/// only member.
fn client_message(text: &[u8]) -> Option<ClientMessage> {
    if text.len() > MAX_CLIENT_TEXT {
        return None;
    }
    let members: HashMap<String, Box<RawValue>> = serde_json::from_slice(text).ok()?;
    if members.len() != 1 {
        return None;
    }
    let (name, value) = members.into_iter().next()?;
    match name.as_str() {
        "ping" => value
            .get()
            .starts_with(|c: char| c == '-' || c.is_ascii_digit())
            .then_some(ClientMessage::Ping(value)),
        "ack" => {
            let Stamp { sec, nanosec } = serde_json::from_str(value.get()).ok()?;
            Some(ClientMessage::Ack(Time { sec, nanosec }))
        }
        _ => None,
    }
}

/// Returns the answer to the ping with the number `ping`.
fn pong_message(ping: &RawValue, device_ns: u64) -> String {
    let message = PongMessage {
        pong: ping,
        device_ns,
    };
    serde_json::to_string(&message).expect("two numbers serialize")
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

/// The packed point clouds that a client has not confirmed, oldest first.
#[derive(Default)]
struct Unconfirmed(VecDeque<Time>);

impl Unconfirmed {
    /// Returns whether another cloud may be sent.
    fn has_room(&self) -> bool {
        self.0.len() < MAX_UNCONFIRMED
    }

    /// Records a cloud sent with `stamp`.
    fn record(&mut self, stamp: Time) {
        self.0.push_back(stamp);
    }

    /// Confirms the oldest cloud with `stamp` and every cloud sent before it.
    /// A stamp that isn't waiting changes nothing.
    fn confirm(&mut self, stamp: Time) {
        if let Some(index) = self.0.iter().position(|sent| *sent == stamp) {
            self.0.drain(..=index);
        }
    }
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

/// The newest point cloud of one Zenoh key and how many came before it.
struct LatestScan {
    key: String,
    sequence: u64,
    scan: Scan,
}

/// The newest point cloud of each Zenoh key a relay has received, for up to
/// [`MAX_SCAN_KEYS`] keys. A key keeps its index.
#[derive(Default)]
struct LatestScans(Vec<LatestScan>);

/// A message in a viewer's queue.
#[derive(Clone)]
enum Message {
    Plain(Bytes),
    /// A point cloud of a key without a waiting place.
    Scan(Scan),
}

/// Hands the samples of one topic to the topic's viewers.
struct Relay {
    queue: broadcast::Sender<Message>,
    scans: watch::Sender<LatestScans>,
    observer: Mutex<Option<BridgeObserver>>,
    /// Number of viewers that report timing.
    timed_viewers: Arc<AtomicUsize>,
    /// Returns the time in nanoseconds since the Unix epoch.
    clock: fn() -> u64,
}

impl Relay {
    fn new(clock: fn() -> u64) -> Self {
        Self {
            queue: broadcast::Sender::new(QUEUE_LENGTH),
            scans: watch::Sender::default(),
            observer: Mutex::new(None),
            timed_viewers: Arc::default(),
            clock,
        }
    }

    /// Returns a viewer of the messages sent from now on. With `timing`, every
    /// point cloud it gets has a [`Receipt`] if its header can be read.
    fn viewer(&self, timing: bool) -> Viewer {
        let timing = timing.then(|| TimedViewer::new(&self.timed_viewers));
        let mut latest = self.scans.subscribe();
        let current = latest.borrow_and_update();
        let queue = self.queue.subscribe();
        let places = current
            .0
            .iter()
            .map(|latest| Place {
                sequence: latest.sequence,
                turn: 0,
            })
            .collect();
        drop(current);
        Viewer {
            queue,
            scans: WaitingScans {
                latest,
                places,
                turn: 0,
                skipped: 0,
            },
            timing,
            packed: None,
            shutdown: CancellationToken::new(),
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

    /// Records a sighting of the topic and hands a sample to every viewer.
    fn forward(&self, key: &str, encoding: &Encoding, payload: &ZBytes) {
        let is_point_cloud = is_point_cloud(encoding);
        let received_ns = if is_point_cloud {
            self.time_if_wanted()
        } else {
            None
        };
        if let Some(observer) = self.lock_observer().as_ref() {
            observer.observe();
        }
        let data = Bytes::from(payload.to_bytes().into_owned());
        if is_point_cloud {
            self.send_scan(key, data, received_ns);
        } else {
            self.send(data);
        }
    }

    /// Returns the current time if a viewer reports timing.
    fn time_if_wanted(&self) -> Option<u64> {
        (self.timed_viewers.load(Ordering::Relaxed) > 0).then(self.clock)
    }

    /// Queues `data` for every viewer.
    fn send(&self, data: Bytes) {
        let _ = self.queue.send(Message::Plain(data));
    }

    /// Puts a point cloud of `key` in the key's waiting place at every viewer,
    /// or queues it if [`MAX_SCAN_KEYS`] other keys have the places.
    ///
    /// `received_ns` is when the cloud was received. If it is `None` and a
    /// viewer that reports timing has joined, the current time is used.
    fn send_scan(&self, key: &str, data: Bytes, received_ns: Option<u64>) {
        self.scans.send_if_modified(|LatestScans(latest)| {
            let receipt = received_ns
                .or_else(|| self.time_if_wanted())
                .and_then(|received_ns| {
                    let stamp = Header::from_cdr(&data[..]).ok()?.stamp();
                    Some(Receipt { stamp, received_ns })
                });
            let scan = Scan::new(data, receipt);
            if let Some(latest) = latest.iter_mut().find(|latest| latest.key == key) {
                latest.sequence += 1;
                latest.scan = scan;
            } else if latest.len() < MAX_SCAN_KEYS {
                latest.push(LatestScan {
                    key: key.to_string(),
                    sequence: 1,
                    scan,
                });
            } else {
                let _ = self.queue.send(Message::Scan(scan));
                return false;
            }
            true
        });
    }
}

/// Counts a viewer that reports timing until it is dropped.
struct TimedViewer(Arc<AtomicUsize>);

impl TimedViewer {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count.clone())
    }
}

impl Drop for TimedViewer {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One connection's view of a topic.
struct Viewer {
    /// Every message without a waiting place, in order. Closes when the
    /// topic's subscriber ends.
    queue: broadcast::Receiver<Message>,
    /// The point clouds waiting to be sent.
    scans: WaitingScans,
    /// Set if the connection reports timing.
    timing: Option<TimedViewer>,
    /// Set if the connection gets point clouds in their packed form.
    packed: Option<PackedBody>,
    /// Cancelled when websrv shuts down.
    shutdown: CancellationToken,
}

/// A connection's position in the point clouds of one Zenoh key.
#[derive(Default)]
struct Place {
    /// Sequence number of the last cloud taken or skipped.
    sequence: u64,
    /// Turn in which a cloud was last taken, or 0.
    turn: u64,
}

/// One waiting point cloud for each Zenoh key. A newer cloud replaces an older
/// one of the same key.
struct WaitingScans {
    latest: watch::Receiver<LatestScans>,
    /// Positions by the index of the key in `latest`.
    places: Vec<Place>,
    /// Clouds taken so far.
    turn: u64,
    /// Clouds replaced before they were taken.
    skipped: u64,
}

impl WaitingScans {
    /// Takes the waiting cloud of the key that was served least recently, if
    /// any cloud is waiting, and counts the clouds of all keys that were
    /// replaced.
    fn take(&mut self) -> Option<Scan> {
        let latest = self.latest.borrow_and_update();
        self.places.resize_with(latest.0.len(), Place::default);
        let mut next: Option<(&mut Place, &LatestScan)> = None;
        for (place, latest) in self.places.iter_mut().zip(&latest.0) {
            if place.sequence == latest.sequence {
                continue;
            }
            self.skipped += latest.sequence - 1 - place.sequence;
            place.sequence = latest.sequence - 1;
            if next.as_ref().is_none_or(|(next, _)| place.turn < next.turn) {
                next = Some((place, latest));
            }
        }
        let (place, latest) = next?;
        self.turn += 1;
        *place = Place {
            sequence: latest.sequence,
            turn: self.turn,
        };
        Some(latest.scan.clone())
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

    /// Returns whether a cloud is waiting.
    fn is_waiting(&self) -> bool {
        let latest = self.latest.borrow();
        let taken = |index| {
            self.places
                .get(index)
                .map_or(0, |place: &Place| place.sequence)
        };
        latest
            .0
            .iter()
            .enumerate()
            .any(|(index, latest)| taken(index) < latest.sequence)
    }

    /// Returns a future that completes [`SEND_TIMEOUT`] after the topic's
    /// subscriber has ended.
    fn closing_deadline(&self) -> impl Future<Output = ()> {
        let mut latest = self.latest.clone();
        async move {
            while latest.changed().await.is_ok() {}
            tokio::time::sleep(SEND_TIMEOUT).await;
        }
    }

    /// Discards the waiting clouds and returns how many clouds were skipped in
    /// all, including those.
    fn finish(mut self) -> u64 {
        let latest = self.latest.borrow_and_update();
        self.places.resize_with(latest.0.len(), Place::default);
        for (place, latest) in self.places.iter().zip(&latest.0) {
            self.skipped += latest.sequence - place.sequence;
        }
        self.skipped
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
    /// Number of viewers that have joined so far.
    joined: AtomicU64,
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

    /// Number of connections to `topic`.
    pub fn viewers(&self, topic: &str) -> usize {
        self.lock().get(topic).map_or(0, |entry| entry.viewers)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, RelayEntry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a viewer to `topic`, starting the topic's relay if none is running.
    /// The viewer is counted until the returned [`Membership`] is dropped.
    ///
    /// Must be called within a Tokio runtime. `shutdown` ends a relay started
    /// here, `observer` records the relay's samples, and `timing` is as for
    /// [`Relay::viewer`].
    fn join(
        self: &Arc<Self>,
        topic: &str,
        session: &zenoh::Session,
        shutdown: Option<CancellationToken>,
        observer: Option<BridgeObserver>,
        timing: bool,
    ) -> (Viewer, Membership) {
        let mut entries = self.lock();
        let running = entries.get_mut(topic).and_then(|entry| {
            let relay = entry.relay.upgrade()?;
            entry.viewers += 1;
            Some(relay)
        });
        let starts = running.is_none();
        let relay = running.unwrap_or_else(|| Arc::new(Relay::new(realtime_ns)));
        relay.set_observer(observer);
        let viewer = relay.viewer(timing);
        if starts {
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
        }
        let membership = Membership {
            relays: self.clone(),
            topic: topic.to_string(),
            relay: Arc::downgrade(&relay),
            number: self.joined.fetch_add(1, Ordering::Relaxed) + 1,
        };
        (viewer, membership)
    }
}

/// Counts a viewer of a topic until it is dropped.
struct Membership {
    relays: Arc<TopicRelays>,
    topic: String,
    relay: Weak<Relay>,
    /// Number of the viewer, different for each one.
    number: u64,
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

/// Returns whether `topic` can match more than one key.
fn has_wildcard(topic: &str) -> bool {
    topic.contains('*')
}

/// Forwards the samples of `topic` to the viewers of `relay` until `stop` is
/// cancelled or the subscriber fails. The viewers' queues close on return.
///
/// Samples of a topic without a wildcard all count as samples of that key, also
/// when they were published to a wildcard that matches it.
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
    let only_key = (!has_wildcard(&topic)).then_some(topic.as_str());

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                debug!("Stop signal received for topic: {:?}", topic);
                break;
            }
            sample = subscriber.recv_async() => {
                match sample {
                    Ok(sample) => relay.forward(
                        only_key.unwrap_or(sample.key_expr().as_str()),
                        sample.encoding(),
                        sample.payload(),
                    ),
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
    /// Returns the deflate level of packed point clouds, from 1, the fastest,
    /// to 9.
    fn packed_compression_level(&self) -> u8 {
        1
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
    /// regardless of this parameter. With `format=packed` it says whether the
    /// body of each packed point cloud is compressed instead.
    #[serde(default = "default_true")]
    pub compress: bool,
    /// Send a timing message after each point cloud and answer pings
    /// (default: false). Only the value `true` enables it.
    #[serde(default, deserialize_with = "is_true")]
    pub timing: bool,
    /// Send point clouds in their packed form (default: false). Only the value
    /// `packed` enables it.
    #[serde(default, rename = "format", deserialize_with = "is_packed")]
    pub packed: bool,
}

fn is_packed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(String::deserialize(deserializer)? == "packed")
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

/// Writes point clouds the way a connection asked for them.
struct ScanWriter {
    /// True if a timing message follows each cloud.
    timing: bool,
    /// Set on a connection with packed clouds.
    body: Option<PackedBody>,
    /// The clouds to be confirmed, on a connection with packed clouds.
    unconfirmed: Option<Unconfirmed>,
    /// True once a cloud that can't be packed has been logged.
    logged_unpacked: bool,
}

impl ScanWriter {
    fn new(viewer: &Viewer) -> Self {
        Self {
            timing: viewer.timing.is_some(),
            body: viewer.packed,
            unconfirmed: viewer.packed.map(|_| Unconfirmed::default()),
            logged_unpacked: false,
        }
    }

    /// Returns whether the client has confirmed enough clouds to get another.
    fn is_ready(&self) -> bool {
        self.unconfirmed.as_ref().is_none_or(Unconfirmed::has_room)
    }

    /// Records a client's confirmation of the cloud with `stamp`.
    fn confirm(&mut self, stamp: Time) {
        if let Some(unconfirmed) = &mut self.unconfirmed {
            unconfirmed.confirm(stamp);
        }
    }

    /// Writes a point cloud and, on a connection with timing, the timing
    /// message of a cloud with a receipt. Returns false if a write failed.
    /// `name` stands for the connection in log messages.
    async fn send<S>(&mut self, sink: &mut S, scan: Scan, name: &str) -> bool
    where
        S: Sink<Frame> + Unpin,
    {
        let packed = match self.body {
            Some(body) => scan.packed(body).await,
            None => None,
        };
        if let Some(unconfirmed) = &mut self.unconfirmed {
            if let Some(stamp) = packed.as_deref().and_then(packed_cloud::stamp) {
                unconfirmed.record(stamp);
            } else if !self.logged_unpacked {
                self.logged_unpacked = true;
                warn!("WebSocket {name} gets point clouds that can't be packed, sending them as published");
            }
        }
        let written = send_frame(sink, Frame::binary(packed.unwrap_or(scan.data))).await;
        if !written {
            return false;
        }
        match scan.receipt.filter(|_| self.timing) {
            Some(Receipt { stamp, received_ns }) => {
                let message = timing_message(stamp, received_ns, realtime_ns());
                send_frame(sink, Frame::text(message)).await
            }
            None => true,
        }
    }
}

/// Returns the close frame for a topic whose subscriber has ended.
fn subscriber_ended() -> Frame {
    Frame::close(CloseCode::Away, b"subscriber ended")
}

/// Decides when a connection's skipped point clouds are logged.
struct SkipLog {
    logged: u64,
    logged_at: Instant,
    /// Last time at which every skipped cloud had been logged.
    clear_at: Instant,
}

/// Point clouds that a connection skipped since the last log message.
#[derive(Debug, PartialEq)]
struct Skips {
    count: u64,
    /// Length of time in which they were skipped.
    period: Duration,
    /// Clouds skipped since the connection opened.
    total: u64,
}

impl SkipLog {
    fn new(now: Instant) -> Self {
        Self {
            logged: 0,
            logged_at: now,
            clear_at: now,
        }
    }

    /// Returns the clouds to log at `now`, when `skipped` clouds have been
    /// skipped in all, and counts them as logged. Returns `None` if there are
    /// none or [`SKIP_LOG_INTERVAL`] has not passed.
    fn due(&mut self, skipped: u64, now: Instant) -> Option<Skips> {
        if skipped == self.logged {
            self.clear_at = now;
            return None;
        }
        if now.duration_since(self.logged_at) < SKIP_LOG_INTERVAL {
            return None;
        }
        self.rest(skipped, now)
    }

    /// Does the same as [`due`](Self::due) whatever time has passed.
    fn rest(&mut self, skipped: u64, now: Instant) -> Option<Skips> {
        if skipped == self.logged {
            return None;
        }
        let skips = Skips {
            count: skipped - self.logged,
            period: now.duration_since(self.clear_at),
            total: skipped,
        };
        *self = Self {
            logged: skipped,
            logged_at: now,
            clear_at: now,
        };
        Some(skips)
    }
}

/// Returns the log message about the clouds that the connection `name` skipped.
fn skip_message(name: &str, skips: &Skips) -> String {
    format!(
        "WebSocket {name} skipped {} point clouds in {:.3} s, {} since it opened",
        skips.count,
        skips.period.as_secs_f64(),
        skips.total
    )
}

/// Forwards the messages of `viewer` to a client until the client leaves, a
/// write fails or the topic's subscriber ends. The client then has
/// [`SEND_TIMEOUT`] to take what is queued or waiting and the close frame.
///
/// If the viewer reports timing, point clouds are followed by timing messages
/// and pings in `stream` are answered. If it gets packed point clouds, no cloud
/// is sent while [`MAX_UNCONFIRMED`] of them wait for a confirmation in
/// `stream`. Returns how many point clouds were replaced before they were sent
/// or were still waiting at the end. `name` stands for
/// the connection in log messages.
async fn serve_viewer<S, C>(mut viewer: Viewer, name: &str, sink: &mut S, stream: &mut C) -> u64
where
    S: Sink<Frame> + Unpin,
    C: Stream<Item = Frame> + Unpin,
{
    let mut skip_log = SkipLog::new(Instant::now());
    let deadline = viewer.scans.closing_deadline();
    let in_time = tokio::select! {
        () = forward(&mut viewer, name, sink, stream, &mut skip_log) => true,
        () = deadline => false,
    };
    if !in_time {
        info!("WebSocket {name} did not take its last messages in time");
        let _ = sink.send(subscriber_ended()).now_or_never();
    }

    let skipped = viewer.scans.finish();
    if let Some(skips) = skip_log.rest(skipped, Instant::now()) {
        warn!("{}", skip_message(name, &skips));
    }
    skipped
}

/// Does the work of [`serve_viewer`] without the limit on the time to close.
/// Once the subscriber has ended and the queue is empty, it writes the waiting
/// clouds as the client confirms earlier ones, and then a close frame. When
/// websrv shuts down, it doesn't wait for confirmations.
async fn forward<S, C>(
    viewer: &mut Viewer,
    name: &str,
    sink: &mut S,
    stream: &mut C,
    skip_log: &mut SkipLog,
) where
    S: Sink<Frame> + Unpin,
    C: Stream<Item = Frame> + Unpin,
{
    let mut writer = ScanWriter::new(viewer);
    let reads_text = writer.timing || viewer.packed.is_some();
    let mut pong_limit = PongLimit::default();
    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);

    let mut ended = false;
    loop {
        if ended && (writer.is_ready() || !viewer.scans.is_waiting()) {
            let Some(scan) = viewer.scans.take() else {
                send_frame(sink, subscriber_ended()).await;
                break;
            };
            if !writer.send(sink, scan, name).await {
                break;
            }
            continue;
        }
        tokio::select! {
            message = viewer.queue.recv(), if !ended => {
                match message {
                    Ok(Message::Plain(data)) => {
                        if !send_frame(sink, Frame::binary(data)).await { break; }
                    }
                    Ok(Message::Scan(scan)) => {
                        if !writer.send(sink, scan, name).await { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("WebSocket {name} lagged by {n} messages, resuming with the oldest still queued");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        warn!("Zenoh subscriber ended, closing WebSocket");
                        ended = true;
                    }
                }
            }
            () = viewer.shutdown.cancelled(), if ended => {
                send_frame(sink, subscriber_ended()).await;
                break;
            }
            scan = viewer.scans.next(), if writer.is_ready() => {
                if let Some(skips) = skip_log.due(viewer.scans.skipped, Instant::now()) {
                    warn!("{}", skip_message(name, &skips));
                }
                if !writer.send(sink, scan, name).await { break; }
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
                    Some(frame) if reads_text && frame.opcode() == OpCode::Text => {
                        match client_message(frame.payload()) {
                            Some(ClientMessage::Ack(stamp)) => writer.confirm(stamp),
                            Some(ClientMessage::Ping(ping)) if writer.timing => {
                                let now = Instant::now();
                                if pong_limit.allows(now) {
                                    pong_limit.record(now);
                                    let pong = pong_message(&ping, realtime_ns());
                                    if !send_frame(sink, Frame::text(pong)).await { break; }
                                }
                            }
                            _ => {}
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
/// message is answered with a `pong` that carries the device's time. Text
/// over 256 bytes is ignored, and so are pings beyond four a second.
///
/// With `?format=packed`, each point cloud is sent in its packed form, see
/// [`packed_cloud`], and the client confirms it with an `ack` text message that
/// holds its stamp. The body is compressed unless the client asks for
/// `compress=false`. While two clouds are unconfirmed, no other is sent, and the
/// newest waits. A cloud that can't be packed is sent as published and needs no
/// confirmation. The parameter is ignored for a topic with a wildcard.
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
    let packed = params.packed && !has_wildcard(&topic);
    let use_compression = params.compress && !packed && !is_incompressible_topic(&topic);
    let options = if use_compression {
        Options::default().with_compression_level(yawc::CompressionLevel::fast())
    } else {
        Options::default().without_compression()
    };
    let body = match (packed, params.compress) {
        (false, _) => None,
        (true, false) => Some(PackedBody::Plain),
        (true, true) => Some(PackedBody::Compressed(ctx.packed_compression_level())),
    };

    info!(
        "WebSocket {topic}{} — compression {}",
        match body {
            Some(PackedBody::Compressed(_)) => " as compressed packed point clouds",
            Some(PackedBody::Plain) => " as packed point clouds",
            None => "",
        },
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

    let shutdown = ctx.shutdown_token();
    let (mut viewer, membership) = ctx.topic_relays().join(
        &topic,
        ctx.zenoh_session(),
        shutdown.clone(),
        ctx.bridge_observer(&topic),
        params.timing,
    );
    viewer.packed = body;
    viewer.shutdown = shutdown.unwrap_or_default();

    tokio::spawn(async move {
        let name = format!("{} on {topic}", membership.number);
        let ws = match ws_future.await {
            Ok(ws) => ws,
            Err(e) => {
                error!("WebSocket upgrade failed: {e}");
                return;
            }
        };
        let (mut sink, mut stream) = ws.split();
        serve_viewer(viewer, &name, &mut sink, &mut stream).await;
        drop(membership);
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
    use crate::topics::{LivenessConfig, TopicLiveness};
    use futures::channel::mpsc;
    use futures::future::BoxFuture;
    use std::cell::Cell;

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

    const KEY: &str = "lidar/points";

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

    /// A cloud that can be packed, with `sec` as its stamp.
    fn packable_cloud(sec: i32) -> Bytes {
        let mut data = FUSION_LIDAR.to_vec();
        data[4..8].copy_from_slice(&sec.to_le_bytes());
        data[8..12].copy_from_slice(&5u32.to_le_bytes());
        data.into()
    }

    /// A client whose connection takes one frame at a time, when it is read.
    struct Client {
        frames: mpsc::Receiver<Frame>,
        /// Ends the connection when dropped.
        to_server: mpsc::UnboundedSender<Frame>,
    }

    impl Client {
        /// Returns the next frame if one has been written.
        fn read(&mut self) -> Option<Frame> {
            self.frames.next().now_or_never().flatten()
        }
    }

    /// Returns a client and the future that serves it as a viewer of `relay`.
    fn connect(relay: &Relay, timing: bool) -> (Client, BoxFuture<'static, u64>) {
        let viewer = relay.viewer(timing);
        let (mut sink, frames) = mpsc::channel(0);
        let (to_server, mut stream) = mpsc::unbounded();
        let serving = async move { serve_viewer(viewer, "test", &mut sink, &mut stream).await };
        let client = Client { frames, to_server };
        (client, serving.boxed())
    }

    /// Runs `serving` until it waits.
    async fn run(serving: &mut BoxFuture<'static, u64>) {
        assert!(futures::poll!(serving).is_pending());
    }

    /// Reads and serves until nothing more is written.
    async fn read_all(client: &mut Client, serving: &mut BoxFuture<'static, u64>) -> Vec<Frame> {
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
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, false);
        relay.send_scan(KEY, cloud(1), Some(0));
        run(&mut serving).await;
        for sec in 2..=9 {
            relay.send_scan(KEY, cloud(sec), Some(0));
            run(&mut serving).await;
        }
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), [cloud(1), cloud(9)]);

        relay.send_scan(KEY, cloud(10), Some(0));
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), [cloud(10)]);
    }

    #[tokio::test]
    async fn a_skipped_scan_gets_no_timing() {
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, true);
        relay.send_scan(KEY, cloud(1), Some(11));
        run(&mut serving).await;
        relay.send_scan(KEY, cloud(2), Some(12));
        relay.send_scan(KEY, cloud(3), Some(13));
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
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, true);
        relay.send_scan(KEY, Bytes::from_static(b"old"), Some(0));
        relay.send_scan(KEY, Bytes::from_static(b"new"), Some(0));
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), ["new"]);
    }

    #[tokio::test]
    async fn a_stalled_viewer_does_not_delay_another() {
        let relay = Relay::new(|| 0);
        let (mut stalled, mut stalled_serving) = connect(&relay, false);
        let (mut reading, mut reading_serving) = connect(&relay, false);
        for sec in 1..=5 {
            relay.send_scan(KEY, cloud(sec), Some(0));
            run(&mut stalled_serving).await;
            let frames = read_all(&mut reading, &mut reading_serving).await;
            assert_eq!(payloads(&frames), [cloud(sec)]);
        }
        let frames = read_all(&mut stalled, &mut stalled_serving).await;
        assert_eq!(payloads(&frames), [cloud(1), cloud(5)]);
    }

    #[tokio::test]
    async fn viewers_share_the_payload() {
        let relay = Relay::new(|| 0);
        let (mut a, mut a_serving) = connect(&relay, false);
        let (mut b, mut b_serving) = connect(&relay, false);
        let scan = cloud(1);
        let video = Bytes::from_static(b"frame");
        relay.send_scan(KEY, scan.clone(), Some(0));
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
        let relay = Relay::new(|| 0);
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
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, false);
        relay.send_scan(KEY, cloud(1), Some(0));
        run(&mut serving).await;
        relay.send_scan(KEY, cloud(2), Some(0));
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

    #[tokio::test(start_paused = true)]
    async fn a_slow_client_has_one_send_timeout_after_the_subscriber_ended() {
        let relay = Relay::new(|| 0);
        let (mut client, serving) = connect(&relay, false);
        for sec in 1..=MAX_SCAN_KEYS as i32 {
            relay.send_scan(&format!("cloud/{sec}"), cloud(sec), Some(0));
            relay.send(Bytes::from_static(b"queued"));
        }
        drop(relay);
        let start = tokio::time::Instant::now();
        let reading = async {
            loop {
                tokio::time::sleep(SEND_TIMEOUT * 2 / 5).await;
                client.read();
            }
        };
        tokio::select! {
            _ = serving => {}
            () = reading => {}
        }
        assert_eq!(start.elapsed(), SEND_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_packed_scan_is_sent_when_it_is_confirmed_in_time() {
        for confirms in [true, false] {
            let relay = Relay::new(|| 0);
            let mut viewer = relay.viewer(false);
            viewer.packed = Some(PackedBody::Plain);
            let (mut sink, mut frames) = mpsc::channel(8);
            let (to_server, mut stream) = mpsc::unbounded();
            let serving =
                tokio::spawn(
                    async move { serve_viewer(viewer, "test", &mut sink, &mut stream).await },
                );
            for sec in 1..=3 {
                relay.send_scan(KEY, packable_cloud(sec), Some(0));
                if sec < 3 {
                    assert_eq!(frames.next().await.unwrap().opcode(), OpCode::Binary);
                }
            }
            let start = tokio::time::Instant::now();
            drop(relay);
            tokio::time::sleep(SEND_TIMEOUT / 2).await;
            if confirms {
                let ack = r#"{"ack":{"sec":1,"nanosec":5}}"#;
                to_server.unbounded_send(Frame::text(ack)).unwrap();
                let scan = frames.next().await.unwrap();
                assert_eq!(packed_cloud::stamp(scan.payload()).unwrap().sec, 3);
                assert_eq!(frames.next().await.unwrap().opcode(), OpCode::Close);
                assert_eq!(serving.await.unwrap(), 0);
            } else {
                assert_eq!(frames.next().await.unwrap().opcode(), OpCode::Close);
                assert_eq!(serving.await.unwrap(), 1);
                assert_eq!(start.elapsed(), SEND_TIMEOUT);
            }
        }
    }

    thread_local! {
        static CLOCK_READS: Cell<u64> = const { Cell::new(0) };
    }

    /// Returns how many times it has been called on this thread.
    fn counting_clock() -> u64 {
        CLOCK_READS.set(CLOCK_READS.get() + 1);
        CLOCK_READS.get()
    }

    #[test]
    fn the_clock_is_read_once_for_a_scan_and_only_for_viewers_with_timing() {
        let relay = Relay::new(counting_clock);
        let schema = Encoding::APPLICATION_CDR.with_schema(POINT_CLOUD_SCHEMA);
        let forward = |sec| relay.forward(KEY, &schema, &ZBytes::from(cloud(sec).to_vec()));

        let mut untimed = relay.viewer(false);
        forward(1);
        assert_eq!(CLOCK_READS.get(), 0);
        assert!(untimed.scans.take().unwrap().receipt.is_none());

        let mut timed = [relay.viewer(true), relay.viewer(true)];
        forward(2);
        assert_eq!(CLOCK_READS.get(), 1);
        for viewer in &mut timed {
            let receipt = viewer.scans.take().unwrap().receipt.unwrap();
            assert_eq!((receipt.stamp.sec, receipt.received_ns), (2, 1));
        }
        relay.forward(KEY, &Encoding::default(), &ZBytes::from(b"other"));
        assert_eq!(CLOCK_READS.get(), 1);

        drop(timed);
        forward(3);
        assert_eq!(CLOCK_READS.get(), 1);
    }

    #[test]
    fn a_scan_on_its_way_when_a_viewer_with_timing_joins_has_a_receipt() {
        let relay = Relay::new(counting_clock);
        let received_ns = relay.time_if_wanted();
        assert!(received_ns.is_none());
        let mut viewer = relay.viewer(true);
        relay.send_scan(KEY, cloud(1), received_ns);
        assert!(viewer.scans.take().unwrap().receipt.is_some());
        assert_eq!(CLOCK_READS.get(), 1);
    }

    #[tokio::test]
    async fn text_that_is_not_a_ping_does_not_count_against_the_ping_limit() {
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, true);
        let send = |text: String| client.to_server.unbounded_send(Frame::text(text)).unwrap();
        for i in 0..3 * MAX_PONGS {
            send(format!(r#"{{"other":{i}}}"#));
        }
        for i in 0..=MAX_PONGS {
            send(format!(r#"{{"ping":{i}}}"#));
        }
        let frames = read_all(&mut client, &mut serving).await;
        let pongs: Vec<_> = frames
            .iter()
            .map(|frame| serde_json::from_slice::<serde_json::Value>(frame.payload()).unwrap())
            .map(|message| message["pong"].as_u64().unwrap())
            .collect();
        assert_eq!(pongs, (0..MAX_PONGS as u64).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn only_the_viewer_with_timing_gets_timing() {
        let relay = Relay::new(|| 0);
        let (mut timed, mut timed_serving) = connect(&relay, true);
        let (mut untimed, mut untimed_serving) = connect(&relay, false);
        for sec in 1..=3 {
            relay.send_scan(KEY, cloud(sec), Some(0));
            let frames = read_all(&mut untimed, &mut untimed_serving).await;
            assert_eq!(payloads(&frames), [cloud(sec)]);
            let frames = read_all(&mut timed, &mut timed_serving).await;
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].payload(), &cloud(sec));
            assert_eq!(frames[1].opcode(), OpCode::Text);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn scans_that_arrive_during_the_last_write_are_counted() {
        let relay = Relay::new(|| 0);
        let (_client, mut serving) = connect(&relay, false);
        relay.send_scan(KEY, cloud(1), Some(0));
        run(&mut serving).await;
        for sec in 2..=50 {
            relay.send_scan(KEY, cloud(sec), Some(0));
        }
        let start = tokio::time::Instant::now();
        assert_eq!(serving.await, 49);
        assert!(start.elapsed() >= SEND_TIMEOUT);
    }

    #[tokio::test]
    async fn a_scan_does_not_replace_one_of_another_key() {
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, false);
        relay.send_scan("lidar/points", cloud(1), Some(0));
        run(&mut serving).await;
        relay.send_scan("lidar/clusters", cloud(100), Some(0));
        relay.send_scan("lidar/points", cloud(2), Some(0));
        relay.send_scan("lidar/points", cloud(3), Some(0));
        let frames = read_all(&mut client, &mut serving).await;
        assert_eq!(payloads(&frames), [cloud(1), cloud(100), cloud(3)]);
        drop(client);
        assert_eq!(serving.await, 1);
    }

    #[test]
    fn keys_with_waiting_scans_take_turns() {
        let relay = Relay::new(|| 0);
        let mut viewer = relay.viewer(false);
        let mut taken = Vec::new();
        for sec in 0..6 {
            relay.send_scan("a", cloud(sec), Some(0));
            relay.send_scan("b", cloud(100 + sec), Some(0));
            taken.push(viewer.scans.take().unwrap().data);
        }
        let expected = [0, 101, 2, 103, 4, 105].map(cloud);
        assert_eq!(taken, expected);
    }

    #[test]
    fn replaced_scans_of_every_key_are_counted_when_one_is_taken() {
        let relay = Relay::new(|| 0);
        let mut viewer = relay.viewer(false);
        relay.send_scan("a", cloud(1), Some(0));
        for sec in 101..=104 {
            relay.send_scan("b", cloud(sec), Some(0));
        }
        assert_eq!(viewer.scans.take().unwrap().data, cloud(1));
        assert_eq!(viewer.scans.skipped, 3);
        relay.send_scan("b", cloud(105), Some(0));
        assert_eq!(viewer.scans.take().unwrap().data, cloud(105));
        assert_eq!(viewer.scans.skipped, 4);
        assert!(viewer.scans.take().is_none());
        assert_eq!(viewer.scans.finish(), 4);
    }

    #[tokio::test]
    async fn scans_of_keys_without_a_waiting_place_are_queued() {
        let relay = Relay::new(|| 0);
        let (mut client, mut serving) = connect(&relay, true);
        let last = MAX_SCAN_KEYS as i32 + 1;
        for sec in 1..=last {
            relay.send_scan(&format!("cloud/{sec}"), cloud(sec), Some(0));
        }
        relay.send_scan(&format!("cloud/{last}"), cloud(last + 1), Some(0));
        let frames = read_all(&mut client, &mut serving).await;
        assert!(frames
            .chunks(2)
            .all(|pair| pair[1].opcode() == OpCode::Text));
        let mut sent: Vec<_> = payloads(&frames).into_iter().step_by(2).collect();
        sent.sort();
        let mut expected: Vec<_> = (1..=last + 1).map(cloud).collect();
        expected.sort();
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_viewer_counts_the_scans_it_skipped() {
        let relay = Relay::new(|| 0);
        relay.send_scan(KEY, cloud(1), Some(0));
        let mut viewer = relay.viewer(false);
        assert!(viewer.scans.take().is_none());
        for sec in 2..=5 {
            relay.send_scan(KEY, cloud(sec), Some(0));
        }
        assert_eq!(viewer.scans.take().unwrap().data, cloud(5));
        assert_eq!(viewer.scans.skipped, 3);
        relay.send_scan(KEY, cloud(6), Some(0));
        assert_eq!(viewer.scans.take().unwrap().data, cloud(6));
        assert_eq!(viewer.scans.skipped, 3);
        assert!(viewer.scans.take().is_none());
        relay.send_scan(KEY, cloud(7), Some(0));
        relay.send_scan(KEY, cloud(8), Some(0));
        assert_eq!(viewer.scans.finish(), 5);
    }

    #[test]
    fn skipped_scans_are_logged_at_intervals() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let skips = |count, seconds, total| {
            Some(Skips {
                count,
                period: Duration::from_secs(seconds),
                total,
            })
        };
        let mut log = SkipLog::new(start);
        assert_eq!(log.due(0, at(2)), None);
        assert_eq!(log.due(3, at(5)), None);
        assert_eq!(log.due(5, at(10)), skips(5, 8, 5));
        assert_eq!(log.due(7, at(15)), None);
        assert_eq!(log.due(9, at(20)), skips(4, 10, 9));
        assert_eq!(log.due(9, at(60)), None);
        assert_eq!(log.due(10, at(61)), skips(1, 1, 10));
        assert_eq!(log.rest(12, at(64)), skips(2, 3, 12));
        assert_eq!(log.rest(12, at(65)), None);
    }

    #[test]
    fn the_message_about_skipped_scans_names_the_connection_and_the_period() {
        let skips = Skips {
            count: 97,
            period: Duration::from_millis(10_042),
            total: 312,
        };
        assert_eq!(
            skip_message("7 on fusion/lidar", &skips),
            "WebSocket 7 on fusion/lidar skipped 97 point clouds in 10.042 s, 312 since it opened"
        );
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

    fn plain(message: Message) -> Bytes {
        match message {
            Message::Plain(data) => data,
            Message::Scan(_) => panic!("expected a message that is not a point cloud"),
        }
    }

    /// Publishes on `topic` until `viewer` receives a sample.
    async fn receive(session: &zenoh::Session, topic: &str, viewer: &mut Viewer) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                session.put(topic, b"sample".as_slice()).await.unwrap();
                tokio::select! {
                    message = viewer.queue.recv() => {
                        assert_eq!(plain(message.unwrap()), "sample");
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
        let (mut first, first_membership) = relays.join("test/shared", &session, None, None, false);
        let (mut second, second_membership) =
            relays.join("test/shared", &session, None, None, false);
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
    async fn a_sample_is_observed_once_for_all_viewers() {
        const TOPIC: &str = "test/observed";
        const SAMPLES: u8 = 20;
        let session = local_session().await;
        let relays = Arc::new(TopicRelays::new());
        let liveness = TopicLiveness::new(&[TOPIC], LivenessConfig::default());
        let sightings = liveness.bridge(TOPIC).unwrap();
        let (mut first, _first) = relays.join(TOPIC, &session, None, liveness.bridge(TOPIC), false);
        let (mut second, _second) =
            relays.join(TOPIC, &session, None, liveness.bridge(TOPIC), false);
        wait_until("the subscriber", || relays.active_subscribers() == 1).await;
        for i in 0..SAMPLES {
            session.put(TOPIC, vec![i]).await.unwrap();
        }
        for viewer in [&mut first, &mut second] {
            for i in 0..SAMPLES {
                let message = tokio::time::timeout(Duration::from_secs(10), viewer.queue.recv())
                    .await
                    .expect("the viewer received nothing");
                assert_eq!(plain(message.unwrap()), vec![i]);
            }
        }
        assert_eq!(sightings.count(), usize::from(SAMPLES));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wildcard_keeps_the_newest_scan_of_each_topic() {
        let session = local_session().await;
        let relays = Arc::new(TopicRelays::new());
        let (mut viewer, _membership) = relays.join("lidar/*", &session, None, None, false);
        wait_until("the subscriber", || relays.active_subscribers() == 1).await;
        for (key, sec) in [("clusters", 100), ("points", 1), ("points", 2)] {
            session
                .put(format!("lidar/{key}"), cloud(sec).to_vec())
                .encoding(Encoding::APPLICATION_CDR.with_schema(POINT_CLOUD_SCHEMA))
                .await
                .unwrap();
        }
        session.put("lidar/end", b"end".as_slice()).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(10), viewer.queue.recv()).await;
        assert_eq!(plain(end.unwrap().unwrap()), "end");
        assert_eq!(viewer.scans.take().unwrap().data, cloud(100));
        assert_eq!(viewer.scans.take().unwrap().data, cloud(2));
        assert_eq!(viewer.scans.finish(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_that_joins_as_the_last_one_leaves_gets_data() {
        let session = local_session().await;
        let relays = Arc::new(TopicRelays::new());
        let (mut viewer, mut membership) =
            relays.join("test/handover", &session, None, None, false);
        for _ in 0..20 {
            receive(&session, "test/handover", &mut viewer).await;
            drop(membership);
            (viewer, membership) = relays.join("test/handover", &session, None, None, false);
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
            relays.join("test/ended", &session, Some(shutdown.clone()), None, false);
        receive(&session, "test/ended", &mut old).await;
        shutdown.cancel();
        while !matches!(
            old.queue.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ) {}

        let (mut new, new_membership) = relays.join("test/ended", &session, None, None, false);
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
                            relays.join("test/race", &session, None, None, false);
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

    #[test]
    fn only_a_well_formed_ack_confirms_a_scan() {
        let ack = |text: &str| match client_message(text.as_bytes()) {
            Some(ClientMessage::Ack(stamp)) => Some((stamp.sec, stamp.nanosec)),
            _ => None,
        };
        assert_eq!(ack(r#"{"ack":{"sec":-3,"nanosec":7}}"#), Some((-3, 7)));
        assert_eq!(
            ack(r#" { "ack" : { "nanosec" : 7, "sec" : 3 } } "#),
            Some((3, 7))
        );
        for text in [
            r#"{"ack":{"sec":3}}"#,
            r#"{"ack":{"sec":3,"nanosec":-7}}"#,
            r#"{"ack":{"sec":3.5,"nanosec":7}}"#,
            r#"{"ack":{"sec":"3","nanosec":7}}"#,
            r#"{"ack":3}"#,
            r#"{"ack":{"sec":3,"nanosec":7},"ping":1}"#,
            r#"[{"ack":{"sec":3,"nanosec":7}}]"#,
            r#"{"ack":{"sec":3,"nanosec":7}"#,
            "",
        ] {
            assert_eq!(ack(text), None, "{text}");
        }
        let padded = |length| format!("{:length$}", r#"{"ack":{"sec":3,"nanosec":7}}"#);
        assert_eq!(ack(&padded(MAX_CLIENT_TEXT)), Some((3, 7)));
        assert_eq!(ack(&padded(MAX_CLIENT_TEXT + 1)), None);
    }

    #[test]
    fn an_ack_confirms_its_scan_and_the_ones_before() {
        let at = |sec| Time { sec, nanosec: 5 };
        let mut unconfirmed = Unconfirmed::default();
        unconfirmed.record(at(1));
        assert!(unconfirmed.has_room());
        unconfirmed.record(at(2));
        assert!(!unconfirmed.has_room());
        unconfirmed.confirm(at(3));
        assert!(!unconfirmed.has_room());
        unconfirmed.confirm(at(1));
        assert_eq!(unconfirmed.0, [at(2)]);
        unconfirmed.confirm(at(1));
        assert_eq!(unconfirmed.0, [at(2)]);
        unconfirmed.record(at(3));
        unconfirmed.confirm(at(3));
        assert!(unconfirmed.0.is_empty());
    }

    #[test]
    fn scans_with_equal_stamps_are_confirmed_one_at_a_time() {
        let stamp = Time { sec: 1, nanosec: 5 };
        let mut unconfirmed = Unconfirmed::default();
        unconfirmed.record(stamp);
        unconfirmed.record(stamp);
        unconfirmed.confirm(stamp);
        assert_eq!(unconfirmed.0.len(), 1);
    }

    const FUSION_LIDAR: &[u8] = include_bytes!("../tests/fixtures/packed/fusion-lidar.cdr");
    const FUSION_LIDAR_PACKED: &[u8] =
        include_bytes!("../tests/fixtures/packed/fusion-lidar.packed");

    #[tokio::test]
    async fn a_scan_is_packed_and_compressed_once_for_every_viewer() {
        let relay = Relay::new(|| 0);
        let mut viewers = [(); 4].map(|_| relay.viewer(false));
        relay.send_scan(KEY, Bytes::from_static(FUSION_LIDAR), None);
        let scans = viewers.each_mut().map(|v| v.scans.take().unwrap());
        assert!(scans.iter().all(|scan| !scan.packed.initialized()));

        let (plain, compressed) = (PackedBody::Plain, PackedBody::Compressed(1));
        let packed = tokio::join!(
            scans[0].packed(compressed),
            scans[1].packed(plain),
            scans[2].packed(compressed),
            scans[3].packed(plain),
        );
        let [a, b, c, d] = [packed.0, packed.1, packed.2, packed.3].map(Option::unwrap);
        assert_eq!(scans[0].compressions.load(Ordering::Relaxed), 1);
        assert_eq!(a.as_ptr(), c.as_ptr());
        assert_eq!(b.as_ptr(), d.as_ptr());
        assert_eq!(b, FUSION_LIDAR_PACKED);
        assert_eq!(a, packed_cloud::compress(FUSION_LIDAR_PACKED, 1).unwrap());
    }

    #[test]
    fn packing_and_compressing_leave_the_runtime_threads_free() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let scan = Scan::new(Bytes::from_static(FUSION_LIDAR), None);
            for body in [PackedBody::Plain, PackedBody::Compressed(1)] {
                let (release, released) = std::sync::mpsc::channel::<()>();
                let occupied = tokio::task::spawn_blocking(move || released.recv());
                let mut packing = std::pin::pin!(scan.packed(body));
                let wait = Duration::from_millis(50);
                assert!(tokio::time::timeout(wait, &mut packing).await.is_err());
                release.send(()).unwrap();
                occupied.await.unwrap().unwrap();
                assert!(packing.await.is_some());
            }
        });
    }

    #[tokio::test]
    async fn a_scan_that_cannot_be_packed_has_no_packed_form() {
        let scan = Scan::new(Bytes::from_static(b"cloud"), None);
        assert!(scan.packed(PackedBody::Compressed(1)).await.is_none());
        assert!(scan.packed(PackedBody::Plain).await.is_none());
    }
}
