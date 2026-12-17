// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Navigation goal for `POST` and `DELETE /api/navigation/goal`.
//!
//! The goal is published on [`GOAL_KEY`] as a CDR `geometry_msgs/PoseStamped`.

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::cdr::CdrError;
use edgefirst_schemas::geometry_msgs::{Point, Pose, PoseStamped, Quaternion};
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use zenoh::bytes::Encoding;

/// Zenoh application key the goal is published on.
pub const GOAL_KEY: &str = "planner/goal_pose";

/// Schema named in the Zenoh encoding of the goal.
pub const GOAL_SCHEMA: &str = "geometry_msgs/msg/PoseStamped";

/// Largest accepted magnitude of a goal's `x` and `y`, in metres.
pub const MAX_GOAL_DISTANCE_M: f64 = 1000.0;

/// Maximum length in bytes of a goal's `frame_id`.
pub const MAX_FRAME_ID_LEN: usize = 255;

/// Body of `POST /api/navigation/goal`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GoalRequest {
    /// Frame the position and heading are given in.
    pub frame_id: String,
    /// Position along the frame's x axis, in metres.
    pub x: f64,
    /// Position along the frame's y axis, in metres.
    pub y: f64,
    /// Heading as a rotation about the frame's z axis, in radians.
    pub yaw: f64,
}

/// A goal within the route's limits.
#[derive(Debug, Clone, PartialEq)]
pub struct Goal {
    frame_id: String,
    x: f64,
    y: f64,
    yaw: f64,
}

impl Goal {
    /// Creates a goal at `(x, y)` metres in `frame_id`, heading `yaw` radians
    /// about z.
    ///
    /// Fails with a message for the client when `frame_id` is empty, longer
    /// than [`MAX_FRAME_ID_LEN`] or contains a control character, when `x`,
    /// `y` or `yaw` is not finite, or when `x` or `y` is beyond
    /// [`MAX_GOAL_DISTANCE_M`].
    pub fn new(frame_id: impl Into<String>, x: f64, y: f64, yaw: f64) -> Result<Self, String> {
        let frame_id = frame_id.into();
        if frame_id.is_empty() {
            return Err("`frame_id` is empty".to_string());
        }
        if frame_id.len() > MAX_FRAME_ID_LEN {
            return Err(format!("`frame_id` exceeds {MAX_FRAME_ID_LEN} bytes"));
        }
        if frame_id.chars().any(char::is_control) {
            return Err("`frame_id` contains a control character".to_string());
        }
        for (name, value) in [("x", x), ("y", y), ("yaw", yaw)] {
            if !value.is_finite() {
                return Err(format!("`{name}` is not a finite number"));
            }
        }
        for (name, value) in [("x", x), ("y", y)] {
            if value.abs() > MAX_GOAL_DISTANCE_M {
                return Err(format!(
                    "`{name}` is beyond {MAX_GOAL_DISTANCE_M} m from the frame's origin"
                ));
            }
        }
        Ok(Self {
            frame_id,
            x,
            y,
            yaw,
        })
    }

    /// Frame the position and heading are given in.
    pub fn frame_id(&self) -> &str {
        &self.frame_id
    }

    /// Position along the frame's x axis, in metres.
    pub fn x(&self) -> f64 {
        self.x
    }

    /// Position along the frame's y axis, in metres.
    pub fn y(&self) -> f64 {
        self.y
    }

    /// Heading as a rotation about the frame's z axis, in radians.
    pub fn yaw(&self) -> f64 {
        self.yaw
    }
}

impl TryFrom<GoalRequest> for Goal {
    type Error = String;

    fn try_from(request: GoalRequest) -> Result<Self, Self::Error> {
        Self::new(request.frame_id, request.x, request.y, request.yaw)
    }
}

/// Time of a published message, as in its `header.stamp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    /// Seconds since the Unix epoch.
    pub sec: i32,
    /// Nanoseconds within the second.
    pub nanosec: u32,
}

impl Stamp {
    /// Returns the current time of the system clock.
    pub fn now() -> Self {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            sec: i32::try_from(since_epoch.as_secs()).unwrap_or(i32::MAX),
            nanosec: since_epoch.subsec_nanos(),
        }
    }
}

impl From<Stamp> for Time {
    fn from(stamp: Stamp) -> Self {
        Time::new(stamp.sec, stamp.nanosec)
    }
}

/// Body of a successful `POST /api/navigation/goal`: the pose that was published.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalResponse {
    pub frame_id: String,
    /// Metres.
    pub x: f64,
    /// Metres.
    pub y: f64,
    /// Radians.
    pub yaw: f64,
    pub stamp: Stamp,
}

