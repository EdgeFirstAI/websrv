# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Tables and targets from the results of several runs."""

import statistics

MET = "met"
MISSED = "missed"
UNDECIDED = "not decided"
NOT_MEASURED = "not measured"
INFORMATION = "for information"

GOOD_NETWORKS = ("wired", "wifi")
WEBSRV = "edgefirst-websr"
LONG_RUN_MIN = 25
MEMORY_GROWTH = 0.10


def scan_format(result):
    """Returns the form in which the page asked for point clouds."""
    return result["config"].get("format", "plain")


def config_key(result):
    """Returns what makes two results repeats of the same configuration."""
    config = result["config"]
    names = ("source", "page", "viewers", "network", "browser", "model", "duration_s")
    return (*(config[name] for name in names), scan_format(result))


def group(results):
    """Returns the results by configuration, in the order they were made."""
    groups = {}
    for result in sorted(results, key=lambda result: result["started"]):
        groups.setdefault(config_key(result), []).append(result)
    return groups


def median_of(results, read):
    """Returns the median over `results` of what `read` returns, leaving out
    None. Returns None when nothing is left."""
    values = [value for value in map(read, results) if value is not None]
    return statistics.median(values) if values else None


def highest_of(results, read):
    """Returns the largest value that `read` returns over `results`, leaving
    out None. Returns None when nothing is left."""
    return max((value for value in map(read, results) if value is not None), default=None)


def viewer_scans(result):
    """Returns the scan summaries of the viewers that received scans."""
    summaries = (viewer["summary"]["scans"] for viewer in result["viewers"])
    return [summary for summary in summaries if summary]


def worst(result, read):
    """Returns the largest value that `read` finds for a viewer, or None."""
    values = [read(scans) for scans in viewer_scans(result)]
    values = [value for value in values if value is not None]
    return max(values) if values else None


def latency(result, name, statistic):
    return worst(
        result,
        lambda scans: ((scans.get("latency_ms") or {}).get(name) or {}).get(statistic),
    )


def decoded_share(result):
    """Returns the lowest share of the sensor's scans that a viewer decoded."""
    shares = [scans["decoded"] / scans["slots"] for scans in viewer_scans(result)]
    return min(shares) if shares else None


def decoded_share_of_known(result):
    """Returns the lowest share decoded by a viewer of the scans known to have
    been published: those any viewer received."""
    if not viewer_scans(result):
        return None
    return min(scans["decoded"] / result["scans_seen"] for scans in viewer_scans(result))


def skipped_scans(result, end):
    """Returns how many scans of the page's topic websrv skipped for the
    connection that missed the most. `end` is `least` or `most`, the ends of
    the range in which the number lies. Returns None if that is not known, or if
    the tool had a connection of its own to that topic."""
    skipped = result.get("skipped_scans")
    if skipped is None or not viewer_scans(result):
        return None
    topics = {viewer["report"]["topic"] for viewer in result["viewers"]}
    if topics & {topic.strip("/") for topic in result["topics"]}:
        return None
    return max(
        (counts[end] for topic in topics for counts in skipped.get(topic, {}).values()), default=0
    )


def decoded_share_with_skips(result):
    """Returns the largest share that the viewer for which websrv skipped the
    most scans can have decoded of those that arrived or were skipped. Returns
    None if that is not known, or if a page's record of scans was full."""
    skipped = skipped_scans(result, "least")
    if skipped is None or any(scans["record_full"] for scans in viewer_scans(result)):
        return None
    return max(scans["decoded"] / (scans["arrived"] + skipped) for scans in viewer_scans(result))


def unconfirmed_scans(result, end):
    """Returns the most scans that were written to a viewer and not decoded.
    `end` is `least` or `most`, the ends of the range in which the number
    lies. Returns None if that is not known."""
    index = ("least", "most").index(end)
    return worst(result, lambda scans: scans.get("unconfirmed_range", (None, None))[index])


def unconfirmed_text(results):
    """Returns the range of `unconfirmed_scans` over all `results`."""
    least, most = (
        highest_of(results, lambda r, end=end: unconfirmed_scans(r, end))
        for end in ("least", "most")
    )
    return "-" if most is None else f"{least} to {most}"


