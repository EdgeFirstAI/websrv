// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for `POST` and `DELETE /api/navigation/goal`: the server
//! publishes through a namespaced Zenoh session and a second session without a
//! namespace observes the samples on the wire key.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::routing::post;
use axum::Router;
use edgefirst_schemas::geometry_msgs::PoseStamped;
use edgefirst_websrv::navigation::{
    clear_goal_handler, set_goal_handler, GoalPublisher, GoalResponse, NavigationContext, GOAL_KEY,
    MAX_FRAME_ID_LEN,
};
use tokio::net::TcpListener;
use zenoh::handlers::FifoChannelHandler;
use zenoh::pubsub::Subscriber;
use zenoh::sample::Sample;

const GOAL_PATH: &str = "/api/navigation/goal";
const ENCODING: &str = "application/cdr;geometry_msgs/msg/PoseStamped";
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIET_PERIOD: Duration = Duration::from_millis(300);

struct TestContext {
    goals: GoalPublisher,
}

impl NavigationContext for TestContext {
    fn goal_publisher(&self) -> &GoalPublisher {
        &self.goals
    }
}

struct Server {
    url: String,
    goals: Subscriber<FifoChannelHandler<Sample>>,
    wire_key: String,
    server_session: zenoh::Session,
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

/// Starts the goal routes on a session with a unique namespace, and an
/// observer session without a namespace that is subscribed to the goal's
/// wire key before this returns.
async fn start_server() -> Server {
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

    let wire_key = format!("{namespace}/{GOAL_KEY}");
    let goals = observer_session
        .declare_subscriber(&wire_key)
        .await
        .expect("Failed to declare the goal subscriber");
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

    let ctx = Arc::new(TestContext {
        goals: GoalPublisher::new(server_session.clone()),
    });
    let app = Router::new()
        .route(
            GOAL_PATH,
            post(set_goal_handler::<TestContext>).delete(clear_goal_handler::<TestContext>),
        )
        .with_state(ctx);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    Server {
        url: format!("http://{addr}{GOAL_PATH}"),
        goals,
        wire_key,
        server_session,
        _observer_session: observer_session,
    }
}

fn unix_seconds() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

async fn next_goal(server: &Server) -> Sample {
    tokio::time::timeout(RECEIVE_TIMEOUT, server.goals.recv_async())
        .await
        .expect("Timed out waiting for a goal sample")
        .expect("Goal subscriber closed")
}

async fn assert_nothing_published(server: &Server) {
    let sample = tokio::time::timeout(QUIET_PERIOD, server.goals.recv_async()).await;
    assert!(sample.is_err(), "unexpected goal sample: {sample:?}");
}

fn decode(sample: &Sample) -> PoseStamped<Vec<u8>> {
    PoseStamped::from_cdr(sample.payload().to_bytes().to_vec()).expect("payload must be CDR")
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{actual} is not {expected}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_publishes_the_goal_and_replies_with_the_published_pose() {
    let server = start_server().await;
    let yaw = std::f64::consts::FRAC_PI_2;
    let before = unix_seconds();

    let response = reqwest::Client::new()
        .post(&server.url)
        .json(
            &serde_json::json!({ "frame_id": "base_footprint", "x": 1.5, "y": -0.25, "yaw": yaw }),
        )
        .send()
        .await
        .expect("request failed");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"].to_str().unwrap(),
        "application/json"
    );
    let reply: GoalResponse = response.json().await.expect("invalid JSON");
    let after = unix_seconds();

    let sample = next_goal(&server).await;
    assert_eq!(sample.key_expr().as_str(), server.wire_key);
    assert_eq!(sample.encoding().to_string(), ENCODING);
    let published = decode(&sample);
    assert_eq!(published.frame_id(), "base_footprint");
    let stamp = published.stamp();
    assert!(
        (before..=after).contains(&i64::from(stamp.sec)),
        "stamp {stamp:?} is not between {before} and {after}"
    );
    assert!(stamp.nanosec < 1_000_000_000);
    let pose = published.pose();
    assert_eq!(
        (pose.position.x, pose.position.y, pose.position.z),
        (1.5, -0.25, 0.0)
    );
    assert_eq!((pose.orientation.x, pose.orientation.y), (0.0, 0.0));
    assert_close(pose.orientation.z, (yaw / 2.0).sin());
    assert_close(pose.orientation.w, (yaw / 2.0).cos());

    assert_eq!(reply.frame_id, "base_footprint");
    assert_eq!((reply.x, reply.y, reply.yaw), (1.5, -0.25, yaw));
    assert_eq!(
        (reply.stamp.sec, reply.stamp.nanosec),
        (stamp.sec, stamp.nanosec)
    );
    assert_nothing_published(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_publishes_a_pose_with_an_empty_frame_id() {
    let server = start_server().await;
    let before = unix_seconds();

    let response = reqwest::Client::new()
        .delete(&server.url)
        .send()
        .await
        .expect("request failed");
    assert_eq!(response.status(), 204);
    assert!(response.bytes().await.unwrap().is_empty());
    let after = unix_seconds();

    let sample = next_goal(&server).await;
    assert_eq!(sample.key_expr().as_str(), server.wire_key);
    assert_eq!(sample.encoding().to_string(), ENCODING);
    let published = decode(&sample);
    assert_eq!(published.frame_id(), "");
    let stamp = published.stamp();
    assert!(
        (before..=after).contains(&i64::from(stamp.sec)),
        "stamp {stamp:?} is not between {before} and {after}"
    );
    let pose = published.pose();
    assert_eq!(
        (pose.position.x, pose.position.y, pose.position.z),
        (0.0, 0.0, 0.0)
    );
    let o = pose.orientation;
    assert_eq!((o.x, o.y, o.z, o.w), (0.0, 0.0, 0.0, 1.0));
    assert_nothing_published(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_goals_are_rejected_and_publish_nothing() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    let long_frame = "f".repeat(MAX_FRAME_ID_LEN + 1);
    for body in [
        r#"{"frame_id":"","x":1,"y":2,"yaw":0}"#.to_string(),
        format!(r#"{{"frame_id":"{long_frame}","x":1,"y":2,"yaw":0}}"#),
        r#"{"frame_id":"base\u0000footprint","x":1,"y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":1000.5,"y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":1,"y":-1e9,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":1e999,"y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":1,"y":2,"yaw":1e999}"#.to_string(),
        r#"{"frame_id":"map","x":NaN,"y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":"1","y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":null,"y":2,"yaw":0}"#.to_string(),
        r#"{"frame_id":"map","x":1,"y":2}"#.to_string(),
        r#"{"frame_id":7,"x":1,"y":2,"yaw":0}"#.to_string(),
        r#"{"x":1,"y":2,"yaw":0}"#.to_string(),
        "[1,2,0]".to_string(),
        "not json".to_string(),
        String::new(),
    ] {
        let response = client
            .post(&server.url)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await
            .expect("request failed");
        assert_eq!(response.status(), 400, "body {body:?}");
        let error: serde_json::Value = response.json().await.expect("error body must be JSON");
        assert!(error["error"].is_string(), "body {body:?}: {error}");
    }

    let without_content_type = client
        .post(&server.url)
        .body(r#"{"frame_id":"map","x":1,"y":2,"yaw":0}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(without_content_type.status(), 400);
    let error: serde_json::Value = without_content_type.json().await.unwrap();
    assert!(error["error"].is_string(), "{error}");

    assert_nothing_published(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goal_replaces_a_cleared_goal_in_order() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    let goal = serde_json::json!({ "frame_id": "odom", "x": -3.0, "y": 4.0, "yaw": 0.0 });

    assert_eq!(
        client
            .post(&server.url)
            .json(&goal)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client.delete(&server.url).send().await.unwrap().status(),
        204
    );
    assert_eq!(
        client
            .post(&server.url)
            .json(&goal)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let frames: Vec<String> = [
        next_goal(&server).await,
        next_goal(&server).await,
        next_goal(&server).await,
    ]
    .iter()
    .map(|sample| decode(sample).frame_id().to_string())
    .collect();
    assert_eq!(frames, ["odom", "", "odom"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goal_is_published_after_the_session_has_reused_its_key_expression_ids() {
    let server = start_server().await;
    for _ in 0..=u32::from(u16::MAX) + 1 {
        let key = server
            .server_session
            .declare_keyexpr("sampled/topic")
            .await
            .expect("Failed to declare the key expression");
        server
            .server_session
            .undeclare(key)
            .await
            .expect("Failed to undeclare the key expression");
    }

    let response = reqwest::Client::new()
        .post(&server.url)
        .json(&serde_json::json!({ "frame_id": "base_footprint", "x": 2.0, "y": 0.5, "yaw": 0.0 }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(response.status(), 200);

    let sample = next_goal(&server).await;
    assert_eq!(sample.key_expr().as_str(), server.wire_key);
    assert_eq!(sample.encoding().to_string(), ENCODING);
    let published = decode(&sample);
    let pose = published.pose();
    assert_eq!((pose.position.x, pose.position.y), (2.0, 0.5));
}
