# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0

"""Chrome windows that show a page of the web UI, driven over the DevTools
protocol."""

import asyncio
import json
import shutil
import tempfile
import urllib.request
from pathlib import Path

from websockets.asyncio.client import connect

import browser_memory

START_TIMEOUT_S = 30
PAGE_TIMEOUT_S = 30
CALL_TIMEOUT_S = 60
CHROME_NAMES = ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome")
CHROME_FLAGS = (
    "--remote-debugging-port=0",
    "--no-first-run",
    "--no-default-browser-check",
    "--ignore-certificate-errors",
    "--enable-precise-memory-info",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-features=CalculateNativeWinOcclusion",
)
HEADLESS_FLAGS = ("--headless=new", "--use-angle=swiftshader", "--enable-unsafe-swiftshader")
SELECT_COLOR_MODE = """
(() => {
    const select = document.getElementById('color-mode')
    if (!select || ![...select.options].some((option) => option.value === %(mode)s)) return false
    select.value = %(mode)s
    select.dispatchEvent(new Event('change'))
    return true
})()
"""
RENDERER = """
(() => {
    const gl = document.createElement('canvas').getContext('webgl')
    const info = gl && gl.getExtension('WEBGL_debug_renderer_info')
    return info ? gl.getParameter(info.UNMASKED_RENDERER_WEBGL) : null
})()
"""


class PageError(Exception):
    """The page did not do what a run needs."""


def find_chrome():
    """Returns the path of an installed Chrome or Chromium."""
    for name in CHROME_NAMES:
        if path := shutil.which(name):
            return path
    raise PageError("no Chrome or Chromium was found; give its path with --chrome")


def _page_socket(port):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f"http://127.0.0.1:{port}/json/list", timeout=10) as response:
        targets = json.load(response)
    return next(t["webSocketDebuggerUrl"] for t in targets if t["type"] == "page")


class Viewer:
    """One Chrome window with its own profile, showing one page."""

    def __init__(self, chrome, profiles, index=0, headless=False):
        self.chrome = chrome
        self.profiles = profiles
        self.index = index
        self.headless = headless
        self.process = None
        self.profile = None
        self.socket = None
        self._next_id = 0

    async def __aenter__(self):
        try:
            await self._start()
        except BaseException:
            await self._stop()
            raise
        return self

    async def __aexit__(self, *_):
        await self._stop()

    async def _start(self):
        self.profile = Path(tempfile.mkdtemp(prefix="profile-", dir=self.profiles))
        flags = [
            *CHROME_FLAGS,
            f"--user-data-dir={self.profile}",
            "--window-size=1600,900",
            f"--window-position={40 * self.index},{40 * self.index}",
        ]
        if self.headless:
            flags += HEADLESS_FLAGS
        self.process = await asyncio.create_subprocess_exec(
            self.chrome,
            *flags,
            "about:blank",
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL,
        )
        port_file = self.profile / "DevToolsActivePort"
        async with asyncio.timeout(START_TIMEOUT_S):
            while not (port_file.exists() and port_file.read_text().count("\n")):
                if self.process.returncode is not None:
                    raise PageError(f"Chrome exited with {self.process.returncode}")
                await asyncio.sleep(0.1)
        port = int(port_file.read_text().split()[0])
        url = await asyncio.to_thread(_page_socket, port)
        self.socket = await connect(url, max_size=None, proxy=None, compression=None)

    async def _stop(self):
        if self.socket:
            await self.socket.close()
        if self.process and self.process.returncode is None:
            self.process.terminate()
            try:
                await asyncio.wait_for(self.process.wait(), 10)
            except TimeoutError:
                self.process.kill()
                await self.process.wait()
        if self.profile:
            shutil.rmtree(self.profile, ignore_errors=True)

    async def _call(self, method, **params):
        self._next_id += 1
        await self.socket.send(
            json.dumps({"id": self._next_id, "method": method, "params": params})
        )
        async with asyncio.timeout(CALL_TIMEOUT_S):
            while True:
                answer = json.loads(await self.socket.recv())
                if answer.get("id") == self._next_id:
                    break
        if "error" in answer:
            raise PageError(f"{method}: {answer['error']['message']}")
        return answer["result"]

    async def evaluate(self, expression):
        """Returns the value of a JavaScript expression on the page."""
        answer = await self._call("Runtime.evaluate", expression=expression, returnByValue=True)
        if "exceptionDetails" in answer:
            details = answer["exceptionDetails"]
            raise PageError(details.get("exception", {}).get("description", details["text"]))
        return answer["result"].get("value")

    async def _wait_for(self, expression, failure):
        try:
            async with asyncio.timeout(PAGE_TIMEOUT_S):
                while not await self.evaluate(expression):
                    await asyncio.sleep(0.25)
        except TimeoutError:
            raise PageError(failure) from None

    async def open(self, url, color_mode=None):
        """Opens `url` and gets it ready to be measured.

        `color_mode` is chosen on the page's colour list once it is offered.
        Raises PageError if the page does not provide `window.streamTiming`.
        """
        answer = await self._call("Page.navigate", url=url)
        if "errorText" in answer:
            raise PageError(f"{url}: {answer['errorText']}")
        await self._wait_for(
            "location.href !== 'about:blank' && document.readyState === 'complete'",
            f"{url} did not finish loading",
        )
        status = await self.evaluate("performance.getEntriesByType('navigation')[0].responseStatus")
        if status and status >= 400:
            raise PageError(f"{url} answered {status}")
        await self._wait_for(
            "Boolean(window.streamTiming)", f"{url} does not provide window.streamTiming"
        )
        if color_mode:
            await self._wait_for(
                SELECT_COLOR_MODE % {"mode": json.dumps(color_mode)},
                f"{url} does not offer the colour mode {color_mode}",
            )

    async def describe(self):
        """Returns the browser's version, graphics and window size."""
        version = await self._call("Browser.getVersion")
        return {
            "product": version["product"],
            "user_agent": version["userAgent"],
            "renderer": await self.evaluate(RENDERER),
            "window": await self.evaluate("[innerWidth, innerHeight, devicePixelRatio]"),
        }

    async def reset(self):
        """Starts a new measurement and returns its start in the page's clock."""
        return await self.evaluate(
            "(window.streamTiming.reset(), window.streamTiming.report().startedMs)"
        )

    async def read_offset(self):
        """Returns the page's clock offset with the page time, or None."""
        return await self.evaluate(
            "((offset) => offset && offset.samples > 0"
            " ? { ...offset, atMs: performance.timeOrigin + performance.now() } : null)"
            "(window.streamTiming.report().offset)"
        )

    async def read_memory(self):
        """Returns the memory that all processes of this Chrome use, in bytes,
        or None if it cannot be read."""
        return await asyncio.to_thread(browser_memory.tree_bytes, self.process.pid)

    async def read_report(self):
        """Returns the page's report and the page time when it was taken."""
        text = await self.evaluate(
            "JSON.stringify({ report: window.streamTiming.report(),"
            " endedMs: performance.timeOrigin + performance.now() })"
        )
        answer = json.loads(text)
        return answer["report"], answer["endedMs"]
