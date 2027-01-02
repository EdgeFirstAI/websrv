# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

import asyncio
import hashlib
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import device


def process(pid, name, ticks, pages):
    fields = ["S", *["0"] * 10, str(ticks), "0", *["0"] * 8, str(pages), "0"]
    return f"{pid} ({name}) {' '.join(fields)}"


def sample(uptime, busy, websrv_ticks, sent, queued, temperature):
    return f"""@sample
@uptime
{uptime} 1.0
@cpu
cpu  {busy} 0 0 {uptime * 200 - busy} 0 0 0 0 0 0
cpu0 {busy} 0 0 {uptime * 100 - busy} 0 0 0 0 0 0
cpu1 0 0 0 {uptime * 100} 0 0 0 0 0 0
@processes
{process(10, "edgefirst-websr", websrv_ticks, 5000)}
{process(11, "odd) (name", 0, 10)}
@memory
MemTotal:        4000000 kB
MemAvailable:    2000000 kB
@network
  eth0: 1 2 3 4 5 6 7 8 {sent} 10 11 12 13 14 15 16
@tcp
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt
   0: 00000000:01BB 00000000:0000 0A 00000000:00000000 00:00000000 00000000
   1: 0100A8C0:01BB 0200A8C0:D431 01 {queued:08X}:00000000 01:00000014 00000000
   2: 0100A8C0:0016 0200A8C0:D432 01 0000FFFF:00000000 01:00000014 00000000
@temperature
cpu-thermal {temperature}
broken
@clock
cpu0 1800000
@end
"""


TEXT = (
    "@host 100 4096\n"
    + sample(100, 1000, 50, 0, 0, 60000)
    + sample(110, 1500, 250, 12_500_000, 65536, 71500)
)


class CommandTest(unittest.TestCase):
    def test_a_login_is_not_read_as_an_option(self):
        command = device.Device("-oProxyCommand=true").command(["a b"])
        self.assertLess(command.index("--"), command.index("-oProxyCommand=true"))
        self.assertEqual(command[-1], "sh -s -- 'a b'")

    def test_without_a_login_the_script_runs_here(self):
        self.assertEqual(device.Device().command([5]), ["sh", "-s", "--", "5"])


class TrafficRulesTest(unittest.TestCase):
    def test_finds_limits(self):
        output = (
            "qdisc noqueue 0: dev lo root refcnt 2\n"
            "qdisc fq_codel 0: dev eth0 root refcnt 2 limit 10240p\n"
            "qdisc ingress ffff: dev eth0 parent ffff:fff1 ----------------\n"
            "qdisc netem 8001: dev ifb0 root refcnt 2 limit 1000 delay 30ms loss 1%\n"
        )
        self.assertEqual(device.parse_traffic_rules(output), ["ingress on eth0", "netem on ifb0"])
        self.assertEqual(device.parse_traffic_rules(""), [])


