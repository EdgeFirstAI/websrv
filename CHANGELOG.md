# Changelog

All notable changes to Maivin WebSrv will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `POST /api/navigation/goal` sets the navigation planner's goal and `DELETE /api/navigation/goal` clears it. websrv publishes the goal as a CDR `geometry_msgs/PoseStamped` on the Zenoh key `planner/goal_pose`; a pose with an empty `frame_id` stands for no goal. `POST` takes `{"frame_id", "x", "y", "yaw"}` in metres and radians, answers `200` with the published pose, and rejects an invalid body with `400` and `{"error": "..."}`. `DELETE` answers `204`.
- `POST /api/navigation/mode` switches the navigation controller between its preview mode, in which paths are planned and the robot is not driven, and its drive mode (EDGEAI-3241). The body is `{"mode": "preview"}` or `{"mode": "drive"}`; websrv publishes the mode as a CDR `std_msgs/UInt8` on the Zenoh key `controller/mode` and answers `204`, or `400` with `{"error": "..."}` for another body.
- `POST /api/navigation/stop` holds the navigation controller's operator stop and `DELETE /api/navigation/stop` releases it (EDGEAI-3241). websrv publishes a CDR `std_msgs/Bool` on the Zenoh key `controller/stop`, `true` for held, and answers `204`. A body sent with `POST` is not read.
- `GET /api/topics/status` samples the navigation topics from start-up: `costmap/costmap`, `costmap/obstacles`, `costmap/status`, `costmap/timing`, `planner/plan`, `planner/corridor`, `planner/status`, `planner/goal` and `planner/timing`.
- edgefirst-schemas 4.2 dependency, which encodes the goal message.
- `/api/rt/<topic>?timing=true` reports when websrv handled each point cloud. After each message whose Zenoh encoding names the schema `sensor_msgs/msg/PointCloud2`, websrv sends the text message `{"timing":{"sec","nanosec","received_ns","written_ns"}}` with the cloud's stamp and the device times at which it was received from Zenoh and written to the connection. On such a connection, on any topic, `{"ping":<number>}` is answered with `{"pong":<the same number>,"device_ns"}`, at most 4 times a second; text over 256 bytes is ignored. Connections without the parameter are unchanged.
- `tools/stream-bench/` measures a point cloud's trip from websrv to the screen, with the load on the device and the browser, and compares the results with the streaming targets. With `--format packed` it measures packed point clouds, and its report shows them beside plain ones.
- `/api/rt/<topic>?format=packed` sends each point cloud in a packed form: positions as differences of 16-bit steps of 2 mm, or more for a cloud that reaches beyond 65 m, and every value split into its bytes. The values are compressed as one raw deflate stream unless `compress=false` is given, and the connection does not use permessage-deflate, also on a topic without point clouds. The client confirms each cloud with `{"ack":{"sec","nanosec"}}`; while two are unconfirmed websrv sends no other, and then continues with the newest. A cloud is packed and compressed once for all connections. A cloud that can't be packed is sent as published. Connections without the parameter, and paths with a wildcard, are unchanged.
- `--packed-compression-level` (`PACKED_COMPRESSION_LEVEL`) sets the deflate level of packed point clouds.
- `tools/pack-timing/` times the packing and compression of recorded point clouds on one core. With `--published` it times the compression of the messages of any topic.

### Changed

