// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the refusal of state-changing requests a browser
//! makes for a page of another site.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::uri::Scheme;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use edgefirst_websrv::cross_site::guard;
use tokio::net::TcpListener;

const CROSS_SITE: [(&str, &str); 4] = [
    ("sec-fetch-site", "cross-site"),
    ("sec-fetch-site", "same-site"),
    ("origin", "https://example.com"),
    ("origin", "null"),
];

async fn count(State(calls): State<Arc<AtomicUsize>>) -> StatusCode {
    calls.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

/// Serves a guarded router with a route for every method and a fallback, each
/// counting its calls, and returns the base URL with the counter.
async fn start_server() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = guard(
        Router::new()
            .route(
                "/api/thing",
                get(count).post(count).put(count).patch(count).delete(count),
            )
            .route("/api/other", post(count))
            .fallback(count)
            .with_state(calls.clone()),
        Scheme::HTTP,
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_from_a_page_of_another_site_are_refused_before_their_handler() {
    let (base, calls) = start_server().await;
    let client = reqwest::Client::new();
    let thing = format!("{base}/api/thing");
    for (name, value) in CROSS_SITE {
        for request in [
            client.post(&thing),
            client.put(&thing),
            client.patch(&thing),
            client.delete(&thing),
            client.post(format!("{base}/api/other")),
            client.post(format!("{base}/no/such/route")),
        ] {
            let response = request.header(name, value).send().await.unwrap();
            assert_eq!(response.status(), 403, "{name}: {value}");
            let error: serde_json::Value = response.json().await.expect("error body must be JSON");
            assert!(error["error"].is_string(), "{name}: {value}: {error}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_from_a_page_of_another_site_are_served() {
    let (base, calls) = start_server().await;
    let client = reqwest::Client::new();
    for (name, value) in CROSS_SITE {
        for request in [
            client.get(format!("{base}/api/thing")),
            client.head(format!("{base}/api/thing")),
            client.get(format!("{base}/index.html")),
        ] {
            let response = request.header(name, value).send().await.unwrap();
            assert_eq!(response.status(), 204, "{name}: {value}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3 * CROSS_SITE.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_from_a_page_of_the_server_and_from_other_clients_are_served() {
    let (base, calls) = start_server().await;
    let client = reqwest::Client::new();
    let thing = format!("{base}/api/thing");
    for headers in [
        vec![],
        vec![("sec-fetch-site", "same-origin")],
        vec![("sec-fetch-site", "none")],
        vec![("origin", base.as_str())],
        vec![
            ("sec-fetch-site", "same-origin"),
            ("origin", "https://example.com"),
        ],
    ] {
        for mut request in [
            client.post(&thing),
            client.put(&thing),
            client.delete(&thing),
        ] {
            for (name, value) in &headers {
                request = request.header(*name, *value);
            }
            assert_eq!(request.send().await.unwrap().status(), 204, "{headers:?}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 15);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_upgrades_from_a_page_of_another_site_are_refused() {
    let (base, calls) = start_server().await;
    let client = reqwest::Client::new();
    for (name, value) in CROSS_SITE {
        for upgrade in ["websocket", "WebSocket"] {
            let response = client
                .get(format!("{base}/api/thing"))
                .header("connection", "Upgrade")
                .header("upgrade", upgrade)
                .header(name, value)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 403, "{upgrade} {name}: {value}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_upgrades_from_a_page_of_the_server_and_from_other_clients_reach_their_handler() {
    let (base, calls) = start_server().await;
    let client = reqwest::Client::new();
    for headers in [
        vec![],
        vec![("sec-fetch-site", "same-origin")],
        vec![("origin", base.as_str())],
    ] {
        let mut request = client
            .get(format!("{base}/api/thing"))
            .header("connection", "Upgrade")
            .header("upgrade", "websocket");
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }
        assert_eq!(request.send().await.unwrap().status(), 204, "{headers:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_of_the_same_host_with_another_scheme_is_refused() {
    let (base, calls) = start_server().await;
    let other_scheme = base.replacen("http://", "https://", 1);
    let client = reqwest::Client::new();
    let write = client
        .post(format!("{base}/api/thing"))
        .header("origin", &other_scheme)
        .send()
        .await
        .unwrap();
    assert_eq!(write.status(), 403);
    let upgrade = client
        .get(format!("{base}/api/thing"))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("origin", &other_scheme)
        .send()
        .await
        .unwrap();
    assert_eq!(upgrade.status(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
