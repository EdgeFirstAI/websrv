# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

import asyncio
import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import report
import stream_bench
import topics


def spread(value):
    return {"count": 9, "min": value, "median": value, "p95": value, "max": value}


def make_result(viewers=1, network="wired", duration=120, repeat=1, cpu=10.0, hz=10.0, **scans):
    summary = {
        "arrived": 1200,
        "decoded": 1200,
        "drawn": 1200,
        "slots": 1200,
        "period_ms": 100,
        "mbit_s": 9.0,
        "decode_ms": spread(5),
        "timed": 1200,
        "clock_uncertainty_ms": 1.0,
        "latency_ms": {"received_to_decoded": spread(30)},
        "scans_behind": spread(1),
        "scans_behind_range": [1, 1],
        "record_full": False,
        "websrv_queue": spread(0),
        "arrived_before_received": 0,
        **scans,
    }
    page = {
        "scans": summary,
        "frames": {"per_s": 60, "interval_ms": spread(16)},
        "long_tasks": {"count": 0, "total_ms": 0, "max_ms": 0},
        "memory": {"first_mb": 100, "last_mb": 105, "slope_mb_per_min": 0.1, "minutes": 30},
    }
    return {
        "version": stream_bench.RESULT_VERSION,
        "client": {"traffic_rules": []},
        "started": f"2026-12-29T10:0{repeat}:00-07:00",
        "repeat": repeat,
        "config": {
            "source": "live",
            "page": "lidar" if viewers else "none",
            "viewers": viewers,
            "network": network,
            "browser": "demo",
            "model": "npu",
            "duration_s": duration,
        },
        "headless": False,
        "scan_rate_hz": 10,
        "versions": {"websrv": "4.5.0"},
        "device": {
            "processes": {"edgefirst-websr": {"cpu_percent": cpu, "rss_max_mb": 30}},
            "cores_percent": {"cpu0": 50, "cpu1": 40},
            "memory_available_mb": spread(900),
            "temperature_c": {"cpu": spread(70)},
            "clock_mhz": {"cpu0": spread(1800)},
            "tcp_queue_bytes": None,
            "sent_mbit_s": {"lo": 900.0, "eth0": 21.0, "eth1": 3.0},
        },
        "lagged_messages": 0,
        "topics": {"odometry": {"hz": hz, "disconnects": 0}},
        "scans_seen": 1200,
        "skipped_scans": {},
        "viewers": [{"summary": page, "report": {"topic": "fusion/lidar"}}] * viewers,
    }


def verdicts(*results):
    groups = report.group(results)
    return {
        row[0]: row[3] for repeats in groups.values() for row in report.target_rows(repeats, groups)
    }


