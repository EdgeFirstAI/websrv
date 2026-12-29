// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared by the tests of routes that publish on Zenoh: a server session with
//! a unique namespace, an observer session without one that receives what the
//! server session publishes, and an HTTP listener for the routes.

use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use zenoh::handlers::FifoChannelHandler;
use zenoh::pubsub::Subscriber;
use zenoh::sample::Sample;

pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
pub const QUIET_PERIOD: Duration = Duration::from_millis(300);

/// Samples the observer session receives on one wire key.
pub type Samples = Subscriber<FifoChannelHandler<Sample>>;

/// A server session and the observer session connected to it.
pub struct Wire {
    /// Session the routes publish through.
    pub server_session: zenoh::Session,
    /// Namespace of the server session: the first part of every wire key.
    pub namespace: String,
    _observer_session: zenoh::Session,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("Failed to bind")
        .local_addr()
        .unwrap()
        .port()
}

fn local_config() -> zenoh::Config {
    let mut config = zenoh::Config::default();
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .unwrap();
    config
}

/// Opens a session without a namespace that listens on a free loopback port,
/// and returns it with its endpoint.
async fn open_observer() -> (zenoh::Session, String) {
    let mut last_error = None;
    for _ in 0..5 {
        let endpoint = format!("tcp/127.0.0.1:{}", free_port());
        let mut config = local_config();
        config
            .insert_json5("listen/endpoints", &format!(r#"["{endpoint}"]"#))
            .unwrap();
        match zenoh::open(config).await {
            Ok(session) => return (session, endpoint),
            Err(e) => last_error = Some(e),
        }
    }
    panic!("Failed to open the observer session: {last_error:?}");
}

/// Opens a server session with a unique namespace and an observer session
/// without a namespace. Returns them with one subscriber of the observer per
/// application key in `keys`, in that order, each receiving what the server
/// session publishes on its key before this returns.
pub async fn open_wire(keys: &[&str]) -> (Wire, Vec<Samples>) {
    let namespace = format!("test-{}", uuid::Uuid::new_v4().simple());
    let (observer_session, endpoint) = open_observer().await;

    let mut server_config = local_config();
    server_config
        .insert_json5("namespace", &format!(r#""{namespace}""#))
        .unwrap();
    server_config
        .insert_json5("connect/endpoints", &format!(r#"["{endpoint}"]"#))
        .unwrap();
    let server_session = zenoh::open(server_config)
        .await
        .expect("Failed to open the server session");

    let mut subscribers = Vec::with_capacity(keys.len());
    for key in keys {
        subscribers.push(
            observer_session
                .declare_subscriber(format!("{namespace}/{key}"))
                .await
                .expect("Failed to declare a subscriber"),
        );
    }
    let probe = observer_session
        .declare_subscriber(format!("{namespace}/probe"))
        .await
        .expect("Failed to declare the probe subscriber");
    let deadline = tokio::time::Instant::now() + RECEIVE_TIMEOUT;
    loop {
        server_session.put("probe", b"x".as_slice()).await.unwrap();
        if tokio::time::timeout(Duration::from_millis(50), probe.recv_async())
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the observer session never received from the server session"
        );
    }

    let wire = Wire {
        server_session,
        namespace,
        _observer_session: observer_session,
    };
    (wire, subscribers)
}

/// Serves `app` on a free loopback port and returns its base URL, without a
/// trailing slash.
pub async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Returns the next sample of `samples`, and panics if none arrives within
/// [`RECEIVE_TIMEOUT`].
pub async fn next_sample(samples: &Samples) -> Sample {
    tokio::time::timeout(RECEIVE_TIMEOUT, samples.recv_async())
        .await
        .expect("Timed out waiting for a sample")
        .expect("Subscriber closed")
}

/// Panics if `samples` receives a sample within [`QUIET_PERIOD`].
pub async fn assert_nothing_published(samples: &Samples) {
    let sample = tokio::time::timeout(QUIET_PERIOD, samples.recv_async()).await;
    assert!(sample.is_err(), "unexpected sample: {sample:?}");
}