- A client of `/api/rt/<topic>` that falls behind on a point cloud continues with the newest one. Each connection holds the cloud being sent and at most one waiting for each Zenoh key, which a newer cloud of that key replaces, instead of a queue of 64 messages. This applies to every message whose Zenoh encoding names the schema `sensor_msgs/msg/PointCloud2`; video and other topics keep their queue. The clouds a connection skipped are counted and logged at most every 10 s and when it closes, with the number of the connection, its topic and the time in which they were skipped. With a wildcard, the first 16 keys that send clouds get a waiting place and further ones use the queue.
- All clients of a topic share one Zenoh subscriber, declared for the first and undeclared after the last, and one copy of each message, instead of a subscriber and a copy for each client.
- When a topic's Zenoh subscriber ends, a client of `/api/rt/<topic>` has 5 s in all to take its queued messages, the waiting point clouds and the close frame, instead of 5 s for each of them. This applies to every connection, video included. A packed point cloud that waits for a confirmation is still sent if the confirmation comes within that time, except when websrv shuts down.
- The log message for a client that overflowed its queue names the connection and its topic and says that it resumes with the oldest message still queued.
- `POST /api/services/status` reads the state of every requested service from one `systemctl show` process, and asks about a service's alternate name (with or without the `edgefirst-` prefix) only when its own name has no unit. It used to start three or four `systemctl` processes per service; a request for ten services now takes about 0.2 s on the device instead of 1.2 s. The reported states are unchanged for service names; a name with a wildcard that matches an enabled unit now reports `enabled` instead of `unknown`.
- Obstacle point cloud topics (`costmap/obstacles`, `costmap/obstacles/dynamic`, any topic whose name contains `costmap/obstacles`) are served without permessage-deflate, like LiDAR point clouds. Deflate shrank an obstacle cloud by about a third and was most of the compression time spent on a Navigation page's streams.

### Fixed

- Updated Zenoh to 1.10.2, which fixes a deadlock in 1.10.0 and 1.10.1. It could leave websrv running without answering any request when several Zenoh peers connected at the same time, for example at start-up.

### Security

- Every state-changing request (any method other than `GET`, `HEAD` and `OPTIONS`) and every WebSocket upgrade that a browser makes for a page of another site is answered `403` before its handler runs: a request whose `Sec-Fetch-Site` header is anything other than `same-origin` or `none`, or, without that header, whose `Origin` is not `https` or differs from its `Host`. A page of another site could otherwise send a `POST` that needs no preflight, such as starting or stopping a recording or holding the navigation controller's stop, and could open `/api/rt/<topic>` and read the camera video and the other streams, from a browser that reaches the unit. Requests without those headers, as scripts and `curl` send, and the web UI's own requests are served as before.
- websrv has no authentication on any route, including the navigation routes added here: anyone who can reach it can change service settings, start and stop services and recordings, set or clear the planner's goal, switch the controller to its drive mode, and hold or release its stop. Keep a unit on a closed private network. Authentication is tracked in EDGEAI-3229.

## [4.4.1] - 2026-10-21

### Fixed

- LiDAR point cloud topics (`lidar/points`, `lidar/clusters`, `fusion/lidar`, any topic whose name contains `lidar`) are served without permessage-deflate, like H.264 and JPEG. Deflate shrank an Ouster cloud by only about 15% but took close to the whole 100 ms frame period on the device, so browsers received fewer than 10 clouds per second and fell further behind until the camera page dropped its LiDAR overlay.
- A `/api/rt` WebSocket closes (code 1001) when its Zenoh subscriber ends, so the client reconnects with a new subscriber instead of staying connected to a socket that no longer receives data.

## [4.4.0] - 2026-10-05

### Added

- `GET /api/topics/status` reports which topics are publishing. websrv samples the `/api/rt` topics the web UI uses at start-up and every 10 s, holding each subscriber only until its first sample or for at most 2 s, and also counts samples forwarded by open `/api/rt` bridges. Each topic reports `available` (seen within the last 15 s) and `last_seen_ms` (`null` before the first sighting), and the response gives `refresh_ms` and `last_cycle_ms`. The optional `topics=a,b` parameter limits the response to those topics and adds unknown ones to the sampled set until they go 60 s unrequested; wildcards and the admin space are rejected with `400`. Rate and bandwidth metrics are planned once zero-copy shared-memory publishing makes continuous subscription cheap.

### Changed

- Updated edgefirst-client to 2.16.1 and refreshed locked dependencies.

## [4.3.0] - 2026-10-05

### Fixed

