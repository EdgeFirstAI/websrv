# Pack Timing

Times the packing of recorded point clouds and the compression of the packed messages, each on its own, on one CPU core. Use it on the device to compare the ways to compress them.

It is a separate crate, so the other compressors are not part of websrv. The packing and the compression in the row `As websrv` are websrv's own source, `src/packed_cloud/`.

## Build

From this directory, for the device:

```bash
cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.31
```

The program is `target/aarch64-unknown-linux-gnu/release/pack-timing`. It needs nothing else on the device.

## Run

```bash
pack-timing [--published] [--core N] [--repeats N] [--interval MS] [--rate HZ] <DIRECTORY>
```

The directory holds the scans: every `.cdr` file is one `sensor_msgs/msg/PointCloud2` message as published. Before it times anything, the program checks that the scalar and the NEON packing give the same bytes for each scan, and stops if they don't.

With `--published` it does not pack anything. The files can then be messages of any type, and it times compressing them as they are, the way websrv compresses the topics that it sends compressed. Use one directory for each topic, with messages that follow each other, because a connection's compressor remembers the messages before.

| Option | Default | Meaning |
|---|---|---|
| `--published` | off | Only compress the messages as published |
| `--core` | 3 | The core it runs on |
| `--repeats` | 5 | How often each method goes through the scans |
| `--interval` | 0 | Milliseconds from one scan to the next. With 100, the caches hold as little of the last scan as they do in websrv at 10 Hz |
| `--rate` | 10 | Scans a second assumed by the bandwidth and load columns |

## Result

The output is a Markdown table. Times are CPU time of the one thread, so other programs on the core don't count, although they do slow it through the shared caches. The last column is the mean time as a share of one core at `--rate`.

| Rows | What is timed |
|---|---|
| `Pack, scalar` and `Pack, NEON` | Packing alone |
| `zlib-rs level L, window W` | Deflating packed scans as one WebSocket connection does, with a window of 2^W bytes |
| `miniz_oxide level L` | The same with the other deflate implementation, whose window is always 32 kB. Its times include filling the output buffer with zeros, 16 KiB at a time |
| `nothing carried` | The compressor starts afresh for each scan |
| `As websrv, level 1` | Compressing the packed scans with websrv's own code, which it does once for all viewers |
| `zstd level 1` | Compressing each packed scan on its own with zstd |
| `Plain scan` | Deflating the scan as published, for comparison |

With `--published` the rows are the size as published and both deflate implementations at level 1, with and without the messages before carried over.

## Tests

`cargo test` runs the tests of the packing. Without an aarch64 computer, the NEON packing can be tested with QEMU:

```bash
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu" cargo test --target aarch64-unknown-linux-gnu
```
