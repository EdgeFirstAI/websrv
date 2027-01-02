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
| Scans websrv skipped for each connection | websrv's journal |
| Messages lost from the full queue of a slow connection | websrv's journal. The count covers all topics that are not point clouds |
| Frame times, tasks over 50 ms and the page's own heap | The page |
| Memory of each viewer's browser, with all of its processes | The operating system of the computer that shows the page, every 5 s |
| Bytes of each topic | The `topics` command |

The page provides its part through `window.streamTiming.report()` and `reset()` when its address has `?timing=true`. The LiDAR page and the 3D layout of the Navigation page have them. A run stops with an error if the page doesn't provide them or recorded no scans.

## What you need

- On your computer: Linux or macOS, Python 3.11 or later, Chrome or Chromium, and a login to the device over SSH that asks for no password.
- On the device: a websrv that supports `?timing=true`, and a web UI whose LiDAR page, or Navigation page for `--page navigation`, provides `window.streamTiming`.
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

The tool runs none of the services' programs. It asks systemd for each service's process and program, and gives the start of the program's SHA-256, its size, when it was modified and its path. A service without a running process is `not running`, and one that systemd has no unit for is `not installed`. For a running service it reads the program of the process, if the login may, and otherwise the file that the unit starts, marked `program of the running process not readable`. That file can be a newer one than the process runs, so restart a service after replacing its program.

## Before a run

1. Start the sensors and the whole navigation stack.
2. Look up the LiDAR's scan rate, for `--scan-rate`.
3. Close every other page that shows the device. On the device, `grep -c ':01BB [0-9A-F:]* 01 ' /proc/net/tcp /proc/net/tcp6` must count no connection to the HTTPS port.
4. Plug the laptop in, turn off power saving, close other programs, and keep the screen on. The browser windows must stay on the screen.
5. Stop the recorder, unless the run is about it.

### Replay runs are not covered yet

These instructions cover live runs and the stand-in below. They don't say how to replay a recorded drive for a run. **A recorded drive can move a robot:** recordings hold `cmd_vel`, `safety_stop` and `planner/goal_pose`. A replay run will need:

- A replay service that moves the stamps to the present. Without that, the times that start at the stamp mean nothing.
- A way to hold back the recorded commands, and a unit that is off the robot or has its robot bridge stopped.
- A recording whose `fusion/lidar` clouds hold `vision_class`, and the exact replay command, written in the report.

## Run one configuration

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page lidar --viewers 1 \
  --network wired --browser demo-laptop --model npu --scan-rate 10 \
  --out results/2026-12-29
```

The tool opens the page in a Chrome window with an empty profile, chooses Vision Class on the LiDAR page, warms up for one minute and measures for two, three times over. That takes about ten minutes. It closes the windows after each measurement and prints the tables at the end.

| Option | Meaning |
|---|---|
| `--source` | `replay` or `live` |
| `--page` | `lidar`, `navigation` for the Navigation page in its 3D layout, or `none` for no viewer |
| `--page-path` | Path of another page, which may have parameters of its own: `'/navigation?layout=3d&quality=low'`. The page must provide `window.streamTiming` |
| `--format` | `plain` or `packed`, the form in which the page should ask for point clouds. The tool adds `format=packed` to the page's address, which has an effect only on a page that supports it, and removes a `format` that `--page-path` has. The Navigation page always asks for packed scans, whatever this option says |
| `--viewers` | Number of windows, all on this computer. `0` is the same as `--page none` |
| `--network` | `wired`, `wifi` or `poor`. The tool does not change the network; the name decides which targets apply |
| `--browser` | A name for the computer |
| `--model` | `npu` or `ara240` |
| `--scan-rate` | Scans a second from the LiDAR. `--network poor` needs it. Without it, the tool takes the median gap between the scans that arrived, which is too long when many are missing, and the report never gives `met` for the scans decoded |
| `--warmup`, `--duration`, `--repeats` | 60 s, 120 s and 3 unless given |
| `--rate-topics` | Topics whose rates are measured |
| `--docroot` | Directory of the web UI on the device, if it is not the usual one. It is only read for the version |

`--source`, `--network`, `--browser` and `--model` are names kept with the results. Use the same names and the same `--duration` in every run that will be compared.

Start each comparison with a run without a viewer. The targets for websrv's CPU and for the rates are differences from it:

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page none \
  --network wired --browser demo-laptop --model npu \
  --out results/2026-12-29
```

