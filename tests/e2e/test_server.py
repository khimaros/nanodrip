"""linux nanodrip-server: dual listeners, import, compression lows, and vm/vl push."""

import hashlib
import http.client
import http.server
import json
import os
import subprocess
import threading
import time
import urllib.parse

from harness import ROOT

SERVER = ROOT / "target" / "debug" / "nanodrip-server"
SECRET = "server-secret-token"
# 2026-07-15 09:00:00 UTC == 02:00:00 PDT (America/Los_Angeles, UTC-7)
SUMMER_NIGHT_PDT = 1784106000
# 2026-07-15 21:00:00 UTC == 14:00:00 PDT (daytime in America/Los_Angeles)
SUMMER_DAY_PDT = 1784149200


def sha1(text):
    return hashlib.sha1(text.encode()).hexdigest()


def http_req(port, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    conn.request(method, path, body, headers or {})
    resp = conn.getresponse()
    return resp.status, resp.read()


def get_json(port, path, headers=None):
    status, body = http_req(port, "GET", path, headers=headers)
    assert status == 200, f"GET {path} -> {status}: {body!r}"
    return json.loads(body)


def post_ns(port, path, payload, secret=SECRET):
    headers = {"content-type": "application/json"}
    if secret is not None:
        headers["api-secret"] = sha1(secret)
    body = payload if isinstance(payload, str) else json.dumps(payload)
    return http_req(port, "POST", path, body, headers)


def post_form(port, path, fields):
    headers = {"x-nanodrip": "1"}
    return http_req(port, "POST", path, urllib.parse.urlencode(fields), headers)[0]


def wait_for(predicate, timeout=5.0, interval=0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(interval)
    assert predicate(), "timed out waiting for condition"


class MockSink:
    """captures VictoriaMetrics import/delete and VictoriaLogs HTTP requests."""

    def __init__(self):
        self.imports = []
        self.deletes = []
        self.logs = []
        self.lock = threading.Lock()
        sink = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("content-length", "0"))
                body = self.rfile.read(length).decode("utf-8", errors="replace")
                with sink.lock:
                    if self.path.startswith("/api/v1/import/prometheus"):
                        sink.imports.append(body)
                    elif self.path.startswith("/api/v1/admin/tsdb/delete_series"):
                        sink.deletes.append((self.path, body))
                    elif self.path.startswith("/insert/jsonline"):
                        sink.logs.append(body)
                self.send_response(204)
                self.end_headers()

            def log_message(self, format, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def vm_import_url(self):
        return f"http://127.0.0.1:{self.port}/api/v1/import/prometheus"

    @property
    def vm_delete_url(self):
        return f"http://127.0.0.1:{self.port}/api/v1/admin/tsdb/delete_series"

    @property
    def vl_import_url(self):
        return f"http://127.0.0.1:{self.port}/insert/jsonline"

    def all_import_lines(self):
        with self.lock:
            return [line for batch in self.imports for line in batch.splitlines() if line]

    def last_import_lines(self):
        with self.lock:
            return [line for line in self.imports[-1].splitlines() if line] if self.imports else []

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class ServerProc:
    """manages a running nanodrip-server child process bound to ephemeral ports."""

    def __init__(self, data_dir, args=(), env=None):
        cmd = [
            str(SERVER),
            "serve",
            "--data-dir", str(data_dir),
            "--ui-listen", "127.0.0.1:0",
            "--nightscout-listen", "127.0.0.1:0",
            *args,
        ]
        full_env = {**os.environ, **(env or {})}
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1, env=full_env
        )
        self.ui_port = None
        self.ns_port = None
        while self.ui_port is None or self.ns_port is None:
            line = self.proc.stdout.readline()
            assert line, f"server exited early: {self.proc.stderr.read()}"
            parts = line.strip().split()
            if len(parts) == 2 and parts[0] == "ui":
                self.ui_port = int(parts[1])
            elif len(parts) == 2 and parts[0] == "nightscout":
                self.ns_port = int(parts[1])

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)