class TargetsTest(unittest.TestCase):
    def test_two_viewers_against_the_other_runs(self):
        found = verdicts(
            make_result(0, cpu=2, hz=10.0), make_result(1, cpu=26), make_result(2, cpu=37, hz=9.7)
        )
        self.assertEqual(found["Scans decoded in the browser"], "met")
        self.assertEqual(found["Scan received by websrv to decoded, median"], "met")
        self.assertEqual(found["Point cloud for each viewer, after decompression"], "met")
        self.assertEqual(found["websrv CPU for the first viewer"], "met")
        self.assertEqual(found["websrv CPU for the second viewer"], "missed")
        self.assertEqual(found["Rate of `odometry`"], "missed")
        self.assertEqual(found["Page main thread"], "not decided")

    def test_without_the_other_runs_the_difference_is_not_measured(self):
        found = verdicts(make_result(2))
        self.assertEqual(found["websrv CPU for the first viewer"], "not measured")
        self.assertEqual(found["Rate of `odometry`"], "not measured")

    def test_without_websrv_its_cpu_is_not_measured(self):
        results = [make_result(count) for count in (0, 1, 2)]
        for result in results:
            result["device"]["processes"] = {"other": {"cpu_percent": 1, "rss_max_mb": 1}}
        self.assertEqual(verdicts(*results)["websrv CPU for the first viewer"], "not measured")

    def test_scans_missing_before_websrv_do_not_decide(self):
        self.assertEqual(
            verdicts(make_result(2, slots=1300))["Scans decoded in the browser"], "not decided"
        )
        self.assertEqual(
            verdicts(make_result(2, slots=1300, decoded=1100))["Scans decoded in the browser"],
            "missed",
        )

    def test_a_latency_within_the_uncertainty_of_the_target_does_not_decide(self):
        near = {"received_to_decoded": {**spread(50.5), "p95": 180}}
        found = verdicts(make_result(2, latency_ms=near))
        self.assertEqual(found["Scan received by websrv to decoded, median"], "not decided")
        self.assertEqual(found["Scan received by websrv to decoded, 95th percentile"], "missed")

    def test_the_uncertainty_of_every_repeat_counts(self):
        name = "Scan received by websrv to decoded, median"
        results = [
            make_result(
                2,
                repeat=i,
                latency_ms={"received_to_decoded": spread(value)},
                clock_uncertainty_ms=doubt,
            )
            for i, (value, doubt) in enumerate(((10, 0.1), (49, 10), (100, 0.1)))
        ]
        self.assertEqual(verdicts(*results)[name], "not decided")
        self.assertIn("49.0 ± 10.0 ms", report.latency_rows(results)[0])

    def test_scans_are_not_all_delivered_without_a_scan_rate(self):
        name = "Scans decoded in the browser"
        without = {**make_result(2, repeat=2), "scan_rate_hz": None}
        self.assertEqual(verdicts(make_result(2), without)[name], "not decided")
        poor = {**make_result(2, decoded=1000), "scan_rate_hz": None}
        self.assertEqual(verdicts(poor)[name], "missed")

    def test_scans_are_not_all_delivered_if_one_repeat_lost_some(self):
        name = "Scans decoded in the browser"
        good = [make_result(2, repeat=repeat) for repeat in (1, 2)]
        self.assertEqual(verdicts(*good)[name], "met")
        self.assertEqual(
            verdicts(*good, make_result(2, repeat=3, decoded=1080))[name], "not decided"
        )

    def test_a_latency_without_the_times_of_every_viewer_is_not_met(self):
        name = "Scan received by websrv to decoded, median"
        self.assertEqual(verdicts(make_result(2))[name], "met")
        few = make_result(2, repeat=2, timed=1000)
        undecoded = make_result(2, repeat=2, decoded=1)
        none = make_result(2, repeat=2, timed=0, latency_ms=None, clock_uncertainty_ms=None)
        for incomplete in (few, undecoded, none):
            self.assertEqual(verdicts(make_result(2), incomplete)[name], "not decided")
        slow = {"received_to_decoded": spread(90)}
        self.assertEqual(verdicts(make_result(2, latency_ms=slow), none)[name], "missed")

    def test_runs_of_another_length_are_not_compared(self):
        long = [make_result(count, duration=1800, cpu=1, hz=5) for count in (0, 1)]
        found = verdicts(*long, make_result(2, cpu=30))
        self.assertEqual(found["websrv CPU for the second viewer"], "not measured")
        self.assertEqual(found["Rate of `odometry`"], "not measured")
        short = [make_result(0, cpu=2), make_result(1, cpu=25)]
        found = verdicts(*long, *short, make_result(2, cpu=30))
        self.assertEqual(found["websrv CPU for the second viewer"], "met")
        self.assertEqual(found["Rate of `odometry`"], "met")

    def test_poor_network(self):
        behind = {"scans_behind": spread(3), "scans_behind_range": [3, 4]}
        found = verdicts(make_result(1, "poor", drawn=700, **behind))
        self.assertEqual(found, {"Scans behind, at most": "missed", "Scans shown": "met"})

    def test_scans_behind_within_the_uncertainty_does_not_decide(self):
        result = make_result(
            1,
            "poor",
            scans_behind=spread(2),
            scans_behind_range=[0, 10],
            clock_uncertainty_ms=800.0,
        )
        [row] = [r for r in report.poor_network_rows([result]) if r[0].startswith("Scans behind")]
        self.assertEqual(
            row[2:], ("2, from 0 to 10 with a clock uncertainty of 800.0 ms", "not decided")
        )

    def test_the_worst_repeat_decides_what_must_never_happen(self):
        behind = [
            make_result(1, "poor", repeat=i, scans_behind=spread(n), scans_behind_range=[n, n])
            for i, n in enumerate((1, 2, 40))
        ]
        self.assertEqual(verdicts(*behind)["Scans behind, at most"], "missed")

    def test_scans_that_websrv_skipped_miss_the_target(self):
        def row(viewers=2, topic="fusion/lidar", least=90, most=100, **scans):
            result = make_result(viewers, **{"slots": 1300, **scans})
            result["skipped_scans"] = {
                topic: {"7": {"least": least, "most": most}, "8": {"least": 0, "most": 0}}
            }
            return report.scans_row([result])[2:]

        for viewers in (1, 2):
            measured, verdict = row(viewers)
            self.assertEqual(verdict, "missed")
            self.assertIn("websrv skipped 90 to 100 for one viewer", measured)
        self.assertEqual(row(least=0)[1], "not decided")
        self.assertEqual(row(least=5, most=5)[1], "not decided")
        self.assertEqual(row(slots=1205, least=5, most=5)[1], "met")
        self.assertEqual(row(1, arrived=1192, decoded=1184, least=8)[1], "missed")
        self.assertEqual(row(1, slots=1200, least=1200, most=1200)[1], "missed")
        self.assertEqual(row(1, record_full=True)[1], "not decided")
        measured, verdict = row(topic="costmap/obstacles")
        self.assertEqual(verdict, "not decided")
        self.assertNotIn("websrv skipped", measured)

    def test_skipped_scans_are_unknown_when_the_tool_reads_the_topic_of_the_page(self):
        result = make_result(1, slots=1300)
        result["skipped_scans"] = {"fusion/lidar": {"7": {"least": 90, "most": 90}}}
        self.assertEqual(report.skipped_scans(result, "least"), 90)
        result["topics"]["/fusion/lidar"] = {"hz": 10.0, "disconnects": 0}
        self.assertIsNone(report.skipped_scans(result, "least"))
        self.assertEqual(report.scans_row([result])[3], "not decided")

    def test_results_without_skipped_scans_are_accepted(self):
        result = make_result(2, slots=1300)
        for missing in ("absent", None):
            if missing is None:
                result["skipped_scans"] = None
            else:
                del result["skipped_scans"]
            self.assertEqual(report.scans_row([result])[3], "not decided")
            self.assertNotIn("Scans websrv skipped", report.render([result]))

    def test_websrv_cpu_against_a_baseline(self):
        name = "websrv CPU for the first viewer, against the baseline"
        now = report.group([make_result(0, cpu=2), make_result(1, cpu=20), make_result(2)])
        for baseline_cpu, expected in ((40, "met"), (19, "missed")):
            before = report.group([make_result(0, cpu=2), make_result(1, cpu=baseline_cpu)])
            rows = {r[0]: r for r in report.websrv_rows(list(now.values())[2], now, before)}
            self.assertEqual(rows[name][3], expected)
        rows = {r[0]: r for r in report.websrv_rows(list(now.values())[2], now)}
        self.assertEqual(rows[name][3], "not measured")

    def test_a_rate_is_met_only_if_every_repeat_has_it(self):
        name = "Rate of `odometry`"
        runs = [make_result(2), make_result(2, repeat=2)]
        idle = [make_result(0), make_result(0, repeat=2)]
        self.assertEqual(verdicts(*runs, *idle)[name], "met")
        silent = make_result(2, repeat=3, hz=None)
        self.assertEqual(verdicts(*runs, silent, *idle)[name], "not decided")
        silent = make_result(0, repeat=3, hz=None)
        self.assertEqual(verdicts(*runs, *idle, silent)[name], "not decided")
        slow = [make_result(2, hz=9), make_result(2, repeat=2, hz=None)]
        self.assertEqual(verdicts(*slow, *idle)[name], "missed")

    def test_scans_ahead_are_met_only_with_the_times_of_every_viewer(self):
        packed = {"unconfirmed_range": [1, 2]}
        self.assertEqual(
            report.range_verdict([make_result(**packed)], "unconfirmed_range", 2), "met"
        )
        few = make_result(repeat=2, timed=10, **packed)
        self.assertEqual(report.range_verdict([few], "unconfirmed_range", 2), "not decided")

    def test_memory_needs_a_long_run(self):
        self.assertEqual(verdicts(make_result(1)), {})
        found = verdicts(make_result(1, duration=1800))
        self.assertEqual(
            {name.split(",")[0]: verdict for name, verdict in found.items()},
            {"Memory of the viewer's Chrome processes": "not measured", "Page's own heap": "met"},
        )

    def test_four_viewers_have_no_target(self):
        self.assertEqual(verdicts(make_result(4)), {})


