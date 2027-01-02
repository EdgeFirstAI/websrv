# Maivin WebSrv

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Build Status](https://github.com/EdgeFirstAI/websrv/actions/workflows/build.yml/badge.svg)](https://github.com/EdgeFirstAI/websrv/actions/workflows/build.yml)
[![Test Status](https://github.com/EdgeFirstAI/websrv/actions/workflows/test.yml/badge.svg)](https://github.com/EdgeFirstAI/websrv/actions/workflows/test.yml)

HTTPS web server for the EdgeFirst Maivin platform, providing real-time visualization, MCAP recording management, and EdgeFirst Studio integration.

## Quick Start

```bash
# Build
cargo build --release

# Run with default settings (requires root for ports 80/443)
sudo ./target/release/edgefirst-websrv

# Run on non-privileged ports
./target/release/edgefirst-websrv --https-port 8443 --http-port 8080
```

Navigate to `https://localhost:8443` (or `https://<hostname>.local:8443` for mDNS).

## WebUI Setup

### Using EdgeFirstAI/webui (Default)

The server serves static files from `--docroot` (default: `/usr/share/webui`).

```bash
# Clone and build the WebUI
git clone https://github.com/EdgeFirstAI/webui.git
cd webui && npm install && npm run build

# Run websrv with WebUI
edgefirst-websrv --docroot /path/to/webui/dist
```

### Custom Web Content

Serve your own HTML/CSS/JavaScript by pointing `--docroot` to your content directory:

```bash
edgefirst-websrv --docroot /var/www/myapp
```

## Configuration

### SSL/TLS Certificates

The server requires HTTPS for browser features like WebGL and hardware video decoding.

**Certificate Priority**:
1. User-provided via `--cert` and `--key`
2. Existing certificate in `--cert-dir`
3. Auto-generated self-signed certificate (saved to `--cert-dir`)
4. Embedded fallback certificate

**Auto-generated certificates** include the device hostname in Subject Alternative Names (SANs), providing a good experience with mDNS `.local` hostnames.

```bash
# Use auto-generated certificate (default)
edgefirst-websrv --cert-dir /etc/edgefirst/ssl

# Use custom certificate
edgefirst-websrv --cert /path/to/cert.crt --key /path/to/key.pem

# Force regenerate certificate
edgefirst-websrv --generate-cert
```

### Ports

```bash
# Default (requires root)
edgefirst-websrv  # HTTPS:443, HTTP:80

# Non-privileged ports
edgefirst-websrv --https-port 8443 --http-port 8080
```

HTTP automatically redirects to HTTPS.

### Storage

```bash
# Set MCAP storage path
edgefirst-websrv --storage-path /data/recordings
```

### Environment Variables

All CLI options can be set via environment variables:

```bash
HTTPS_PORT=8443 HTTP_PORT=8080 CERT_DIR=/etc/ssl edgefirst-websrv
```

## CLI Reference

| Option | Environment | Default | Description |
|--------|-------------|---------|-------------|
| `--docroot` | `DOCROOT` | `/usr/share/webui` | Web document root |
| `--https-port` | `HTTPS_PORT` | `443` | HTTPS port |
| `--http-port` | `HTTP_PORT` | `80` | HTTP port (redirects to HTTPS) |
| `--cert-dir` | `CERT_DIR` | `/etc/edgefirst/ssl` | Certificate directory |
| `--cert` | `CERT` | - | Certificate file path |
| `--key` | `KEY` | - | Private key file path |
| `--generate-cert` | - | `false` | Force regenerate certificate |
| `--storage-path` | `STORAGE_PATH` | `.` | MCAP storage directory |
| `--system` | `SYSTEM` | `false` | Run in system mode |
| `--config-dir` | `CONFIG_DIR` | `/etc/default` | Service configuration directory |
| `--packed-compression-level` | `PACKED_COMPRESSION_LEVEL` | `1` | Deflate level of packed point clouds, 1 (fastest) to 9 (smallest) |

Run `edgefirst-websrv --help` for full options.

A WebSocket connection to `/api/rt/<topic>?format=packed` gets [packed point clouds](ARCHITECTURE.md#packed-point-clouds) and never uses permessage-deflate, whatever the topic. Ask for it on point cloud topics only: other topics would arrive uncompressed.

## Documentation

- [ARCHITECTURE.md](ARCHITECTURE.md) - System design and component overview
- [TESTING.md](TESTING.md) - Testing guide and procedures
- [Stream benchmark](tools/stream-bench/README.md) - How to measure point cloud streaming from the device to the browser
- [Pack timing](tools/pack-timing/README.md) - How to time the packing and compression of recorded point clouds on the device
- [EdgeFirst Documentation](https://doc.edgefirst.ai/latest/maivin/) - Platform documentation

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## License

Copyright 2025 Au-Zone Technologies Inc.

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for details.

## Security

The web server has no authentication on any route. Anyone who can reach it can change service settings, start and stop services and recordings, set or clear the navigation planner's goal, switch the navigation controller to its drive mode, and hold or release its stop. Keep a unit on a closed private network.

For security vulnerabilities, see [SECURITY.md](SECURITY.md).