class ParseTest(unittest.TestCase):
    def test_summary(self):
        host, samples = device.parse_samples(TEXT)
        summary = device.summarize(host, samples, 443)
        self.assertEqual(summary["elapsed_s"], 10)
        self.assertEqual(set(summary["processes"]), {"edgefirst-websr", "odd) (name"})
        self.assertAlmostEqual(summary["processes"]["edgefirst-websr"]["cpu_percent"], 20)
        self.assertAlmostEqual(summary["processes"]["edgefirst-websr"]["rss_max_mb"], 20.48)
        self.assertAlmostEqual(summary["cores_percent"]["cpu0"], 50)
        self.assertAlmostEqual(summary["cores_percent"]["cpu1"], 0)
        self.assertEqual(summary["memory_available_mb"]["min"], 2000)
        self.assertEqual(summary["temperature_c"]["cpu-thermal"]["max"], 71.5)
        self.assertEqual(summary["clock_mhz"]["cpu0"]["min"], 1800)
        self.assertAlmostEqual(summary["sent_mbit_s"]["eth0"], 10)
        self.assertEqual(summary["tcp_queue_bytes"]["count"], 2)
        self.assertEqual(summary["tcp_queue_bytes"]["max"], 65536)

    def test_an_unfinished_reading_is_left_out(self):
        _, samples = device.parse_samples(TEXT + "@sample\n@uptime\n120 1.0\n")
        self.assertEqual(len(samples), 2)

    def test_one_reading_is_not_enough(self):
        host, samples = device.parse_samples(TEXT)
        with self.assertRaises(ValueError):
            device.summarize(host, samples[:1], 443)

    def test_messages_lost_from_queues(self):
        log = (
            "readable\n"
            "99.5 unit edgefirst-websrv[7]: WebSocket 1 on imu lagged by 2 messages, resuming\n"
            "100.5 unit edgefirst-websrv[7]: WebSocket 1 on imu lagged by 3 messages, resuming\n"
            "101.0 unit websrv[7]: WebSocket subscriber lagged by 4 messages, skipping to latest\n"
        )
        self.assertEqual(
            device.parse_skips(log, (100, 100), (200, 200)), {"messages": 7, "scans": {}}
        )
        self.assertEqual(
            device.parse_skips("readable\n", (0, 0), (1, 1)), {"messages": 0, "scans": {}}
        )
        self.assertIsNone(device.parse_skips("", (0, 0), (1, 1)))

    def test_skipped_scans_by_topic_and_connection(self):
        def line(at, connection, topic, count, period):
            return (
                f"{at:.6f} unit edgefirst-websrv[7]: [WARN edgefirst_websrv::websocket] "
                f"WebSocket {connection} on {topic} skipped {count} point clouds "
                f"in {period:.3f} s, 999 since it opened\n"
            )

        log = "readable\n" + "".join(
            [
                line(99, 7, "fusion/lidar", 1000, 10),
                line(103, 7, "fusion/lidar", 70, 10),
                line(113, 7, "fusion/lidar", 97, 10),
                line(150, 8, "fusion/lidar", 5, 0.2),
                line(160, 9, "costmap/obstacles", 6, 2),
                line(205, 7, "fusion/lidar", 40, 10),
                line(212, 7, "fusion/lidar", 2000, 7),
            ]
        )
        self.assertEqual(
            device.parse_skips(log, (100, 100), (200, 200)),
            {
                "messages": 0,
                "scans": {
                    "fusion/lidar": {
                        "7": {"least": 97, "most": 207},
                        "8": {"least": 5, "most": 5},
                    },
                    "costmap/obstacles": {"9": {"least": 6, "most": 6}},
                },
            },
        )

    def test_the_time_with_and_without_a_fraction(self):
        exact = 1798578000.25
        self.assertEqual(device.parse_time("1798578000.250000000\n"), (exact, exact))
        self.assertEqual(device.parse_time("1798578000.%N\n"), (1798578000, 1798578001))

    def test_skips_near_an_uncertain_start_or_end_are_not_certain(self):
        line = "{} unit websrv[7]: WebSocket 7 on fusion/lidar skipped 5 point clouds in 1.000 s\n"
        for written_s, least, most in (
            (100.5, 0, 0),
            (102.5, 0, 5),
            (103.5, 5, 5),
            (200.5, 0, 5),
            (202.5, 0, 5),
            (203.5, 0, 0),
        ):
            found = device.parse_skips(
                "readable\n" + line.format(written_s), (101, 102), (200, 202)
            )
            counts = found["scans"].get("fusion/lidar", {}).get("7", {"least": 0, "most": 0})
            self.assertEqual(counts, {"least": least, "most": most}, written_s)


