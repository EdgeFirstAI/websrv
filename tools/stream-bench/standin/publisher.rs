// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Publishes made-up point clouds and stamped messages for websrv.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;
use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use edgefirst_schemas::std_msgs::Header;
use zenoh::bytes::Encoding;

const POINT_STEP: usize = 16;

#[derive(Parser)]
struct Args {
    /// Zenoh endpoint of websrv
    #[arg(long, default_value = "tcp/127.0.0.1:17447")]
    connect: String,

    /// Points in a cloud
    #[arg(long, default_value = "31250")]
    points: u32,

    /// Clouds per second
    #[arg(long, default_value = "10")]
    rate: f64,

    /// Leave out every Nth cloud
    #[arg(long)]
    skip_every: Option<u64>,
}

fn now() -> Time {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Time {
        sec: elapsed.as_secs() as i32,
        nanosec: elapsed.subsec_nanos(),
    }
}

fn cloud(stamp: Time, points: u32, turn: f32) -> Vec<u8> {
    let field = |name, offset| PointFieldView {
        name,
        offset,
        datatype: 7,
        count: 1,
    };
    let fields = [
        field("x", 0),
        field("y", 4),
        field("z", 8),
        field("vision_class", 12),
    ];
    let mut data = Vec::with_capacity(points as usize * POINT_STEP);
    for i in 0..points {
        let angle = turn + i as f32 * 0.01;
        let range = 2.0 + (i % 100) as f32 * 0.1;
        for value in [
            range * angle.cos(),
            range * angle.sin(),
            (i % 32) as f32 * 0.05,
            (i % 5) as f32,
        ] {
            data.extend_from_slice(&value.to_le_bytes());
        }
    }
    PointCloud2::builder()
        .stamp(stamp)
        .frame_id("lidar")
        .height(1)
        .width(points)
        .fields(&fields)
        .point_step(POINT_STEP as u32)
        .row_step(points * POINT_STEP as u32)
        .data(&data)
        .is_dense(true)
        .build()
        .unwrap()
        .into_cdr()
}

#[tokio::main]
async fn main() -> zenoh::Result<()> {
    let args = Args::parse();
    let namespace = hostname::get()?.to_string_lossy().into_owned();
    let mut config = zenoh::Config::default();
    config.insert_json5("namespace", &format!("{namespace:?}"))?;
    config.insert_json5("mode", r#""client""#)?;
    config.insert_json5("scouting/multicast/enabled", "false")?;
    config.insert_json5("connect/endpoints", &format!("[{:?}]", args.connect))?;
    let session = zenoh::open(config).await?;

    let cdr = |schema: &str| Encoding::APPLICATION_CDR.with_schema(schema);
    let mut interval = tokio::time::interval(Duration::from_secs_f64(1.0 / args.rate));
    for turn in 0u64.. {
        interval.tick().await;
        let stamp = now();
        for topic in [
            "odometry",
            "costmap/status",
            "planner/status",
            "controller/status",
        ] {
            let header = Header::builder().stamp(stamp).frame_id("odom").build()?;
            session
                .put(topic, header.into_cdr())
                .encoding(cdr("std_msgs/msg/Header"))
                .await?;
        }
        if args.skip_every.is_some_and(|n| turn % n == n - 1) {
            continue;
        }
        session
            .put(
                "fusion/lidar",
                cloud(stamp, args.points, turn as f32 * 0.05),
            )
            .encoding(cdr("sensor_msgs/msg/PointCloud2"))
            .await?;
    }
    Ok(())
}
