# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Summaries of what a page and the topic connections recorded in one run."""

import bisect
import math
import statistics

NS_PER_MS = 1e6


def percentile(values, percent):
    """Returns the nearest-rank percentile of `values`, which must not be empty."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(percent / 100 * len(ordered)) - 1)]


def spread(values):
    """Returns the count, minimum, median, 95th percentile and maximum, or None."""
    if not values:
        return None
    return {
        "count": len(values),
        "min": min(values),
        "median": statistics.median(values),
        "p95": percentile(values, 95),
        "max": max(values),
    }


class ClockOffset:
    """Device time minus page time, from readings taken during a run.

    A reading is `{"atMs", "deviceMinusPageMs", "uncertaintyMs"}`, with `atMs`
    in the page's clock. Between two readings the offset is interpolated, and
    the larger uncertainty of the two applies.
    """

    def __init__(self, readings):
        self.readings = sorted(readings, key=lambda reading: reading["atMs"])
        if not self.readings:
            raise ValueError("no clock offset was measured")
        self._times = [reading["atMs"] for reading in self.readings]

    def _around(self, at_ms):
        after = bisect.bisect_left(self._times, at_ms)
        return (
            self.readings[max(0, after - 1)],
            self.readings[min(after, len(self.readings) - 1)],
        )

    def at(self, at_ms):
        """Returns the offset in milliseconds at the page time `at_ms`."""
        before, after = self._around(at_ms)
        span = after["atMs"] - before["atMs"]
        if span <= 0:
            return before["deviceMinusPageMs"]
        share = (at_ms - before["atMs"]) / span
        change = after["deviceMinusPageMs"] - before["deviceMinusPageMs"]
        return before["deviceMinusPageMs"] + share * change

    def uncertainty_at(self, at_ms):
        """Returns the uncertainty in milliseconds at the page time `at_ms`."""
        return max(reading["uncertaintyMs"] for reading in self._around(at_ms))


def stamp_ms(item):
    """Returns the stamp of a scan or a message in milliseconds."""
    return item["sec"] * 1000 + item["nanosec"] / NS_PER_MS


def _is_step(stamp_gap, received_gap, period):
    """Returns whether the stamps moved by much more than time did."""
    return stamp_gap / 2 - period > received_gap


def count_slots(stamps_ms, received_ms):
    """Counts the scans a sensor with a steady period took between the first
    and the last of `stamps_ms`, which are in order of arrival.

    `received_ms` holds the time each was received. A step in the stamps that
    the times of receipt do not show, such as a recording starting over, counts
    as one period. Returns the count and the period in milliseconds, which is
    None for fewer than two stamps.
    """
    gaps = [b - a for a, b in zip(stamps_ms, stamps_ms[1:]) if b > a]
    if not gaps:
        return len(stamps_ms), None
    period = statistics.median(gaps)
    slots = 1
    for i in range(1, len(stamps_ms)):
        gap = stamps_ms[i] - stamps_ms[i - 1]
        step = gap <= 0 or _is_step(gap, received_ms[i] - received_ms[i - 1], period)
        slots += 1 if step else max(1, round(gap / period))
    return slots, period


def queue_depths(received, done):
    """Returns, for each item, how many items received before it were not done
    at the moment it was received. Both lists are in the order of receipt."""
    finished = sorted(done)
    return [index - bisect.bisect_right(finished, moment) for index, moment in enumerate(received)]


def _timed_scans(scans, clock):
    """Returns the scans that have a timing message, with every time in
    milliseconds of the device's clock."""
    timed = []
    for scan in scans:
        if scan.get("receivedNs") is None or scan.get("writtenNs") is None:
            continue
        entry = {
            "stamp": stamp_ms(scan),
            "received": scan["receivedNs"] / NS_PER_MS,
            "written": scan["writtenNs"] / NS_PER_MS,
        }
        for key in ("arrived", "decoded", "drawn"):
            value = scan.get(f"{key}Ms")
            entry[key] = None if value is None else value + clock.at(value)
        if scan.get("arrivedMs") is not None:
            entry["uncertainty"] = clock.uncertainty_at(scan["arrivedMs"])
        timed.append(entry)
    return timed


def _differences(items, start, end):
    return spread(
        [
            item[end] - item[start]
            for item in items
            if item.get(start) is not None and item.get(end) is not None
        ]
    )