def run_cli(*args, env=None):
    full_env = {**os.environ, **(env or {})}
    return subprocess.run(
        [str(SERVER), *args], capture_output=True, text=True, env=full_env, check=True
    )


def compression_dip_entries(start_time):
    """a classic fast drop (>=2 mg/dL/min, >=25 mg/dL) that rebounds within 30m and holds 10m."""
    values = [
        (0, 110), (300, 110), (600, 108),
        (900, 92), (1200, 74), (1500, 72),
        (1800, 96), (2100, 106), (2400, 108), (2700, 109),
    ]
    return [
        {"type": "sgv", "sgv": g, "date": (start_time + dt) * 1000, "direction": "Flat"}
        for dt, g in values
    ]


def test_dual_listeners_isolate_nightscout_and_hide_ble(tmp_path):
    data = tmp_path / "data"
    run_cli("set-secret", "--data-dir", str(data), "--person", "0", "--secret", SECRET)
    srv = ServerProc(data, args=["--device", "scout"])
    try:
        status = get_json(srv.ui_port, "/api/status")
        assert status["device"] == "scout"
        assert status["ble"] is False
        assert status["people"][0]["nightscout"] is True

        # nightscout listener exposes only /api/v1/ write-only surface
        ns_status = get_json(srv.ns_port, "/api/v1/status")
        assert ns_status == {"status": "ok", "apiEnabled": True, "name": "scout"}
        assert http_req(srv.ns_port, "GET", "/")[0] == 404
        assert http_req(srv.ns_port, "GET", "/api/status")[0] == 404
        assert http_req(srv.ns_port, "GET", "/api/readings")[0] == 404
        assert http_req(srv.ns_port, "POST", "/api/nightscout", "person=0&secret=x",
                        {"x-nanodrip": "1"})[0] == 404
        assert http_req(srv.ns_port, "GET", "/api/v1/entries",
                        headers={"api-secret": sha1(SECRET)})[0] == 404
        assert http_req(srv.ns_port, "GET", "/api/v1/treatments?find%5Bcreated_at%5D%5B$gte%5D=0",
                        headers={"api-secret": sha1(SECRET)})[0] == 200
        assert post_ns(srv.ns_port, "/api/v1/entries", [
            {"type": "sgv", "sgv": 114, "date": SUMMER_DAY_PDT * 1000, "direction": "Flat"},
        ])[0] == 200
        rows = get_json(srv.ui_port, "/api/readings?person=0")
        assert [(r["time"], r["glucose"]) for r in rows] == [(SUMMER_DAY_PDT, 114)]
    finally:
        srv.close()

    # persists across restart
    srv = ServerProc(data, args=["--device", "scout"])
    try:
        rows = get_json(srv.ui_port, "/api/readings?person=0")
        assert [(r["time"], r["glucose"]) for r in rows] == [(SUMMER_DAY_PDT, 114)]
    finally:
        srv.close()


