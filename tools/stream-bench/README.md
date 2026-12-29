# Point Cloud Stream Benchmark

Measures a point cloud's trip from websrv to the screen, and what the trip costs the device and the browser. Run it by hand, from the computer that shows the page. Each run is written to a file, and the tool turns any set of files into tables and compares them with the targets.

## What it measures

Each scan is followed by its stamp, `header.stamp`, through six moments:

| Moment | Read from |
|---|---|
| The scan's stamp | The message |
| Received by websrv from Zenoh | websrv, on a connection opened with `?timing=true` |
| Written to the connection | websrv, on the same connection |
| Arrived at the page | The page |
| Decoded | The page |
| First frame drawn with it | The page |

It also records:

| Measure | How |
|---|---|
| CPU of each process and core, memory, temperature and clock speed of the device | `/proc` and `/sys`, read every 5 s over SSH |
| Rates of odometry, costmap, planner and controller | Their own stamps, on one small topic connection each. These connections are open in every run, with or without a viewer |
| Scans waiting in websrv for each connection | The received and written times of the connection's scans |
| Bytes waiting in the kernel for each connection | `/proc/net/tcp` on the device |
| Messages websrv skipped for a slow connection | websrv's journal. The count covers all topics |
| Frame times, tasks over 50 ms and memory of the page | The page |
| Bytes of each topic | The `topics` command |

The page provides its part through `window.streamTiming.report()` and `reset()` when its address has `?timing=true`. Pages without them, such as the Navigation page, get frame times, long tasks and memory from the tool, and no scan times.

## What you need

- On your computer: Linux or macOS, Python 3.11 or later, Chrome or Chromium, and a login to the device over SSH that asks for no password.
- On the device: a websrv that supports `?timing=true`, and a web UI whose LiDAR page provides `window.streamTiming`.
- The LiDAR page needs `vision_class` in the clouds of `fusion/lidar`, so fusion must run with a vision model, or the recording must hold its output.

Set the tool up from the root of this repository:

```bash
python3 -m venv venv
source venv/bin/activate
pip install -r tools/stream-bench/requirements.txt
```

Check the login and the versions on the device:

```bash
python tools/stream-bench/stream_bench.py versions --ssh torizon@DEVICE
```

## Before a run

1. Decide where the data comes from.
   - **Live:** the sensors and the whole navigation stack are running.
   - **Replay:** a recorded drive plays on the device. Stamps must be moved to the present, or the times that start at the stamp mean nothing.
2. **A recorded drive can move a robot.** Recordings hold `cmd_vel`, `safety_stop` and `planner/goal_pose`. Replay only on a unit that is off the robot, or with the robot bridge stopped.
3. Close every other page that shows the device. On the device, `grep -c ':01BB [0-9A-F:]* 01 ' /proc/net/tcp /proc/net/tcp6` must count no connection to the HTTPS port.
4. Plug the laptop in, turn off power saving, close other programs, and keep the screen on. The browser windows must stay on the screen.
5. Stop the recorder, unless the run is about it.

## Run one configuration

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page lidar --viewers 1 \
  --network wired --browser demo-laptop --model npu \
  --out results/2026-12-29
```

The tool opens the page in a Chrome window with an empty profile, chooses Vision Class on the LiDAR page, warms up for one minute and measures for two, three times over. That takes about ten minutes. It then prints the tables.

| Option | Meaning |
|---|---|
| `--source` | `replay` or `live` |
| `--page` | `lidar`, `navigation`, or `none` for no viewer |
| `--page-path` | Path of another page. It must provide `window.streamTiming` |
| `--viewers` | Number of windows, all on this computer. `0` is the same as `--page none` |
| `--network` | `wired`, `wifi` or `poor`. The tool does not change the network; the name decides which targets apply |
| `--browser` | A name for the computer |
| `--model` | `npu` or `ara240` |
| `--warmup`, `--duration`, `--repeats` | 60 s, 120 s and 3 unless given |
| `--rate-topics` | Topics whose rates are measured |
| `--docroot` | Directory of the web UI on the device, if it is not the usual one. It is only read for the version |

`--source`, `--network`, `--browser` and `--model` are names kept with the results. Use the same names in every run that will be compared.

Start each comparison with a run without a viewer. The targets for websrv's CPU and for the rates are differences from it:

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page none \
  --network wired --browser demo-laptop --model npu \
  --out results/2026-12-29
```

