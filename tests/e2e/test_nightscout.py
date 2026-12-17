"""nightscout v1 compatible upload api, keyed to each person by their api secret."""

import hashlib
import http.client
import json
import urllib.parse

import pytest
from harness import CODE, NOW, Broker, Run
from sensor import Sensor

SECRET_A = "alpha-secret-key"
SECRET_B = "bravo-secret-key"
HTTP = ["--device", "kitchen", "--http", "127.0.0.1:0"]


def sha1(text):
    return hashlib.sha1(text.encode()).hexdigest()


def request(run, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request(method, path, body, headers or {})
    response = conn.getresponse()
    return response.status, response.read()


def get_json(run, path, headers=None):
    status, body = request(run, "GET", path, headers=headers)
    assert status == 200, f"GET {path} returned {status}: {body!r}"
    return json.loads(body)


def post_form(run, path, fields, guard=True):
    headers = {"x-nanodrip": "1"} if guard else {}
    return request(run, "POST", path, urllib.parse.urlencode(fields), headers)[0]


def post_ns(run, path, payload, secret=SECRET_A, raw_secret=False):
    headers = {"content-type": "application/json"}
    if secret is not None:
        headers["api-secret"] = secret if raw_secret else sha1(secret)
    body = payload if isinstance(payload, str) else json.dumps(payload)
    return request(run, "POST", path, body, headers)


def start(tmp_path, args=()):
    history = ["--history-dir", str(tmp_path / "history")]
    return Run(Sensor(CODE), tmp_path, args=[*HTTP, *history, *args])


def test_nightscout_status_endpoints(tmp_path):
    run = start(tmp_path)
    for path in ("/api/v1/status", "/api/v1/status.json"):
        data = get_json(run, path)
        assert data["status"] == "ok"
        assert data["apiEnabled"] is True
    run.close()


def test_secret_configuration_and_auth_check(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"secret": SECRET_A}, guard=False) == 403
    assert request(run, "GET", "/api/v1/experiments/test",
                   headers={"api-secret": sha1(SECRET_A)})[0] == 401
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    status = get_json(run, "/api/status")
    assert status["people"][0]["nightscout"] is True
    assert SECRET_A not in json.dumps(status) and sha1(SECRET_A) not in json.dumps(status)
    assert request(run, "GET", "/api/v1/experiments/test",
                   headers={"api-secret": sha1(SECRET_A)})[0] == 200
    assert request(run, "GET", "/api/v1/experiments/test",
                   headers={"api-secret": sha1("wrong-secret")})[0] == 401
    assert request(run, "GET", "/api/v1/experiments/test")[0] == 401
    run.close()

    # secret survives restart and can be cleared
    run = start(tmp_path)
    assert get_json(run, "/api/status")["people"][0]["nightscout"] is True
    assert request(run, "GET", "/api/v1/experiments/test",
                   headers={"api-secret": sha1(SECRET_A)})[0] == 200
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": ""}) == 200
    assert get_json(run, "/api/status")["people"][0]["nightscout"] is False
    assert request(run, "GET", "/api/v1/experiments/test",
                   headers={"api-secret": sha1(SECRET_A)})[0] == 401
    run.close()


