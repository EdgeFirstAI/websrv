# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Summaries of what a page and the topic connections recorded in one run."""

import bisect
import itertools
import math
import statistics

NS_PER_MS = 1e6
MAX_SCANS = 20_000
# Number of messages after a gap in which the least delayed one is looked for.
STEP_WINDOW = 20
"""Scans that a page keeps in its report, the newest ones."""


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


def _steps(stamps, received, period):
    """Returns, for each of `stamps` but the first, whether the stamps jumped
    there: they went back or stood still, or they moved by much more than time
    did. The time is that between the least delayed messages on both sides, so
    that a late message before a gap does not make the gap a jump."""
    leads = [stamp - moment for stamp, moment in zip(stamps, received)]
    steps = []
    before = -math.inf
    for i in range(1, len(stamps)):
        before = max(before, leads[i - 1])
        gap = stamps[i] - stamps[i - 1]
        jumped = gap < 0 or max(leads[i : i + STEP_WINDOW]) - before > gap / 2 + period
        if jumped:
            before = -math.inf
        steps.append(jumped or gap == 0)
    return steps


def number_slots(stamps_ms, received_ms, period=None):
    """Numbers the periods of a sensor with a steady period that `stamps_ms`,
    in order of arrival, fall into. The first is 0.

    `received_ms` holds the time each was received. A step in the stamps that
    the times of receipt do not show, such as a recording starting over, counts
    as one period. `period` is in milliseconds; if it is None, it is the median
    gap between the stamps. Returns the numbers and the period, which is None
    if it is not given and there are fewer than two stamps.
    """
    gaps = [b - a for a, b in zip(stamps_ms, stamps_ms[1:]) if b > a]
    if not gaps:
        return list(range(len(stamps_ms))), period
    period = period or statistics.median(gaps)
    numbers = [0]
    for i, step in enumerate(_steps(stamps_ms, received_ms, period), 1):
        gap = stamps_ms[i] - stamps_ms[i - 1]
        numbers.append(numbers[-1] + (1 if step else max(1, round(gap / period))))
    return numbers, period


def count_slots(stamps_ms, received_ms, period=None):
    """Counts the periods of the sensor from the first to the last of
    `stamps_ms`. Takes and returns the same as `number_slots` otherwise."""
    numbers, period = number_slots(stamps_ms, received_ms, period)
    return (numbers[-1] + 1 if numbers else 0), period


def queue_depths(received, done):
    """Returns, for each item, how many items received before it were not done
    at the moment it was received. Both lists are in the order of receipt."""
    finished = sorted(done)
    return [
        max(0, index - bisect.bisect_right(finished, moment))
        for index, moment in enumerate(received)
    ]


def _first_from(moments):
    """Returns, for each moment, the earliest of it and those after it."""
    return list(itertools.accumulate(reversed(moments), min))[::-1]


def scans_behind(timed, period=None, late=0, every_period=True, started=None, ended=None):
    """Returns, for each scan, how many scans before it the page had neither
    decoded nor passed over when websrv received it.

    `timed` holds the scans that arrived, as `_timed_scans` returns them.
    `late` moves the decoding times by that many times their uncertainty. With
    `every_period`, a period of the sensor without a scan counts as a scan that
    websrv received and the page did not decode. So does each period between
    `started` and the first scan and between the last scan and `ended`, both in
    milliseconds of the device's clock.
    """
    received, decoded = [], []
    numbers, _ = number_slots(
        [item["stamp"] for item in timed], [item["received"] for item in timed], period
    )
    if every_period and period and started is not None:
        first = timed[0]["received"]
        for step in range(math.floor((first - started) / period), 0, -1):
            received.append(first - step * period)
            decoded.append(math.inf)
    for i, item in enumerate(timed):
        if every_period and i:
            steps = numbers[i] - numbers[i - 1]
            before = timed[i - 1]["received"]
            for step in range(1, steps):
                received.append(before + (item["received"] - before) * step / steps)
                decoded.append(math.inf)
        received.append(item["received"])
        done = item["decoded"]
        decoded.append(math.inf if done is None else done + late * item["uncertainty"])
    if every_period and period and ended is not None:
        last = timed[-1]["received"]
        for step in range(1, math.floor((ended - last) / period) + 1):
            received.append(last + step * period)
            decoded.append(math.inf)
    return queue_depths(received, _first_from(decoded))


def scans_unconfirmed(timed, late=0):
    """Returns, for each scan that arrived, how many scans were written and not
    confirmed at the moment it was written, itself included.

    A page confirms a scan, and those written before it, when it has decoded it.
    It also confirms one it could not decode, at a time it doesn't report. With
    `late` below 0 that is when the scan arrived, otherwise when the next scan
    was decoded. Takes the same `timed` and `late` as `scans_behind`.
    """
    written = [item["written"] for item in timed]
    confirmed = []
    for item in timed:
        done = item["decoded"]
        if done is None:
            done = item["arrived"] if late < 0 else math.inf
        done += late * item["uncertainty"]
        confirmed.append(max(done, math.nextafter(item["written"], math.inf)))
    return [depth + 1 for depth in queue_depths(written, _first_from(confirmed))]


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