- Recording duration and per-topic FPS in the recordings list exclude wall-clock steps taken during the recording. Files from recorders that write `clock_sync` metadata take steps only from their `clock_step` metadata, so a pause in the data still counts toward the duration; older files fall back to detecting jumps over 5 s.
- Recordings without a summary section (power loss, crash) now report topics, duration and FPS instead of an empty entry.
- Per-topic FPS in the recordings list is computed over each topic's own span, so topics that start recording later than others no longer read low.

### Added

- `clock_steps` in each `/api/recordings` file entry: the number of clock steps excluded from the duration.
- `scanning` in each `/api/recordings` file entry: `true` while a recording without a summary is being scanned in the background, so the listing no longer waits for it; re-request the listing for the result.

### Changed

- Updated all dependencies to their latest releases, including the major upgrades axum-server 0.8, mcap 0.25, sysinfo 0.39 and tower-http 0.7, and zenoh 1.10, edgefirst-client 2.16, tokio 1.53 and rustls 0.23.45. With tower-http 0.7 the web UI's static files carry `ETag` validators and answer conditional requests with `304 Not Modified`.

## [4.2.0] - 2026-09-07

### Fixed

- `POST /api/config/{service}` can now add keys that are missing from a service
  configuration file and activate keys that ship commented out, instead of
  silently returning 200 OK having written nothing. This unblocked the LiDAR
  settings page, since `lidarpub.default` ships 19 of its 26 keys commented
  (EDGEAI-1402).
- Numbers, booleans and arrays submitted to the config API are now written
  correctly instead of being replaced with an empty value. Space-separated
  values such as `TF_VEC` and `AZIMUTH` round-trip losslessly through
  `GET` followed by `POST` (EDGEAI-1402).
- The `fileName` field the web UI posts alongside config values is no longer
  treated as a setting (EDGEAI-1402).
- Lines beginning with `;` are now recognised as comments, matching systemd's
  own `EnvironmentFile` parser. `GET` no longer returns them as settings named
  `;KEY`, which made posting back an unmodified `GET` response fail the whole
  save, and activating a `;`-commented key now inserts the value below that
  line instead of appending a duplicate (EDGEAI-1402).
- Configuration files are written atomically, so an interrupted save can no
  longer leave a truncated file that prevents the service from starting
  (EDGEAI-1402).
- `check_service_status` now checks the exit status of `systemctl restart`
  instead of only whether the process could be spawned. A unit that fails to
  come back up after a config change now returns an error naming the unit and
  its stderr, instead of a `restarted: true` response for a restart that
  never actually succeeded (EDGEAI-1402).

### Added

- `POST /api/config/{service}` returns a JSON report naming the disposition of
  every submitted key — `updated`, `inserted`, `appended`, `unset` or
  `unchanged` — plus any keys that matched nothing in the file (EDGEAI-1402).
- `--config-dir` / `CONFIG_DIR` selects the directory holding service
  configuration files, defaulting to `/etc/default` (EDGEAI-1402).

### Changed

- `POST /api/config/{service}` now rejects the entire request with 400 if any
  key or value is invalid, leaving the file untouched, and returns 404 rather
  than 500 when the service has no configuration file. Values containing
  newlines or control characters are refused, since they would inject
  additional lines into a file systemd feeds to services running as root
  (EDGEAI-1402).
- The service is no longer restarted when a save changes nothing (EDGEAI-1402).
- Configuration lines are written as `KEY="value"` without spaces around `=`,
  matching the convention documented in the shipped `.default` files
  (EDGEAI-1402).
- `POST /api/config/{service}` now responds with `application/json` instead of
  `text/plain`, including for a malformed body or a missing `Content-Type`,
  which previously bypassed the handler and answered in `text/plain`
  (EDGEAI-1402).
- `POST /api/config/{service}` refuses keys that name a loader or
  language-runtime variable — anything beginning `LD_`, plus `PATH`, `ENV`,
  `IFS`, `BASH_ENV`, `SHELLOPTS`, `GLIBC_TUNABLES`, `PYTHONPATH`,
  `PYTHONHOME`, `PYTHONSTARTUP`, `PERL5LIB` and `NODE_OPTIONS`. These are read
  before a service's own code runs, and since most units run as root and a
  successful save restarts the unit, an appended `LD_PRELOAD=` line would be
  code execution as root. They appear in no shipped configuration file, so
  nothing legitimate is refused (EDGEAI-1402).