/// Encodes `goal` as a CDR `geometry_msgs/PoseStamped` with position
/// `(x, y, 0)` and the rotation about z by `yaw` as orientation.
pub fn encode_goal(goal: &Goal, stamp: Time) -> Result<Vec<u8>, CdrError> {
    let half_yaw = goal.yaw / 2.0;
    let pose = Pose {
        position: Point {
            x: goal.x,
            y: goal.y,
            z: 0.0,
        },
        orientation: Quaternion {
            x: 0.0,
            y: 0.0,
            z: half_yaw.sin(),
            w: half_yaw.cos(),
        },
    };
    let message = PoseStamped::builder()
        .stamp(stamp)
        .frame_id(goal.frame_id.as_str())
        .pose(pose)
        .build()?;
    Ok(message.into_cdr())
}

/// Encodes the message that clears the goal: a CDR `geometry_msgs/PoseStamped`
/// with an empty `frame_id`, a zero position and the identity orientation.
pub fn encode_no_goal(stamp: Time) -> Result<Vec<u8>, CdrError> {
    let message = PoseStamped::builder().stamp(stamp).build()?;
    Ok(message.into_cdr())
}

/// Publisher of the navigation goal on [`GOAL_KEY`].
pub struct GoalPublisher {
    publisher: zenoh::pubsub::Publisher<'static>,
}

impl GoalPublisher {
    /// Declares the publisher on `session`.
    pub async fn declare(session: &zenoh::Session) -> anyhow::Result<Self> {
        let publisher = session
            .declare_publisher(GOAL_KEY)
            .encoding(Encoding::APPLICATION_CDR.with_schema(GOAL_SCHEMA))
            .await
            .map_err(|e| anyhow::anyhow!("failed to declare the goal publisher: {e}"))?;
        Ok(Self { publisher })
    }

    /// Publishes `goal` stamped with the current time and returns the stamp.
    pub async fn set(&self, goal: &Goal) -> anyhow::Result<Stamp> {
        let stamp = Stamp::now();
        self.publish(encode_goal(goal, stamp.into())?).await?;
        Ok(stamp)
    }

    /// Publishes the message that clears the goal, stamped with the current
    /// time, and returns the stamp.
    pub async fn clear(&self) -> anyhow::Result<Stamp> {
        let stamp = Stamp::now();
        self.publish(encode_no_goal(stamp.into())?).await?;
        Ok(stamp)
    }

    async fn publish(&self, cdr: Vec<u8>) -> anyhow::Result<()> {
        self.publisher
            .put(cdr)
            .await
            .map_err(|e| anyhow::anyhow!("failed to publish on {GOAL_KEY}: {e}"))
    }
}

fn error_response(status: StatusCode, error: String) -> Response {
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

/// Application state needed by the goal handlers.
pub trait NavigationContext: Send + Sync + 'static {
    fn goal_publisher(&self) -> &GoalPublisher;
}