def websrv_cpu(result):
    """Returns websrv's CPU use in percent of one core, or None if it was not
    running."""
    return result["device"]["processes"].get(WEBSRV, {}).get("cpu_percent")


def judge(value, limit):
    if value is None:
        return NOT_MEASURED
    return MET if value <= limit else MISSED


def number(value, unit="", digits=1):
    return "-" if value is None else f"{value:.{digits}f}{unit}"


def scans_row(results):
    """Returns the row on the scans that the pages decoded. The medians of the
    repeats are shown and can miss the target. It is met only if every repeat
    meets it."""
    shares = (decoded_share, decoded_share_of_known, decoded_share_with_skips)
    share = median_of(results, decoded_share)
    known = median_of(results, decoded_share_of_known)
    with_skips = median_of(results, decoded_share_with_skips)
    if share is None:
        verdict = NOT_MEASURED
    elif known < 0.99 or (with_skips is not None and with_skips < 0.99):
        verdict = MISSED
    elif all(result["scan_rate_hz"] for result in results) and all(
        value is None or value >= 0.99 for read in shares for value in map(read, results)
    ):
        verdict = MET
    else:
        verdict = UNDECIDED
    measured = (
        "-"
        if share is None
        else f"{100 * share:.1f}% of the sensor's period, {100 * known:.1f}% of those received"
    )
    skipped = highest_of(results, lambda r: skipped_scans(r, "most"))
    if verdict in (MISSED, UNDECIDED) and skipped:
        least = highest_of(results, lambda r: skipped_scans(r, "least"))
        measured += f"; websrv skipped {least} to {skipped} for one viewer"
    return "Scans decoded in the browser", "at least 99% of those published", measured, verdict


def all_timed(results):
    """Returns whether at least 99% of the scans of every viewer have times in
    the clock of the device."""
    return all(
        len(viewer_scans(result)) == len(result["viewers"])
        and all(
            scans.get("clock_uncertainty_ms") is not None
            and scans["timed"] >= 0.99 * scans["arrived"]
            for scans in viewer_scans(result)
        )
        for result in results
    )


def all_decoded(results):
    """Returns whether every viewer decoded at least 99% of the scans that
    arrived."""
    return all(
        scans["decoded"] >= 0.99 * scans["arrived"]
        for result in results
        for scans in viewer_scans(result)
    )


def latency_rows(results):
    rows = []
    complete = all_timed(results) and all_decoded(results)
    for name, statistic, limit in (("median", "median", 50), ("95th percentile", "p95", 100)):

        def at_end(sign, statistic=statistic):
            """Returns the median of the latencies with their uncertainty
            added `sign` times."""

            def read(result):
                value = latency(result, "received_to_decoded", statistic)
                doubt = worst(result, lambda scans: scans.get("clock_uncertainty_ms"))
                return None if value is None else value + sign * doubt

            return median_of(results, read)

        low, value, high = at_end(-1), at_end(0), at_end(1)
        verdict = judge(high, limit)
        if (verdict == MISSED and low <= limit) or (verdict == MET and not complete):
            verdict = UNDECIDED
        measured = (
            "-" if value is None else f"{value:.1f} ± {max(high - value, value - low):.1f} ms"
        )
        rows.append(
            (f"Scan received by websrv to decoded, {name}", f"{limit} ms", measured, verdict)
        )
    return rows


def with_viewers(results, count, groups, any_format=False):
    """Returns the results in `groups` that differ from `results` only in
    having `count` viewers, or an empty list. For no viewer, only the source,
    the model and the length must be the same. With `any_format`, the form of
    the point clouds may differ if there is no result with the same."""
    config = results[0]["config"]
    names = ("source", "model", "duration_s")
    if count:
        names += ("page", "network", "browser")
    found = [
        candidate
        for candidate in groups.values()
        if candidate[0]["config"]["viewers"] == count
        and all(candidate[0]["config"][name] == config[name] for name in names)
    ]
    for candidate in found:
        if scan_format(candidate[0]) == scan_format(results[0]):
            return candidate
    return found[0] if found and (any_format or not count) else []


