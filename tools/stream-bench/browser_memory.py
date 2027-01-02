# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Memory of a browser with all of its processes, on Linux and macOS."""

import re
import subprocess
import sys
from pathlib import Path

UNITS = {"B": 1, "K": 2**10, "M": 2**20, "G": 2**30}
TOP = ("top", "-l", "1", "-stats", "pid,ppid,mem")
TOP_TIMEOUT_S = 20


def process_tree(parents, root):
    """Returns `root` and its descendants, or an empty set if `root` does not
    run. `parents` holds the parent of each running process."""
    if root not in parents:
        return set()
    children = {}
    for pid, parent in parents.items():
        children.setdefault(parent, []).append(pid)
    tree, waiting = set(), [root]
    while waiting:
        pid = waiting.pop()
        if pid not in tree:
            tree.add(pid)
            waiting += children.get(pid, [])
    return tree


def read_text(path):
    """Returns the text of a file, with bytes that are not UTF-8 replaced."""
    return path.read_text(errors="replace")


def linux_bytes(root, proc="/proc", read=read_text):
    """Returns the memory of a process tree: the proportional share of each
    process, in which memory that several processes use counts once, with what
    is swapped out. Returns None if the tree is gone or a process of it may not
    be read."""
    parents = {}
    for directory in Path(proc).glob("[0-9]*"):
        try:
            stat = read(directory / "stat")
        except OSError:
            continue
        parents[int(directory.name)] = int(stat.rsplit(")", 1)[1].split()[1])
    total_kb = 0
    for pid in process_tree(parents, root):
        try:
            text = read(Path(proc, str(pid), "smaps_rollup"))
        except (FileNotFoundError, ProcessLookupError):
            continue
        except OSError:
            return None
        total_kb += sum(map(int, re.findall(r"^(?:Pss|SwapPss):\s+(\d+) kB$", text, re.M)))
    return total_kb * 1024 or None


def macos_bytes(root, output):
    """Returns the sum of the physical footprints of a process tree in the
    output of `TOP`, or None if the tree is not in it."""
    parents, footprints = {}, {}
    for pid, parent, size, unit in re.findall(
        r"^(\d+)\s+(\d+)\s+(\d+(?:\.\d+)?)([BKMG])[+-]?\s*$", output, re.M
    ):
        parents[int(pid)] = int(parent)
        footprints[int(pid)] = float(size) * UNITS[unit]
    return sum(footprints[pid] for pid in process_tree(parents, root)) or None


def tree_bytes(root):
    """Returns the memory of the process `root` with all of its descendants, or
    None if it cannot be read on this computer."""
    if sys.platform == "linux":
        return linux_bytes(root)
    if sys.platform == "darwin":
        try:
            result = subprocess.run(
                TOP, capture_output=True, text=True, errors="replace", timeout=TOP_TIMEOUT_S
            )
        except (OSError, subprocess.TimeoutExpired):
            return None
        return macos_bytes(root, result.stdout)
    return None