def summarize_scans(report, offsets, ended_ms, period=None):
    """Summarizes the scans of a page's report. Returns None without scans.

    `offsets` are the clock offsets read during the run, as `ClockOffset`
    takes them. `ended_ms` is when the report was taken, in the page's clock.
    `period` is the sensor's, in milliseconds, as `number_slots` takes it.
    Latencies are in milliseconds. `received` is the time websrv received the
    scan from Zenoh. `scans_behind_range` holds the largest number of scans
    behind if only the scans that arrived count and the page's clock is as early
    as its uncertainty allows, and if every period of the sensor counts and the
    clock is as late. `unconfirmed_range` holds the largest number of
    `scans_unconfirmed` with the page's clock, and the confirmation of scans it
    could not decode, as early and as late as they can be. When the
    page's record of scans is full, the summary starts at the first scan in it.
    """
    scans = report.get("scans") or []
    if not scans:
        return None
    arrivals = [scan["arrivedMs"] for scan in scans]
    record_full = len(scans) >= MAX_SCANS
    started_ms = arrivals[0] if record_full else report["startedMs"]
    window_s = (ended_ms - started_ms) / 1000
    received = [scan.get("receivedNs") for scan in scans]
    slots, period = count_slots(
        [stamp_ms(scan) for scan in scans],
        arrivals if None in received else [ns / NS_PER_MS for ns in received],
        period,
    )
    if period:
        for quiet in (arrivals[0] - started_ms, ended_ms - arrivals[-1]):
            slots += max(0, math.floor(quiet / period) - 2)
    decoded = sum(scan.get("decodedMs") is not None for scan in scans)
    summary = {
        "arrived": len(scans),
        "decoded": decoded,
        "drawn": sum(scan.get("drawnMs") is not None for scan in scans),
        "record_full": record_full,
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

    clock = ClockOffset(offsets)
    timed = _timed_scans(scans, clock)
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
    started = started_ms + clock.at(started_ms)
    ended = ended_ms + clock.at(ended_ms)
    latest = ended + clock.uncertainty_at(ended_ms)
    summary["scans_behind"] = spread(scans_behind(timed, period, started=started, ended=ended))
    summary["scans_behind_range"] = [
        max(scans_behind(timed, period, late=-1, every_period=False)),
        max(scans_behind(timed, period, late=1, started=started, ended=latest)),
    ]
    summary["unconfirmed_range"] = [max(scans_unconfirmed(timed, late)) for late in (-1, 1)]
    return summary


def summarize_memory(samples):
    """Returns the medians of the first and the last quarter of the memory
    readings `samples`, and the slope of the line that fits them best."""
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


def _covers(samples, window_s):
    """Returns whether readings reach from the start to the end of `window_s`
    seconds without a gap, give or take a tenth of it."""
    if len(samples) < 2:
        return False
    times = [sample["atMs"] / 1000 for sample in samples]
    gaps = [b - a for a, b in zip(times, times[1:])]
    return max(*gaps, window_s - (times[-1] - times[0])) <= window_s / 10


def summarize_page(report, offsets, ended_ms, period=None, processes=()):
    """Summarizes everything in a page's report. Takes the same as
    `summarize_scans`, and the memory readings of the browser's processes."""
    window_s = (ended_ms - report["startedMs"]) / 1000

    def memory(samples):
        return summarize_memory(samples) if _covers(samples, window_s) else None

    frames = report["frames"]
    durations = [task["durationMs"] for task in report["longTasks"]]
    return {
        "window_s": window_s,
        "scans": summarize_scans(report, offsets, ended_ms, period),
        "frames": {
            "per_s": frames["count"] / window_s,
            "interval_ms": spread(frames["intervalsMs"]),
        },
        "long_tasks": {
            "count": len(durations),
            "total_ms": sum(durations),
            "max_ms": max(durations, default=0),
        },
        "memory": memory(report["memory"]),
        "process_memory": memory(processes),
    }


def stamp_rate(messages, started_ms=None, ended_ms=None):
    """Returns the messages per second according to their stamps, or None.

    Messages are in order of arrival. A repeated stamp is not a new message,
    and a step in the stamps is left out. With `started_ms` and `ended_ms`, more
    than two periods without a message after the start or before the end count
    as time in which messages were missing.
    """
    stamped = [m for m in messages if m["sec"] is not None]
    stamps = [stamp_ms(m) for m in stamped]
    gaps = [b - a for a, b in zip(stamps, stamps[1:])]
    forward = [gap for gap in gaps if gap > 0]
    if not forward:
        return None
    period = statistics.median(forward)
    steps = _steps(stamps, [m["atMs"] for m in stamped], period)
    gaps = [gap for gap, step in zip(gaps, steps) if not step]
    if not gaps:
        return None
    silent = 0
    if started_ms is not None and ended_ms is not None:
        for quiet in (stamped[0]["atMs"] - started_ms, ended_ms - stamped[-1]["atMs"]):
            silent += max(0, math.floor(quiet / period) - 2) * period
    return 1000 * len(gaps) / (sum(gaps) + silent)


def summarize_topic(messages, started_ms, ended_ms):
    """Summarizes the messages that one topic connection received between
    `started_ms` and `ended_ms`, in the clock of their `atMs`.

    A message is `{"atMs", "bytes", "sec", "nanosec"}`, with None for a stamp
    that could not be read. `hz` comes from the stamps, `messages_per_s` from
    the number received.
    """
    window_s = (ended_ms - started_ms) / 1000
    return {
        "messages": len(messages),
        "hz": stamp_rate(messages, started_ms, ended_ms),
        "messages_per_s": len(messages) / window_s,
        "mbit_s": sum(m["bytes"] for m in messages) * 8 / 1e6 / window_s,
    }