def sent_for_a_viewer(results, others):
    """Returns the Mbit/s that the device sent for each viewer, above what it
    sent without one, on the network interface where that is the most. Returns
    None if there is no run without a viewer or websrv ran on the viewers'
    computer. An interface that only some of the runs have is left out."""
    if any(result.get("local") for result in results):
        return None
    viewers = results[0]["config"]["viewers"]
    idle_results = with_viewers(results, 0, others)
    if not viewers or not idle_results:
        return None

    def added(interface):
        def read(result):
            return result["device"]["sent_mbit_s"][interface]

        return median_of(results, read) - median_of(idle_results, read)

    interfaces = (set(result["device"]["sent_mbit_s"]) for result in [*results, *idle_results])
    names = set.intersection(*interfaces) - {"lo"}
    found = [added(name) for name in names]
    return max(found) / viewers if found else None


def websrv_rows(results, others, baseline=None):
    """Returns the rows on websrv's CPU use of a run with two viewers.

    `others` and `baseline` hold groups of results, as `group` returns them.
    """

    def cpu(count, groups=others, any_format=False):
        return median_of(with_viewers(results, count, groups, any_format), websrv_cpu)

    none, one, two = cpu(0), cpu(1), median_of(results, websrv_cpu)
    first = None if None in (none, one) else one - none
    second = None if None in (one, two) else two - one
    idle, viewed = cpu(0, baseline or {}), cpu(1, baseline or {}, any_format=True)
    before = None if None in (idle, viewed) else viewed - idle
    if None in (first, before):
        change = NOT_MEASURED
    else:
        change = MET if first < before else MISSED
    return [
        (
            "websrv CPU for the first viewer",
            "25% of one core",
            number(first, "%"),
            judge(first, 25),
        ),
        (
            "websrv CPU for the second viewer",
            "10% of one core",
            number(second, "%"),
            judge(second, 10),
        ),
        (
            "websrv CPU for the first viewer, against the baseline",
            "less" if before is None else f"less than {before:.1f}%",
            number(first, "%"),
            change,
        ),
    ]


def rate_rows(results, others):
    """Returns a row for each rate topic, against the run with no viewer. A
    rate that is missing from a repeat is never within its target."""
    idle = with_viewers(results, 0, others)
    rows = []
    for topic in results[0]["topics"]:

        def read(result, topic=topic):
            return result["topics"].get(topic, {}).get("hz")

        now, before = median_of(results, read), median_of(idle, read)
        change = None if None in (now, before) else 100 * (now - before) / before
        measured = "-" if now is None else f"{now:.2f} Hz"
        if change is not None:
            measured += f", {change:+.1f}%"
        verdict = NOT_MEASURED if change is None else judge(abs(change), 2)
        if verdict == MET and None in map(read, [*results, *idle]):
            verdict = UNDECIDED
        rows.append((f"Rate of `{topic}`", "within 2% of no viewer", measured, verdict))
    return rows


def main_thread_row(results):
    """Returns the row on the longest decoding. It is never decided: a page does
    not report which thread decodes, and the time of a packed scan includes work
    off the main thread."""
    longest = highest_of(results, lambda r: worst(r, lambda s: (s["decode_ms"] or {}).get("max")))
    if longest is None:
        measured, verdict = "-", NOT_MEASURED
    else:
        reason = (
            "the page does not report which thread decoded"
            if scan_format(results[0]) == "plain"
            else "with waiting and work off the main thread"
        )
        measured, verdict = f"longest decoding {longest:.1f} ms, {reason}", UNDECIDED
    return "Page main thread", "no point cloud task over 8 ms", measured, verdict


def bandwidth_row(results):
    if scan_format(results[0]) != "plain":
        name = "Point cloud for each viewer, as sent"
    else:
        name = "Point cloud for each viewer, after decompression"
    value = median_of(results, lambda r: worst(r, lambda s: s["mbit_s"]))
    return (
        name,
        "10 Mbit/s",
        number(value, " Mbit/s"),
        judge(value, 10),
    )


