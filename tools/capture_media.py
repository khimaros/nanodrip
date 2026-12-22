"""capture deterministic dark-mode hero screenshot from synthetic CGM data."""

import base64
import json
import math
import os
import pathlib
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]
SERVER_BIN = ROOT / "target/release/nanodrip-server"
OUTPUT_WEBP = ROOT / "docs/media/hero.webp"

VIEWPORT_W = 1280
VIEWPORT_H = 800
MAX_HERO_BYTES = 500 * 1024
STEP_SECONDS = 300
HISTORY_DAYS = 4
SENSOR_AGE_OFFSET = 5 * 86400
SENSOR_ID = "a1b2c3d4e5f6"
SENSOR_NAME = "DXCM01"
DEVICE_NAME = "demo"
TARGET_LOW = 70
TARGET_HIGH = 140
WEBP_QUALITY = "85"
READY_EXPR = (
    '(() => {'
    ' const v = document.getElementById("value")?.textContent?.trim();'
    ' const m = document.getElementById("mean")?.textContent?.trim();'
    ' const lines = document.querySelectorAll("#chart .line").length;'
    ' const tags = document.querySelectorAll("#chart .tag-name").length;'
    ' return Boolean(v && v !== "--" && m && m !== "--" && lines > 0 && tags >= 4);'
    '})()'
)


def find_browser() -> str:
    for candidate in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
        found = shutil.which(candidate)
        if found:
            return found
    raise RuntimeError("no headless chrome/chromium binary found in PATH")


def synthetic_glucose(hours_ago: float) -> float:
    """smooth, repeatable CGM curve over a 24h cycle with brief low and high crests."""
    phase = hours_ago % 24.0
    day = int(hours_ago // 24.0)
    base = 92.0 + 4.0 * math.sin((phase + day * 1.1) * math.pi / 12.0)
    breakfast = 36.0 * math.exp(-((phase - 14.5) / 1.3) ** 2)
    lunch = 56.0 * math.exp(-((phase - 8.5) / 1.15) ** 2)
    dinner = 40.0 * math.exp(-((phase - 2.3) / 1.25) ** 2)
    overnight_dip = -26.0 * math.exp(-((phase - 19.5) / 0.75) ** 2) if day == 0 else 0.0
    ripple = 2.0 * math.sin(hours_ago * 1.7)
    return max(55.0, min(220.0, base + breakfast + lunch + dinner + overnight_dip + ripple))


def build_fixtures(workdir: pathlib.Path, anchor: int) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path]:
    """write synthetic status, readings, and tags JSON files for import."""
    total_steps = HISTORY_DAYS * 24 * 12
    start_time = anchor - total_steps * STEP_SECONDS

    status = {
        "device": DEVICE_NAME,
        "people": [
            {
                "id": 0,
                "name": "demo",
                "target_low": TARGET_LOW,
                "target_high": TARGET_HIGH,
            }
        ],
        "sensors": [{"id": SENSOR_ID, "name": SENSOR_NAME, "person": 0}],
    }

    raw_values = [
        (start_time + i * STEP_SECONDS, round(synthetic_glucose((total_steps - i) / 12.0)))
        for i in range(total_steps + 1)
    ]

    readings = []
    for i, (ts, glucose) in enumerate(raw_values):
        clock = SENSOR_AGE_OFFSET + (ts - start_time)
        if i >= 3:
            prev_ts, prev_g = raw_values[i - 3]
            trend = round((glucose - prev_g) / ((ts - prev_ts) / 60.0), 2)
        else:
            trend = 0.0
        readings.append(
            {
                "sensor": SENSOR_ID,
                "clock": clock,
                "time": ts,
                "glucose": glucose,
                "state": 6,
                "trend": trend,
                "person": 0,
            }
        )

    tags = [
        {"time": anchor - 15 * 3600, "name": "breakfast", "kind": "note", "person": 0},
        {"time": anchor - 9 * 3600, "name": "lunch", "kind": "note", "person": 0},
        {"time": anchor - 6 * 3600, "name": "walk", "kind": "note", "person": 0},
        {"time": anchor - 3 * 3600, "name": "dinner", "kind": "note", "person": 0},
    ]

    status_path = workdir / "status.json"
    readings_path = workdir / "readings.json"
    tags_path = workdir / "tags.json"
    status_path.write_text(json.dumps(status), encoding="utf-8")
    readings_path.write_text(json.dumps(readings), encoding="utf-8")
    tags_path.write_text(json.dumps(tags), encoding="utf-8")
    return status_path, readings_path, tags_path


def wait_server_ready(port: int, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    url = f"http://127.0.0.1:{port}/api/status"
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=1.0) as resp:
                if resp.status == 200:
                    return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"nanodrip-server did not become ready on port {port}")


