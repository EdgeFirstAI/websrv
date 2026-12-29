// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Mode and operator's stop of the navigation controller, for
//! `POST /api/navigation/mode` and `POST` and `DELETE /api/navigation/stop`.
//!
//! The mode is published on [`MODE_KEY`] as a CDR `std_msgs/UInt8` and the
//! stop on [`STOP_KEY`] as a CDR `std_msgs/Bool`.

use crate::cross_site::refuse_cross_site;
use crate::navigation::error_response;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{middleware, Json, Router};
use edgefirst_schemas::cdr::CDR_LE_HEADER;
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use zenoh::bytes::Encoding;
use zenoh::qos::CongestionControl;

/// Path of the route that sets the controller's mode.
pub const MODE_PATH: &str = "/api/navigation/mode";

/// Path of the routes that hold and release the operator's stop.
pub const STOP_PATH: &str = "/api/navigation/stop";

/// Zenoh application key the controller's mode is published on.
pub const MODE_KEY: &str = "controller/mode";

/// Schema named in the Zenoh encoding of the mode.
pub const MODE_SCHEMA: &str = "std_msgs/msg/UInt8";

/// Zenoh application key the operator's stop is published on.
pub const STOP_KEY: &str = "controller/stop";

/// Schema named in the Zenoh encoding of the stop.
pub const STOP_SCHEMA: &str = "std_msgs/msg/Bool";

/// Value of `edgefirst_msgs/ControllerStatus` `MODE_DRIVE`.
pub const MODE_DRIVE: u8 = 2;

/// Value of `edgefirst_msgs/ControllerStatus` `MODE_PREVIEW`.
pub const MODE_PREVIEW: u8 = 3;

/// Mode the controller is switched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveMode {
    /// Paths are planned and the robot is not driven.
    Preview,
    /// The robot is driven to its goal.
    Drive,
}

impl DriveMode {
    /// Value of the mode in `edgefirst_msgs/ControllerStatus`.
    pub fn code(self) -> u8 {
        match self {
            Self::Preview => MODE_PREVIEW,
            Self::Drive => MODE_DRIVE,
        }
    }

    /// Name of the mode in a request body.
    pub fn name(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Drive => "drive",
        }
    }
}

/// Body of `POST /api/navigation/mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ModeRequest {
    /// `"preview"` or `"drive"`.
    pub mode: DriveMode,
}

fn encode_byte(value: u8) -> Vec<u8> {
    let mut cdr = CDR_LE_HEADER.to_vec();
    cdr.push(value);
    cdr
}

/// Encodes `mode` as a CDR `std_msgs/UInt8` holding [`DriveMode::code`].
pub fn encode_mode(mode: DriveMode) -> Vec<u8> {
    encode_byte(mode.code())
}

/// Encodes the operator's stop as a CDR `std_msgs/Bool`: `true` while the
/// stop is held.
pub fn encode_stop(held: bool) -> Vec<u8> {
    encode_byte(u8::from(held))
}

/// Publisher of the controller's mode on [`MODE_KEY`] and of the operator's
/// stop on [`STOP_KEY`].
pub struct ControllerPublisher {
    session: zenoh::Session,
}

impl ControllerPublisher {
    /// Creates a publisher that publishes through `session`.
    pub fn new(session: zenoh::Session) -> Self {
        Self { session }
    }

    /// Publishes `mode`.
    pub async fn set_mode(&self, mode: DriveMode) -> anyhow::Result<()> {
        self.publish(MODE_KEY, MODE_SCHEMA, encode_mode(mode)).await
    }

    /// Publishes the operator's stop: held when `held` is `true`, released
    /// otherwise.
    pub async fn set_stop(&self, held: bool) -> anyhow::Result<()> {
        self.publish(STOP_KEY, STOP_SCHEMA, encode_stop(held)).await
    }

    async fn publish(&self, key: &str, schema: &str, cdr: Vec<u8>) -> anyhow::Result<()> {
        self.session
            .put(key, cdr)
            .encoding(Encoding::APPLICATION_CDR.with_schema(schema))
            .congestion_control(CongestionControl::Block)
            .await
            .map_err(|e| anyhow::anyhow!("failed to publish on {key}: {e}"))
    }
}

