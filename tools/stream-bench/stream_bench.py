#!/usr/bin/env python3
# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Measures a point cloud's trip from websrv to the screen, and what it costs
the device and the browser. See README.md."""

import argparse
import asyncio
import contextlib
import datetime
import json
import math
import platform
import sys
import time
import urllib.parse
from pathlib import Path

import analysis
import device as device_module
import topics
from browser import PageError, Viewer, find_chrome
from report import render

RESULT_VERSION = 3
PAGE_REPORT_VERSION = 1
OFFSET_INTERVAL_S = 20
CLOSE_S = 6
"""Time in which websrv notices that a page has gone and logs what it skipped."""
PAGES = {
    "none": None,
    "lidar": {"path": "/lidar", "color_mode": "vision_class", "topic": "fusion/lidar"},
    "navigation": {"path": "/navigation?layout=3d", "color_mode": None, "topic": None},
}
RATE_TOPICS = ("odometry", "costmap/status", "planner/status", "controller/status")


def parse_arguments(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    run = commands.add_parser("run", help="measure one configuration")
    add_device(run)
    run.add_argument("--page", choices=PAGES, default="lidar")
    run.add_argument(
        "--page-path", help="open this path instead; the page must provide window.streamTiming"
    )
    run.add_argument("--viewers", type=int, default=1, help="browser windows (default: 1)")
    run.add_argument(
        "--format",
        choices=("plain", "packed"),
        default="plain",
        help="form in which the LiDAR page is told to ask for point clouds (default: plain); "
        "the results name the form that the page received",
    )
    run.add_argument("--source", required=True, help="where the data comes from: replay or live")
    run.add_argument("--network", required=True, help="for example wired, wifi or poor")
    run.add_argument("--browser", required=True, help="name of the computer that shows the page")
    run.add_argument("--model", required=True, help="where the vision model runs: npu or ara240")
    run.add_argument(
        "--scan-rate",
        type=float,
        help="scans a second from the LiDAR; needed for poor (default: from the scans that arrive)",
    )
    run.add_argument("--note", default="", help="kept in the results")
    run.add_argument("--warmup", type=float, default=60, help="seconds (default: 60)")
    run.add_argument("--duration", type=float, default=120, help="seconds (default: 120)")
    run.add_argument("--repeats", type=int, default=3, help="default: 3")
    run.add_argument(
        "--rate-topics",
        nargs="*",
        default=list(RATE_TOPICS),
        help=f"small topics whose rates are measured (default: {' '.join(RATE_TOPICS)})",
    )
    run.add_argument("--interval", type=float, default=5, help="seconds between device readings")
    run.add_argument("--chrome", help="path of Chrome or Chromium")
    run.add_argument("--headless", action="store_true", help="show no window; not for results")
    run.add_argument("--out", type=Path, default=Path("results"), help="default: results")

    survey = commands.add_parser("topics", help="measure the size and rate of topics")
    survey.add_argument("--url", required=True, help="address of websrv, https://HOST")
    survey.add_argument("--duration", type=float, default=30, help="seconds (default: 30)")
    survey.add_argument("--compress", action="store_true", help="accept compressed messages")
    survey.add_argument(
        "--format",
        choices=("plain", "packed"),
        default="plain",
        help="form of point clouds (default: plain)",
    )
    survey.add_argument("--json", action="store_true", help="write JSON instead of a table")
    survey.add_argument("topics", nargs="+")

    versions = commands.add_parser("versions", help="list the versions on the device")
    add_device(versions, url=False)

    report = commands.add_parser("report", help="write tables from result files")
    report.add_argument("results", nargs="+", type=Path, help="result files or directories")
    report.add_argument(
        "--baseline",
        nargs="+",
        type=Path,
        default=[],
        help="earlier result files or directories to compare websrv's CPU with",
    )

    arguments = parser.parse_args(argv)
    if arguments.command == "run":
        if arguments.page == "none" and not arguments.page_path:
            arguments.viewers = 0
        if arguments.viewers == 0:
            arguments.page, arguments.page_path = "none", None
            arguments.format = "plain"
        if arguments.viewers < 0 or arguments.repeats < 1:
            parser.error("--viewers must not be negative and --repeats must be at least 1")
        if arguments.scan_rate is not None and arguments.scan_rate <= 0:
            parser.error("--scan-rate must be positive")
        if arguments.network == "poor" and arguments.viewers and not arguments.scan_rate:
            parser.error("--network poor needs --scan-rate")
        if arguments.duration <= 0 or arguments.warmup < 0 or arguments.interval <= 0:
            parser.error("--duration and --interval must be positive and --warmup not negative")
        if arguments.interval > arguments.duration:
            parser.error("--interval must not be longer than --duration")
    return arguments


def add_device(parser, url=True):
    if url:
        parser.add_argument("--url", required=True, help="address of websrv, https://HOST")
    where = parser.add_mutually_exclusive_group(required=True)
    where.add_argument("--ssh", metavar="USER@HOST", help="device to log in to without a password")
    where.add_argument("--local", action="store_true", help="websrv runs on this computer")
    parser.add_argument(
        "--docroot",
        default="/usr/share/edgefirst/webui",
        help="directory of the web UI on the device (default: %(default)s)",
    )


def url_port(url):
    """Returns the port of an http or https address."""
    parts = urllib.parse.urlsplit(url)
    return parts.port or (443 if parts.scheme == "https" else 80)


def page_for(arguments):
    """Returns the path, colour mode and topic of the page to open, or None.
    A topic of None stands for any."""
    if arguments.page_path:
        return {"path": arguments.page_path, "color_mode": None, "topic": None}
    return PAGES[arguments.page]


def page_address(arguments, page):
    """Returns the address that opens `page` with timing and the form of point
    clouds asked for. They replace `timing` and `format` in its path."""
    parts = urllib.parse.urlsplit(arguments.url.rstrip("/") + page["path"])
    added = {"timing": "true"}
    if arguments.format != "plain":
        added["format"] = arguments.format
    kept = urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
    query = [(name, value) for name, value in kept if name not in ("timing", "format")] + list(
        added.items()
    )
    return urllib.parse.urlunsplit(parts._replace(query=urllib.parse.urlencode(query)))


def received_format(reports):
    """Returns `packed` if every page says that it received packed scans, and
    otherwise `plain`. A report without a format counts as plain."""
    packed = reports and all(report.get("format") == "packed" for report in reports)
    return "packed" if packed else "plain"


def check_page(page, report, started_ms):
    """Raises PageError unless `report` is of the known version, covers the
    topic of `page`, has scans, and started at `started_ms`."""
    if report.get("version") != PAGE_REPORT_VERSION:
        raise PageError(f"the page's report has the unknown version {report.get('version')}")
    if page["topic"] and report["topic"] != page["topic"]:
        raise PageError(f"the page showed {report['topic']}, not {page['topic']}")
    if report["startedMs"] != started_ms:
        raise PageError("the page started again during the run")
    if not report["scans"]:
        raise PageError("the page received no scans")


async def poll_offsets(viewers, offsets):
    """Appends the clock offset of each viewer to its list until cancelled."""
    while True:
        for viewer, readings in zip(viewers, offsets):
            if reading := await viewer.read_offset():
                readings.append(reading)
        await asyncio.sleep(OFFSET_INTERVAL_S)


async def poll_memory(viewers, readings, interval_s):
    """Appends the memory of each viewer's browser to its list until
    cancelled."""
    while True:
        for viewer, taken in zip(viewers, readings):
            used = await viewer.read_memory()
            if used is not None:
                taken.append({"atMs": 1000 * time.monotonic(), "usedBytes": used})
        await asyncio.sleep(interval_s)


async def measure_pages(viewers, taps, device, arguments):
    """Measures for the duration of a run. Returns the device's readings, what
    each viewer recorded, the clock offsets and the browser's memory read for
    each, a summary of each tap's topic, and the start and end of the
    measurement by the device's clock, each as the earliest and the latest time
    it can be."""
    offsets = [[] for _ in viewers]
    memories = [[] for _ in viewers]
    before_start, _ = await device.time_s()
    starts = [await viewer.reset() for viewer in viewers]
    for tap in taps:
        tap.reset()
    started = time.monotonic()
    after_start = asyncio.create_task(device.time_s())
    polls = [
        asyncio.create_task(poll_offsets(viewers, offsets)),
        asyncio.create_task(poll_memory(viewers, memories, arguments.interval)),
    ]
    intervals = math.ceil(arguments.duration / arguments.interval)
    readings = asyncio.create_task(device.sample(arguments.duration / intervals, intervals + 1))
    try:
        await asyncio.sleep(arguments.duration)
        for poll in polls:
            if poll.done():
                await poll
    finally:
        for poll in polls:
            poll.cancel()
        await asyncio.gather(*polls, return_exceptions=True)
    for viewer, taken in zip(viewers, offsets):
        if reading := await viewer.read_offset():
            taken.append(reading)
    ended = time.monotonic()
    topic_rows = {
        tap.topic: {
            **analysis.summarize_topic(tap.messages, 1000 * started, 1000 * ended),
            "disconnects": tap.disconnects,
        }
        for tap in taps
    }
    before_end, _ = await device.time_s()
    pages = [await viewer.read_report() for viewer in viewers]
    _, after_end = await device.time_s()
    _, started_by = await after_start
    window = (before_start, started_by), (before_end, after_end)
    page = page_for(arguments)
    for (report, _), start in zip(pages, starts):
        check_page(page, report, start)
    host, samples = await readings
    return host, samples, pages, offsets, memories, topic_rows, window


async def run_once(arguments, device, versions, repeat):
    """Measures one repeat and returns its result."""
    page = page_for(arguments)
    started = datetime.datetime.now().astimezone()
    rules = await device_module.traffic_rules()
    profiles = arguments.out / "profiles"
    profiles.mkdir(parents=True, exist_ok=True)
    chrome = (arguments.chrome or find_chrome()) if page else None
    async with contextlib.AsyncExitStack() as stack:
        taps = [topics.TopicTap(arguments.url, topic) for topic in arguments.rate_topics]
        await stack.enter_async_context(topics.running(taps))
        viewers = []
        for index in range(arguments.viewers):
            viewer = Viewer(chrome, profiles, index, arguments.headless)
            viewers.append(await stack.enter_async_context(viewer))
        for viewer in viewers:
            await viewer.open(page_address(arguments, page), page["color_mode"])
        browser = await viewers[0].describe() if viewers else None

        await asyncio.sleep(arguments.warmup)
        host, samples, pages, offsets, memories, topic_rows, window = await measure_pages(
            viewers, taps, device, arguments
        )
    if viewers:
        await asyncio.sleep(CLOSE_S)
    skips = await device.skips(*window) or {"messages": None, "scans": None}

    period = 1000 / arguments.scan_rate if arguments.scan_rate else None
    summaries = [
        analysis.summarize_page(report, taken, ended_ms, period, memory)
        for (report, ended_ms), taken, memory in zip(pages, offsets, memories)
    ]
    seen = {(scan["sec"], scan["nanosec"]) for report, _ in pages for scan in report["scans"]}
    return {
        "version": RESULT_VERSION,
        "started": started.isoformat(timespec="seconds"),
        "repeat": repeat,
        "config": {
            "source": arguments.source,
            "page": arguments.page_path or arguments.page,
            "viewers": arguments.viewers,
            "format": received_format([report for report, _ in pages]),
            "network": arguments.network,
            "browser": arguments.browser,
            "model": arguments.model,
            "duration_s": arguments.duration,
        },
        "requested_format": arguments.format,
        "scan_rate_hz": arguments.scan_rate,
        "note": arguments.note,
        "headless": arguments.headless,
        "url": arguments.url,
        "local": arguments.local,
        "client": {
            "system": platform.platform(),
            "browser": browser,
            "traffic_rules": rules,
        },
        "versions": versions,
        "device": device_module.summarize(host, samples, url_port(arguments.url)),
        "lagged_messages": skips["messages"],
        "skipped_scans": skips["scans"],
        "topics": topic_rows,
        "scans_seen": len(seen),
        "viewers": [
            {
                "summary": summary,
                "report": report,
                "offsets": taken,
                "processMemory": memory,
                "endedMs": ended_ms,
            }
            for summary, (report, ended_ms), taken, memory in zip(
                summaries, pages, offsets, memories
            )
        ],
    }


def result_name(result):
    """Returns the file name of a result."""
    config = result["config"]
    parts = [
        result["started"][:19].replace(":", "").replace("T", "-"),
        config["source"],
        config["page"],
        f"{config['viewers']}v",
        *(["packed"] if config.get("format") == "packed" else []),
        config["network"],
        config["browser"],
        config["model"],
        str(result["repeat"]),
    ]
    text = "_".join(parts)
    return "".join(c if c.isalnum() or c in "-_." else "-" for c in text) + ".json"


async def command_run(arguments):
    device = device_module.Device(arguments.ssh)
    versions = await device.versions(arguments.docroot)
    results = []
    for repeat in range(1, arguments.repeats + 1):
        print(f"Repeat {repeat} of {arguments.repeats}", file=sys.stderr, flush=True)
        result = await run_once(arguments, device, versions, repeat)
        path = arguments.out / result_name(result)
        path.write_text(json.dumps(result))
        print(f"Wrote {path}", file=sys.stderr, flush=True)
        results.append(result)
    print(render(results))


def survey_taps(arguments):
    """Returns the connections of the `topics` command. Only topics with point
    clouds are asked for in the packed form."""
    taps = []
    for topic in arguments.topics:
        packed = arguments.format == "packed" and topic.strip("/") in topics.POINT_CLOUDS
        taps.append(topics.TopicTap(arguments.url, topic, arguments.compress or packed, packed))
    return taps


async def command_topics(arguments):
    taps = survey_taps(arguments)
    async with topics.running(taps):
        await asyncio.sleep(1)
        for tap in taps:
            tap.reset()
        started = time.monotonic()
        await asyncio.sleep(arguments.duration)
        ended = time.monotonic()
        rows = {
            tap.topic: {
                **analysis.summarize_topic(tap.messages, 1000 * started, 1000 * ended),
                "wire_mbit_s": tap.total_wire_bytes() * 8 / 1e6 / (ended - started),
            }
            for tap in taps
        }
    if arguments.json:
        print(json.dumps(rows, indent=2))
        return
    print("| Topic | Messages/s | Mbit/s | Mbit/s received | Bytes a message |")
    print("|---|---|---|---|---|")
    for topic, row in rows.items():
        size = row["mbit_s"] / row["messages_per_s"] * 125000 if row["messages"] else 0
        print(
            f"| {topic} | {row['messages_per_s']:.2f} | {row['mbit_s']:.3f} "
            f"| {row['wire_mbit_s']:.3f} | {size:.0f} |"
        )


async def command_versions(arguments):
    for name, version in (
        await device_module.Device(arguments.ssh).versions(arguments.docroot)
    ).items():
        print(f"{name}\t{version}")


def load_results(paths):
    """Reads result files, and every result file in the directories given."""
    files = []
    for path in paths:
        files += sorted(path.glob("*.json")) if path.is_dir() else [path]
    results = [json.loads(file.read_text()) for file in files]
    for file, result in zip(files, results):
        if result.get("version") != RESULT_VERSION:
            raise ValueError(f"{file} is not a result of this version of the tool")
    if not results:
        raise ValueError("no result files were found")
    return results


def main(argv=None):
    arguments = parse_arguments(argv)
    try:
        if arguments.command == "report":
            baseline = load_results(arguments.baseline) if arguments.baseline else []
            print(render(load_results(arguments.results), baseline))
        else:
            command = {
                "run": command_run,
                "topics": command_topics,
                "versions": command_versions,
            }[arguments.command]
            asyncio.run(command(arguments))
    except (PageError, RuntimeError, ValueError, OSError) as error:
        print(f"Error: {error}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130
    return 0


if __name__ == "__main__":
    sys.exit(main())
