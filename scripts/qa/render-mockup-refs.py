#!/usr/bin/env python3
"""Capture Alidade's four local prototype views with headless Chrome."""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, BinaryIO
from urllib.parse import urlsplit

REPO = Path(__file__).resolve().parents[2]
MOCKUP = REPO.parent / "mimir-context-library/platform-specs/ui-mockups/index.html"
OUT_DIR = REPO / ".reviews/visual/references"
WIDTH, HEIGHT = 1440, 900
VIEWS = ("deck", "fit", "dag", "map")
TIMEOUT = 20
MAX_FRAME = 32 * 1024 * 1024
WEBSOCKET_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class CaptureError(Exception):
    pass


def read_exact(stream: BinaryIO, size: int) -> bytes:
    data = stream.read(size)
    if len(data) != size:
        raise CaptureError("Chrome closed the DevTools WebSocket")
    return data


class DevTools:
    """Send Chrome DevTools Protocol commands over a local RFC 6455 connection."""

    def __init__(self, sock: socket.socket, stream: BinaryIO, port: int, path: str):
        self.sock = sock
        self.stream = stream
        self.command_id = 0
        self.page_loaded = False
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        request = (
            f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {key}\r\n\r\n"
        )
        sock.sendall(request.encode("ascii"))
        status = stream.readline(4096).split()
        if status[:2] != [b"HTTP/1.1", b"101"]:
            raise CaptureError("Chrome refused the DevTools WebSocket upgrade")
        headers = http.client.parse_headers(stream)
        accept = hashlib.sha1((key + WEBSOCKET_GUID).encode("ascii"), usedforsecurity=False)
        if (
            headers.get("Upgrade", "").lower() != "websocket"
            or "upgrade" not in headers.get("Connection", "").lower().replace(" ", "").split(",")
            or headers.get("Sec-WebSocket-Accept") != base64.b64encode(accept.digest()).decode()
        ):
            raise CaptureError("Chrome returned an invalid DevTools WebSocket handshake")

    def send(self, opcode: int, payload: bytes) -> None:
        size = len(payload)
        header = bytes([0x80 | opcode])
        if size < 126:
            header += bytes([0x80 | size])
        elif size <= 0xFFFF:
            header += struct.pack("!BH", 0x80 | 126, size)
        else:
            header += struct.pack("!BQ", 0x80 | 127, size)
        mask = os.urandom(4)
        masked = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
        self.sock.sendall(header + mask + masked)

    def receive(self) -> dict[str, Any]:
        message = bytearray()
        reading_message = False
        while True:
            flags, length = read_exact(self.stream, 2)
            if flags & 0x70 or length & 0x80:
                raise CaptureError("Chrome sent invalid DevTools WebSocket frame flags")
            final, opcode = bool(flags & 0x80), flags & 0x0F
            if length == 126:
                length = struct.unpack("!H", read_exact(self.stream, 2))[0]
            elif length == 127:
                length = struct.unpack("!Q", read_exact(self.stream, 8))[0]
            if length + len(message) > MAX_FRAME:
                raise CaptureError("Chrome's DevTools WebSocket message exceeded the size limit")
            if opcode >= 0x8 and (length > 125 or not final):
                raise CaptureError("Chrome sent an invalid DevTools WebSocket control frame")
            payload = read_exact(self.stream, length)
            if opcode == 0x8:
                self.send(0x8, payload)
                raise CaptureError("Chrome closed the DevTools WebSocket")
            if opcode == 0x9:
                self.send(0xA, payload)
                continue
            if opcode == 0xA:
                continue
            if opcode != (0x0 if reading_message else 0x1):
                raise CaptureError("Chrome sent an unexpected DevTools WebSocket opcode")
            message.extend(payload)
            if final:
                return json.loads(message)
            reading_message = True

    def next_message(self, deadline: float, operation: str) -> dict[str, Any]:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise CaptureError(f"Chrome timed out during {operation}")
        self.sock.settimeout(remaining)
        try:
            message = self.receive()
        except TimeoutError:
            raise CaptureError(f"Chrome timed out during {operation}") from None
        if message.get("method") == "Page.loadEventFired":
            self.page_loaded = True
        return message

    def call(self, method: str, **params: Any) -> dict[str, Any]:
        self.command_id += 1
        self.sock.settimeout(TIMEOUT)
        self.send(
            0x1, json.dumps({"id": self.command_id, "method": method, "params": params}).encode()
        )
        deadline = time.monotonic() + TIMEOUT
        while True:
            message = self.next_message(deadline, method)
            if message.get("id") != self.command_id:
                continue
            if "error" in message:
                raise CaptureError(f"Chrome {method} failed: {message['error']['message']}")
            return message["result"]

    def load(self, mockup: Path) -> None:
        self.call(
            "Emulation.setDeviceMetricsOverride",
            width=WIDTH,
            height=HEIGHT,
            deviceScaleFactor=1,
            mobile=False,
        )
        self.call("Page.enable")
        self.call("Network.enable")
        self.call("Network.setBlockedURLs", urls=["http://*", "https://*", "ws://*", "wss://*"])
        self.page_loaded = False
        result = self.call("Page.navigate", url=mockup.as_uri())
        if "errorText" in result:
            raise CaptureError(f"Chrome could not load {mockup}: {result['errorText']}")
        deadline = time.monotonic() + TIMEOUT
        while not self.page_loaded:
            self.next_message(deadline, f"load of {mockup}")

    def evaluate(self, expression: str) -> Any:
        result = self.call(
            "Runtime.evaluate", expression=expression, awaitPromise=True, returnByValue=True
        )
        if "exceptionDetails" in result:
            exception = result["exceptionDetails"]
            raise CaptureError(exception.get("exception", {}).get("description", exception["text"]))
        return result["result"]["value"]


