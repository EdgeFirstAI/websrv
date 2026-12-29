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
use axum::http::uri::Scheme;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{middleware, Json, Router};
use edgefirst_schemas::cdr::CDR_LE_HEADER;
use log::{error, info};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinError;
use zenoh::bytes::Encoding;
use zenoh::qos::CongestionControl;
use zenoh::Wait;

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

const MODE_NAMES: [&str; 2] = ["preview", "drive"];

/// Value of `edgefirst_msgs/ControllerStatus` `MODE_DRIVE`.
pub const MODE_DRIVE: u8 = 2;

/// Value of `edgefirst_msgs/ControllerStatus` `MODE_PREVIEW`.
pub const MODE_PREVIEW: u8 = 3;

/// Mode the controller is switched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    /// Mode with `name` in a request body, if there is one.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Preview, Self::Drive]
            .into_iter()
            .find(|mode| mode.name() == name)
    }
}

/// Body of `POST /api/navigation/mode`: a JSON object whose only member is
/// `mode`, the string `"preview"` or `"drive"`. Any other JSON value, another
/// or a repeated member, and a `mode` that is not one of those strings fail
/// to deserialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeRequest {
    pub mode: DriveMode,
}

impl<'de> Deserialize<'de> for ModeRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModeRequestVisitor;

        impl<'de> Visitor<'de> for ModeRequestVisitor {
            type Value = ModeRequest;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str(r#"an object with a `mode` of "preview" or "drive""#)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut mode = None;
                while let Some(member) = map.next_key::<String>()? {
                    if member != "mode" {
                        return Err(de::Error::unknown_field(&member, &["mode"]));
                    }
                    if mode.is_some() {
                        return Err(de::Error::duplicate_field("mode"));
                    }
                    let name = map.next_value::<String>()?;
                    mode = Some(
                        DriveMode::from_name(&name)
                            .ok_or_else(|| de::Error::unknown_variant(&name, &MODE_NAMES))?,
                    );
                }
                mode.map(|mode| ModeRequest { mode })
                    .ok_or_else(|| de::Error::missing_field("mode"))
            }
        }

        deserializer.deserialize_map(ModeRequestVisitor)
    }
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
/// stop on [`STOP_KEY`]. Messages are published one at a time, in the order
/// they were asked for.
pub struct ControllerPublisher {
    session: zenoh::Session,
    turn: Arc<Mutex<()>>,
}

impl ControllerPublisher {
    /// Creates a publisher that publishes through `session`.
    pub fn new(session: zenoh::Session) -> Self {
        Self {
            session,
            turn: Arc::default(),
        }
    }

    /// Publishes `mode`. Dropping the returned future before the message's
    /// turn publishes nothing; from then on the message is published.
    pub async fn set_mode(&self, mode: DriveMode) -> anyhow::Result<()> {
        self.publish(MODE_KEY, MODE_SCHEMA, encode_mode(mode)).await
    }

    /// Publishes the operator's stop: held when `held` is `true`, released
    /// otherwise. Dropping the returned future acts as it does for
    /// [`set_mode`](Self::set_mode).
    pub async fn set_stop(&self, held: bool) -> anyhow::Result<()> {
        self.publish(STOP_KEY, STOP_SCHEMA, encode_stop(held)).await
    }

    async fn publish(
        &self,
        key: &'static str,
        schema: &'static str,
        cdr: Vec<u8>,
    ) -> anyhow::Result<()> {
        let session = self.session.clone();
        in_turn(&self.turn, move || {
            session
                .put(key, cdr)
                .encoding(Encoding::APPLICATION_CDR.with_schema(schema))
                .congestion_control(CongestionControl::Block)
                .wait()
        })
        .await
        .map_err(|e| anyhow::anyhow!("publishing on {key} did not finish: {e}"))?
        .map_err(|e| anyhow::anyhow!("failed to publish on {key}: {e}"))
    }
}