def make_packed(viewers=1, sent=9.0, **options):
    result = make_result(viewers, **{"unconfirmed_range": [1, 2], **options})
    result["config"]["format"] = "packed"
    result["device"]["sent_mbit_s"]["eth0"] = sent
    return result


class PackedTest(unittest.TestCase):
    def test_bandwidth_is_the_size_of_the_messages_as_sent(self):
        name = "Point cloud for each viewer, as sent"
        self.assertEqual(verdicts(make_packed(2, mbit_s=9.9))[name], "met")
        found = verdicts(make_packed(2, mbit_s=10.1))
        self.assertEqual(found[name], "missed")
        self.assertNotIn("Point cloud for each viewer, after decompression", found)
        self.assertNotIn(name, verdicts(make_result(2)))

    def test_traffic_for_a_viewer_needs_a_device_and_a_run_without_viewers(self):
        idle = make_result(0)
        idle["device"]["sent_mbit_s"]["eth0"] = 4.0
        packed = make_packed(2, sent=23.0)
        for results, others, expected in (
            ([packed], [idle, packed], 9.5),
            ([packed], [packed], None),
            ([{**packed, "local": True}], [idle, packed], None),
        ):
            self.assertEqual(report.sent_for_a_viewer(results, report.group(others)), expected)

    def test_traffic_for_a_viewer_is_that_of_the_interface_it_uses(self):
        idle, packed = make_result(0), make_packed(1)
        idle["device"]["sent_mbit_s"] = {"lo": 0.0, "eth0": 100.0, "eth1": 0.0}
        packed["device"]["sent_mbit_s"] = {"lo": 50.0, "eth0": 100.0, "eth1": 10.0, "tun0": 90.0}
        self.assertEqual(report.sent_for_a_viewer([packed], report.group([idle])), 10)
        again = make_packed(1, repeat=2)
        again["device"]["sent_mbit_s"] = {"lo": 50.0, "eth0": 100.0}
        self.assertEqual(report.sent_for_a_viewer([packed, again], report.group([idle])), 0)

    def test_no_more_than_two_scans_may_be_unconfirmed(self):
        name = "Scans written and not decoded, at most"
        for scans, expected in (
            ([1, 2], "met"),
            ([2, 3], "not decided"),
            ([3, 3], "missed"),
            (None, "not measured"),
        ):
            result = make_packed(1, "poor", unconfirmed_range=scans)
            if scans is None:
                del result["viewers"][0]["summary"]["scans"]["unconfirmed_range"]
            self.assertEqual(verdicts(result)[name], expected)
        self.assertNotIn(name, verdicts(make_result(1, "poor", unconfirmed_range=[9, 9])))

    def test_a_viewer_without_a_range_leaves_the_target_undecided(self):
        def without(name):
            result = make_packed(1, network="poor", repeat=2)
            del result["viewers"][0]["summary"]["scans"][name]
            return result

        for row, name in (
            ("Scans written and not decoded, at most", "unconfirmed_range"),
            ("Scans behind, at most", "scans_behind_range"),
        ):
            known = make_packed(1, network="poor")
            self.assertEqual(verdicts(known)[row], "met")
            self.assertEqual(verdicts(known, without(name))[row], "not decided")
            over = make_packed(1, network="poor", **{name: [3, 4]})
            self.assertEqual(verdicts(over, without(name))[row], "missed")

    def test_waiting_and_inflating_do_not_count_against_the_main_thread(self):
        def row(result):
            groups = report.group([result])
            rows = report.target_rows([result], groups)
            return next(row for row in rows if row[0] == "Page main thread")

        slow = {"decode_ms": spread(14)}
        found = row(make_packed(2, **slow))
        self.assertEqual(found[3], "not decided")
        self.assertIn("off the main thread", found[2])
        self.assertEqual(row(make_packed(2, decode_ms=None))[3], "not measured")

    def test_a_plain_scan_does_not_decide_the_main_thread(self):
        def row(result):
            rows = report.target_rows([result], report.group([result]))
            return next(row for row in rows if row[0] == "Page main thread")

        for page in ("lidar", "navigation"):
            result = make_result(2, decode_ms=spread(14))
            result["config"]["page"] = page
            found = row(result)
            self.assertEqual(found[3], "not decided")
            self.assertIn("longest decoding 14.0 ms", found[2])
            self.assertIn("does not report which thread", found[2])

    def test_viewers_are_compared_in_the_same_form(self):
        name = "websrv CPU for the second viewer"
        plain = [make_result(0, cpu=2), make_result(1, cpu=30), make_result(2, cpu=60)]
        self.assertEqual(verdicts(*plain, make_packed(2, cpu=35))[name], "not measured")
        found = verdicts(*plain[:2], make_packed(1, cpu=20), make_packed(2, cpu=28))
        self.assertEqual(found[name], "met")

    def test_the_baseline_may_be_plain(self):
        now = report.group([make_result(0, cpu=2), make_packed(1, cpu=20), make_packed(2)])
        before = report.group([make_result(0, cpu=2), make_result(1, cpu=40)])
        rows = {r[0]: r for r in report.websrv_rows(list(now.values())[2], now, before)}
        name = "websrv CPU for the first viewer, against the baseline"
        self.assertEqual(rows[name][3], "met")
        plain, packed = make_result(1, cpu=40), make_packed(1, cpu=10)
        for viewed in ([plain, packed], [packed, plain]):
            before = report.group([make_result(0, cpu=2)])
            before.update({report.config_key(result): [result] for result in viewed})
            rows = {r[0]: r for r in report.websrv_rows(list(now.values())[2], now, before)}
            self.assertEqual(rows[name][3], "missed")

    def test_a_run_that_got_plain_scans_is_not_shown_as_packed(self):
        warning = "1 runs asked for packed scans"
        result = {**make_result(1), "requested_format": "packed"}
        text = report.render([result])
        self.assertIn(warning, text)
        self.assertNotIn("page lidar, packed scans", text)
        self.assertNotIn("_packed_", stream_bench.result_name(result))
        self.assertNotIn(warning, report.render([{**make_packed(1), "requested_format": "packed"}]))
        self.assertNotIn(warning, report.render([{**make_result(1), "requested_format": "plain"}]))

    def test_plain_and_packed_are_shown_side_by_side(self):
        idle = make_result(0, cpu=2)
        idle["device"]["sent_mbit_s"]["eth0"] = 4.0
        plain = make_result(1, cpu=12, unconfirmed_range=[4, 6])
        packed = make_packed(1, cpu=9)
        text = report.render([idle, plain, packed])
        self.assertEqual(text.count("## Plain and packed: live, page lidar, 1 viewer"), 1)
        for row in (
            "| Sent by the device for each viewer, Mbit/s | 17.0 | 5.0 |",
            "| websrv CPU above no viewer, % of one core | 10.0 | 7.0 |",
            "| Scans written and not decoded, most | 4 to 6 | 1 to 2 |",
        ):
            self.assertIn(row, text)
        self.assertIn("packed scans", text)
        self.assertNotIn("Plain and packed", report.render([idle, plain]))
        self.assertNotIn("Plain and packed", report.render([packed]))