@unittest.skipUnless(os.path.exists("/proc/stat"), "needs Linux")
class ScriptTest(unittest.TestCase):
    def test_sampler_output_is_understood(self):
        host, samples = asyncio.run(device.Device().sample(0.2, 2))
        self.assertEqual(len(samples), 2)
        summary = device.summarize(host, samples, 443)
        self.assertGreater(summary["elapsed_s"], 0)
        self.assertTrue(summary["cores_percent"])
        self.assertGreater(summary["memory_available_mb"]["min"], 0)

    def test_versions(self):
        versions = asyncio.run(device.Device().versions(str(device.HERE / "standin")))
        self.assertIn("kernel", versions)
        self.assertRegex(versions["webui"], "^[0-9a-f]{12}$")

    def service_versions(self, directory, units):
        """Returns the versions on a device whose systemd knows `units`, a
        LoadState, a MainPID and a program by unit name."""
        systemctl = Path(directory, "systemctl")
        cases = "".join(
            f"{unit}.service)\n"
            f"echo 'MainPID={pid}'\n"
            f"echo 'ExecStart={{ path={program} ; argv[]={program} --system ; pid=0 }}'\n"
            f"echo 'LoadState={state}' ;;\n"
            for unit, (state, pid, program) in units.items()
        )
        systemctl.write_text(
            "#!/bin/sh\n"
            '[ "$1" = show ] || exit 1\n'
            "for unit; do :; done\ncase $unit in\n"
            f"{cases}*) echo LoadState=not-found; echo MainPID=0 ;;\nesac\n"
        )
        systemctl.chmod(0o755)
        path = f"{directory}:{os.environ['PATH']}"
        with mock.patch.dict(os.environ, PATH=path):
            return asyncio.run(device.Device().versions(directory))

    def test_programs_are_read_and_not_run(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as directory:
            marker = Path(directory, "was-run")
            program = Path(directory, "edgefirst-program")
            program.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
            program.chmod(0o755)
            os.utime(program, (86400, 86400))
            names = ("edgefirst-camera", "edgefirst-planner", "edgefirst-replay")
            for name in names:
                Path(directory, name).symlink_to(program)
            versions = self.service_versions(
                directory,
                {
                    "camera": ("loaded", 0, program),
                    "edgefirst-planner": ("loaded", 0, program),
                    "planner": ("loaded", 0, "/usr/bin/other"),
                    "edgefirst-model": ("masked", 0, program),
                    "fusion": ("loaded", 0, Path(directory, "missing")),
                },
            )
            digest = hashlib.sha256(program.read_bytes()).hexdigest()[:12]
            size = program.stat().st_size
            expected = f"{digest}, {size} bytes, 1970-01-02 00:00:00, {program}, not running"
            self.assertEqual(versions["camera"], expected)
            self.assertEqual(versions["planner"], expected)
            self.assertEqual(versions["model"], "not installed")
            self.assertEqual(versions["replay"], "not installed")
            self.assertEqual(versions["fusion"], f"unreadable, {directory}/missing, not running")
            self.assertFalse(marker.exists())

    def test_a_running_service_is_described_by_its_running_program(self):
        running = os.path.realpath(sys.executable)
        with open(running, "rb") as file:
            digest = hashlib.file_digest(file, "sha256").hexdigest()[:12]
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as directory:
            versions = self.service_versions(
                directory,
                {
                    "edgefirst-websrv": ("loaded", 0, "/usr/bin/old"),
                    "websrv": ("loaded", os.getpid(), "/usr/bin/wrapper"),
                },
            )
        self.assertRegex(
            versions["websrv"],
            rf"^{digest}, {os.path.getsize(running)} bytes, [-0-9]+ [:0-9]+, {running}$",
        )

    def test_an_unreadable_running_program_is_marked(self):
        above_every_pid = 2**22 + 1
        with tempfile.TemporaryDirectory() as directory:
            program = Path(directory, "program")
            program.write_bytes(b"installed")
            digest = hashlib.sha256(b"installed").hexdigest()[:12]
            versions = self.service_versions(
                directory, {"edgefirst-websrv": ("loaded", above_every_pid, program)}
            )
        self.assertRegex(
            versions["websrv"],
            rf"^{digest}, 9 bytes, [-0-9]+ [:0-9]+, {program}, "
            "program of the running process not readable$",
        )

    def test_a_failing_script_is_an_error(self):
        with self.assertRaisesRegex(RuntimeError, "exited with 3: no"):
            asyncio.run(device.Device().run("echo no >&2; exit 3"))
