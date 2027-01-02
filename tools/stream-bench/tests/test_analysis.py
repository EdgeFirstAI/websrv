# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

import random
import unittest

import analysis

START_MS = 1_798_578_000_000.0


def split(ms):
    sec = int(ms // 1000)
    return {"sec": sec, "nanosec": round((ms - sec * 1000) * 1e6)}


def make_scan(stamp_ms, offset_ms, received=20, written=25, arrived=30, decoded=36, drawn=40):
    """Returns a scan with each time given in milliseconds after its stamp, on
    a page whose clock is `offset_ms` behind the device's."""
    page = stamp_ms - offset_ms
    return {
        **split(stamp_ms),
        "bytes": 500_000,
        "receivedNs": (stamp_ms + received) * 1e6,
        "writtenNs": (stamp_ms + written) * 1e6,
        "arrivedMs": page + arrived,
        "decodedMs": None if decoded is None else page + decoded,
        "drawnMs": None if drawn is None else page + drawn,
    }


def make_report(scans, offset_ms):
    return {
        "startedMs": START_MS - offset_ms,
        "scans": scans,
        "frames": {"count": 600, "intervalsMs": [16.0] * 599 + [50.0]},
        "longTasks": [{"startMs": 0, "durationMs": 61}, {"startMs": 90, "durationMs": 55}],
        "memory": [],
    }


def reading(at_ms, offset_ms, uncertainty_ms=1.0):
    return {"atMs": at_ms, "deviceMinusPageMs": offset_ms, "uncertaintyMs": uncertainty_ms}


def simulated_reading(rng, page_ms, offset_ms, there_ms, back_ms):
    """Returns the best of 60 round trips whose shortest legs are `there_ms`
    and `back_ms`, on a page whose clock is `offset_ms` behind the device's."""
    best = None
    for _ in range(60):
        sent = page_ms
        handled = sent + there_ms + rng.expovariate(0.2)
        returned = handled + back_ms + rng.expovariate(0.2)
        trip = returned - sent
        if best is None or trip < best[0]:
            best = (trip, handled + offset_ms - (sent + returned) / 2)
    return reading(page_ms, best[1], best[0] / 2)


class SpreadTest(unittest.TestCase):
    def test_describes_values(self):
        self.assertEqual(
            analysis.spread(list(range(1, 101))),
            {"count": 100, "min": 1, "median": 50.5, "p95": 95, "max": 100},
        )
        self.assertEqual(analysis.spread([7])["p95"], 7)
        self.assertIsNone(analysis.spread([]))


class ClockOffsetTest(unittest.TestCase):
    def test_interpolates_between_readings(self):
        clock = analysis.ClockOffset([reading(2000, 14, 3), reading(1000, 10, 2)])
        self.assertEqual(clock.at(1500), 12)
        self.assertEqual(clock.at(1000), 10)
        self.assertEqual(clock.at(0), 10)
        self.assertEqual(clock.at(9000), 14)
        self.assertEqual(clock.uncertainty_at(1500), 3)
        self.assertEqual(clock.uncertainty_at(500), 2)

    def test_needs_a_reading(self):
        with self.assertRaises(ValueError):
            analysis.ClockOffset([])

    def test_stays_within_its_uncertainty(self):
        rng = random.Random(1)
        for offset, there, back in ((0, 2, 2), (-3e6, 1, 1), (250, 1, 40), (250, 40, 1)):
            with self.subTest(offset=offset, there=there, back=back):
                drift = 2e-5
                readings = [
                    simulated_reading(rng, at, offset + drift * at, there, back)
                    for at in range(0, 1_800_000, 20_000)
                ]
                clock = analysis.ClockOffset(readings)
                for at in range(0, 1_780_000, 7_000):
                    error = abs(clock.at(at) - (offset + drift * at))
                    self.assertLessEqual(error, clock.uncertainty_at(at) + 1e-6)


class SlotsTest(unittest.TestCase):
    def test_counts_missing_scans(self):
        stamps = [i * 100 + (i % 3) for i in range(100) if i not in (10, 50, 51, 52, 53, 54)]
        slots, period = analysis.count_slots(stamps, [s + 20 for s in stamps])
        self.assertEqual(slots, 100)
        self.assertAlmostEqual(period, 100, delta=2)

    def test_a_step_in_the_stamps_is_one_period(self):
        received = [i * 100 for i in range(20)]
        for step in (60_000, -60_000):
            stamps = [at + (step if i >= 10 else 0) for i, at in enumerate(received)]
            self.assertEqual(analysis.count_slots(stamps, received)[0], 20)

    def test_few_scans(self):
        self.assertEqual(analysis.count_slots([5], [5]), (1, None))
        self.assertEqual(analysis.count_slots([], []), (0, None))


class QueueTest(unittest.TestCase):
    def test_counts_what_is_not_done(self):
        self.assertEqual(analysis.queue_depths([0, 10, 20, 30], [25, 26, 27, 31]), [0, 1, 2, 0])
        self.assertEqual(analysis.queue_depths([0, 10], [-5, 5]), [0, 0])


class ScansTest(unittest.TestCase):
    def summarize(self, scans, offset=0.0, window_ms=1000, period=None):
        report = make_report(scans, offset)
        ended = START_MS + window_ms - offset
        return analysis.summarize_scans(report, [reading(START_MS, offset)], ended, period)

    def test_times_are_in_the_device_clock(self):
        scans = [make_scan(START_MS + i * 100, 12_345.5) for i in range(10)]
        summary = self.summarize(scans, 12_345.5)
        expected = {
            "stamp_to_received": 20,
            "received_to_written": 5,
            "written_to_arrived": 5,
            "arrived_to_decoded": 6,
            "decoded_to_drawn": 4,
            "received_to_decoded": 16,
            "stamp_to_drawn": 40,
        }
        for name, value in expected.items():
            self.assertAlmostEqual(summary["latency_ms"][name]["median"], value, places=2)
        self.assertEqual((summary["arrived"], summary["decoded"], summary["slots"]), (10, 10, 10))
        self.assertAlmostEqual(summary["mbit_s"], 40)
        self.assertEqual(summary["websrv_queue"]["max"], 0)
        self.assertEqual(summary["arrived_before_received"], 0)

    def test_a_stream_that_stops_is_missing_scans(self):
        scans = [make_scan(START_MS + i * 100, 0) for i in range(5)]
        self.assertGreaterEqual(self.summarize(scans, window_ms=2000)["slots"], 17)

    def test_scans_behind(self):
        scans = [make_scan(START_MS + i * 100, 0, decoded=350, arrived=340) for i in range(10)]
        self.assertEqual(self.summarize(scans)["scans_behind"]["max"], 3)

    def test_scans_behind_counts_those_that_never_arrived(self):
        scans = [
            make_scan(START_MS + i * 100, 0, written=390, arrived=395, decoded=400)
            for i in range(0, 50, 5)
        ]
        summary = self.summarize(scans, window_ms=5000, period=100)
        self.assertGreaterEqual(summary["slots"], 46)
        self.assertEqual(summary["scans_behind"]["max"], 7)
        self.assertEqual(summary["scans_behind_range"], [0, 7])

    def test_latencies_and_their_uncertainty_come_together(self):
        timed = make_scan(START_MS, 0)
        untimed = {**timed, "receivedNs": None, "writtenNs": None}
        offsets = [reading(START_MS, 0)]
        for scan, taken, expected in (
            (timed, offsets, True),
            (timed, [], False),
            (untimed, offsets, False),
        ):
            summary = analysis.summarize_scans(make_report([scan], 0), taken, START_MS + 1000)
            self.assertEqual("latency_ms" in summary, expected)
            self.assertEqual("clock_uncertainty_ms" in summary, expected)

    def test_scans_behind_counts_a_silence_at_the_end(self):
        scans = [make_scan(START_MS + i * 100, 0) for i in range(20)]
        steady = self.summarize(scans, window_ms=2000)
        self.assertEqual(steady["scans_behind_range"], [0, 0])
        stalled = self.summarize(scans, window_ms=5000)
        self.assertEqual(stalled["scans_behind_range"], [0, 29])
        self.assertEqual(stalled["scans_behind"]["max"], 29)

    def test_scans_behind_counts_a_silence_at_the_start(self):
        scans = [make_scan(START_MS + 3000 + i * 100, 0) for i in range(20)]
        stalled = self.summarize(scans, window_ms=5000)
        self.assertEqual(stalled["scans_behind_range"][0], 0)
        self.assertGreaterEqual(stalled["scans_behind_range"][1], 29)

    def test_scans_behind_has_the_range_of_the_clock_offset(self):
        scans = [make_scan(START_MS + i * 100, 0, arrived=100, decoded=130) for i in range(20)]
        report = make_report(scans, 0)
        ended = START_MS + 2000
        summary = analysis.summarize_scans(report, [reading(START_MS, 0, 300)], ended)
        self.assertEqual(summary["scans_behind"]["max"], 1)
        self.assertEqual(summary["scans_behind_range"], [0, 4])

    def test_unconfirmed_scans_count_the_one_being_written(self):
        for decoded, expected in ((36, 1), (124, 1), (126, 2), (226, 3)):
            scans = [make_scan(START_MS + i * 100, 0, decoded=decoded) for i in range(10)]
            found = analysis.summarize_scans(
                make_report(scans, 0), [reading(START_MS, 0, 0)], START_MS + 1000
            )
            self.assertEqual(found["unconfirmed_range"], [expected, expected])

    def test_a_scan_the_page_could_not_decode_is_confirmed_between_its_arrival_and_the_next(self):
        for undecoded, arrived, expected in (
            ((100, 200), 30, [1, 2]),
            ((100, 101), 30, [1, 3]),
            ((100, 101), 130, [2, 3]),
            (range(600), 30, [1, 600]),
        ):
            scans = [
                make_scan(START_MS + i * 100, 0, arrived=arrived, decoded=None)
                if i in undecoded
                else make_scan(START_MS + i * 100, 0)
                for i in range(600)
            ]
            found = analysis.summarize_scans(
                make_report(scans, 0), [reading(START_MS, 0, 0)], START_MS + 60_000
            )
            self.assertEqual(found["unconfirmed_range"], expected)

    def test_scans_the_page_rejects_do_not_hide_the_ones_written_ahead(self):
        for rejects, expected in (
            (lambda i: False, [4, 4]),
            (lambda i: i % 50 == 0, [4, 5]),
            (lambda i: i % 2 == 0, [2, 5]),
            (lambda i: True, [1, 300]),
        ):
            scans = [
                make_scan(
                    START_MS + i * 100,
                    0,
                    received=0,
                    written=2,
                    arrived=5,
                    decoded=None if rejects(i) else 355,
                )
                for i in range(300)
            ]
            found = analysis.summarize_scans(
                make_report(scans, 0), [reading(START_MS, 0)], START_MS + 30_000
            )
            self.assertEqual(found["unconfirmed_range"], expected)

    def test_a_confirmation_covers_the_scans_written_before(self):
        decoded = [36, 36, 36, 400, 36, 126, 126, 126]
        scans = [make_scan(START_MS + i * 100, 0, decoded=ms) for i, ms in enumerate(decoded)]
        found = analysis.summarize_scans(
            make_report(scans, 0), [reading(START_MS, 0, 0)], START_MS + 1000
        )
        self.assertEqual(found["unconfirmed_range"], [2, 2])

    def test_unconfirmed_scans_have_the_range_of_the_clock_offset(self):
        scans = [make_scan(START_MS + i * 100, 0, decoded=120) for i in range(10)]
        found = analysis.summarize_scans(
            make_report(scans, 0), [reading(START_MS, 0, 10)], START_MS + 1000
        )
        self.assertEqual(found["unconfirmed_range"], [1, 2])

    def test_a_full_record_counts_from_its_first_scan(self):
        capped = analysis.MAX_SCANS
        self.addCleanup(setattr, analysis, "MAX_SCANS", capped)
        analysis.MAX_SCANS = 10
        scans = [make_scan(START_MS + 5000 + i * 100, 0) for i in range(10)]
        summary = self.summarize(scans, window_ms=6000)
        self.assertTrue(summary["record_full"])
        self.assertEqual(summary["slots"], 10)
        self.assertAlmostEqual(summary["mbit_s"], 41.2, places=1)
        self.assertFalse(self.summarize(scans[1:], window_ms=6000)["record_full"])

    def test_a_scan_the_page_skipped_is_not_behind_for_ever(self):
        scans = [
            make_scan(START_MS + i * 100, 0, decoded=None if i == 2 else 36, drawn=None)
            for i in range(10)
        ]
        summary = self.summarize(scans)
        self.assertEqual(summary["decoded"], 9)
        self.assertEqual(summary["drawn"], 0)
        self.assertEqual(summary["scans_behind"]["max"], 1)

    def test_a_wrong_offset_shows(self):
        scans = [make_scan(START_MS + i * 100, 0) for i in range(10)]
        report = make_report(scans, 0)
        summary = analysis.summarize_scans(report, [reading(START_MS, -50)], START_MS + 1000)
        self.assertEqual(summary["arrived_before_received"], 10)

    def test_without_timing_or_offset_there_are_no_latencies(self):
        scans = [make_scan(START_MS + i * 100, 0) for i in range(10)]
        summary = analysis.summarize_scans(make_report(scans, 0), [], START_MS + 1000)
        self.assertEqual(summary["timed"], 0)
        self.assertNotIn("latency_ms", summary)
        for scan in scans:
            scan["receivedNs"] = scan["writtenNs"] = None
        summary = self.summarize(scans)
        self.assertEqual((summary["timed"], summary["arrived"]), (0, 10))

    def test_values_the_page_does_not_have_are_skipped(self):
        scans = [make_scan(START_MS + i * 100, 0) for i in range(10)]
        scans[0]["receivedNs"] = scans[0]["writtenNs"] = None
        scans[1]["decodedMs"] = scans[1]["drawnMs"] = None
        scans[2]["drawnMs"] = None
        summary = self.summarize(scans)
        counts = {name: summary[name] for name in ("arrived", "decoded", "drawn", "timed", "slots")}
        self.assertEqual(counts, {"arrived": 10, "decoded": 9, "drawn": 8, "timed": 9, "slots": 10})
        self.assertEqual(summary["decode_ms"]["count"], 9)
        self.assertEqual(summary["latency_ms"]["received_to_decoded"]["count"], 8)
        self.assertAlmostEqual(summary["latency_ms"]["received_to_decoded"]["min"], 16, places=2)
        self.assertEqual(summary["latency_ms"]["decoded_to_drawn"]["count"], 7)

    def test_a_page_that_decodes_nothing(self):
        scans = [make_scan(START_MS + i * 100, 0, decoded=None, drawn=None) for i in range(10)]
        summary = self.summarize(scans)
        self.assertEqual((summary["decoded"], summary["drawn"]), (0, 0))
        self.assertIsNone(summary["decode_ms"])
        self.assertIsNone(summary["latency_ms"]["received_to_decoded"])
        self.assertEqual(summary["scans_behind"]["max"], 9)

    def test_no_scans(self):
        self.assertIsNone(self.summarize([]))


class PageTest(unittest.TestCase):
    def test_frames_tasks_and_memory(self):
        report = make_report([], 0)
        report["memory"] = [
            {"atMs": START_MS + i * 10_000, "usedBytes": 50e6 + i * 1e6} for i in range(13)
        ]
        summary = analysis.summarize_page(report, [], START_MS + 120_000)
        self.assertEqual(summary["frames"]["per_s"], 5)
        self.assertEqual(summary["frames"]["interval_ms"]["max"], 50)
        self.assertEqual(summary["long_tasks"], {"count": 2, "total_ms": 116, "max_ms": 61})
        self.assertAlmostEqual(summary["memory"]["slope_mb_per_min"], 6)
        self.assertAlmostEqual(summary["memory"]["first_mb"], 51)
        self.assertAlmostEqual(summary["memory"]["last_mb"], 61)
        self.assertAlmostEqual(summary["memory"]["minutes"], 2)

    def test_memory_needs_readings_of_the_whole_run(self):
        readings = [{"atMs": i * 5000, "usedBytes": 50e6} for i in range(361)]
        for taken, expected in (
            (readings, True),
            (readings[::3], True),
            (readings[:12], False),
            (readings[-12:], False),
            (readings[:100] + readings[-100:], False),
            (readings[:271:90], False),
            ([], False),
        ):
            report = make_report([], 0)
            ended_ms = report["startedMs"] + 1_801_000
            report["memory"] = [{**r, "atMs": r["atMs"] + report["startedMs"]} for r in taken]
            summary = analysis.summarize_page(report, [], ended_ms, None, taken)
            self.assertEqual(summary["process_memory"] is not None, expected)
            self.assertEqual(summary["memory"] is not None, expected)


class TopicTest(unittest.TestCase):
    def message(self, stamp_ms, at_ms=None):
        return {"atMs": stamp_ms if at_ms is None else at_ms, "bytes": 125, **split(stamp_ms)}

    def test_rate_comes_from_the_stamps(self):
        messages = [self.message(START_MS + i * 50, i * 50 + (i % 2) * 30) for i in range(40)]
        summary = analysis.summarize_topic(messages, 0, 2000)
        self.assertAlmostEqual(summary["hz"], 20)
        self.assertEqual(summary["messages_per_s"], 20)
        self.assertAlmostEqual(summary["mbit_s"], 0.02)

    def test_a_dropout_lowers_the_rate(self):
        messages = [self.message(START_MS + i * 100) for i in range(101) if not 40 < i < 60]
        self.assertAlmostEqual(analysis.stamp_rate(messages), 8.1)

    def test_a_dropout_after_a_late_message_lowers_the_rate(self):
        messages = [
            self.message(
                START_MS + i * 100, 5999 if i == 40 else max(i * 100, 6000 if i > 40 else 0)
            )
            for i in range(101)
            if not 40 < i < 60
        ]
        self.assertAlmostEqual(analysis.stamp_rate(messages), 8.1)

    def test_a_step_forward_does_not_change_the_rate(self):
        for late in (0, 90):
            messages = [
                self.message(START_MS + i * 100 + (5000 if i > 50 else 0), i * 100 + i % 2 * late)
                for i in range(100)
            ]
            self.assertAlmostEqual(analysis.stamp_rate(messages), 10)

    def test_silence_at_the_ends_lowers_the_rate(self):
        messages = [self.message(START_MS + i * 100, i * 100) for i in range(101)]
        for window, expected in (((0, 10_000), 10), ((-250, 10_250), 10), ((0, 120_000), 0.835)):
            rate = analysis.summarize_topic(messages, *window)["hz"]
            self.assertAlmostEqual(rate, expected, places=2)
        self.assertLess(analysis.summarize_topic(messages, -10_000, 10_000)["hz"], 5.1)

    def test_repeats_and_steps_do_not_change_the_rate(self):
        messages = [
            self.message(START_MS + i * 100 - (500_000 if i > 50 else 0), i * 100)
            for i in range(100)
        ]
        messages.insert(10, dict(messages[9]))
        self.assertAlmostEqual(analysis.stamp_rate(messages), 10)

    def test_messages_without_stamps_have_no_rate(self):
        message = {"atMs": 0, "bytes": 1, "sec": None, "nanosec": None}
        self.assertIsNone(analysis.summarize_topic([message, message], 0, 1000)["hz"])