class RenderTest(unittest.TestCase):
    def test_repeats_are_combined(self):
        text = report.render([make_result(1, repeat=i, cpu=10 * i) for i in (1, 2, 3)])
        self.assertIn("| websrv CPU, % of one core | 20.0 (10.0 to 30.0) |", text)
        self.assertIn("| websrv | 4.5.0 |", text)
        self.assertIn("No target applies", text)
        self.assertNotIn("## Warnings", text)

    def test_counts_are_those_of_the_viewer_with_the_fewest(self):
        result = make_result(1)
        result["viewers"] += make_result(1, drawn=700)["viewers"]
        self.assertIn("| Scans drawn | 700 |", report.render([result]))

    def test_the_traffic_of_the_busiest_interface_is_shown(self):
        text = report.render([make_result(1)])
        self.assertIn("| Sent by the device on its busiest interface, Mbit/s | 21.0 |", text)

    def test_doubts_about_a_run(self):
        result = make_result(1, record_full=True)
        result["client"]["traffic_rules"] = ["netem on ifb0"]
        text = report.render([result])
        self.assertIn("record of scans was full", text)
        self.assertIn("netem on ifb0", text)
        result = make_result(1, "poor")
        result["client"]["traffic_rules"] = ["netem on ifb0"]
        self.assertNotIn("netem", report.render([result]))

    def test_a_run_without_viewers(self):
        text = report.render([make_result(0)])
        self.assertIn("| Rate of `odometry`, Hz | 10.00 |", text)
        self.assertNotIn("Scans arrived", text)

    def test_warnings(self):
        other = make_result(1, repeat=2, arrived_before_received=4, timed=1100)
        other["versions"] = {"websrv": "4.6.0"}
        other["topics"]["odometry"]["disconnects"] = 2
        text = report.render([make_result(1), other])
        self.assertIn("same versions", text)
        self.assertIn("4 scans arrived before", text)
        self.assertIn("100 scans have no timing", text)
        self.assertIn("ended 2 times", text)


