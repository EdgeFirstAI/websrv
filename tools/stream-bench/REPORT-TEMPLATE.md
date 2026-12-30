# Point Cloud Stream Baseline, YYYY-MM-DD

Measured by NAME on DATE with `tools/stream-bench` at websrv commit COMMIT.

## Summary

Two or three sentences: which targets are met today, which are not, and by how much.

## Setup

| Item | Value |
|---|---|
| Device | Model, serial number, on the robot or off it |
| LiDAR | Model and scan rate |
| Recording | File name, length, and the replay command |
| Demo laptop | Model, processor, graphics, screen, system, Chrome version |
| Fast computer | Model, processor, graphics, screen, system, Chrome version |
| Wired network | Switch or direct cable, link speed |
| Wi-Fi | Access point, channel, width, signal strength at the laptop |
| Poor network | 20 Mbit/s, 30 ms delay, 1% loss, set on the laptop |
| Room temperature | °C |
| Services stopped for the runs | Names |

## Versions

Paste the Versions table. Add the versions of the services and the web UI by hand: the table identifies them by their files.

## Runs

Two minutes after one of warm-up, three times over, unless noted. The tool's README doesn't cover replay runs yet, so describe how each was made. Give the reason for each run that was not made.

| Source | Page | Viewers | Network | Browser | Model | Made |
|---|---|---|---|---|---|---|
| Replay | None | 0 | Wired | Demo laptop | NPU | |
| Replay | LiDAR | 1 | Wired | Demo laptop | NPU | |
| Replay | LiDAR | 2 | Wired | Demo laptop | NPU | |
| Replay | LiDAR | 4 | Wired | Demo laptop | NPU | |
| Replay | Navigation | 1 | Wired | Demo laptop | NPU | |
| Replay | LiDAR | 1 | 5 GHz Wi-Fi | Demo laptop | NPU | |
| Replay | LiDAR | 2 | 5 GHz Wi-Fi | Demo laptop | NPU | |
| Replay | LiDAR | 1 | Poor | Demo laptop | NPU | |
| Replay | LiDAR | 1 | Wired | Fast computer | NPU | |
| Live | None | 0 | Wired | Demo laptop | NPU | |
| Live | LiDAR | 1 | Wired | Demo laptop | NPU | |
| Live | LiDAR | 2 | Wired | Demo laptop | NPU | |
| Live | None | 0 | Wired | Demo laptop | Ara240 | |
| Live | LiDAR | 1 | Wired | Demo laptop | Ara240 | |
| Live | LiDAR | 1, 30 minutes, once | Wired | Demo laptop | NPU | |

## Targets

Two viewers, on wired or good 5 GHz Wi-Fi, with the full navigation stack running. Paste the Targets table under this one and copy its results here.

| Measure | Target | Result | Met |
|---|---|---|---|
| Scans decoded in the browser | At least 99% of those published | | |
| Scan published to decoded | 50 ms median, 100 ms at the 95th percentile | | |
| Point cloud bandwidth | At most 10 Mbit/s for each viewer. The tool measures plain scans after decompression and packed scans as sent | | |
| websrv CPU | At most 25% of one core for the first viewer and less than in the baseline, and 10% more for the second | | |
| Effect on the robot | Odometry, costmap, planner and controller rates within 2% of those with no viewer | | |
| Page main thread | No task over 8 ms from point cloud work | | |
| Browser memory, all processes of Chrome | Steady over 30 minutes, one viewer | | |
| Poor network, one viewer | Never more than two scans behind, and at least half of them shown | | |

Four viewers have no target.

## Topics

Paste the output of the `topics` command.

## Results of each run

Paste the tables of each run.

## Observations

What limits the stream today, what was unexpected, and what the results cannot show.

## Targets to confirm

Which targets should change, to what, and why.