/// `POST /api/navigation/goal` — publishes the goal in the JSON body and
/// answers `200` with the published pose as a [`GoalResponse`]. An invalid
/// body returns `400` and a failure to publish `500`, both with
/// `{"error": "..."}`.
pub async fn set_goal_handler<T: NavigationContext>(
    State(ctx): State<Arc<T>>,
    body: Result<Json<GoalRequest>, JsonRejection>,
) -> Response {
    let goal = match body
        .map_err(|rejection| rejection.body_text())
        .and_then(|Json(request)| Goal::try_from(request))
    {
        Ok(goal) => goal,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, error),
    };
    match ctx.goal_publisher().set(&goal).await {
        Ok(stamp) => {
            info!(
                "Navigation goal set in {:?}: x {} m, y {} m, yaw {} rad",
                goal.frame_id, goal.x, goal.y, goal.yaw
            );
            Json(GoalResponse {
                frame_id: goal.frame_id,
                x: goal.x,
                y: goal.y,
                yaw: goal.yaw,
                stamp,
            })
            .into_response()
        }
        Err(e) => {
            error!("Failed to set the navigation goal: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `DELETE /api/navigation/goal` — publishes the message that clears the goal
/// and answers `204`. A failure to publish returns `500` with
/// `{"error": "..."}`.
pub async fn clear_goal_handler<T: NavigationContext>(State(ctx): State<Arc<T>>) -> Response {
    match ctx.goal_publisher().clear().await {
        Ok(_) => {
            info!("Navigation goal cleared");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            error!("Failed to clear the navigation goal: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgefirst_schemas::geometry_msgs::PoseStamped;
    use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI};

    fn request(frame_id: &str, x: f64, y: f64, yaw: f64) -> GoalRequest {
        GoalRequest {
            frame_id: frame_id.to_string(),
            x,
            y,
            yaw,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn accepts_goals_within_the_limits() {
        for ok in [
            request("base_footprint", 0.0, 0.0, 0.0),
            request("odom", 1.5, -0.25, FRAC_PI_2),
            request("map", MAX_GOAL_DISTANCE_M, -MAX_GOAL_DISTANCE_M, -PI),
            request(&"f".repeat(MAX_FRAME_ID_LEN), 0.0, 0.0, 100.0),
        ] {
            let goal = Goal::try_from(ok.clone()).unwrap();
            assert_eq!(goal.frame_id(), ok.frame_id);
            assert_eq!((goal.x(), goal.y(), goal.yaw()), (ok.x, ok.y, ok.yaw));
        }
    }

    #[test]
    fn rejects_an_empty_long_or_unprintable_frame_id() {
        for bad in [
            String::new(),
            "f".repeat(MAX_FRAME_ID_LEN + 1),
            "base\0footprint".to_string(),
            "base\nfootprint".to_string(),
        ] {
            let error = Goal::new(bad.as_str(), 0.0, 0.0, 0.0).unwrap_err();
            assert!(error.contains("frame_id"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn rejects_numbers_that_are_not_finite() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let error = Goal::new("map", bad, 0.0, 0.0).unwrap_err();
            assert!(error.contains("`x`"), "{error}");
            let error = Goal::new("map", 0.0, bad, 0.0).unwrap_err();
            assert!(error.contains("`y`"), "{error}");
            let error = Goal::new("map", 0.0, 0.0, bad).unwrap_err();
            assert!(error.contains("`yaw`"), "{error}");
        }
    }

    #[test]
    fn rejects_positions_beyond_the_limit() {
        let beyond = MAX_GOAL_DISTANCE_M + 0.001;
        let error = Goal::new("map", beyond, 0.0, 0.0).unwrap_err();
        assert!(error.contains("`x`"), "{error}");
        let error = Goal::new("map", -beyond, 0.0, 0.0).unwrap_err();
        assert!(error.contains("`x`"), "{error}");
        let error = Goal::new("map", 0.0, beyond, 0.0).unwrap_err();
        assert!(error.contains("`y`"), "{error}");
        let error = Goal::new("map", 0.0, -beyond, 0.0).unwrap_err();
        assert!(error.contains("`y`"), "{error}");
    }

    #[test]
    fn request_needs_every_field() {
        let full = r#"{"frame_id":"map","x":1.5,"y":-0.25,"yaw":0}"#;
        assert_eq!(
            serde_json::from_str::<GoalRequest>(full).unwrap(),
            request("map", 1.5, -0.25, 0.0)
        );
        for missing in [
            r#"{"x":1.5,"y":-0.25,"yaw":0}"#,
            r#"{"frame_id":"map","y":-0.25,"yaw":0}"#,
            r#"{"frame_id":"map","x":1.5,"yaw":0}"#,
            r#"{"frame_id":"map","x":1.5,"y":-0.25}"#,
        ] {
            assert!(
                serde_json::from_str::<GoalRequest>(missing).is_err(),
                "{missing}"
            );
        }
    }

    #[test]
    fn goal_encodes_the_position_and_the_rotation_about_z() {
        let stamp = Time::new(1_797_404_808, 13_702_875);
        let goal = Goal::new("base_footprint", 1.5, -0.25, FRAC_PI_2).unwrap();
        let cdr = encode_goal(&goal, stamp).unwrap();
        let pose = PoseStamped::from_cdr(cdr).unwrap();
        assert_eq!(pose.stamp(), stamp);
        assert_eq!(pose.frame_id(), "base_footprint");
        let p = pose.pose();
        assert_eq!(
            (p.position.x, p.position.y, p.position.z),
            (1.5, -0.25, 0.0)
        );
        assert_eq!((p.orientation.x, p.orientation.y), (0.0, 0.0));
        assert_close(p.orientation.z, FRAC_1_SQRT_2);
        assert_close(p.orientation.w, FRAC_1_SQRT_2);
    }

    #[test]
    fn goal_with_no_yaw_encodes_the_identity_orientation() {
        let goal = Goal::new("odom", 2.0, 3.0, 0.0).unwrap();
        let cdr = encode_goal(&goal, Time::new(1, 2)).unwrap();
        let o = PoseStamped::from_cdr(cdr).unwrap().pose().orientation;
        assert_eq!((o.x, o.y, o.z, o.w), (0.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn no_goal_encodes_an_empty_frame_id() {
        let stamp = Time::new(1_797_404_808, 999_999_999);
        let pose = PoseStamped::from_cdr(encode_no_goal(stamp).unwrap()).unwrap();
        assert_eq!(pose.stamp(), stamp);
        assert_eq!(pose.frame_id(), "");
        let p = pose.pose();
        assert_eq!((p.position.x, p.position.y, p.position.z), (0.0, 0.0, 0.0));
        let o = p.orientation;
        assert_eq!((o.x, o.y, o.z, o.w), (0.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn response_serializes_to_contract_shape() {
        let value = serde_json::to_value(GoalResponse {
            frame_id: "base_footprint".to_string(),
            x: 1.5,
            y: -0.25,
            yaw: 0.5,
            stamp: Stamp {
                sec: 1_797_404_808,
                nanosec: 13_702_875,
            },
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "frame_id": "base_footprint",
                "x": 1.5,
                "y": -0.25,
                "yaw": 0.5,
                "stamp": { "sec": 1_797_404_808, "nanosec": 13_702_875 }
            })
        );
    }
}
