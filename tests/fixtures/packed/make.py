#!/usr/bin/env python3
# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Writes the packed point cloud fixtures next to this file. See README.md."""

import hashlib
import math
import random
import struct
import zlib
from pathlib import Path

HERE = Path(__file__).parent
TYPES = {"INT8": 1, "UINT8": 2, "INT16": 3, "UINT16": 4, "INT32": 5, "UINT32": 6}
TYPES |= {"FLOAT32": 7, "FLOAT64": 8}
FORMATS = " bBhHiIfd"
NAN = math.nan
INF = math.inf


class Cloud:
    """A point cloud. `fields` holds (name, offset, type, count) and `points` a
    tuple for each point with the values of the fields in order."""

    def __init__(self, fields, points, point_step=None, stamp=(1798578000, 250000000), **options):
        self.fields = [(name, offset, TYPES[kind], count) for name, offset, kind, count in fields]
        self.points = points
        ends = [offset + self.width(kind, count) for _, offset, kind, count in self.fields]
        self.point_step = point_step or max(ends)
        self.stamp = stamp
        self.frame = options.get("frame", "lidar")
        self.height = options.get("height", 1)
        self.row_padding = options.get("row_padding", 0)
        self.big_endian = options.get("big_endian", False)

    @staticmethod
    def width(kind, count):
        return struct.calcsize(FORMATS[kind]) * count

    def values(self, name):
        """Returns the values of one field, one tuple for each point."""
        index = 0
        for field, _, _, count in self.fields:
            if field == name:
                return [point[index : index + count] for point in self.points]
            index += count
        raise KeyError(name)

    def cdr(self):
        """Returns the cloud as a little-endian CDR `sensor_msgs/msg/PointCloud2`."""
        out = bytearray()

        def put(kind, value):
            out.extend(bytes(-len(out) % struct.calcsize(kind)))
            out.extend(struct.pack("<" + kind, value))

        def put_text(text):
            data = text.encode() + b"\0"
            put("I", len(data))
            out.extend(data)

        width = len(self.points) // self.height
        row_step = width * self.point_step + self.row_padding
        put("i", self.stamp[0])
        put("I", self.stamp[1])
        put_text(self.frame)
        put("I", self.height)
        put("I", width)
        put("I", len(self.fields))
        for name, offset, kind, count in self.fields:
            put_text(name)
            put("I", offset)
            put("B", kind)
            put("I", count)
        put("B", self.big_endian)
        put("I", self.point_step)
        put("I", row_step)
        put("I", self.height * row_step)
        order = ">" if self.big_endian else "<"
        for row in range(self.height):
            for point in self.points[row * width : (row + 1) * width]:
                data = bytearray(b"\xee" * self.point_step)
                index = 0
                for _, offset, kind, count in self.fields:
                    values = point[index : index + count]
                    struct.pack_into(f"{order}{count}{FORMATS[kind]}", data, offset, *values)
                    index += count
                out.extend(data)
            out.extend(b"\xdd" * self.row_padding)
        put("B", all(math.isfinite(v) for axis in "xyz" for (v,) in self.values(axis)))
        return bytes([0, 1, 0, 0]) + bytes(out)

    def packed(self):
        """Returns the packed form of the cloud."""
        axes = [[as_float32(value) for (value,) in self.values(axis)] for axis in "xyz"]
        finite = [abs(value) for axis in axes for value in axis if math.isfinite(value)]
        step_um = 2000
        while finite and steps(max(finite), step_um) > 32767:
            step_um *= 2
        others = [field for field in self.fields if field[0] not in ("x", "y", "z")]

        entries = b"".join(
            struct.pack("<BBB", kind, count, len(name.encode())) + name.encode()
            for name, _, kind, count in others
        )
        frame = self.frame.encode()
        length = 26 + len(frame) + 1 + len(entries)
        out = bytearray(b"PCPK")
        out += struct.pack("<BBH", 1, 0, length)
        out += struct.pack("<iIII", *self.stamp, len(self.points), step_um)
        out += struct.pack("<H", len(frame)) + frame
        out += struct.pack("<B", len(others)) + entries

        invalid = [not all(map(math.isfinite, point)) for point in zip(*axes)]
        for axis in axes:
            codes = []
            previous = 0
            for value, bad in zip(axis, invalid):
                q = -32768 if bad else steps(value, step_um)
                d = (q - previous + 32768) % 65536 - 32768
                codes.append(2 * d if d >= 0 else -2 * d - 1)
                previous = q
            out += bytes(code & 0xFF for code in codes)
            out += bytes(code >> 8 for code in codes)
        for name, _, kind, count in others:
            rows = [struct.pack(f"<{count}{FORMATS[kind]}", *v) for v in self.values(name)]
            for plane in range(self.width(kind, count)):
                out += bytes(row[plane] for row in rows)
        return bytes(out)


def deflated(packed, change=lambda body: body, after=b""):
    """Returns `packed` with its body changed by `change` and compressed, and
    `after` behind the end of the stream."""
    length = struct.unpack_from("<H", packed, 6)[0]
    compressor = zlib.compressobj(6, zlib.DEFLATED, -15)
    body = compressor.compress(change(packed[length:])) + compressor.flush()
    return packed[:5] + b"\x01" + packed[6:length] + body + after


def as_float32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


def steps(value, step_um):
    """Returns `value` in steps, with halves rounded away from zero."""
    scaled = abs(value) / (step_um / 1e6)
    whole = math.floor(scaled)
    whole += scaled - whole >= 0.5
    return -whole if value < 0 else whole