def memory_rows(results):
    """Returns the rows on the growth of the browser's memory. The processes
    decide if they were measured for every viewer, and otherwise the page's
    heap, if that was."""

    def growth(name):
        summaries = [viewer["summary"] for result in results for viewer in result["viewers"]]
        found = [memory for summary in summaries if (memory := summary.get(name))]
        values = [memory["last_mb"] / memory["first_mb"] - 1 for memory in found]
        return max(values, default=None) if len(values) == len(summaries) else None

    def text(value):
        return "-" if value is None else f"{100 * value:+.1f}%"

    target = f"at most {100 * MEMORY_GROWTH:.0f}% more"
    processes, heap = growth("process_memory"), growth("memory")
    decides = processes is None
    return [
        (
            "Memory of the viewer's Chrome processes, last quarter against first",
            target,
            text(processes),
            judge(processes, MEMORY_GROWTH),
        ),
        (
            "Page's own heap, without workers, last quarter against first",
            target if decides else "-",
            text(heap),
            judge(heap, MEMORY_GROWTH) if decides else INFORMATION,
        ),
    ]


def range_verdict(results, name, limit):
    """Returns the verdict on the range `name` of every viewer's scans, which
    must not go over `limit`. It is not decided if a range or the times of some
    scans are missing and no range is above the limit."""
    ranges = [
        scans.get(name) or (None, None) for result in results for scans in viewer_scans(result)
    ]
    known = [(least, most) for least, most in ranges if most is not None]
    if not known:
        return NOT_MEASURED
    if max(least for least, _ in known) > limit:
        return MISSED
    complete = len(known) == len(ranges) and all_timed(results)
    return MET if complete and max(most for _, most in known) <= limit else UNDECIDED


def unconfirmed_row(results):
    """Returns the row on the packed scans that websrv sent ahead."""
    verdict = range_verdict(results, "unconfirmed_range", 2)
    return "Scans written and not decoded, at most", "2", unconfirmed_text(results), verdict


def poor_network_rows(results):
    def highest(read):
        return highest_of(results, lambda r: worst(r, read))

    behind = highest(lambda s: (s.get("scans_behind") or {}).get("max"))
    if behind is None:
        measured, verdict = "-", NOT_MEASURED
    else:
        least = highest(lambda s: s.get("scans_behind_range", [None])[0])
        most = highest(lambda s: s.get("scans_behind_range", [None])[-1])
        doubt = highest(lambda s: s.get("clock_uncertainty_ms"))
        measured = (
            f"{behind:.0f}, from {least:.0f} to {most:.0f} "
            f"with a clock uncertainty of {doubt:.1f} ms"
        )
        verdict = range_verdict(results, "scans_behind_range", 2)

    def drawn_share(result):
        shares = [scans["drawn"] / scans["slots"] for scans in viewer_scans(result)]
        return min(shares) if shares else None

    shown = median_of(results, drawn_share)
    return [
        ("Scans behind, at most", "2", measured, verdict),
        (
            "Scans shown",
            "at least 50%",
            "-" if shown is None else f"{100 * shown:.1f}%",
            NOT_MEASURED if shown is None else MET if shown >= 0.5 else MISSED,
        ),
    ]


def target_rows(results, groups, baseline=None):
    """Returns (measure, target, measured, verdict) for each target that
    applies to a configuration."""
    config = results[0]["config"]
    rows = []
    if config["viewers"] == 2 and config["network"] in GOOD_NETWORKS:
        rows += [scans_row(results), *latency_rows(results), bandwidth_row(results)]
        rows += websrv_rows(results, groups, baseline)
        rows += rate_rows(results, groups)
        rows.append(main_thread_row(results))
    if config["viewers"] == 1 and config["network"] == "poor":
        rows += poor_network_rows(results)
    if config["viewers"] == 1 and config["duration_s"] >= LONG_RUN_MIN * 60:
        rows += memory_rows(results)
    if config["viewers"] and scan_format(results[0]) != "plain":
        rows.append(unconfirmed_row(results))
    return rows