def test_duplicate_secret_for_another_person_is_refused(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/person", {"name": "Sam"}) == 200
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    assert post_form(run, "/api/nightscout", {"person": 1, "secret": SECRET_A}) == 400
    assert post_form(run, "/api/nightscout", {"person": 1, "secret": SECRET_B}) == 200
    assert post_form(run, "/api/nightscout", {"person": 2, "secret": "third-secret"}) == 400
    run.close()


@pytest.mark.parametrize("path", ["/api/v1/entries", "/api/v1/entries.json"])
def test_upload_entries_stores_readings_and_maps_directions(tmp_path, path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    # spaced more than 15 minutes apart so each reading falls back to its direction arrow
    entries = [
        {"type": "sgv", "sgv": 112, "date": (NOW - 3600) * 1000, "direction": "FortyFiveUp",
         "device": "xDrip4iOS", "extra": {"nested": [1, 2]}},
        {"type": "sgv", "sgv": 124.0, "date": float((NOW - 1800) * 1000), "direction": "Flat"},
        {"type": "cal", "slope": 1000, "date": NOW * 1000},
        {"type": "sgv", "sgv": 135, "date": NOW * 1000, "direction": "SingleDown"},
    ]
    assert post_ns(run, path, entries)[0] == 200
    rows = get_json(run, "/api/readings?person=0")
    assert [(r["time"], r["glucose"], r["state"], r["trend"]) for r in rows] == [
        (NOW - 3600, 112, 6, 1.5),
        (NOW - 1800, 124, 6, 0.0),
        (NOW, 135, 6, -2.5),
    ]
    run.close()


def test_consecutive_flat_nightscout_uploads_compute_15m_ols_trend(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    # rising +0.4 mg/dL/min (+2 mg/dL per 5 min): nightscout marks all of these "Flat",
    # sent out of order as a backfill batch.
    entries = [
        {"type": "sgv", "sgv": 106, "date": NOW * 1000, "direction": "Flat"},
        {"type": "sgv", "sgv": 100, "date": (NOW - 900) * 1000, "direction": "Flat"},
        {"type": "sgv", "sgv": 104, "date": (NOW - 300) * 1000, "direction": "Flat"},
        {"type": "sgv", "sgv": 102, "date": (NOW - 600) * 1000, "direction": "Flat"},
    ]
    assert post_ns(run, "/api/v1/entries.json", entries)[0] == 200
    rows = get_json(run, "/api/readings?person=0")
    assert [(r["time"], r["glucose"], r["trend"]) for r in rows] == [
        (NOW - 900, 100, 0.0),
        (NOW - 600, 102, 0.4),
        (NOW - 300, 104, 0.4),
        (NOW, 106, 0.4),
    ]
    run.close()


def test_treatments_and_write_only_entries_and_chunked_upload(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    for path in ("/api/v1/treatments", "/api/v1/treatments.json"):
        assert request(run, "GET", path)[0] == 401
        assert get_json(run, f"{path}?find%5Bcreated_at%5D%5B$gte%5D=2026-01-01",
                        headers={"api-secret": sha1(SECRET_A)}) == []
        assert post_ns(run, path, [{"eventType": "Note"}], secret=None)[0] == 401
        assert post_ns(run, path, [{"eventType": "Note"}])[0] == 200

    # send a chunked transfer-encoding POST to /api/v1/entries.json with NOT COMPUTABLE direction
    payload = json.dumps([
        {"type": "sgv", "sgv": 118, "date": NOW * 1000, "direction": "NOT COMPUTABLE"},
    ]).encode()
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.putrequest("POST", "/api/v1/entries.json")
    conn.putheader("content-type", "application/json")
    conn.putheader("api-secret", sha1(SECRET_A))
    conn.putheader("transfer-encoding", "chunked")
    conn.endheaders()
    conn.send(f"{len(payload):x}\r\n".encode() + payload + b"\r\n0\r\n\r\n")
    resp = conn.getresponse()
    assert resp.status == 200
    resp.read()

    # GET /api/v1/entries stays disabled (404) so the upload surface is write-only
    assert request(run, "GET", "/api/v1/entries", headers={"api-secret": sha1(SECRET_A)})[0] == 404
    assert request(run, "GET", "/api/v1/entries.json", headers={"api-secret": sha1(SECRET_A)})[0] == 404
    rows = get_json(run, "/api/readings?person=0")
    assert [(r["time"], r["glucose"], r["trend"]) for r in rows] == [(NOW, 118, None)]
    run.close()


def test_single_entry_object_and_older_backfill_survive_restart(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    assert post_ns(run, "/api/v1/entries.json",
                   {"type": "sgv", "sgv": 140, "date": NOW * 1000, "direction": "Flat"})[0] == 200
    # older reading uploaded later must not underflow sensor clock and must deduplicate
    older = [
        {"type": "sgv", "sgv": 105, "date": (NOW - 7200) * 1000, "direction": "DoubleUp"},
        {"type": "sgv", "sgv": 140, "date": NOW * 1000, "direction": "Flat"},
    ]
    assert post_ns(run, "/api/v1/entries", older)[0] == 200
    run.close()

    run = start(tmp_path)
    rows = get_json(run, "/api/readings?person=0")
    assert [(r["time"], r["glucose"], r["trend"]) for r in rows] == [
        (NOW - 7200, 105, 3.5),
        (NOW, 140, 0.0),
    ]
    run.close()


def test_secret_routes_uploads_to_each_person_and_publishes_mqtt(tmp_path):
    broker = Broker()
    run = start(tmp_path, args=["--mqtt", f"127.0.0.1:{broker.port}"])
    assert post_form(run, "/api/person", {"name": "Sam"}) == 200
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    assert post_form(run, "/api/nightscout", {"person": 1, "secret": SECRET_B}) == 200

    assert post_ns(run, "/api/v1/entries.json", [
        {"type": "sgv", "sgv": 115, "date": NOW * 1000, "direction": "Flat"},
        {"type": "sgv", "sgv": 110, "date": (NOW - 300) * 1000, "direction": "Flat"},
    ], secret=SECRET_A)[0] == 200
    assert post_ns(run, "/api/v1/entries.json", [
        {"type": "sgv", "sgv": 96, "date": NOW * 1000, "direction": "FortyFiveDown"},
    ], secret=SECRET_B)[0] == 200

    assert [r["glucose"] for r in get_json(run, "/api/readings?person=0")] == [110, 115]
    assert [r["glucose"] for r in get_json(run, "/api/readings?person=1")] == [96]

    assert get_json(run, "/api/status")["mqtt_pending"] == 6
    run.pump("flush")
    assert get_json(run, "/api/status")["mqtt_pending"] == 0
    me_msgs = [(m[1]["time"], m[1]["glucose"], m[2]) for m in broker.messages
               if m[0] == "nanodrip/kitchen/person/me/glucose"]
    sam_msgs = [(m[1]["time"], m[1]["glucose"], m[2]) for m in broker.messages
                if m[0] == "nanodrip/kitchen/person/Sam/glucose"]
    assert me_msgs == [(NOW - 300, 110, False), (NOW, 115, True)]
    assert sam_msgs == [(NOW, 96, True)]
    assert all("backfill" not in m[1] for m in broker.messages)
    run.close()
    broker.close()


def test_devicestatus_and_error_responses(tmp_path):
    run = start(tmp_path)
    assert post_form(run, "/api/nightscout", {"person": 0, "secret": SECRET_A}) == 200
    assert post_ns(run, "/api/v1/entries.json", [], secret="wrong")[0] == 401
    assert post_ns(run, "/api/v1/entries.json", [], secret=None)[0] == 401
    assert post_ns(run, "/api/v1/entries.json", "{not json")[0] == 400
    for path in ("/api/v1/devicestatus", "/api/v1/devicestatus.json"):
        assert post_ns(run, path, {"uploader": {"battery": 85}}, secret=None)[0] == 401
        assert post_ns(run, path, {"uploader": {"battery": 85}})[0] == 200
    run.close()


def test_page_offers_nightscout_secret_form(tmp_path):
    run = start(tmp_path)
    status, body = request(run, "GET", "/")
    assert status == 200
    page = body.decode("ascii")
    assert "/api/nightscout" in page
    assert "nightscout" in page.lower()
    run.close()