def start_server(data_dir: pathlib.Path) -> tuple[subprocess.Popen[str], int]:
    proc = subprocess.Popen(
        [
            str(SERVER_BIN),
            "serve",
            "--data-dir",
            str(data_dir),
            "--device",
            DEVICE_NAME,
            "--tz",
            "UTC",
            "--ui-listen",
            "127.0.0.1:0",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None
    line = proc.stdout.readline().strip()
    if not line.startswith("ui "):
        proc.kill()
        stderr = proc.stderr.read() if proc.stderr else ""
        raise RuntimeError(f"unexpected nanodrip-server startup line {line!r}: {stderr}")
    port = int(line.split()[1])
    wait_server_ready(port)
    return proc, port


def recv_exact(sock: socket.socket, count: int) -> bytes:
    buf = bytearray()
    while len(buf) < count:
        chunk = sock.recv(count - len(buf))
        if not chunk:
            raise EOFError("unexpected websocket close")
        buf.extend(chunk)
    return bytes(buf)


class CdpClient:
    """minimal stdlib RFC 6455 websocket client for Chrome DevTools Protocol."""

    def __init__(self, ws_url: str):
        parsed = urllib.parse.urlparse(ws_url)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 80
        path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
        self.sock = socket.create_connection((host, port), timeout=15)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode("ascii"))
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.sock.recv(1024)
        if b" 101 " not in head.split(b"\r\n", 1)[0]:
            raise RuntimeError(f"websocket upgrade failed: {head!r}")
        self.next_id = 1

    def close(self) -> None:
        self.sock.close()

    def _send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        length = len(payload)
        header = bytearray([0x81])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.extend(struct.pack("!BH", 0x80 | 126, length))
        else:
            header.extend(struct.pack("!BQ", 0x80 | 127, length))
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + mask + masked)

    def _recv_message(self) -> dict:
        while True:
            b1, b2 = recv_exact(self.sock, 2)
            opcode = b1 & 0x0F
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", recv_exact(self.sock, 2))[0]
            elif length == 127:
                length = struct.unpack("!Q", recv_exact(self.sock, 8))[0]
            payload = recv_exact(self.sock, length)
            if opcode == 0x08:
                raise EOFError("websocket closed by peer")
            if opcode == 0x01:
                return json.loads(payload.decode("utf-8"))

    def call(self, method: str, params: dict | None = None) -> dict:
        call_id = self.next_id
        self.next_id += 1
        self._send_text(json.dumps({"id": call_id, "method": method, "params": params or {}}))
        while True:
            msg = self._recv_message()
            if msg.get("id") == call_id:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method} failed: {msg['error']}")
                return msg.get("result", {})


def wait_cdp_target(profile_dir: pathlib.Path, timeout: float = 15.0) -> str:
    port_file = profile_dir / "DevToolsActivePort"
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if port_file.is_file():
            lines = port_file.read_text(encoding="utf-8").splitlines()
            if lines and lines[0].isdigit():
                debug_port = int(lines[0])
                try:
                    with urllib.request.urlopen(
                        f"http://127.0.0.1:{debug_port}/json/list", timeout=1.0
                    ) as resp:
                        targets = json.loads(resp.read().decode("utf-8"))
                    for target in targets:
                        if target.get("type") == "page" and target.get("webSocketDebuggerUrl"):
                            return target["webSocketDebuggerUrl"]
                except OSError:
                    pass
        time.sleep(0.1)
    raise RuntimeError("timed out waiting for Chrome DevTools target")


def capture_screenshot(browser: str, port: int, profile_dir: pathlib.Path, png_path: pathlib.Path) -> None:
    cmd = [
        browser,
        "--headless=new",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--force-dark-mode",
        "--hide-scrollbars",
        f"--window-size={VIEWPORT_W},{VIEWPORT_H}",
        "--remote-debugging-port=0",
        f"--user-data-dir={profile_dir}",
        f"http://127.0.0.1:{port}/",
    ]
    chrome = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        ws_url = wait_cdp_target(profile_dir)
        cdp = CdpClient(ws_url)
        try:
            cdp.call(
                "Emulation.setDeviceMetricsOverride",
                {"width": VIEWPORT_W, "height": VIEWPORT_H, "deviceScaleFactor": 1, "mobile": False},
            )
            cdp.call(
                "Emulation.setEmulatedMedia",
                {"features": [{"name": "prefers-color-scheme", "value": "dark"}]},
            )
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                res = cdp.call("Runtime.evaluate", {"expression": READY_EXPR, "returnByValue": True})
                if res.get("result", {}).get("value") is True:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("timed out waiting for CGM chart to render")
            time.sleep(0.15)
            shot = cdp.call("Page.captureScreenshot", {"format": "png"})
            png_path.write_bytes(base64.b64decode(shot["data"]))
        finally:
            cdp.close()
    finally:
        chrome.terminate()
        try:
            chrome.wait(timeout=5)
        except subprocess.TimeoutExpired:
            chrome.kill()
            chrome.wait(timeout=5)


def main() -> int:
    if not SERVER_BIN.is_file():
        print(f"missing {SERVER_BIN}; run `make build` first", file=sys.stderr)
        return 1
    browser = find_browser()
    cwebp = shutil.which("cwebp")
    if not cwebp:
        raise RuntimeError("missing cwebp binary in PATH")

    anchor = (int(time.time()) // STEP_SECONDS) * STEP_SECONDS - 120
    with tempfile.TemporaryDirectory(prefix="nanodrip-media-") as tmp:
        workdir = pathlib.Path(tmp)
        data_dir = workdir / "data"
        profile_dir = workdir / "chrome-profile"
        png_path = workdir / "hero.png"
        status_path, readings_path, tags_path = build_fixtures(workdir, anchor)

        subprocess.run(
            [
                str(SERVER_BIN),
                "import",
                "--data-dir",
                str(data_dir),
                "--status",
                str(status_path),
                "--readings",
                str(readings_path),
                "--tags",
                str(tags_path),
            ],
            check=True,
        )

        proc, port = start_server(data_dir)
        try:
            capture_screenshot(browser, port, profile_dir, png_path)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

        OUTPUT_WEBP.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [cwebp, "-q", WEBP_QUALITY, "-quiet", str(png_path), "-o", str(OUTPUT_WEBP)],
            check=True,
        )

    size = OUTPUT_WEBP.stat().st_size
    if size > MAX_HERO_BYTES:
        print(f"{OUTPUT_WEBP} is {size} bytes, exceeding {MAX_HERO_BYTES}", file=sys.stderr)
        return 1
    print(f"wrote {OUTPUT_WEBP.relative_to(ROOT)} ({size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