def describe(config):
    viewers = f"{config['viewers']} viewer{'' if config['viewers'] == 1 else 's'}"
    parts = [config["source"], f"page {config['page']}", viewers, config["network"]]
    if config.get("format", "plain") != "plain":
        parts.insert(2, f"{config['format']} scans")
    parts += [config["browser"], f"model on {config['model']}", f"{config['duration_s']:g} s"]
    return ", ".join(parts)


def table(header, rows):
    lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    return lines + ["| " + " | ".join(row) + " |" for row in rows]


def range_text(results, read, digits=1):
    """Returns the median of the repeats, with their range if they differ."""
    values = [value for value in map(read, results) if value is not None]
    if not values:
        return "-"
    text = f"{statistics.median(values):.{digits}f}"
    low, high = f"{min(values):.{digits}f}", f"{max(values):.{digits}f}"
    return text if low == high else f"{text} ({low} to {high})"


def hottest(result):
    values = [zone["max"] for zone in result["device"]["temperature_c"].values() if zone]
    return max(values) if values else None


def slowest_clock(result):
    values = [cpu["min"] for cpu in result["device"]["clock_mhz"].values() if cpu]
    return min(values) if values else None


def busiest_interface(result):
    """Returns the Mbit/s the device sent on the network interface that sent
    the most, or None."""
    sent = result["device"]["sent_mbit_s"]
    return max((rate for name, rate in sent.items() if name != "lo"), default=None)


def measurement_rows(results):
    """Returns (measure, text) for everything a configuration recorded."""

    def scan(name, statistic=None):
        def read(result):
            def value(scans):
                found = scans.get(name)
                return found.get(statistic) if statistic and found else found

            return worst(result, value)

        return read

    def fewest(name):
        return lambda result: min((scans[name] for scans in viewer_scans(result)), default=None)

    def behind_end(index):
        return lambda scans: (scans.get("scans_behind_range") or (None, None))[index]

    def page(read):
        return lambda result: max(
            (value for v in result["viewers"] if (value := read(v["summary"])) is not None),
            default=None,
        )

    rows = [
        ("Scans arrived", range_text(results, fewest("arrived"), 0)),
        ("Scans decoded", range_text(results, fewest("decoded"), 0)),
        ("Scans drawn", range_text(results, fewest("drawn"), 0)),
        ("Scans in the sensor's period", range_text(results, scan("slots"), 0)),
        ("Sensor's period, ms", range_text(results, scan("period_ms"))),
        (
            "Point cloud messages, Mbit/s for a viewer",
            range_text(results, scan("mbit_s")),
        ),
        (
            "Sent by the device on its busiest interface, Mbit/s",
            range_text(results, busiest_interface),
        ),
    ]
    for name, text in (
        ("stamp_to_received", "Stamp to received by websrv"),
        ("received_to_written", "Received to written"),
        ("written_to_arrived", "Written to arrived at the page"),
        ("arrived_to_decoded", "Arrived to decoded"),
        ("decoded_to_drawn", "Decoded to drawn"),
        ("received_to_decoded", "Received by websrv to decoded"),
        ("stamp_to_drawn", "Stamp to drawn"),
    ):
        middle = range_text(results, lambda r, n=name: latency(r, n, "median"))
        high = range_text(results, lambda r, n=name: latency(r, n, "p95"))
        rows.append((f"{text}, ms: median; 95th percentile", f"{middle}; {high}"))
    rows += [
        ("Clock uncertainty, ms", range_text(results, scan("clock_uncertainty_ms"), 2)),
        ("Scans waiting in websrv, most", range_text(results, scan("websrv_queue", "max"), 0)),
        ("Scans behind, most", range_text(results, scan("scans_behind", "max"), 0)),
        (
            "Scans behind, most, at the ends of the uncertainty",
            "; ".join(
                range_text(results, lambda r, i=i: worst(r, behind_end(i)), 0) for i in (0, 1)
            ),
        ),
        (
            "Scans written and not decoded, most, at the ends of the uncertainty",
            "; ".join(
                range_text(results, lambda r, end=end: unconfirmed_scans(r, end), 0)
                for end in ("least", "most")
            ),
        ),
        (
            "Scans websrv skipped for a viewer, at least; at most",
            "; ".join(
                range_text(results, lambda r, end=end: skipped_scans(r, end), 0)
                for end in ("least", "most")
            ),
        ),
        (
            "Messages lost from full queues in websrv, all topics",
            range_text(results, lambda r: r["lagged_messages"], 0),
        ),
        (
            "Unacknowledged bytes of a connection, most",
            range_text(results, lambda r: (r["device"]["tcp_queue_bytes"] or {}).get("max"), 0),
        ),
        ("websrv CPU, % of one core", range_text(results, websrv_cpu)),
        (
            "All cores, % busy",
            range_text(results, lambda r: statistics.mean(r["device"]["cores_percent"].values())),
        ),
        (
            "Memory available, MB, least",
            range_text(results, lambda r: r["device"]["memory_available_mb"]["min"], 0),
        ),
        ("Hottest zone, °C", range_text(results, hottest)),
        ("Slowest clock seen, MHz", range_text(results, slowest_clock, 0)),
        ("Frames a second", range_text(results, page(lambda s: s["frames"]["per_s"]))),
        (
            "Frame interval, ms: 95th percentile",
            range_text(results, page(lambda s: (s["frames"]["interval_ms"] or {}).get("p95"))),
        ),
        ("Tasks over 50 ms", range_text(results, page(lambda s: s["long_tasks"]["count"]), 0)),
        ("Longest task, ms", range_text(results, page(lambda s: s["long_tasks"]["max_ms"]))),
        (
            "Memory of a viewer's Chrome processes at the end, MB",
            range_text(results, page(lambda s: (s.get("process_memory") or {}).get("last_mb"))),
        ),
        (
            "Page's own heap at the end, without workers, MB",
            range_text(results, page(lambda s: (s["memory"] or {}).get("last_mb"))),
        ),
    ]
    for topic in results[0]["topics"]:
        text = range_text(results, lambda r, t=topic: r["topics"].get(t, {}).get("hz"), 2)
        rows.append((f"Rate of `{topic}`, Hz", text))
    return [row for row in rows if row[1] not in ("-", "-; -")]