/// Runs `work` on a blocking thread in its turn: once all work given to
/// `turn` earlier has run or was dropped while it waited for its turn.
/// Dropping the returned future while `work` waits for its turn leaves it
/// not run. Work whose turn has come is run and keeps the turn until it
/// returns, whether it is running or waits for a blocking thread, and
/// whether or not the returned future is dropped.
async fn in_turn<R: Send + 'static>(
    turn: &Arc<Mutex<()>>,
    work: impl FnOnce() -> R + Send + 'static,
) -> Result<R, JoinError> {
    let held = Arc::clone(turn).lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _held = held;
        work()
    })
    .await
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
/// [`STOP_PATH`], for a server reached with `scheme`. Each answers `403` with
/// `{"error": "..."}` to a request a browser makes for a page of another
/// site, as [`is_cross_site`](crate::cross_site::is_cross_site) tells, and
/// publishes nothing for it.
pub fn routes<T: ControllerContext>(scheme: Scheme) -> Router<Arc<T>> {
    Router::new()
        .route(MODE_PATH, post(set_mode_handler::<T>))
        .route(
            STOP_PATH,
            post(hold_stop_handler::<T>).delete(release_stop_handler::<T>),
        )
        .route_layer(middleware::from_fn_with_state(scheme, refuse_cross_site))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::mpsc;
    use std::time::Duration;

    type Turn = Pin<Box<dyn Future<Output = Result<(), JoinError>>>>;

    fn logged(turn: &Arc<Mutex<()>>, log: &mpsc::Sender<u8>, entry: u8) -> Turn {
        let turn = Arc::clone(turn);
        let log = log.clone();
        Box::pin(async move { in_turn(&turn, move || log.send(entry).unwrap()).await })
    }

    fn stalled(
        turn: &Arc<Mutex<()>>,
        log: &mpsc::Sender<u8>,
        entry: u8,
    ) -> (Turn, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let turn = Arc::clone(turn);
        let log = log.clone();
        let (started, has_started) = mpsc::channel();
        let (finish, may_finish) = mpsc::channel::<()>();
        let work = move || {
            started.send(()).unwrap();
            may_finish.recv().unwrap();
            log.send(entry).unwrap();
        };
        let stalled: Turn = Box::pin(async move { in_turn(&turn, work).await });
        (stalled, has_started, finish)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_given_up_on_after_it_started_finishes_before_later_work() {
        let turn = Arc::new(Mutex::new(()));
        let (log, entries) = mpsc::channel();
        let (mut first, has_started, finish) = stalled(&turn, &log, 1);
        assert!(futures::poll!(&mut first).is_pending());
        has_started.recv().unwrap();
        let mut second = logged(&turn, &log, 2);
        let mut third = logged(&turn, &log, 3);
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut third).is_pending());
        drop(first);
        assert!(entries.try_recv().is_err());
        finish.send(()).unwrap();
        second.await.unwrap();
        third.await.unwrap();
        assert_eq!(entries.try_iter().collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn work_given_up_on_while_it_waits_for_a_thread_keeps_its_turn() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(2)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let turn = Arc::new(Mutex::new(()));
            let (log, entries) = mpsc::channel();
            let (busy, is_busy) = mpsc::channel();
            let (free, may_free) = mpsc::channel::<()>();
            let may_free = Arc::new(std::sync::Mutex::new(may_free));
            for _ in 0..2 {
                let busy = busy.clone();
                let may_free = Arc::clone(&may_free);
                tokio::task::spawn_blocking(move || {
                    busy.send(()).unwrap();
                    may_free.lock().unwrap().recv().unwrap();
                });
                is_busy.recv().unwrap();
            }
            let (mut first, has_started, finish) = stalled(&turn, &log, 1);
            let mut second = logged(&turn, &log, 2);
            assert!(futures::poll!(&mut first).is_pending());
            assert!(futures::poll!(&mut second).is_pending());
            drop(first);
            free.send(()).unwrap();
            free.send(()).unwrap();
            has_started.recv().unwrap();
            let early = tokio::time::timeout(Duration::from_millis(100), &mut second).await;
            assert!(early.is_err());
            finish.send(()).unwrap();
            second.await.unwrap();
            assert_eq!(entries.try_iter().collect::<Vec<_>>(), [1, 2]);
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_given_up_on_before_its_turn_is_not_run() {
        let turn = Arc::new(Mutex::new(()));
        let (log, entries) = mpsc::channel();
        let (mut first, has_started, finish) = stalled(&turn, &log, 1);
        assert!(futures::poll!(&mut first).is_pending());
        has_started.recv().unwrap();
        let mut second = logged(&turn, &log, 2);
        let mut third = logged(&turn, &log, 3);
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut third).is_pending());
        drop(second);
        finish.send(()).unwrap();
        first.await.unwrap();
        third.await.unwrap();
        assert_eq!(entries.try_iter().collect::<Vec<_>>(), [1, 3]);
    }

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
            r#"{"mode":{"drive":null}}"#,
            r#"{"mode":"drive","mode":"drive"}"#,
            r#"{"mode":"drive","force":true}"#,
            r#"["drive"]"#,
            r#""drive""#,
            "{}",
        ] {
            assert!(serde_json::from_str::<ModeRequest>(bad).is_err(), "{bad}");
        }
    }
}
