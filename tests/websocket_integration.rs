// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the WebSocket ↔ Zenoh bridge.
//!
//! Spins up a minimal axum server with the `websocket_handler`, publishes
//! a Zenoh message on the subscribed topic, and verifies the WebSocket
//! client receives it.

use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use edgefirst_websrv::websocket::{
    websocket_handler, MessageStream, TopicRelays, WebSocketContext,
};
use futures::StreamExt;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

/// Minimal context that satisfies WebSocketContext for testing.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_websocket_receives_zenoh_message() {
    // Create a Zenoh session for both publisher and subscriber sides
    let zenoh_session = zenoh::open(zenoh::Config::default())
        .await
        .expect("Failed to open Zenoh session");

    let ctx = Arc::new(TestContext {
        err_stream: Arc::new(MessageStream::new()),
        zenoh_session: zenoh_session.clone(),
        topic_relays: Arc::new(TopicRelays::new()),
        shutdown: CancellationToken::new(),
    });

    // Build a minimal router with only the WebSocket route
    let app = Router::new()
        .route("/api/rt/{*topic}", get(websocket_handler::<TestContext>))
        .with_state(ctx.clone());

    // Bind to a random port
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().unwrap();

    // Spawn the server
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Connect a WebSocket client to /api/rt/test/topic
    let url = format!("ws://{addr}/api/rt/test/topic");
    let (mut ws, _response) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("Failed to connect WebSocket");

    // Give the Zenoh subscriber a moment to set up
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Publish a message on the same topic via Zenoh
    let payload = b"hello from zenoh";
    zenoh_session
        .put("test/topic", payload.as_slice())
        .await
        .expect("Failed to publish Zenoh message");

    // Wait for the WebSocket message with a timeout
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .expect("Timed out waiting for WebSocket message")
        .expect("WebSocket stream ended")
        .expect("WebSocket error");

    match msg {
        Message::Binary(data) => {
            assert_eq!(&data[..], payload, "Payload mismatch");
        }
        other => panic!("Expected binary message, got: {other:?}"),
    }

    // Clean shutdown
    let _ = ws.close(None).await;
    ctx.shutdown.cancel();
}

/// When the Zenoh subscriber behind a connection ends, the server closes the
/// WebSocket so the client reconnects instead of waiting on a silent socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_websocket_closes_when_subscriber_ends() {
    let zenoh_session = zenoh::open(zenoh::Config::default())
        .await
        .expect("Failed to open Zenoh session");

    let ctx = Arc::new(TestContext {
        err_stream: Arc::new(MessageStream::new()),
        zenoh_session: zenoh_session.clone(),
        topic_relays: Arc::new(TopicRelays::new()),
        shutdown: CancellationToken::new(),
    });

    let app = Router::new()
        .route("/api/rt/{*topic}", get(websocket_handler::<TestContext>))
        .with_state(ctx.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let url = format!("ws://{addr}/api/rt/test/ending");
    let (mut ws, _response) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("Failed to connect WebSocket");

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Ends the connection's Zenoh listener while the socket stays open.
    ctx.shutdown.cancel();

    let ending = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("WebSocket stayed open after its Zenoh subscriber ended");
    match ending {
        Some(Ok(Message::Close(Some(frame)))) => assert_eq!(frame.code, CloseCode::Away),
        other => panic!("expected a Close frame with code 1001, got {other:?}"),
    }
}