def format_rows(plain, packed, groups):
    """Returns (measure, plain, packed) for two groups of results that differ
    in the form of the scans."""

    def extra_cpu(results):
        idle = median_of(with_viewers(results, 0, groups), websrv_cpu)
        used = median_of(results, websrv_cpu)
        return None if None in (idle, used) else used - idle

    def of_scans(read, choose=median_of):
        return lambda results: choose(results, lambda r: worst(r, read))

    measures = [
        ("Sent by the device for each viewer, Mbit/s", lambda r: sent_for_a_viewer(r, groups)),
        ("Point cloud messages, Mbit/s for a viewer", of_scans(lambda s: s["mbit_s"])),
        ("websrv CPU, % of one core", lambda r: median_of(r, websrv_cpu)),
        ("websrv CPU above no viewer, % of one core", extra_cpu),
        (
            "Received by websrv to decoded, ms, median",
            lambda r: median_of(r, lambda one: latency(one, "received_to_decoded", "median")),
        ),
        (
            "Received by websrv to decoded, ms, 95th percentile",
            lambda r: median_of(r, lambda one: latency(one, "received_to_decoded", "p95")),
        ),
        (
            "Longest decoding, ms",
            of_scans(lambda s: (s["decode_ms"] or {}).get("max"), highest_of),
        ),
    ]
    rows = [(name, number(read(plain)), number(read(packed))) for name, read in measures]
    rows.append(
        ("Scans written and not decoded, most", unconfirmed_text(plain), unconfirmed_text(packed))
    )
    return rows


def format_pairs(groups):
    """Returns the pairs of groups that differ only in the form of the scans,
    plain first."""
    return [
        (groups[(*key[:-1], "plain")], results)
        for key, results in groups.items()
        if key[-1] == "packed" and (*key[:-1], "plain") in groups
    ]


