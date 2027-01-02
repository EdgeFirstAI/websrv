# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""CPU, memory, temperature, clock speed and versions of the device."""

import asyncio
import re
import shlex
from pathlib import Path

from analysis import spread

HERE = Path(__file__).parent


class Device:
    """Runs shell scripts on the device over SSH, or on this machine."""

    def __init__(self, ssh=None):
        self.ssh = ssh

    def command(self, args):
        """Returns the command that runs a script from its standard input with
        the arguments `args`."""
        if not self.ssh:
            return ["sh", "-s", "--", *(str(a) for a in args)]
        remote = " ".join(["sh", "-s", "--", *(shlex.quote(str(a)) for a in args)])
        return ["ssh", "-o", "BatchMode=yes", "--", self.ssh, remote]

    async def run(self, script, *args):
        """Returns the standard output of the shell script `script`."""
        command = self.command(args)
        process = await asyncio.create_subprocess_exec(
            *command,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            output, errors = await process.communicate(script.encode())
        except asyncio.CancelledError:
            process.kill()
            raise
        if process.returncode:
            reason = errors.decode(errors="replace").strip()
            raise RuntimeError(f"{command[0]} exited with {process.returncode}: {reason}")
        return output.decode(errors="replace")

    async def sample(self, interval_s, count):
        """Returns `count` readings taken `interval_s` seconds apart."""
        script = (HERE / "device_sampler.sh").read_text()
        return parse_samples(await self.run(script, interval_s, count))

    async def versions(self, docroot):
        """Returns what identifies the system, the program of each service and
        the web UI in the device's directory `docroot`, by name. No program of
        a service is run."""
        output = await self.run((HERE / "device_versions.sh").read_text(), docroot)
        return dict(line.split("\t", 1) for line in output.splitlines() if "\t" in line)

    async def time_s(self):
        """Returns the earliest and the latest time that the device's clock can
        show, in seconds since the Unix epoch."""
        return parse_time(await self.run("date +%s.%N"))

    async def skips(self, since, until):
        """Returns what websrv logged as skipped between two times of the
        device's clock, as `parse_skips` does."""
        output = await self.run(
            "units='-u websrv -u edgefirst-websrv'\n"
            '[ -n "$(journalctl $units -n 1 -o cat -q 2>/dev/null)" ] || exit 0\n'
            "echo readable\n"
            'journalctl $units --since "@$1" -o short-unix -q '
            '| grep -e "lagged by" -e "point clouds in" || true\n',
            int(since[0]),
        )
        return parse_skips(output, since, until)


async def traffic_rules():
    """Returns the limits that `tc` has set on this computer's interfaces."""
    return parse_traffic_rules(
        await Device().run("command -v tc >/dev/null || exit 0\ntc qdisc show\n")
    )


def parse_traffic_rules(output):
    """Returns the network emulators and ingress rules in the output of
    `tc qdisc show`."""
    found = (
        re.match(r"qdisc (netem|ingress) .*?\bdev (\S+)", line) for line in output.splitlines()
    )
    return [f"{rule.group(1)} on {rule.group(2)}" for rule in found if rule]


def parse_time(output):
    """Returns the earliest and the latest time in seconds that the output of
    `date +%s.%N` stands for. They are 1 s apart if `date` cannot write the
    fraction."""
    seconds, fraction = re.match(r"(\d+)(\.\d+)?", output).groups()
    time_s = float(seconds + (fraction or ""))
    return time_s, time_s if fraction else time_s + 1


def parse_skips(output, since, until):
    """Returns the messages and scans skipped between `since` and `until`
    according to the journal lines in the output of `Device.skips`. Each of the
    two is the earliest and the latest time it can be.

    `messages` counts what full queues lost, over all topics. `scans` holds the
    skipped point clouds by topic and connection number. A log line covers a
    length of time: `least` counts the lines that lie within the two times in
    any case, and `most` also those that can lie partly within them. Returns None if the journal
    could not be read.
    """
    lines = output.splitlines()
    if not lines or lines[0] != "readable":
        return None
    messages, scans = 0, {}
    for line in lines[1:]:
        written_s = float(line.split(" ", 1)[0])
        if lagged := re.search(r"lagged by (\d+) messages", line):
            if since[0] <= written_s <= until[1]:
                messages += int(lagged.group(1))
        elif skipped := re.search(
            r"WebSocket (\d+) on (.+) skipped (\d+) point clouds in ([\d.]+) s", line
        ):
            number, topic, count, period_s = skipped.groups()
            started_s = written_s - float(period_s)
            if started_s >= until[1] or written_s <= since[0]:
                continue
            entry = scans.setdefault(topic, {}).setdefault(number, {"least": 0, "most": 0})
            entry["most"] += int(count)
            if started_s >= since[1] and written_s <= until[0]:
                entry["least"] += int(count)
    return {"messages": messages, "scans": scans}


def _parse_process(line):
    """Returns (pid, name, CPU ticks, resident pages) from a /proc/PID/stat line."""
    pid, rest = line.split(" (", 1)
    name, rest = rest.rsplit(") ", 1)
    fields = rest.split()
    return int(pid), name, int(fields[11]) + int(fields[12]), int(fields[21])


def _parse_section(sample, section, line):
    fields = line.split()
    if section == "uptime":
        sample["uptime_s"] = float(fields[0])
    elif section == "cpu":
        ticks = [int(value) for value in fields[1:9]]
        idle = ticks[3] + ticks[4]
        sample["cpu"][fields[0]] = (sum(ticks) - idle, sum(ticks))
    elif section == "processes":
        pid, name, ticks, pages = _parse_process(line)
        sample["processes"][pid] = (name, ticks, pages)
    elif section == "memory":
        sample["memory_kb"][fields[0].rstrip(":")] = int(fields[1])
    elif section == "network":
        interface, counters = line.split(":", 1)
        sample["sent_bytes"][interface.strip()] = int(counters.split()[8])
    elif section == "tcp" and fields[0] != "sl":
        port = int(fields[1].rsplit(":", 1)[1], 16)
        established = fields[3] == "01"
        if established:
            queued = int(fields[4].split(":")[0], 16)
            sample["tcp"].append((port, fields[2], queued))
    elif section == "temperature" and len(fields) == 2:
        sample["temperature_c"][fields[0]] = int(fields[1]) / 1000
    elif section == "clock" and len(fields) == 2:
        sample["clock_mhz"][fields[0]] = int(fields[1]) / 1000


def parse_samples(text):
    """Parses the output of `device_sampler.sh`.

    An unfinished last reading is left out.
    """
    host = {"ticks_per_s": 100, "page_bytes": 4096}
    samples = []
    sample, section = None, None
    for line in text.splitlines():
        if line.startswith("@"):
            section = line[1:].split()[0]
            if section == "host":
                _, ticks, page = line.split()
                host = {"ticks_per_s": int(ticks), "page_bytes": int(page)}
            elif section == "sample":
                sample = {
                    "uptime_s": 0.0,
                    "cpu": {},
                    "processes": {},
                    "memory_kb": {},
                    "sent_bytes": {},
                    "tcp": [],
                    "temperature_c": {},
                    "clock_mhz": {},
                }
            elif section == "end":
                samples.append(sample)
        elif sample is not None and line.strip():
            _parse_section(sample, section, line)
    return host, samples


def summarize(host, samples, port):
    """Summarizes the readings of one run.

    CPU use of processes and cores is in percent of one core, over the whole
    run. A process that started or ended during the run counts from its first
    to its last reading. `tcp_queue_bytes` describes what the kernel holds
    unacknowledged for each connection to `port`.
    """
    if len(samples) < 2:
        raise ValueError("at least two readings are needed")
    first, last = samples[0], samples[-1]
    elapsed = last["uptime_s"] - first["uptime_s"]

    ranges = {}
    for sample in samples:
        for pid, (name, ticks, pages) in sample["processes"].items():
            entry = ranges.setdefault((pid, name), {"first": ticks, "rss": []})
            entry["last"] = ticks
            entry["rss"].append(pages * host["page_bytes"] / 1e6)
    processes = {}
    for (_, name), entry in ranges.items():
        total = processes.setdefault(
            name, {"cpu_percent": 0.0, "rss_first_mb": 0.0, "rss_last_mb": 0.0, "rss_max_mb": 0.0}
        )
        total["cpu_percent"] += (
            100 * (entry["last"] - entry["first"]) / host["ticks_per_s"] / elapsed
        )
        total["rss_first_mb"] += entry["rss"][0]
        total["rss_last_mb"] += entry["rss"][-1]
        total["rss_max_mb"] += max(entry["rss"])

    cores = {}
    for name, (busy, total) in last["cpu"].items():
        if name == "cpu" or name not in first["cpu"]:
            continue
        first_busy, first_total = first["cpu"][name]
        cores[name] = 100 * (busy - first_busy) / max(1, total - first_total)

    queues = [queued for sample in samples for local, _, queued in sample["tcp"] if local == port]
    return {
        "elapsed_s": elapsed,
        "processes": processes,
        "cores_percent": cores,
        "memory_available_mb": spread(
            [s["memory_kb"]["MemAvailable"] / 1000 for s in samples if s["memory_kb"]]
        ),
        "temperature_c": {
            zone: spread([s["temperature_c"][zone] for s in samples if zone in s["temperature_c"]])
            for zone in first["temperature_c"]
        },
        "clock_mhz": {
            cpu: spread([s["clock_mhz"][cpu] for s in samples if cpu in s["clock_mhz"]])
            for cpu in first["clock_mhz"]
        },
        "sent_mbit_s": {
            name: (last["sent_bytes"][name] - sent) * 8 / 1e6 / elapsed
            for name, sent in first["sent_bytes"].items()
            if name in last["sent_bytes"]
        },
        "tcp_queue_bytes": spread(queues),
    }