- `POST /api/config/{service}` now requires the body's `fileName` to match the
  `{service}` URL segment and returns 400 when they disagree. The segment was
  previously ignored, so a request could name one service in the URL and
  rewrite and restart another. Every web UI settings page already posts the
  two in agreement (EDGEAI-1402).

## [4.1.0] - 2026-08-31

### Changed
- Set the Zenoh session namespace to the system hostname and map
  `/api/rt/{topic}` to the bare application key `{topic}` (no extra `rt/`
  segment). Wire keys are `{hostname}/camera/h264` and so on (EDGEAI-1396).

## [4.0.1] - 2026-05-25

### Removed

- Dead `--mask` / `--detect` CLI flags (and matching `MASK` / `DETECT` environment variables) — these defaulted to the legacy `/rt/model/mask_compressed` and `/rt/model/boxes2d` topics that the EdgeFirst `model` service no longer publishes
- `mask_topic` and `detect_topic` fields from the `WebUISettings` JSON returned by `GET /api/config/{service}` — the webui never read these and they would now point at non-existent topics

### Changed

- Documentation: removed `--mask` and `--detect` rows from the CLI argument table in `ARCHITECTURE.md`

## [4.0.0] - 2026-03-10

### Changed

- **BREAKING**: Migrate web framework from actix-web to axum 0.8
- **BREAKING**: Replace OpenSSL with rustls for TLS — removes system OpenSSL dependency
- **BREAKING**: Replace actix-web-actors WebSocket with yawc — adds RFC 7692 permessage-deflate compression
- **BREAKING**: All API endpoints moved under `/api/` prefix with RESTful naming conventions
  - `/start` → `POST /api/recorder/start`
  - `/stop` → `POST /api/recorder/stop`
  - `/recorder-status` → `GET /api/recorder/status`
  - `/current-recording` → `GET /api/recorder/current`
  - `/replay` → `POST /api/replay/start`
  - `/replay-end` → `POST /api/replay/stop`
  - `/replay-status` → `GET /api/replay/status`
  - `/delete` → `DELETE /api/recordings`
  - `/download/{file}` → `GET /api/recordings/download/{file}`
  - `/check-storage` → `GET /api/storage`
  - `/config/service/status` → `POST /api/services/status`
  - `/config/services/update` → `POST /api/services/update`
  - `/config/{service}/details` → `GET /api/config/{service}`
  - `/config/{service}` (POST) → `POST /api/config/{service}`
  - `/rt/{topic}` → `/api/rt/{topic}`
  - `/ws/dropped` → `/api/ws/dropped`
  - `/mcap/` (WebSocket) → `GET /api/recordings` (HTTP JSON)
- Replace MCAP listing WebSocket with HTTP GET endpoint returning JSON
- WebSocket broadcast uses tokio::sync::broadcast channels instead of actix actor mailboxes
- Static files served exclusively from `/*` (no API route conflicts)
- Automatic `.html` extension resolution for clean URLs (e.g., `/config/camera` serves `config/camera.html`)

### Added

- systemd socket activation support via `listenfd` for non-root operation
- WebSocket permessage-deflate compression with `?compress=false` opt-out
- Per-client WebSocket ping/pong keepalive (30s interval) and send timeouts (5s)
- Path traversal protection for MCAP downloads and config file writes
- Input validation for service names in configuration endpoints
- rustls PEM parsing validation in SSL integration tests
- WebSocket compression benchmark test

### Fixed

- WebSocket upgrade errors now return HTTP 500 instead of panicking
- TLS private key parsing returns descriptive error instead of panicking
- Recording start failure now returns HTTP 500 instead of misleading 200
- MCAP file listing moved to `spawn_blocking` to avoid blocking Tokio workers

### Removed

