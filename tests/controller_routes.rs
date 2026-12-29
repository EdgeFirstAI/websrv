// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for `POST /api/navigation/mode` and `POST` and
//! `DELETE /api/navigation/stop`: the server publishes through a namespaced
//! Zenoh session and a second session without a namespace observes the
//! samples on the wire keys.

mod common;

use std::sync::Arc;

use axum::http::uri::Scheme;
use common::{Samples, Wire};
use edgefirst_websrv::controller::{
    routes, ControllerContext, ControllerPublisher, MODE_KEY, MODE_PATH, STOP_KEY, STOP_PATH,
};
use edgefirst_websrv::cross_site::guard;
use zenoh::sample::Sample;

const MODE_ENCODING: &str = "application/cdr;std_msgs/msg/UInt8";
const STOP_ENCODING: &str = "application/cdr;std_msgs/msg/Bool";

struct TestContext {
    controller: ControllerPublisher,
}

impl ControllerContext for TestContext {
    fn controller_publisher(&self) -> &ControllerPublisher {
        &self.controller
    }
}

struct Server {
    mode_url: String,
    stop_url: String,
    https_origin: String,
    modes: Samples,
    stops: Samples,
    wire: Wire,
}

/// Starts the mode and stop routes on a session with a unique namespace, and
/// an observer session without a namespace that is subscribed to both wire
/// keys before this returns.
async fn start_server() -> Server {
    let (wire, mut subscribers) = common::open_wire(&[MODE_KEY, STOP_KEY]).await;
    let ctx = Arc::new(TestContext {
        controller: ControllerPublisher::new(wire.server_session.clone()),
    });
    let app = guard(routes::<TestContext>().with_state(ctx), Scheme::HTTP);
    let base = common::serve(app).await;
    let stops = subscribers.remove(1);
    let modes = subscribers.remove(0);

    Server {
        mode_url: format!("{base}{MODE_PATH}"),
        stop_url: format!("{base}{STOP_PATH}"),
        https_origin: base.replacen("http://", "https://", 1),
        modes,
        stops,
        wire,
    }
}

fn payload(sample: &Sample) -> Vec<u8> {
    sample.payload().to_bytes().to_vec()
}

