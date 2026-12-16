// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Test-only loopback mock of the EdgeFirst Studio JSON-RPC API.

use axum::{extract::State, routing::post, Json, Router};
use edgefirst_client::Client;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// JWT with `server="test"`, `username="tester"` and `exp` in 2100, so the
/// client never tries to renew it. The signature is never verified.
const FAKE_JWT: &str = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.\
    eyJzZXJ2ZXIiOiJ0ZXN0IiwiZXhwIjo0MTAyNDQ0ODAwLCJ1c2VybmFtZSI6InRlc3RlciJ9.c2ln";

type Responses = Arc<HashMap<&'static str, Value>>;
type Requests = Arc<Mutex<Vec<Value>>>;

/// A running mock Studio server.
pub(crate) struct MockStudio {
    url: String,
    requests: Requests,
}

impl MockStudio {
    /// Starts a server that answers each JSON-RPC method in `responses` with
    /// that result. Any other method gets a JSON-RPC error.
    pub(crate) async fn start(responses: &[(&'static str, Value)]) -> Self {
        let responses: Responses = Arc::new(responses.iter().cloned().collect());
        let requests: Requests = Arc::default();
        let app = Router::new()
            .route("/api", post(handle))
            .with_state((responses, requests.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Studio");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { url, requests }
    }

    /// Returns a client authenticated against this server.
    pub(crate) fn client(&self) -> Client {
        Client::new()
            .expect("Client::new")
            .with_memory_storage()
            .with_token(FAKE_JWT)
            .expect("with_token")
            .with_url(&self.url)
            .expect("with_url")
    }

    /// Returns the `params` of every request received for `method`.
    pub(crate) fn params(&self, method: &str) -> Vec<Value> {
        self.requests
            .lock()
            .expect("requests lock")
            .iter()
            .filter(|r| r["method"] == method)
            .map(|r| r["params"].clone())
            .collect()
    }
}

async fn handle(
    State((responses, requests)): State<(Responses, Requests)>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let method = request["method"].as_str().unwrap_or_default().to_string();
    requests.lock().expect("requests lock").push(request);
    Json(match responses.get(method.as_str()) {
        Some(result) => json!({ "jsonrpc": "2.0", "id": "0", "result": result }),
        None => json!({
            "jsonrpc": "2.0",
            "id": "0",
            "error": { "code": -32000, "message": format!("unmocked method {method}") }
        }),
    })
}