def summarize_scans(report, offsets, ended_ms):
    """Summarizes the scans of a page's report. Returns None without scans.

    `offsets` are the clock offsets read during the run, as `ClockOffset`
    takes them. `ended_ms` is when the report was taken, in the page's clock.
    Latencies are in milliseconds. `received` is the time websrv received the
    scan from Zenoh.
    """
    scans = report.get("scans") or []
    if not scans:
        return None
    window_s = (ended_ms - report["startedMs"]) / 1000
    arrivals = [scan["arrivedMs"] for scan in scans]
    received = [scan.get("receivedNs") for scan in scans]
    slots, period = count_slots(
        [stamp_ms(scan) for scan in scans],
        arrivals if None in received else [ns / NS_PER_MS for ns in received],
    )
    if period:
        for quiet in (arrivals[0] - report["startedMs"], ended_ms - arrivals[-1]):
            slots += max(0, math.floor(quiet / period) - 2)
    decoded = sum(scan.get("decodedMs") is not None for scan in scans)
    summary = {
        "arrived": len(scans),
        "decoded": decoded,
        "drawn": sum(scan.get("drawnMs") is not None for scan in scans),
        "slots": slots,
        "period_ms": period,
        "mbit_s": sum(scan["bytes"] for scan in scans) * 8 / 1e6 / window_s,
        "bytes": spread([scan["bytes"] for scan in scans]),
        "decode_ms": spread(
            [
                scan["decodedMs"] - scan["arrivedMs"]
                for scan in scans
                if scan.get("decodedMs") is not None
            ]
        ),
        "timed": 0,
    }
    if not offsets:
        return summary

    timed = _timed_scans(scans, ClockOffset(offsets))
    summary["timed"] = len(timed)
    if not timed:
        return summary
    summary["clock_uncertainty_ms"] = max(reading["uncertaintyMs"] for reading in offsets)
    summary["latency_ms"] = {
        "stamp_to_received": _differences(timed, "stamp", "received"),
        "received_to_written": _differences(timed, "received", "written"),
        "written_to_arrived": _differences(timed, "written", "arrived"),
        "arrived_to_decoded": _differences(timed, "arrived", "decoded"),
        "decoded_to_drawn": _differences(timed, "decoded", "drawn"),
        "received_to_decoded": _differences(timed, "received", "decoded"),
        "stamp_to_drawn": _differences(timed, "stamp", "drawn"),
    }
    summary["arrived_before_received"] = sum(
        item["arrived"] < item["received"] - item["uncertainty"]
        for item in timed
        if item["arrived"] is not None
    )
    received = [item["received"] for item in timed]
    summary["websrv_queue"] = spread(queue_depths(received, [item["written"] for item in timed]))
    passed = float("inf")
    caught_up = []
    for item in reversed(timed):
        passed = min(passed, float("inf") if item["decoded"] is None else item["decoded"])
        caught_up.append(passed)
    summary["scans_behind"] = spread(queue_depths(received, caught_up))
    return summary


def summarize_memory(samples):
    """Returns the medians of the first and the last quarter of the page's
    memory readings, and the slope of the line that fits them best."""
    if len(samples) < 4:
        return None
    used = [sample["usedBytes"] / 1e6 for sample in samples]
    minutes = [sample["atMs"] / 60000 for sample in samples]
    quarter = len(used) // 4
    slope = statistics.linear_regression(minutes, used).slope
    return {
        "first_mb": statistics.median(used[:quarter]),
        "last_mb": statistics.median(used[-quarter:]),
        "slope_mb_per_min": slope,
        "minutes": minutes[-1] - minutes[0],
    }


def summarize_page(report, offsets, ended_ms):
    """Summarizes everything in a page's report."""
    window_s = (ended_ms - report["startedMs"]) / 1000
    frames = report["frames"]
    durations = [task["durationMs"] for task in report["longTasks"]]
    return {
        "window_s": window_s,
        "scans": summarize_scans(report, offsets, ended_ms),
        "frames": {
            "per_s": frames["count"] / window_s,
            "interval_ms": spread(frames["intervalsMs"]),
        },
        "long_tasks": {
            "count": len(durations),
            "total_ms": sum(durations),
            "max_ms": max(durations, default=0),
        },
        "memory": summarize_memory(report["memory"]),
    }


def stamp_rate(messages):
    """Returns the messages per second according to their stamps, or None.

    Messages are in order of arrival. A repeated stamp is not a new message,
    and a step in the stamps is left out.
    """
    stamped = [m for m in messages if m["sec"] is not None]
    pairs = [
        (stamp_ms(b) - stamp_ms(a), b["atMs"] - a["atMs"]) for a, b in zip(stamped, stamped[1:])
    ]
    pairs = [pair for pair in pairs if pair[0] > 0]
    if not pairs:
        return None
    period = statistics.median(gap for gap, _ in pairs)
    gaps = [gap for gap, received in pairs if not _is_step(gap, received, period)]
    return 1000 * len(gaps) / sum(gaps) if gaps else None


def summarize_topic(messages, window_s):
    """Summarizes the messages of one topic connection.

    A message is `{"atMs", "bytes", "sec", "nanosec"}`, with None for a stamp
    that could not be read. `hz` comes from the stamps, `messages_per_s` from
    the number received.
    """
    return {
        "messages": len(messages),
        "hz": stamp_rate(messages),
        "messages_per_s": len(messages) / window_s,
        "mbit_s": sum(m["bytes"] for m in messages) * 8 / 1e6 / window_s,
    }