# design_twin uses the first primary region and also treats canvas/chart/plot roles as primary.
# The Command Deck is a dashboard, so its largest panel represents the main visual area.
CAPTURE_BOUNDS = """async (name) => {
    const section = document.querySelector(`#view-${name}`);
    const tab = document.querySelector(`#navTabs button[data-view="${name}"]`);
    if (!tab || !section) throw new Error(`Missing mockup view or tab: ${name}`);
    await document.fonts.ready;
    tab.click();
    // The tab's click handler draws during the first frame. The next frame follows that paint.
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    if (!tab.matches('.active') || !section.matches('.active') || !section.getClientRects().length) {
        throw new Error(`Mockup tab did not activate: ${name}`);
    }

    const viewport = { width: innerWidth, height: innerHeight };
    const workspace = section.closest('main');
    if (!workspace) throw new Error(`Missing workspace for ${name}`);
    const clip = workspace.getBoundingClientRect();
    const area = (element, id, role, primary = false) => {
        if (!element) return null;
        const rect = element.getBoundingClientRect();
        const inWorkspace = workspace.contains(element);
        const x = Math.max(0, rect.left, inWorkspace ? clip.left : 0);
        const y = Math.max(0, rect.top, inWorkspace ? clip.top : 0);
        const width = Math.min(innerWidth, rect.right, inWorkspace ? clip.right : innerWidth) - x;
        const height = Math.min(innerHeight, rect.bottom, inWorkspace ? clip.bottom : innerHeight) - y;
        if (width <= 0 || height <= 0) return null;
        return { id, role, bounds: { x, y, width, height }, primary };
    };

    const primaryId = { fit: 'polarCanvas', dag: 'dagCanvas', map: 'starCanvas' }[name];
    const paintedCanvases = [...section.querySelectorAll('canvas')].map(canvas => {
        const region = area(canvas, canvas.id, canvas.id === primaryId ? 'canvas' : 'graphic',
                            canvas.id === primaryId);
        const context = canvas.getContext('2d');
        const pixels = context?.getImageData(0, 0, canvas.width, canvas.height).data;
        if (!region || !pixels?.some((value, i) => i % 4 === 3 && value > 0)) {
            throw new Error(`Mockup canvas did not paint: ${canvas.id}`);
        }
        return region;
    });

    const panes = [...section.querySelectorAll(':scope > .pane')].map((pane, index) => {
        const title = pane.querySelector('.pane-title')?.textContent.trim();
        return area(pane, pane.id || title || `${name}-pane-${index + 1}`, 'panel');
    }).filter(Boolean);
    if (name === 'deck' && panes.length) {
        const size = pane => pane.bounds.width * pane.bounds.height;
        panes.reduce((largest, pane) => size(pane) > size(largest) ? pane : largest).primary = true;
    }

    const elements = [
        area(document.querySelector('header.titlebar'), 'titlebar', 'chrome'),
        area(document.querySelector('aside.rail'), 'character-rail', 'sidebar'),
        area(document.querySelector('#navTabs'), 'navTabs', 'navigation'),
        ...panes,
        ...paintedCanvases,
    ].filter(Boolean);
    if (!panes.length || !elements.some(element => element.primary)) {
        throw new Error(`Missing mockup bounds for ${name}`);
    }
    return { viewport, elements };
}"""


def chrome_executable() -> str:
    installed = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    if installed.is_file() and os.access(installed, os.X_OK):
        return str(installed)
    for name in ("google-chrome", "chromium", "chromium-browser"):
        if executable := shutil.which(name):
            return executable
    raise CaptureError("Google Chrome or Chromium is required to render the mockup")