- actix-web, actix-web-actors, actix-web-lab, actix-files dependencies
- OpenSSL dependency (replaced by rustls)
- Embedded `server.pem` fallback certificate (runtime generation via rcgen)
- CDR serialization for dropped-frame error notifications

## [3.8.5] - 2026-03-02

### Fixed

- Return HTTP 404 instead of 500 when storage configuration is missing (no recorder installed)
- MCAP WebSocket listing returns clear "No storage configured" message instead of generic config error
- Service monitor resolves both `edgefirst-<name>` and `<name>` systemd unit names automatically
- Expand environment variables (`$HOME`, `${VAR}`) in STORAGE path from `/etc/default/recorder`

### Changed

- Remove unused Zenoh topic and SSL cert/key options from `websrv.default`

## [3.8.4] - 2026-03-01

### Fixed

- Filter empty `CONNECT` and `LISTEN` environment variables before passing to Zenoh endpoint parser to prevent panics

## [3.8.3] - 2026-03-01

### Fixed

- Default docroot path changed from `/usr/share/webui` to `/usr/share/edgefirst/webui`
- Removed `SYSTEM` variable from `websrv.default` (system mode is configured via systemd unit file)

## [3.8.2] - 2026-02-26

### Changed

- Use short environment variable names for systemd configuration
- Add complete `websrv.default` reference file with all options documented

### Fixed

- Update NOTICE file dependency versions to match current Cargo.lock

### Maintenance

- Update Cargo.lock with latest dependency versions
- Add `.github/copilot-instructions.md` project guidance

## [3.8.1] - 2026-02-03

### Fixed

- Release artifact filenames now use `X.Y.Z` format instead of `vX.Y.Z`

## [3.8.0] - 2026-02-03

### Added

- Graceful shutdown coordination with SIGTERM/SIGINT signal handling
- `ShutdownCoordinator` module for coordinated shutdown of all server components
- Global shutdown token propagation to WebSocket connections and Zenoh subscribers
- `cancel_all_uploads()` and `wait_for_completion()` methods for upload manager shutdown
- Flexible SSL certificate management with auto-generation support
- CLI options for certificate configuration (`--cert-dir`, `--cert`, `--key`, `--generate-cert`)
- Self-signed certificate generation with mDNS hostname in SANs
- TESTING.md documentation for comprehensive testing guide

### Changed

- WebSocket Zenoh listeners now respond to both per-connection and global shutdown signals
- Server performs explicit cleanup of active uploads and Zenoh session on shutdown
- Certificate priority chain: CLI args → cert-dir → auto-generate → embedded fallback
- README.md rewritten with focus on usage and configuration
- ARCHITECTURE.md updated with TLS certificate management section

## [3.7.0] - 2026-01-04

### Added

- Initial open source release
- MCAP upload to EdgeFirst Studio with real-time progress tracking
- EdgeFirst Studio authentication (login/logout/status APIs)
- Background upload worker with power loss recovery
- Extended upload mode with AGTG auto-labeling support
- 80 COCO classes for YOLOX/SAM2 auto-labeling
- SBOM generation and license compliance validation
- Web UI for Maivin platform control
- Real-time data visualization
- MCAP file playback and analysis
- System monitoring and diagnostics
- RESTful API
- WebSocket support

### Changed

- Migrated from Bitbucket to GitHub
- Updated license to Apache-2.0
- SPS v2.1.1 compliance with complete documentation
- Updated to Rust 1.90.0

### Security

- Added security policy and vulnerability reporting process
- Sanitized authentication error messages to prevent information leakage

[Unreleased]: https://github.com/EdgeFirstAI/websrv/compare/v4.4.1...HEAD
[4.4.1]: https://github.com/EdgeFirstAI/websrv/compare/v4.4.0...v4.4.1
[4.4.0]: https://github.com/EdgeFirstAI/websrv/compare/v4.3.0...v4.4.0
[4.3.0]: https://github.com/EdgeFirstAI/websrv/compare/v4.2.0...v4.3.0
