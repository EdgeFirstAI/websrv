# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import browser_memory

HOLD = "import sys; held = bytearray(b'x' * {size}); print('ready', flush=True); sys.stdin.read()"


class TreeTest(unittest.TestCase):
    def test_a_tree_holds_the_descendants_and_no_others(self):
        parents = {10: 1, 11: 10, 12: 11, 13: 1, 14: 13, 15: 10}
        self.assertEqual(browser_memory.process_tree(parents, 10), {10, 11, 12, 15})
        self.assertEqual(browser_memory.process_tree(parents, 99), set())


class LinuxTest(unittest.TestCase):
    def write(self, proc, pid, parent, kb=None, swapped_kb=0):
        directory = Path(proc, str(pid))
        directory.mkdir()
        (directory / "stat").write_text(f"{pid} (a) b (c) S {parent} 1 1 0")
        if kb is not None:
            (directory / "smaps_rollup").write_text(
                "5000-7000 ---p 00000000 00:00 0 [rollup]\n"
                f"Rss: 999999 kB\nPss:   {kb} kB\nPss_Anon: 5 kB\nSwapPss: {swapped_kb} kB\n"
            )

    def test_the_shares_of_all_processes_are_added_up(self):
        with tempfile.TemporaryDirectory() as proc:
            self.write(proc, 10, 1, 1000)
            self.write(proc, 11, 10, 2000, 500)
            self.write(proc, 12, 11)
            self.write(proc, 13, 1, 4000)
            Path(proc, "meminfo").write_text("")
            self.assertEqual(browser_memory.linux_bytes(10, proc), 3500 * 1024)
            self.assertIsNone(browser_memory.linux_bytes(99, proc))

    def test_a_process_name_may_end_within_a_character(self):
        with tempfile.TemporaryDirectory() as proc:
            self.write(proc, 10, 1, 1000)
            self.write(proc, 11, 1)
            Path(proc, "11", "stat").write_bytes(b"11 (na\xc3) S 1 1 1 0")
            self.assertEqual(browser_memory.linux_bytes(10, proc), 1000 * 1024)

    def test_a_process_that_may_not_be_read_leaves_no_figure(self):
        with tempfile.TemporaryDirectory() as proc:
            self.write(proc, 10, 1, 1000)
            self.write(proc, 11, 10)

            def refuse(path):
                if path.parent.name == "11" and path.name == "smaps_rollup":
                    raise PermissionError
                return path.read_text()

            self.assertIsNone(browser_memory.linux_bytes(10, proc, refuse))


class MacosTest(unittest.TestCase):
    OUTPUT = """\
Processes: 4 total, 2 running, 2 sleeping, 40 threads
2026/12/30 10:00:00
PhysMem: 15G used (2G wired), 900M unused.

PID    PPID   MEM
10     1      150M
11     10     1536K+
12     11     1.5G-
13     1      900M
14     10     512B
"""

    def test_the_footprints_of_all_processes_are_added_up(self):
        expected = 150 * 2**20 + 1536 * 2**10 + 1.5 * 2**30 + 512
        self.assertEqual(browser_memory.macos_bytes(10, self.OUTPUT), expected)
        self.assertIsNone(browser_memory.macos_bytes(99, self.OUTPUT))
        self.assertIsNone(browser_memory.macos_bytes(10, "unknown option"))


@unittest.skipUnless(sys.platform in ("linux", "darwin"), "needs Linux or macOS")
class RunningTest(unittest.TestCase):
    def test_memory_held_by_a_child_is_counted(self):
        def measured(size):
            child = [sys.executable, "-c", HOLD.format(size=size)]
            parent = [sys.executable, "-c", f"import subprocess; subprocess.run({child!r})"]
            with subprocess.Popen(parent, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
                process.stdout.readline()
                found = browser_memory.tree_bytes(process.pid)
                process.stdin.close()
            return found

        self.assertAlmostEqual((measured(100_000_000) - measured(1)) / 1e6, 100, delta=15)


if __name__ == "__main__":
    unittest.main()