def devtools_target(profile: Path, browser: subprocess.Popen) -> tuple[int, str]:
    deadline = time.monotonic() + TIMEOUT
    port_file = profile / "DevToolsActivePort"
    while True:
        try:
            lines = port_file.read_text().splitlines()
            if len(lines) >= 2:
                port = int(lines[0])
                break
        except FileNotFoundError:
            pass
        if browser.poll() is not None:
            raise CaptureError(f"Chrome exited before opening DevTools ({browser.returncode})")
        if time.monotonic() >= deadline:
            raise CaptureError("Chrome did not open its loopback DevTools port")
        time.sleep(0.05)
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=TIMEOUT)
    try:
        connection.request("GET", "/json/list")
        response = connection.getresponse()
        if response.status != 200:
            raise CaptureError(f"Chrome DevTools target listing returned HTTP {response.status}")
        targets = json.load(response)
    finally:
        connection.close()
    for target in targets:
        if target["type"] == "page" and target["url"] == "about:blank":
            url = urlsplit(target["webSocketDebuggerUrl"])
            if url.scheme == "ws" and url.hostname == "127.0.0.1" and url.port == port:
                return port, url.path
    raise CaptureError("Chrome DevTools did not advertise a loopback target for about:blank")


def capture_views(devtools: DevTools, mockup: Path) -> dict[str, bytes]:
    devtools.load(mockup)
    artifacts = {}
    for view in VIEWS:
        bounds = devtools.evaluate(f"({CAPTURE_BOUNDS})({json.dumps(view)})")
        if bounds["viewport"] != {"width": WIDTH, "height": HEIGHT}:
            raise CaptureError(f"{view} has the wrong viewport: {bounds['viewport']}")
        response = devtools.call("Page.captureScreenshot", format="png", fromSurface=True)
        png = base64.b64decode(response["data"], validate=True)
        if png[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" or len(png) < 24:
            raise CaptureError(f"Chrome did not return a PNG for {view}")
        dimensions = struct.unpack_from("!II", png, 16)
        if dimensions != (WIDTH, HEIGHT):
            raise CaptureError(
                f"{view} PNG is {dimensions[0]}x{dimensions[1]}, expected {WIDTH}x{HEIGHT}"
            )
        artifacts[f"{view}.png"] = png
        artifacts[f"{view}-bounds.json"] = (json.dumps(bounds, indent=2) + "\n").encode()
    return artifacts


def render(mockup: Path) -> dict[str, bytes]:
    with tempfile.TemporaryDirectory(prefix="alidade-mockup-chrome-") as tmp:
        profile = Path(tmp) / "profile"
        command = [
            chrome_executable(),
            "--headless=new",
            f"--user-data-dir={profile}",
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
            "--force-device-scale-factor=1",
            f"--window-size={WIDTH},{HEIGHT}",
            "--no-first-run",
            "--disable-background-networking",
            "--disable-component-update",
            "--no-proxy-server",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost",
            "about:blank",
        ]
        with subprocess.Popen(
            command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        ) as browser:
            try:
                port, path = devtools_target(profile, browser)
                with (
                    socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT) as sock,
                    sock.makefile("rb") as stream,
                ):
                    return capture_views(DevTools(sock, stream, port, path), mockup)
            finally:
                browser.terminate()
                try:
                    browser.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    browser.kill()
                    browser.wait()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mockup", type=Path, default=MOCKUP, help="local mockup HTML path")
    parser.add_argument("--out-dir", type=Path, default=OUT_DIR, help="reference output directory")
    parser.add_argument(
        "--dry-run", action="store_true", help="print the plan without starting Chrome"
    )
    args = parser.parse_args()
    mockup = args.mockup.expanduser().resolve()
    out_dir = args.out_dir.expanduser().resolve()
    if args.dry_run:
        print(f"Render {mockup} in headless Chrome at {WIDTH}x{HEIGHT} with scale factor 1.")
        for view in VIEWS:
            print(f"  {out_dir / (view + '.png')} and {out_dir / (view + '-bounds.json')}")
        return 0

    try:
        if not mockup.is_file():
            raise CaptureError(f"mockup HTML not found: {mockup}. Pass its path with --mockup.")
        artifacts = render(mockup)
        out_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".render-", dir=out_dir) as tmp:
            staging = Path(tmp)
            for name, data in artifacts.items():
                (staging / name).write_bytes(data)
            for name in artifacts:
                (staging / name).replace(out_dir / name)
        print(f"Rendered {len(VIEWS)} Alidade mockup references to {out_dir}.")
    except (CaptureError, OSError, ValueError, http.client.HTTPException) as error:
        print(f"render-mockup-refs: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