def test_import_preserves_ble_sensors_tags_and_resyncs_clean_vm(tmp_path):
    data = tmp_path / "data"
    sink = MockSink()
    ble_base = SUMMER_DAY_PDT - 100_000
    status_file = tmp_path / "status.json"
    readings_file = tmp_path / "readings.json"
    extra_file = tmp_path / "extra.json"
    tags_file = tmp_path / "tags.json"

    status_file.write_text(json.dumps({
        "people": [{"id": 0, "name": "Alice", "target_low": 70, "target_high": 140}],
        "sensors": [{"id": "aabbccddeeff", "name": "DXCM1", "person": 0}],
    }))
    readings_file.write_text(json.dumps([
        # first-day BLE reading (clock < 86400) -> kept in store, excluded from VM
        {"sensor": "aabbccddeeff", "clock": 3600, "time": ble_base + 3600,
         "glucose": 99, "state": 6, "trend": 0.2, "backfill": False},
        # post-first-day BLE reading inside unreliable tag -> excluded from VM
        {"sensor": "aabbccddeeff", "clock": 90_000, "time": ble_base + 90_000,
         "glucose": 65, "state": 6, "trend": -1.2, "backfill": False},
        # sensor error state (state 18) -> excluded from VM
        {"sensor": "aabbccddeeff", "clock": 90_600, "time": ble_base + 90_600,
         "glucose": None, "state": 18, "trend": None, "backfill": False},
        # clean BLE reading -> pushed to VM with original BLE trend preserved
        {"sensor": "aabbccddeeff", "clock": 91_200, "time": ble_base + 91_200,
         "glucose": 108, "state": 6, "trend": 0.4, "backfill": False},
    ]))
    extra_file.write_text(json.dumps([
        {"sensor": "4e5300000000", "clock": SUMMER_DAY_PDT - 1_600_000_000,
         "time": SUMMER_DAY_PDT, "glucose": 122, "state": 6, "trend": 0.7, "backfill": False},
    ]))
    tags_file.write_text(json.dumps([
        {"time": ble_base + 89_900, "end": ble_base + 90_100, "kind": "unreliable",
         "value": None, "name": "compression", "person": 0},
        {"time": ble_base + 91_000, "end": None, "kind": "note",
         "value": None, "name": "lunch", "person": 0},
        {"time": ble_base + 91_100, "end": None, "kind": "meter",
         "value": 105, "name": "meter", "person": 0},
    ]))

    run_cli(
        "import",
        "--data-dir", str(data),
        "--status", str(status_file),
        "--readings", str(readings_file),
        "--readings", str(extra_file),
        "--tags", str(tags_file),
    )
    run_cli(
        "resync-vm",
        "--data-dir", str(data),
        "--site", "home",
        "--tz", "America/Los_Angeles",
        "--vm-import-url", sink.vm_import_url,
        "--vm-delete-url", sink.vm_delete_url,
    )

    try:
        assert len(sink.deletes) == 1
        lines = sink.all_import_lines()
        t_clean = (ble_base + 91_200) * 1000
        t_extra = SUMMER_DAY_PDT * 1000
        assert lines == [
            f'nanodrip_person_glucose{{person="Alice",site="home"}} 108 {t_clean}',
            f'nanodrip_person_trend{{person="Alice",site="home"}} 0.4 {t_clean}',
            f'nanodrip_person_glucose{{person="Alice",site="home"}} 122 {t_extra}',
            f'nanodrip_person_trend{{person="Alice",site="home"}} 0.7 {t_extra}',
        ]
        # verify imported BLE sensor metadata + tags survive in live serve
        srv = ServerProc(data, args=["--device", "scout"])
        try:
            st = get_json(srv.ui_port, "/api/status")
            assert st["people"][0]["name"] == "Alice"
            assert st["people"][0]["target_low"] == 70
            assert st["people"][0]["target_high"] == 140
            assert any(s["id"] == "aabbccddeeff" and s["name"] == "DXCM1" for s in st["sensors"])
            assert st["capacity"] >= 100_000
            tags = get_json(srv.ui_port, "/api/tags?person=0")
            assert len(tags) == 3
        finally:
            srv.close()
    finally:
        sink.close()