def process_rows(results):
    names = {name for result in results for name in result["device"]["processes"]}

    def reader(name, field):
        return lambda r: r["device"]["processes"].get(name, {}).get(field)

    ordered = sorted(names, key=lambda name: -(median_of(results, reader(name, "cpu_percent"))))
    return [
        (
            f"`{name}`",
            range_text(results, reader(name, "cpu_percent")),
            range_text(results, reader(name, "rss_max_mb"), 0),
        )
        for name in ordered[:15]
    ]


def core_rows(results):
    cores = sorted(results[0]["device"]["cores_percent"], key=lambda name: int(name[3:]))
    return [
        (core, range_text(results, lambda r, c=core: r["device"]["cores_percent"].get(c)))
        for core in cores
    ]


def warnings(results):
    """Returns what makes a set of results doubtful."""
    found = []
    versions = {tuple(sorted(result["versions"].items())) for result in results}
    if len(versions) > 1:
        found.append("The results were not all made with the same versions.")
    if any(result["headless"] for result in results):
        found.append("Some results were made without a browser window.")
    unpacked = sum(
        result.get("requested_format") == "packed" and scan_format(result) != "packed"
        for result in results
    )
    if unpacked:
        found.append(
            f"{unpacked} runs asked for packed scans, but a page did not say that it received "
            "them. They are shown as plain."
        )
    early = sum(
        scans.get("arrived_before_received", 0) for r in results for scans in viewer_scans(r)
    )
    if early:
        found.append(
            f"{early} scans arrived before websrv received them: the clock offset is wrong."
        )
    untimed = sum(scans["arrived"] - scans["timed"] for r in results for scans in viewer_scans(r))
    if untimed:
        found.append(f"{untimed} scans have no timing message or no clock offset.")
    if any(scans.get("record_full") for r in results for scans in viewer_scans(r)):
        found.append(
            "A page's record of scans was full: the run was too long for it, and only the "
            "newest scans were counted."
        )
    rules = {
        rule
        for r in results
        if r["config"]["network"] != "poor"
        for rule in r["client"]["traffic_rules"]
    }
    if rules:
        found.append(
            "Traffic rules were in place on the computer in runs that were not on the poor "
            f"network: {', '.join(sorted(rules))}."
        )
    ended = sum(topic["disconnects"] for r in results for topic in r["topics"].values())
    if ended:
        found.append(f"The connections that measure rates ended {ended} times.")
    return found


def render(results, baseline=()):
    """Returns the tables of `results` as markdown. `baseline` holds earlier
    results that some targets are compared with."""
    groups = group(results)
    earlier = group(baseline)
    lines = ["## Versions", ""]
    seen = {}
    for result in results:
        for name, version in result["versions"].items():
            seen.setdefault(name, {})[version] = None
    lines += table(
        ("Component", "Version"), [(name, "<br>".join(found)) for name, found in seen.items()]
    )
    if doubts := warnings(results):
        lines += ["", "## Warnings", ""] + [f"- {doubt}" for doubt in doubts]
    lines += ["", "## Targets", ""]
    rows = [
        (describe(repeats[0]["config"]), *row)
        for repeats in groups.values()
        for row in target_rows(repeats, groups, earlier)
    ]
    if rows:
        lines += table(("Run", "Measure", "Target", "Measured", "Result"), rows)
    else:
        lines.append("No target applies to these runs.")
    for plain, packed in format_pairs(groups):
        lines += ["", f"## Plain and packed: {describe(plain[0]['config'])}", ""]
        lines += table(("Measure", "Plain", "Packed"), format_rows(plain, packed, groups))
    for repeats in groups.values():
        lines += ["", f"## {describe(repeats[0]['config'])}", ""]
        lines.append(f"Repeats: {len(repeats)}. Started: {repeats[0]['started']}.")
        lines.append("")
        lines += table(("Measure", "Median (range) of the repeats"), measurement_rows(repeats))
        lines.append("")
        lines += table(("Process", "CPU, % of one core", "Memory, MB"), process_rows(repeats))
        lines.append("")
        lines += table(("Core", "Busy, %"), core_rows(repeats))
    return "\n".join(lines)