For memory and heat, make one long run:

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page lidar --viewers 1 \
  --network wired --browser demo-laptop --model npu \
  --duration 1800 --repeats 1 --out results/2026-12-29
```

## Make a poor network

These commands limit what your computer receives from the device to 20 Mbit/s, with 30 ms of delay and 1% of loss. They run on your computer (Linux), need root, and leave the device's other traffic alone. Set `IF` to the wired interface and `DEVICE_IP` to the device's address.

```bash
sudo modprobe ifb numifbs=0
sudo ip link add ifb0 type ifb
sudo ip link set ifb0 up
sudo tc qdisc add dev "$IF" handle ffff: ingress
sudo tc filter add dev "$IF" parent ffff: protocol ip u32 \
  match ip src "$DEVICE_IP/32" action mirred egress redirect dev ifb0
sudo tc qdisc add dev ifb0 root netem rate 20mbit delay 30ms loss 1%
```

`ping DEVICE_IP` now shows about 30 ms. Use the device's IPv4 address in `--url` and `--ssh`, because the filter does not match IPv6. Run with `--network poor`, then undo it:

```bash
sudo tc qdisc del dev "$IF" ingress
sudo ip link del ifb0
```

## Size and rate of topics

```bash
python tools/stream-bench/stream_bench.py topics --url https://DEVICE --duration 30 \
  fusion/lidar costmap/costmap costmap/obstacles planner/plan camera/h264
```

`Mbit/s` counts the messages and `Mbit/s received` what crossed the connection, which is less when `--compress` is given and websrv compresses the topic. Each topic is a connection of its own, so don't measure topics during a run.

## Write the report

```bash
python tools/stream-bench/stream_bench.py report results/2026-12-29 > results/2026-12-29/tables.md
```

Copy [REPORT-TEMPLATE.md](REPORT-TEMPLATE.md), fill in its first section, and paste the tables in. Keep the result files with the report: they hold every scan and can be read again.

## Read the results

- **Published to decoded** is measured from the moment websrv received the scan. The time from the LiDAR to websrv, which includes fusion, is `Stamp to received by websrv`.
- **Scans decoded** is compared with the number of periods of the LiDAR in the run. A scan that fusion left out, that is missing from the recording, or that Zenoh dropped counts as missing. If only such scans are missing, the target is `not decided`.
- **Page main thread** compares the longest decoding with 8 ms. Browsers report no task under 50 ms, and drawing is not included, so a short decoding is `not decided`. Record a performance profile in the browser's developer tools to decide it.
- **Clock uncertainty** is half of the shortest round trip between the page and websrv. A latency closer than that to its target is `not decided`.
- **Scans behind** is how many scans websrv had received and the page had not yet decoded when a new one arrived at websrv.
- **Browser memory** compares the median of the last quarter of a long run with that of the first, and allows 10% more.
- Several windows on one computer share its processor, graphics and network. Compare frame times only between runs with the same number of windows.
- Replay loads the device itself. Compare replay runs with each other, and take the effect on the robot from live runs.

The report starts with warnings when the versions differ between the files, when scans have no timing, when scans seem to arrive before websrv received them, or when a run had no visible window.

## Try it without a device

`standin/` holds a small page with the same interface as the LiDAR page and a publisher of made-up clouds. Everything stays on the loopback interface.

```bash
cargo build --bins --examples
target/debug/edgefirst-websrv --docroot tools/stream-bench/standin \
  --http-port 18080 --https-port 18443 --cert-dir target/stream-bench \
  --listen tcp/127.0.0.1:17447 --no-multicast-scouting &
target/debug/examples/stream-bench-publisher &

python tools/stream-bench/stream_bench.py run --local --url https://localhost:18443 \
  --source standin --network wired --browser this --model none \
  --viewers 1 --warmup 5 --duration 20 --repeats 1

kill %1 %2
```

`--local` reads this computer instead of a device. `--headless` opens no window and is meant for trying the tool only.

## Tests

```bash
python -m unittest discover -s tools/stream-bench/tests -t tools/stream-bench
```