def test_live_vm_vl_push_and_retroactive_compression_low_cleanup(tmp_path):
    data = tmp_path / "data"
    sink = MockSink()
    run_cli("set-secret", "--data-dir", str(data), "--person", "0", "--secret", SECRET)
    srv = ServerProc(
        data,
        args=[
            "--device", "scout",
            "--site", "home",
            "--tz", "America/Los_Angeles",
            "--vm-import-url", sink.vm_import_url,
            "--vm-delete-url", sink.vm_delete_url,
            "--vl-import-url", sink.vl_import_url,
        ],
    )
    try:
        # devicestatus must NOT be sent to VL or VM
        assert post_ns(srv.ns_port, "/api/v1/devicestatus", {"uploader": {"battery": 91}})[0] == 200

        # daytime dip (14:00 PDT) must NOT be flagged as compression low
        day_entries = compression_dip_entries(SUMMER_DAY_PDT)
        assert post_ns(srv.ns_port, "/api/v1/entries", day_entries)[0] == 200
        wait_for(lambda: len(sink.all_import_lines()) >= len(day_entries) * 2 - 1)
        assert get_json(srv.ui_port, "/api/tags?person=0") == []
        assert len(sink.deletes) == 0

        # VL logged readings, never devicestatus
        wait_for(lambda: len(sink.logs) > 0)
        vl_records = [json.loads(line) for batch in sink.logs for line in batch.splitlines() if line]
        assert len(vl_records) == len(day_entries)
        assert all("battery" not in json.dumps(rec) for rec in vl_records)

        # nighttime dip (02:00 PDT = 09:00 UTC) MUST be auto-tagged unreliable and resynced in VM
        night_entries = compression_dip_entries(SUMMER_NIGHT_PDT)
        # upload fall first (no recovery yet -> no compression low yet)
        assert post_ns(srv.ns_port, "/api/v1/entries", night_entries[:6])[0] == 200
        wait_for(lambda: any(str((SUMMER_NIGHT_PDT + 1500) * 1000) in line
                             for line in sink.all_import_lines()))
        assert get_json(srv.ui_port, "/api/tags?person=0") == []

        # now upload recovery -> triggers compression low tag + retroactive VM delete + clean re-import
        assert post_ns(srv.ns_port, "/api/v1/entries", night_entries[6:])[0] == 200
        wait_for(lambda: len(sink.deletes) == 1 and len(sink.imports) >= 3)

        tags = get_json(srv.ui_port, "/api/tags?person=0")
        assert len(tags) == 1
        assert tags[0]["kind"] == "unreliable"
        assert tags[0]["name"] == "compression"
        assert tags[0]["time"] == SUMMER_NIGHT_PDT + 900
        assert tags[0]["end"] == SUMMER_NIGHT_PDT + 1500

        # last VM import (post-delete resync) excludes the dip timestamps (900, 1200, 1500)
        reimported = "\n".join(sink.last_import_lines())
        for dip_dt in (900, 1200, 1500):
            assert str((SUMMER_NIGHT_PDT + dip_dt) * 1000) not in reimported
        assert str((SUMMER_NIGHT_PDT + 2100) * 1000) in reimported

        # manual UI tag removal also triggers retroactive VM resync
        assert post_form(srv.ui_port, "/api/tag/remove", {
            "person": 0, "kind": "unreliable", "name": "compression",
            "time": tags[0]["time"], "end": tags[0]["end"],
        }) == 200
        wait_for(lambda: len(sink.deletes) == 2)
    finally:
        srv.close()
        sink.close()


def test_help_prints_usage_without_creating_data_dir(tmp_path):
    for argv in (["--help"], ["-h"], ["help"], ["serve", "--help"]):
        res = subprocess.run(
            [str(SERVER), *argv],
            check=False,
            cwd=tmp_path,
            capture_output=True,
            text=True,
        )
        assert res.returncode == 0, f"{argv} failed: {res.stderr}"
        assert "usage:" in res.stdout.lower()
        assert "serve" in res.stdout and "import" in res.stdout and "resync-vm" in res.stdout
        assert not (tmp_path / "data").exists()


def test_version_prints_without_creating_data_dir(tmp_path):
    for argv in (["--version"], ["-V"]):
        res = subprocess.run(
            [str(SERVER), *argv],
            check=False,
            cwd=tmp_path,
            capture_output=True,
            text=True,
        )
        assert res.returncode == 0, f"{argv} failed: {res.stderr}"
        assert res.stdout.strip().startswith("nanodrip-server ")
        assert not (tmp_path / "data").exists()