class PagesTest(unittest.TestCase):
    PAGE = {"topic": "fusion/lidar"}

    def check(self, topic="fusion/lidar", started=5.0, scans=({},), version=1):
        page_report = {
            "version": version,
            "topic": topic,
            "startedMs": started,
            "scans": list(scans),
        }
        stream_bench.check_page(self.PAGE, page_report, 5.0)

    def test_a_complete_report_is_accepted(self):
        self.check()

    def test_another_topic_is_refused(self):
        with self.assertRaisesRegex(stream_bench.PageError, "lidar/points"):
            self.check(topic="lidar/points")

    def test_only_pages_that_say_so_received_packed_scans(self):
        packed, plain, silent = {"format": "packed"}, {"format": "plain"}, {}
        for reports, expected in (
            ([packed], "packed"),
            ([packed, packed], "packed"),
            ([plain], "plain"),
            ([silent], "plain"),
            ([packed, silent], "plain"),
            ([], "plain"),
        ):
            self.assertEqual(stream_bench.received_format(reports), expected)

    def test_a_report_that_started_again_is_refused(self):
        with self.assertRaisesRegex(stream_bench.PageError, "started again"):
            self.check(started=9.0)

    def test_another_version_is_refused(self):
        with self.assertRaisesRegex(stream_bench.PageError, "version 2"):
            self.check(version=2)

    def test_a_report_without_scans_is_refused(self):
        with self.assertRaisesRegex(stream_bench.PageError, "no scans"):
            self.check(scans=())