/// Application state needed by the mode and stop handlers.
pub trait ControllerContext: Send + Sync + 'static {
    fn controller_publisher(&self) -> &ControllerPublisher;
}

/// `POST /api/navigation/mode` — publishes the mode named in the JSON body
/// `{"mode": "preview" | "drive"}` and answers `204`. An invalid body returns
/// `400` and a failure to publish `500`, both with `{"error": "..."}`.
pub async fn set_mode_handler<T: ControllerContext>(
    State(ctx): State<Arc<T>>,
    body: Result<Json<ModeRequest>, JsonRejection>,
) -> Response {
    let mode = match body {
        Ok(Json(request)) => request.mode,
        Err(rejection) => return error_response(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    match ctx.controller_publisher().set_mode(mode).await {
        Ok(()) => {
            info!("Navigation controller set to {} mode", mode.name());
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            error!("Failed to set the navigation controller's mode: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

async fn publish_stop<T: ControllerContext>(ctx: &T, held: bool) -> Response {
    let action = if held { "held" } else { "released" };
    match ctx.controller_publisher().set_stop(held).await {
        Ok(()) => {
            info!("Navigation controller's operator stop {action}");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            error!("Navigation controller's operator stop not {action}: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `POST /api/navigation/stop` — publishes a held operator's stop and answers
/// `204`. The body is not read. A failure to publish returns `500` with
/// `{"error": "..."}`.
pub async fn hold_stop_handler<T: ControllerContext>(State(ctx): State<Arc<T>>) -> Response {
    publish_stop(ctx.as_ref(), true).await
}

/// `DELETE /api/navigation/stop` — publishes a released operator's stop and
/// answers `204`. A failure to publish returns `500` with `{"error": "..."}`.
pub async fn release_stop_handler<T: ControllerContext>(State(ctx): State<Arc<T>>) -> Response {
    publish_stop(ctx.as_ref(), false).await
}

/// Routes of the controller: `POST` [`MODE_PATH`], and `POST` and `DELETE`
/// [`STOP_PATH`]. Each answers `403` with `{"error": "..."}` to a request a
/// browser makes for a page of another site, as
/// [`is_cross_site`](crate::cross_site::is_cross_site) tells, and publishes
/// nothing for it.
pub fn routes<T: ControllerContext>() -> Router<Arc<T>> {
    Router::new()
        .route(MODE_PATH, post(set_mode_handler::<T>))
        .route(
            STOP_PATH,
            post(hold_stop_handler::<T>).delete(release_stop_handler::<T>),
        )
        .route_layer(middleware::from_fn(refuse_cross_site))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_encode_their_controller_status_value() {
        assert_eq!(DriveMode::Drive.code(), 2);
        assert_eq!(DriveMode::Preview.code(), 3);
        assert_eq!(
            encode_mode(DriveMode::Drive),
            [0x00, 0x01, 0x00, 0x00, 0x02]
        );
        assert_eq!(
            encode_mode(DriveMode::Preview),
            [0x00, 0x01, 0x00, 0x00, 0x03]
        );
    }

    #[test]
    fn stop_encodes_one_for_held_and_zero_for_released() {
        assert_eq!(encode_stop(true), [0x00, 0x01, 0x00, 0x00, 0x01]);
        assert_eq!(encode_stop(false), [0x00, 0x01, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn request_names_a_mode_in_lower_case() {
        for mode in [DriveMode::Preview, DriveMode::Drive] {
            let body = format!(r#"{{"mode":"{}"}}"#, mode.name());
            assert_eq!(
                serde_json::from_str::<ModeRequest>(&body).unwrap(),
                ModeRequest { mode }
            );
        }
        for bad in [
            r#"{"mode":"watch"}"#,
            r#"{"mode":"Drive"}"#,
            r#"{"mode":2}"#,
            "{}",
        ] {
            assert!(serde_json::from_str::<ModeRequest>(bad).is_err(), "{bad}");
        }
    }
}
