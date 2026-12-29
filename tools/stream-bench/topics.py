# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Topic connections to websrv that record sizes and stamps."""

import asyncio
import contextlib
import json
import ssl
import struct
import time

from websockets.asyncio.client import ClientConnection, connect
from websockets.exceptions import WebSocketException

RECONNECT_S = 1.0
PACKED = b"PCPK"
POINT_CLOUDS = (
    "fusion/lidar",
    "fusion/occupancy",
    "fusion/radar",
    "lidar/clusters",
    "lidar/points",
    "radar/clusters",
    "radar/targets",
)


def insecure_tls():
    """Returns a TLS context that accepts any certificate."""
    context = ssl.create_default_context()
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    return context


def header_stamp(payload):
    """Returns (sec, nanosec) of a packed point cloud or of the
    `std_msgs/Header` that starts a CDR message, or (None, None) if there is
    none."""
    if payload.startswith(PACKED):
        return struct.unpack_from("<iI", payload, 8) if len(payload) >= 16 else (None, None)
    if len(payload) < 12 or payload[0] != 0 or payload[1] > 1:
        return None, None
    sec, nanosec = struct.unpack_from("<iI" if payload[1] else ">iI", payload, 4)
    return (sec, nanosec) if nanosec < 1_000_000_000 else (None, None)


def ack(payload):
    """Returns the message that confirms a packed point cloud."""
    sec, nanosec = header_stamp(payload)
    return json.dumps({"ack": {"sec": sec, "nanosec": nanosec}})


class CountingConnection(ClientConnection):
    """A client connection that counts the bytes it receives, before any
    decompression."""

    wire_bytes = 0

    def data_received(self, data):
        self.wire_bytes += len(data)
        super().data_received(data)


class TopicTap:
    """Receives one topic and keeps the size and stamp of each message.

    With `packed`, it asks for packed point clouds and confirms each one.
    `compress` then says whether their bodies are compressed. Use it for topics
    with point clouds only: websrv compresses no other message on such a
    connection.
    """

    def __init__(self, base_url, topic, compress=False, packed=False):
        scheme, host = base_url.split("://", 1)
        self.topic = topic
        self.url = (
            f"{'wss' if scheme == 'https' else 'ws'}://{host.rstrip('/')}/api/rt/{topic}/"
            f"?compress={str(compress).lower()}{'&format=packed' if packed else ''}"
        )
        self.compression = "deflate" if compress else None
        self.tls = insecure_tls() if scheme == "https" else None
        self.messages = []
        self.wire_bytes = 0
        self.connection = None
        self.disconnects = 0

    def reset(self):
        """Forgets what was received so far."""
        self.messages = []
        self.disconnects = 0
        self.wire_bytes = 0
        if self.connection:
            self.connection.wire_bytes = 0

    def total_wire_bytes(self):
        """Returns the bytes received since the last reset, with framing."""
        return self.wire_bytes + (self.connection.wire_bytes if self.connection else 0)

    async def run(self):
        """Receives until cancelled, connecting again when the connection ends."""
        while True:
            try:
                async with connect(
                    self.url,
                    ssl=self.tls,
                    compression=self.compression,
                    max_size=None,
                    proxy=None,
                    create_connection=CountingConnection,
                ) as connection:
                    self.connection = connection
                    async for payload in connection:
                        self._record(payload)
                        if payload[:4] == PACKED:
                            await connection.send(ack(payload))
            except (OSError, WebSocketException):
                pass
            finally:
                if self.connection:
                    self.wire_bytes += self.connection.wire_bytes
                    self.connection = None
            self.disconnects += 1
            await asyncio.sleep(RECONNECT_S)

    def _record(self, payload):
        if isinstance(payload, str):
            return
        sec, nanosec = header_stamp(payload)
        self.messages.append(
            {
                "atMs": time.monotonic() * 1000,
                "bytes": len(payload),
                "sec": sec,
                "nanosec": nanosec,
            }
        )


@contextlib.asynccontextmanager
async def running(taps):
    """Runs `taps` for the length of the context."""
    tasks = [asyncio.create_task(tap.run()) for tap in taps]
    try:
        yield taps
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