class BrowserMemoryTest(unittest.TestCase):
    PROCESSES = "Memory of the viewer's Chrome processes, last quarter against first"
    HEAP = "Page's own heap, without workers, last quarter against first"

    def result(self, *processes, heap=105):
        result = make_result(1, duration=1800)
        viewer = result["viewers"][0]["summary"]
        viewer["memory"] = {"first_mb": 100, "last_mb": heap}
        result["viewers"] = [
            {"summary": {**viewer, **({"process_memory": found} if found else {})}, "report": {}}
            for found in processes
        ]
        return result

    def rows(self, *results):
        return {row[0]: row for row in report.memory_rows(results)}

    def test_the_processes_decide_when_they_were_measured(self):
        grown = {"first_mb": 500, "last_mb": 700}
        rows = self.rows(self.result(grown))
        self.assertEqual(rows[self.PROCESSES][2:], ("+40.0%", "missed"))
        self.assertEqual(rows[self.HEAP][1:], ("-", "+5.0%", "for information"))
        steady = {"first_mb": 500, "last_mb": 510}
        rows = self.rows(self.result(steady, heap=300))
        self.assertEqual(rows[self.PROCESSES][3], "met")
        self.assertEqual(rows[self.HEAP][3], "for information")

    def test_the_heap_decides_when_the_processes_were_not_measured(self):
        steady = {"first_mb": 500, "last_mb": 510}
        for results in ([self.result(None)], [self.result(steady), self.result(None)]):
            rows = self.rows(*results)
            self.assertEqual(rows[self.PROCESSES][2:], ("-", "not measured"))
            self.assertEqual(rows[self.HEAP][1:], ("at most 10% more", "+5.0%", "met"))

    def test_the_heap_decides_only_if_it_was_measured_for_every_viewer(self):
        missing = self.result(None)
        missing["viewers"][0]["summary"]["memory"] = None
        rows = self.rows(self.result(None), missing)
        self.assertEqual(rows[self.HEAP][1:], ("at most 10% more", "-", "not measured"))

    def test_both_figures_are_named_in_the_tables(self):
        text = report.render([self.full()])
        self.assertIn("| Memory of a viewer's Chrome processes at the end, MB | 700.0 |", text)
        self.assertIn("| Page's own heap at the end, without workers, MB | 105.0 |", text)

    def full(self):
        result = make_result(1, duration=1800)
        summary = result["viewers"][0]["summary"]
        summary["process_memory"] = {"first_mb": 500, "last_mb": 700}
        return result