async fn assert_no_content(response: reqwest::Response) {
    assert_eq!(response.status(), 204);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_mode_publishes_the_mode_of_the_controller() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    for (name, code) in [("preview", 3_u8), ("drive", 2_u8)] {
        let response = client
            .post(&server.mode_url)
            .json(&serde_json::json!({ "mode": name }))
            .send()
            .await
            .expect("request failed");
        assert_no_content(response).await;

        let sample = common::next_sample(&server.modes).await;
        assert_eq!(
            sample.key_expr().as_str(),
            format!("{}/{MODE_KEY}", server.wire.namespace)
        );
        assert_eq!(sample.encoding().to_string(), MODE_ENCODING);
        assert_eq!(payload(&sample), [0x00, 0x01, 0x00, 0x00, code], "{name}");
    }
    common::assert_nothing_published(&server.modes).await;
    common::assert_nothing_published(&server.stops).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modes_other_than_preview_and_drive_are_rejected_and_publish_nothing() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    for body in [
        r#"{"mode":"watch"}"#,
        r#"{"mode":"Drive"}"#,
        r#"{"mode":""}"#,
        r#"{"mode":2}"#,
        r#"{"mode":null}"#,
        r#"{"mode":["drive"]}"#,
        r#"{"mode":{"drive":null}}"#,
        r#"{"mode":"drive","mode":"preview"}"#,
        r#"{"mode":"drive","force":true}"#,
        r#"["drive"]"#,
        "{}",
        r#""drive""#,
        "not json",
        "",
    ] {
        let response = client
            .post(&server.mode_url)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .expect("request failed");
        assert_eq!(response.status(), 400, "body {body:?}");
        let error: serde_json::Value = response.json().await.expect("error body must be JSON");
        assert!(error["error"].is_string(), "body {body:?}: {error}");
    }

    let without_content_type = client
        .post(&server.mode_url)
        .body(r#"{"mode":"drive"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(without_content_type.status(), 400);
    let error: serde_json::Value = without_content_type.json().await.unwrap();
    assert!(error["error"].is_string(), "{error}");

    common::assert_nothing_published(&server.modes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_stop_publishes_a_held_stop() {
    let server = start_server().await;
    let response = reqwest::Client::new()
        .post(&server.stop_url)
        .send()
        .await
        .expect("request failed");
    assert_no_content(response).await;

    let sample = common::next_sample(&server.stops).await;
    assert_eq!(
        sample.key_expr().as_str(),
        format!("{}/{STOP_KEY}", server.wire.namespace)
    );
    assert_eq!(sample.encoding().to_string(), STOP_ENCODING);
    assert_eq!(payload(&sample), [0x00, 0x01, 0x00, 0x00, 0x01]);
    common::assert_nothing_published(&server.stops).await;
    common::assert_nothing_published(&server.modes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_stop_holds_the_stop_whatever_its_body() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    for (content_type, body) in [
        ("application/json", r#"{"stop":false}"#),
        ("application/json", "not json"),
        ("text/plain", "false"),
    ] {
        let response = client
            .post(&server.stop_url)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .expect("request failed");
        assert_no_content(response).await;
        let sample = common::next_sample(&server.stops).await;
        assert_eq!(
            payload(&sample),
            [0x00, 0x01, 0x00, 0x00, 0x01],
            "body {body:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_stop_publishes_a_released_stop() {
    let server = start_server().await;
    let response = reqwest::Client::new()
        .delete(&server.stop_url)
        .send()
        .await
        .expect("request failed");
    assert_no_content(response).await;

    let sample = common::next_sample(&server.stops).await;
    assert_eq!(
        sample.key_expr().as_str(),
        format!("{}/{STOP_KEY}", server.wire.namespace)
    );
    assert_eq!(sample.encoding().to_string(), STOP_ENCODING);
    assert_eq!(payload(&sample), [0x00, 0x01, 0x00, 0x00, 0x00]);
    common::assert_nothing_published(&server.stops).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_and_its_release_are_published_in_order() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    for held in [true, false, true] {
        let request = if held {
            client.post(&server.stop_url)
        } else {
            client.delete(&server.stop_url)
        };
        assert_eq!(request.send().await.unwrap().status(), 204);
    }

    let flags: Vec<u8> = [
        common::next_sample(&server.stops).await,
        common::next_sample(&server.stops).await,
        common::next_sample(&server.stops).await,
    ]
    .iter()
    .map(|sample| payload(sample)[4])
    .collect();
    assert_eq!(flags, [1, 0, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_methods_are_not_allowed() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    assert_eq!(
        client.get(&server.mode_url).send().await.unwrap().status(),
        405
    );
    assert_eq!(
        client
            .delete(&server.mode_url)
            .send()
            .await
            .unwrap()
            .status(),
        405
    );
    assert_eq!(
        client.get(&server.stop_url).send().await.unwrap().status(),
        405
    );
    common::assert_nothing_published(&server.modes).await;
    common::assert_nothing_published(&server.stops).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_are_at_their_documented_paths() {
    assert_eq!(MODE_PATH, "/api/navigation/mode");
    assert_eq!(STOP_PATH, "/api/navigation/stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_from_a_page_of_another_site_are_refused_and_publish_nothing() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    let mode = serde_json::json!({ "mode": "drive" });
    for (name, value) in [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-site", "same-site"),
        ("origin", "https://example.com"),
        ("origin", "null"),
        ("origin", server.https_origin.as_str()),
    ] {
        for request in [
            client.post(&server.stop_url),
            client.delete(&server.stop_url),
            client.post(&server.mode_url).json(&mode),
        ] {
            let response = request.header(name, value).send().await.unwrap();
            assert_eq!(response.status(), 403, "{name}: {value}");
            let error: serde_json::Value = response.json().await.expect("error body must be JSON");
            assert!(error["error"].is_string(), "{name}: {value}: {error}");
        }
    }
    common::assert_nothing_published(&server.modes).await;
    common::assert_nothing_published(&server.stops).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_from_a_page_of_the_server_are_served() {
    let server = start_server().await;
    let client = reqwest::Client::new();
    let origin = server.stop_url.trim_end_matches(STOP_PATH).to_string();
    for (name, value) in [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-site", "none"),
        ("origin", origin.as_str()),
    ] {
        let response = client
            .post(&server.stop_url)
            .header(name, value)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{name}: {value}");
        common::next_sample(&server.stops).await;
    }
}
