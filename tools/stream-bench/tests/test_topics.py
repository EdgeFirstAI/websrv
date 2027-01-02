# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

import asyncio
import json
import struct
import unittest

import topics
from websockets.asyncio.server import serve


def message(sec, nanosec, order="<"):
    return bytes([0, order == "<", 0, 0]) + struct.pack(order + "iI", sec, nanosec) + b"rest"


def packed(sec, nanosec):
    return b"PCPK" + bytes([1, 0, 57, 0]) + struct.pack("<iI", sec, nanosec) + bytes(80)


class HeaderStampTest(unittest.TestCase):
    def test_reads_the_stamp_of_a_packed_cloud(self):
        self.assertEqual(topics.header_stamp(packed(-5, 7)), (-5, 7))
        self.assertEqual(topics.header_stamp(packed(-5, 7)[:15]), (None, None))

    def test_reads_both_byte_orders(self):
        self.assertEqual(topics.header_stamp(message(-5, 999_999_999)), (-5, 999_999_999))
        self.assertEqual(topics.header_stamp(message(7, 8, ">")), (7, 8))

    def test_refuses_what_is_not_a_header(self):
        for payload in (b"", b"\0\1\0\0\1\2\3", b"\5" * 40, message(1, 1_000_000_000)):
            self.assertEqual(topics.header_stamp(payload), (None, None))


class TapTest(unittest.IsolatedAsyncioTestCase):
    async def test_counts_a_refused_connection_and_tries_again(self):
        attempts = []

        def refuse(connection, request):
            attempts.append(request.path)
            return connection.respond(404, "")

        topics.RECONNECT_S, before = 0.01, topics.RECONNECT_S
        self.addCleanup(setattr, topics, "RECONNECT_S", before)
        async with serve(lambda _: None, "127.0.0.1", 0, process_request=refuse) as server:
            port = server.sockets[0].getsockname()[1]
            tap = topics.TopicTap(f"http://127.0.0.1:{port}", "missing")
            async with topics.running([tap]), asyncio.timeout(5):
                while len(attempts) < 3:
                    await asyncio.sleep(0.01)
        self.assertGreaterEqual(tap.disconnects, 2)
        self.assertEqual(tap.messages, [])

    async def test_confirms_packed_clouds_and_no_others(self):
        paths, answers = [], []

        async def handler(connection):
            paths.append(connection.request.path)
            for payload in (message(1, 0), packed(2, 5), "text", packed(3, 6)):
                await connection.send(payload)
            async for answer in connection:
                answers.append(json.loads(answer))

        async with serve(handler, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            tap = topics.TopicTap(f"http://127.0.0.1:{port}", "fusion/lidar", True, True)
            async with topics.running([tap]), asyncio.timeout(5):
                while len(answers) < 2:
                    await asyncio.sleep(0.01)
        self.assertEqual(paths, ["/api/rt/fusion/lidar/?compress=true&format=packed"])
        self.assertEqual([m["sec"] for m in tap.messages], [1, 2, 3])
        self.assertEqual(
            answers, [{"ack": {"sec": 2, "nanosec": 5}}, {"ack": {"sec": 3, "nanosec": 6}}]
        )

    async def test_records_and_connects_again(self):
        paths = []

        async def handler(connection):
            paths.append(connection.request.path)
            await connection.send("text is not recorded")
            await connection.send(message(len(paths), 0) + bytes(10_000))
            await connection.close()

        topics.RECONNECT_S, before = 0.01, topics.RECONNECT_S
        self.addCleanup(setattr, topics, "RECONNECT_S", before)
        async with serve(handler, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            tap = topics.TopicTap(f"http://127.0.0.1:{port}/", "costmap/status")
            async with topics.running([tap]), asyncio.timeout(5):
                while len(tap.messages) < 2:
                    await asyncio.sleep(0.01)
        self.assertEqual(paths[0], "/api/rt/costmap/status/?compress=false")
        self.assertEqual([m["sec"] for m in tap.messages[:2]], [1, 2])
        self.assertEqual(tap.messages[0]["bytes"], 10_016)
        self.assertGreaterEqual(tap.disconnects, 1)
        self.assertGreater(tap.total_wire_bytes(), 20_032)
        tap.reset()
        self.assertEqual((tap.messages, tap.total_wire_bytes()), ([], 0))