class PageTest(unittest.TestCase):
    def arguments(self, *options):
        return stream_bench.parse_arguments([*CommandTest.RUN, *options])

    def test_parameters_are_joined_to_those_of_the_path(self):
        for options, expected in (
            (["--page", "lidar"], "/lidar?timing=true"),
            (["--page", "lidar", "--format", "packed"], "/lidar?timing=true&format=packed"),
            (["--page-path", "/a?layout=3d"], "/a?layout=3d&timing=true"),
            (["--page-path", "/a?x=1&timing=false#b"], "/a?x=1&timing=true#b"),
            (["--page-path", "/a?format=x", "--format", "packed"], "/a?timing=true&format=packed"),
            (["--page-path", "/a?format=packed"], "/a?timing=true"),
            (["--page-path", "/a?"], "/a?timing=true"),
        ):
            arguments = self.arguments(*options)
            arguments.url = "https://device/"
            address = stream_bench.page_address(arguments, stream_bench.page_for(arguments))
            self.assertEqual(address, "https://device" + expected)

    def test_the_navigation_page_shows_its_3d_layout_and_needs_scans(self):
        arguments = self.arguments("--page", "navigation")
        page = stream_bench.page_for(arguments)
        self.assertIn("layout=3d", stream_bench.page_address(arguments, page))
        found = {"version": 1, "topic": "lidar/points", "startedMs": 5, "scans": []}
        with self.assertRaisesRegex(stream_bench.PageError, "no scans"):
            stream_bench.check_page(page, found, 5)
        for topic in ("lidar/points", "fusion/lidar"):
            stream_bench.check_page(page, {**found, "topic": topic, "scans": [{}]}, 5)


class SurveyTest(unittest.TestCase):
    def test_only_point_cloud_topics_are_asked_for_packed(self):
        command = ["topics", "--url", "http://localhost", "/fusion/lidar/", "costmap/costmap"]
        for options, expected in (
            ([], ["compress=false", "compress=false"]),
            (["--compress"], ["compress=true", "compress=true"]),
            (["--format", "packed"], ["compress=true&format=packed", "compress=false"]),
        ):
            arguments = stream_bench.parse_arguments([*command, *options])
            taps = stream_bench.survey_taps(arguments)
            self.assertEqual([tap.url.split("?")[1] for tap in taps], expected)