XYZ = [("x", 0, "FLOAT32", 1), ("y", 4, "FLOAT32", 1), ("z", 8, "FLOAT32", 1)]
LABELS = [
    ("vision_class", 12, "UINT16", 1),
    ("instance_id", 14, "UINT16", 1),
    ("track_id", 16, "UINT32", 1),
]
REFLECT = ("reflect", 20, "UINT8", 1)


def positions(rng, count, reach=20.0):
    """Returns points along rings, as a rotating sensor sees them, with some
    exactly halfway between two steps."""
    points = []
    for i in range(count):
        angle = i * 0.02
        distance = reach * (0.3 + 0.2 * math.sin(i * 0.05)) + rng.uniform(-0.01, 0.01)
        point = (distance * math.cos(angle), distance * math.sin(angle), (i % 32) * 0.1 - 1.2)
        if i % 50 == 7:
            point = (0.125 * (i % 9 - 4), -0.375, 0.625)
        points.append(point)
    return points


def label(rng, i):
    """Returns the class, instance and track of a point."""
    if i % 40 < 12:
        return (1, i // 40 + 1, 70_000 + i // 40)
    return (rng.choice((0, 0, 0, 3)), 0, 0)


def make_clouds():
    rng = random.Random(3)
    clouds = {
        "example": Cloud(
            [*XYZ, ("vision_class", 12, "UINT16", 1), ("reflect", 14, "UINT8", 1)],
            [
                (1.000, -0.500, 0.250, 0, 10),
                (1.004, -0.498, 0.250, 0, 12),
                (NAN, NAN, NAN, 65535, 0),
                (1.010, -0.500, 0.252, 1, 200),
            ],
            stamp=(100, 500_000_000),
        ),
        "empty": Cloud([*XYZ, *LABELS, REFLECT], []),
        "xyz-only": Cloud(XYZ, positions(rng, 64)),
    }
    lidar = [(*p, *label(rng, i), rng.randrange(256)) for i, p in enumerate(positions(rng, 400))]
    clouds["fusion-lidar"] = Cloud([*XYZ, *LABELS, REFLECT], lidar)
    clouds["fusion-lidar-plain"] = Cloud([*XYZ, *LABELS], [point[:-1] for point in lidar[:200]])
    clouds["big-endian"] = Cloud([*XYZ, *LABELS, REFLECT], lidar[:100], big_endian=True)
    clouds["fusion-model"] = Cloud(
        [
            *XYZ,
            ("fusion_class", 12, "UINT8", 1),
            ("vision_class", 13, "UINT8", 1),
            ("instance_id", 14, "UINT16", 1),
            ("reflect", 16, "UINT8", 1),
        ],
        [
            (*p, rng.randrange(4), *label(rng, i)[:2], rng.randrange(256))
            for i, p in enumerate(positions(rng, 300))
        ],
    )
    clouds["clusters"] = Cloud(
        [*XYZ, ("cluster_id", 12, "UINT32", 1), ("reflect", 16, "UINT8", 1)],
        [(*p, i // 25, rng.randrange(256)) for i, p in enumerate(positions(rng, 300))],
    )
    invalid = {0: (NAN, NAN, NAN), 1: (NAN, 1.0, 2.0), 30: (3.0, INF, 1.0), 31: (1.0, 2.0, -INF)}
    invalid[63] = (NAN, NAN, NAN)
    clouds["nan"] = Cloud(
        [*XYZ, ("reflect", 12, "UINT8", 1)],
        [(*invalid.get(i, p), i) for i, p in enumerate(positions(rng, 64))],
    )
    far = positions(rng, 64)
    far[20] = (-70.0, 12.0, 0.5)
    clouds["far"] = Cloud([*XYZ, ("reflect", 12, "UINT8", 1)], [(*p, 9) for p in far])
    edge = positions(rng, 32)
    edge[5] = (65.534, -65.534, 65.5345)
    clouds["range-edge"] = Cloud(XYZ, edge)
    clouds["padded"] = Cloud(
        [
            ("reflect", 1, "UINT8", 1),
            ("x", 4, "FLOAT32", 1),
            ("y", 8, "FLOAT32", 1),
            ("z", 16, "FLOAT32", 1),
            ("normal", 20, "FLOAT32", 3),
            ("offset_ns", 40, "FLOAT64", 1),
        ],
        [(i, *p, i * 0.5, -1.0, 0.25, i * 1e-3) for i, p in enumerate(positions(rng, 60))],
        point_step=52,
        height=3,
        row_padding=10,
        frame="lidar_été",
    )
    return clouds


def main():
    files = {}
    for name, cloud in make_clouds().items():
        files[f"{name}.cdr"] = cloud.cdr()
        files[f"{name}.packed"] = cloud.packed()
    lidar = files["fusion-lidar.packed"]
    files["truncated.packed"] = lidar[:-100]
    for name in ("example", "fusion-lidar", "nan", "far", "empty", "big-endian"):
        files[f"{name}.deflated.packed"] = deflated(files[f"{name}.packed"])
    files["too-long.deflated.packed"] = deflated(lidar, lambda body: body + b"\x00")
    files["short.deflated.packed"] = deflated(lidar, lambda body: body[:-1])
    files["trailing.deflated.packed"] = deflated(lidar, after=b"\x00")
    for name, data in files.items():
        (HERE / name).write_bytes(data)
    sums = [f"{hashlib.sha256(data).hexdigest()}  {name}\n" for name, data in sorted(files.items())]
    (HERE / "SHA256SUMS").write_text("".join(sums))


if __name__ == "__main__":
    main()