To see what packed point clouds change, make the same runs with `--format packed` and put the results in the same directory. The report then has a table with plain and packed side by side for each configuration that was run in both forms. A run counts as packed only if the `report()` of every page has `format: 'packed'`, which a page may say only if every scan was packed. Otherwise it is shown as plain, with a warning. The Navigation page asks for packed scans in every run, so its runs are shown as packed without `--format packed`, and have no plain runs to stand beside.

A page keeps the times of its newest 20 000 scans, which is 33 minutes at 10 scans a second. After a longer run, the report warns that the record was full and counts from the first scan in it.

For memory and heat, make one long run:

```bash
python tools/stream-bench/stream_bench.py run \
  --url https://DEVICE --ssh torizon@DEVICE \
  --source live --page lidar --viewers 1 \
  --network wired --browser demo-laptop --model npu --scan-rate 10 \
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

The report warns when a run that is not named `poor` was made with an ingress rule or a network emulator in place on your computer.

## Size and rate of topics

```bash
python tools/stream-bench/stream_bench.py topics --url https://DEVICE --duration 30 \
  fusion/lidar costmap/costmap costmap/obstacles planner/plan camera/h264
```

With `--format packed`, the tool asks for packed point clouds on `fusion/lidar`, `fusion/occupancy`, `fusion/radar`, `lidar/clusters`, `lidar/points`, `radar/clusters` and `radar/targets`, and confirms each one. It asks for every other topic as without the option, because websrv turns the WebSocket compression off on a connection with `format=packed`, whatever the topic. The bodies of packed clouds are compressed, so `Mbit/s` is then close to `Mbit/s received`.

`Mbit/s` counts the messages and `Mbit/s received` what crossed the connection, which is less when websrv compresses the connection, with `--compress`. Each topic is a connection of its own, so don't measure topics during a run.

## Write the report

```bash
python tools/stream-bench/stream_bench.py report results/2026-12-29 > results/2026-12-29/tables.md
```

To compare websrv's CPU with an earlier day, name its results too: `report results/NEW --baseline results/OLD`. Without a baseline, that target is `not measured`. The report refuses result files whose `version` is not the tool's own, so make the runs you compare with the same version of the tool.

Copy [REPORT-TEMPLATE.md](REPORT-TEMPLATE.md), fill in its first section, and paste the tables in. Keep the result files with the report: they hold every scan and can be read again.

## Read the results

- **Published to decoded** is measured from the moment websrv received the scan. The time from the LiDAR to websrv, which includes fusion, is `Stamp to received by websrv`.
- **Scans decoded** is compared with the number of periods of the LiDAR in the run. A scan that fusion left out, that is missing from the recording, or that Zenoh dropped counts as missing. If only such scans are missing, the target is `not decided`. So is a target that would be met in a run without `--scan-rate`, or that one of the repeats does not meet. A scan that websrv received and skipped for a viewer counts as published: if one viewer did not decode more than 1% of the scans that arrived or were skipped, the target is `missed`, also when the others fill the periods. Skipped scans are left out of the verdict when a page's record of scans was full.
- **Scans websrv skipped for a viewer** is given for the connection to the page's topic that missed the most, as a range. websrv logs how many point clouds a connection skipped and in how long, at most every 10 s and when the connection closes. The low end adds up the messages that lie within the measurement, and the high end also those that reach over its start or end. The start and the end are known to within the time it takes to read the device's clock around them, and that is part of the range. The verdict uses the low end. The number is not given when `--rate-topics` names the page's topic, because the tool's own connection is then among those counted. The tool reads the journal 6 s after it has closed the pages, so that the last message is in it. A websrv that keeps point clouds in a queue does not log them as skipped scans, but among the messages lost from full queues.
- **websrv CPU for the first viewer** is the increase over the run with no viewer.
- **Point cloud for each viewer, after decompression** counts the bytes the page was given. When websrv compresses the topic, fewer crossed the network. The report also gives what the device sent on its busiest interface, for all connections together.
- **Point cloud for each viewer, as sent** replaces it for packed scans. The body of a packed scan is compressed before websrv sends it and the page counts the message before unpacking it, so this is its size on the network, without the overhead of the protocols. **Sent by the device for each viewer** is given beside it where plain and packed runs are compared: the traffic of one of the device's interfaces above its traffic in the run with no viewer, divided by the number of viewers. It is taken from the interface where that is the most. It includes everything the page receives.
- **Scans written and not decoded** is how many scans websrv had written to a viewer, the last one included, that the page had not decoded by then. A page confirms a packed scan when it has decoded it or found that it can't, and websrv sends no more while two are unconfirmed, so the number is at most 2 for packed scans. The two values are for the page's clock as early and as late as its uncertainty allows. The page doesn't report when it confirmed a scan that it could not decode, so for the low value such a scan counts until it arrived, and for the high one until the next scan was decoded. The target is `missed` if even the low one is over 2, and `met` only if the values are known for every viewer and repeat, with times for at least 99% of the scans. When a page is slow, websrv writes the next scan as soon as a confirmation arrives, which is often within the clock's uncertainty of the decoding. The high value is then 3 and the target `not decided`. So it is when the page rejected scans and only the high value is over 2.
- **Page main thread** gives the longest time from arrival to decoded of all repeats, and is always `not decided`. A page doesn't report which thread decoded its scans: the 3D layout of the Navigation page does it in a worker. The time of a packed scan also includes inflating the body off the main thread and waiting for the scan before it. Browsers report no task under 50 ms, and drawing is not included. Record a performance profile in the browser's developer tools to decide it.
- **Rate of a topic** comes from the stamps of its messages. More than two periods without a message at the start or the end of the run count as missing messages. If a repeat, with or without viewers, has no rate for the topic, the target is `missed` or `not decided`, never `met`.
- **Clock uncertainty** is half of the shortest round trip between the page and websrv. A latency closer than that to its target is `not decided`. So is one that meets its target when a viewer or repeat has no times for more than 1% of its scans or did not decode them.
- **The clock offset is biased on a slow network.** The page finds the offset with small messages on the connection that carries the scans, so the answer waits behind scans already on their way, while the question does not. The offset then comes out too low by up to the stated uncertainty, and so do the times of everything on the page: latencies and `Scans behind` look better than they are.
- **Scans behind** is how many scans before it the page had not yet decoded when websrv received a new one. A period of the LiDAR for which no scan arrived counts as a scan. The report gives the largest number of all repeats, and the range it can have. The low end counts only the scans that arrived, with the page's clock as early as its uncertainty allows. The high end counts every period from the start to the end of the run, with the clock as late. The target is `met` if the high end meets it and every repeat has a range, with times for at least 99% of the scans, `missed` if the low end misses it, and otherwise `not decided`.
- **Memory of the viewer's Chrome processes** compares the median of the last quarter of a long run with that of the first, and allows 10% more. It covers every process of the Chrome that the tool started for the viewer, with its workers and graphics process, but not memory on a graphics card. On Linux it is the sum of the processes' proportional shares, in which memory that several of them use counts once. On macOS it is the sum of their physical footprints, as `top` gives them. It is `not measured` if the readings don't reach from the start to the end of the run or have a gap of more than a tenth of it. Compare the sizes only between runs on the same system.
- **Page's own heap, without workers** is what the page itself reports. The Navigation page keeps its scans in a worker, so they are not in it. It is `for information` when the processes were measured for every viewer, and decides the target only when they were not. Its readings must cover the run in the same way, for every viewer.
- Several windows on one computer share its processor, graphics and network. Compare frame times only between runs with the same number of windows.
- Replay loads the device itself. Compare replay runs with each other, and take the effect on the robot from live runs.

The report starts with warnings when the versions differ between the files, which includes a service that ran in only some of them, when scans have no timing, when scans seem to arrive before websrv received them, when a page's record of scans was full, when traffic rules were in place, or when a run had no visible window.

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

Add `--format packed` for packed point clouds. `--local` reads this computer instead of a device, and the traffic for each viewer is then `not measured`. `--headless` opens no window and is meant for trying the tool only.

## Tests

```bash
python -m unittest discover -s tools/stream-bench/tests -t tools/stream-bench
```