class MeasureTest(unittest.IsolatedAsyncioTestCase):
    async def test_messages_after_the_end_do_not_count(self):
        tap = topics.TopicTap("http://localhost", "odometry")
        times = [0]

        class Device:
            async def sample(self, interval, count):
                await asyncio.sleep(0.05)
                tap._record(bytes(100))
                await asyncio.sleep(0.15)
                tap._record(bytes(100))
                return {}, []

            async def time_s(self):
                times.append(times[-1] + 1)
                return times[-1], times[-1] + 0.5

        arguments = stream_bench.parse_arguments([*CommandTest.RUN, "--page", "none"])
        arguments.duration = 0.1
        *_, rows, window = await stream_bench.measure_pages([], [tap], Device(), arguments)
        self.assertEqual(window, ((1, 2.5), (3, 4.5)))
        self.assertEqual(len(tap.messages), 2)
        self.assertEqual(rows["odometry"]["messages"], 1)

    async def test_the_last_device_reading_is_at_the_end(self):
        taken = []

        class Device:
            async def sample(self, interval, count):
                taken.append((interval, count))
                return {}, []

            async def time_s(self):
                return 0, 0

        arguments = stream_bench.parse_arguments([*CommandTest.RUN, "--page", "none"])
        for duration, interval in ((0.1, 0.05), (0.1, 0.06), (0.1, 0.1)):
            arguments.duration, arguments.interval = duration, interval
            await stream_bench.measure_pages([], [], Device(), arguments)
        self.assertEqual(taken, [(0.05, 3), (0.05, 3), (0.1, 2)])


class CommandTest(unittest.TestCase):
    RUN = (
        "run --url https://h --local --source live --network wired --browser b --model npu".split()
    )

    def test_no_page_means_no_viewer(self):
        arguments = stream_bench.parse_arguments([*self.RUN, "--page", "none"])
        self.assertEqual(arguments.viewers, 0)
        arguments = stream_bench.parse_arguments([*self.RUN, "--viewers", "0"])
        self.assertEqual(arguments.page, "none")

    def test_a_run_without_viewers_has_no_form(self):
        packed = [*self.RUN, "--format", "packed"]
        self.assertEqual(stream_bench.parse_arguments(packed).format, "packed")
        arguments = stream_bench.parse_arguments([*packed, "--page", "none"])
        self.assertEqual(arguments.format, "plain")

    def test_defaults(self):
        arguments = stream_bench.parse_arguments(self.RUN)
        self.assertEqual((arguments.warmup, arguments.duration, arguments.repeats), (60, 120, 3))

    def test_the_poor_network_needs_the_scan_rate(self):
        poor = [word if word != "wired" else "poor" for word in self.RUN]
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            stream_bench.parse_arguments(poor)
        arguments = stream_bench.parse_arguments([*poor, "--scan-rate", "10"])
        self.assertEqual(arguments.scan_rate, 10)

    def test_a_baseline_is_named_after_the_results(self):
        arguments = stream_bench.parse_arguments("report new --baseline old older".split())
        self.assertEqual(arguments.results, [Path("new")])
        self.assertEqual(arguments.baseline, [Path("old"), Path("older")])

    def test_ports(self):
        self.assertEqual(stream_bench.url_port("https://host"), 443)
        self.assertEqual(stream_bench.url_port("https://host:8443/"), 8443)

    def test_results_are_read_from_a_directory(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as directory:
            path = Path(directory)
            result = make_result(1)
            name = stream_bench.result_name(result)
            self.assertEqual(name, "2026-12-29-100100_live_lidar_1v_wired_demo_npu_1.json")
            packed = stream_bench.result_name(make_packed(1))
            self.assertEqual(packed, "2026-12-29-100100_live_lidar_1v_packed_wired_demo_npu_1.json")
            (path / name).write_text(json.dumps(result))
            self.assertEqual(stream_bench.load_results([path]), [result])
            (path / "other.json").write_text("{}")
            with self.assertRaises(ValueError):
                stream_bench.load_results([path])
            older = {**result, "version": stream_bench.RESULT_VERSION - 1}
            (path / "other.json").write_text(json.dumps(older))
            with self.assertRaises(ValueError):
                stream_bench.load_results([path])
