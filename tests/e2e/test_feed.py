"""what leaves the device: the mqtt feed and the web ui."""

import gzip
import http.client
import json
import pathlib
import re
import socket
from urllib.parse import unquote
from xml.etree.ElementTree import canonicalize

import pytest
from cryptography.hazmat.primitives.asymmetric import ec
from harness import CODE, NOW, Broker, Run, saved_key
from sensor import Sensor

SVG_NAMESPACE = "http://www.w3.org/2000/svg"
ASSETS = pathlib.Path(__file__).parents[2] / "assets"


@pytest.fixture
def signer():
    return ec.generate_private_key(ec.SECP256R1())


@pytest.fixture
def broker():
    broker = Broker()
    yield broker
    broker.close()


def mqtt_args(port):
    return ["--device", "kitchen", "--mqtt", f"127.0.0.1:{port}"]


def topic(sensor, kind):
    return f"nanodrip/kitchen/{sensor.address.hex()}/{kind}"


def web(run, target, method="GET"):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request(method, target)
    response = conn.getresponse()
    return response.status, response.getheader("content-type"), response.read()


def web_json(run, target):
    status, _, body = web(run, target)
    assert status == 200
    return json.loads(body)


def test_reading_is_published_retained(tmp_path, signer, broker):
    sensor = Sensor(CODE, signer.public_key(), glucose=143, age=30)
    Run(sensor, tmp_path, signer, args=mqtt_args(broker.port)).connect()
    assert broker.per_sensor() == [(topic(sensor, "glucose"),
                                {"sensor": sensor.address.hex(), "clock": 863970,
                                 "time": NOW - 30, "glucose": 143, "state": 6,
                                 "trend": 1.1}, True)]


def test_each_sensor_has_its_own_topics(tmp_path, signer, broker):
    args = mqtt_args(broker.port)
    first = Sensor(CODE, signer.public_key(), glucose=143)
    second = Sensor(CODE, signer.public_key(), glucose=98, address=bytes.fromhex("a1a2a3a4a5a6"))
    for name, sensor in (("first", first), ("second", second)):
        (tmp_path / name).mkdir()
        Run(sensor, tmp_path / name, signer, args=args).connect()
    assert [(m[0], m[1]["glucose"]) for m in broker.per_sensor()] == [
        (topic(first, "glucose"), 143), (topic(second, "glucose"), 98)]


def test_credentials_are_sent(tmp_path, signer, broker):
    args = [*mqtt_args(broker.port), "--mqtt-user", "drip", "--mqtt-pass", "s3cret"]
    Run(Sensor(CODE, signer.public_key()), tmp_path, signer, args=args).connect()
    assert broker.logins[0] == (b"nanodrip-kitchen", b"drip", b"s3cret")


def test_warmup_is_published_with_null_glucose(tmp_path, signer, broker):
    sensor = Sensor(CODE, signer.public_key(), state=2)
    Run(sensor, tmp_path, signer, args=mqtt_args(broker.port)).connect()
    assert [m[1]["glucose"] for m in broker.per_sensor()] == [None]


def test_backfill_is_published_in_order_on_glucose_topics(tmp_path, signer, broker):
    Run(Sensor(CODE, signer.public_key()), tmp_path, signer).connect()
    sensor = Sensor(CODE, bonded=True, glucose=110, clock=864000, age=30)
    sensor.key = saved_key(tmp_path, sensor.address)
    # out of order, and includes a twin of the live reading at 863970
    sensor.history = [(863370, 102), (863070, 101), (863970, 109)]
    Run(sensor, tmp_path, last_seen=862900, args=mqtt_args(broker.port)).connect()
    assert all(not m[0].endswith("/backfill") for m in broker.messages)
    assert all("backfill" not in m[1] for m in broker.messages)
    sensor_msgs = [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.messages
                   if m[0] == topic(sensor, "glucose")]
    person_msgs = [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.messages
                   if m[0] == "nanodrip/kitchen/person/me/glucose"]
    expected = [(863070, 101, False), (863370, 102, False), (863970, 110, True)]
    assert sensor_msgs == expected
    assert person_msgs == expected


def test_older_backfill_in_a_later_session_does_not_overwrite_retained(tmp_path, signer, broker):
    history = ["--history-dir", str(tmp_path / "history")]
    args = [*mqtt_args(broker.port), *history]
    first = Sensor(CODE, signer.public_key(), glucose=120, clock=800000, age=0)
    Run(first, tmp_path, signer, args=args).connect()
    broker.messages.clear()
    second = Sensor(CODE, bonded=True, glucose=125, clock=800300, age=0)
    second.key = saved_key(tmp_path, second.address)
    second.history = [(750000, 99)]
    Run(second, tmp_path, args=args).connect()
    sensor_msgs = [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.messages
                   if m[0] == topic(second, "glucose")]
    assert sensor_msgs == [(750000, 99, False), (800300, 125, True)]


def test_unsent_mqtt_readings_survive_a_restart(tmp_path, signer):
    history = ["--history-dir", str(tmp_path / "history")]
    broker = Broker()
    args = [*mqtt_args(broker.port), *history]
    first = Sensor(CODE, signer.public_key(), glucose=120, clock=800000, age=0)
    Run(first, tmp_path, signer, args=args).connect()
    assert [m[1]["glucose"] for m in broker.per_sensor()] == [120]
    port = broker.port
    broker.close()

    # broker is down: two new readings arrive and the device restarts before recovery
    for clock, glucose in ((800300, 125), (800600, 130)):
        sensor = Sensor(CODE, bonded=True, glucose=glucose, clock=clock, age=0)
        sensor.key = saved_key(tmp_path, sensor.address)
        Run(sensor, tmp_path, args=args).connect()

    broker = Broker(port)
    run = Run(Sensor(CODE), tmp_path, args=[*args, "--http", "127.0.0.1:0"])
    assert web_json(run, "/api/status")["mqtt_pending"] == 4
    run.pump("flush")
    assert web_json(run, "/api/status")["mqtt_pending"] == 0
    sensor_msgs = [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.per_sensor()]
    assert sensor_msgs == [(800300, 125, False), (800600, 130, True)]
    run.close()
    broker.close()


def test_first_reading_during_broker_outage_survives_restart(tmp_path, signer):
    history = ["--history-dir", str(tmp_path / "history")]
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    args = [*mqtt_args(port), *history]
    Run(Sensor(CODE, signer.public_key(), glucose=142, clock=800000, age=0),
        tmp_path, signer, args=args).connect()
    broker = Broker(port)
    run = Run(Sensor(CODE), tmp_path, args=[*args, "--http", "127.0.0.1:0"])
    assert web_json(run, "/api/status")["mqtt_pending"] == 2
    run.pump("flush")
    assert [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.per_sensor()] == [
        (800000, 142, True)]
    run.close()
    broker.close()


def test_pre_existing_history_is_not_replayed_when_broker_is_enabled(tmp_path, signer, broker):
    history = ["--history-dir", str(tmp_path / "history")]
    Run(Sensor(CODE, signer.public_key(), glucose=111, clock=800000, age=0),
        tmp_path, signer, args=history).connect()
    args = [*mqtt_args(broker.port), *history, "--http", "127.0.0.1:0"]
    run = Run(Sensor(CODE), tmp_path, args=args)
    assert web_json(run, "/api/status")["mqtt_pending"] == 0
    run.pump("flush")
    assert broker.messages == []
    sensor = Sensor(CODE, bonded=True, glucose=122, clock=800300, age=0)
    sensor.key = saved_key(tmp_path, sensor.address)
    run.sensor = sensor
    run.session()
    assert [(m[1]["clock"], m[1]["glucose"], m[2]) for m in broker.per_sensor()] == [
        (800300, 122, True)]
    run.close()


def test_broker_outage_delivers_after_recovery(tmp_path, signer):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    run = Run(Sensor(CODE, signer.public_key(), glucose=155), tmp_path, signer,
              args=[*mqtt_args(port), "--http", "127.0.0.1:0"]).session()
    assert run.errors == []
    assert web_json(run, "/api/status")["mqtt_pending"] == 2, "the sensor's topic and the person's"
    broker = Broker(port)
    run.pump("flush")
    assert [m[1]["glucose"] for m in broker.per_sensor()] == [155]
    assert web_json(run, "/api/status")["mqtt_pending"] == 0
    run.close()
    broker.close()


def test_status_api(tmp_path, signer):
    sensor = Sensor(CODE, signer.public_key(), glucose=143)
    run = Run(sensor, tmp_path, signer, args=["--device", "kitchen", "--http", "127.0.0.1:0"])
    assert web_json(run, "/api/status")["latest"] is None
    run.session()
    status = web_json(run, "/api/status")
    assert status["device"] == "kitchen"
    assert status["latest"]["glucose"] == 143
    assert status["count"] == 1
    run.close()


def backfilled_run(tmp_path, signer):
    Run(Sensor(CODE, signer.public_key()), tmp_path, signer).connect()
    sensor = Sensor(CODE, bonded=True, glucose=110, clock=864000, age=30)
    sensor.key = saved_key(tmp_path, sensor.address)
    sensor.history = [(863370, 104), (863070, 101), (863670, 107), (863970, 109)]
    return Run(sensor, tmp_path, last_seen=862900, args=["--http", "127.0.0.1:0"]).session()


def test_readings_are_ordered_and_deduplicated(tmp_path, signer):
    run = backfilled_run(tmp_path, signer)
    rows = web_json(run, "/api/readings")
    assert [r["clock"] for r in rows] == [863070, 863370, 863670, 863970]
    assert rows[-1]["glucose"] == 110, "the live reading wins over its backfill twin"
    run.close()


def test_readings_limit_keeps_newest(tmp_path, signer):
    run = backfilled_run(tmp_path, signer)
    assert [r["glucose"] for r in web_json(run, "/api/readings?limit=2")] == [107, 110]
    run.close()


def test_index_offers_all_history(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    page = web(run, "/")[2].decode("ascii")
    assert '["max", ALL_HISTORY]' in page
    run.close()


def test_index_is_self_contained(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    status, content_type, body = web(run, "/")
    page = body.decode("ascii").replace(SVG_NAMESPACE, "")
    assert status == 200 and content_type.startswith("text/html")
    assert "nanodrip" in page and "/api/readings" in page
    for loaded in ("src=", "@import", "url(http", 'rel="stylesheet"', 'fetch("http'):
        assert loaded not in page, "the page must work offline"
    run.close()


def test_index_supports_gzip_and_etag_caching(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    plain_resp = conn.getresponse()
    plain_body = plain_resp.read()
    etag = plain_resp.getheader("etag")
    assert plain_resp.status == 200 and etag
    assert plain_resp.getheader("content-encoding") is None
    assert "no-cache" in (plain_resp.getheader("cache-control") or "")
    assert "accept-encoding" in (plain_resp.getheader("vary") or "").lower()

    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/", headers={"Accept-Encoding": "gzip, deflate"})
    gz_resp = conn.getresponse()
    gz_body = gz_resp.read()
    assert gz_resp.status == 200
    assert gz_resp.getheader("content-encoding") == "gzip"
    assert gz_resp.getheader("etag") == etag
    assert len(gz_body) < len(plain_body) // 2
    assert gzip.decompress(gz_body) == plain_body

    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/", headers={"Accept-Encoding": "gzip", "If-None-Match": etag})
    cached_resp = conn.getresponse()
    assert cached_resp.status == 304
    assert cached_resp.read() == b""
    assert cached_resp.getheader("etag") == etag
    run.close()


def test_index_carries_the_logo_files(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    page = web(run, "/")[2].decode("ascii")
    run.close()
    header = re.search(r"<header>.*?</header>", page, re.DOTALL).group()
    for shape in re.findall(r"<path [^>]*>", (ASSETS / "logo.svg").read_text()):
        assert shape in header
    icon = re.search(r'<link rel="icon" href="data:image/svg\+xml,([^"]*)">', page).group(1)
    assert (canonicalize(unquote(icon), strip_text=True)
            == canonicalize((ASSETS / "icon.svg").read_text(), strip_text=True))


def test_index_cites_every_target_source(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    page = web(run, "/")[2].decode("ascii")
    for source in ("10.2337/dci19-0028", "PMC7296129", "bmjdrc-2023-003989", "dc23-2149",
                   "dc25-0452", "dc23-1581", "1932296818822496"):
        assert source in page
    run.close()


def test_index_offers_twelve_hours_and_no_certificate_form(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    page = web(run, "/")[2].decode("ascii")
    assert '["12h", 12]' in page
    assert "cert-form" not in page and "keks_p" not in page
    run.close()


def test_idle_connections_do_not_block_requests(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    idle = [socket.create_connection(("127.0.0.1", run.http_port)) for _ in range(3)]
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=1)
    conn.request("GET", "/api/status")
    assert conn.getresponse().status == 200
    for sock in idle:
        sock.close()
    run.close()


@pytest.mark.parametrize("state", [1, 15, 24])
def test_inactive_sensor_state_keeps_prior_reading(tmp_path, signer, state):
    history = ["--history-dir", str(tmp_path / "history")]
    Run(Sensor(CODE, signer.public_key(), glucose=114, clock=863700), tmp_path, signer,
        args=history).connect()
    sensor = Sensor(CODE, bonded=True, glucose=114, state=state, clock=864000)
    sensor.key = saved_key(tmp_path, sensor.address)
    run = Run(sensor, tmp_path, last_seen=863600, args=[*history, "--http", "127.0.0.1:0"]).session()
    status = web_json(run, "/api/status")
    rows = web_json(run, "/api/readings")
    run.close()
    assert status["latest"]["state"] == state and status["latest"]["glucose"] is None
    assert [(r["glucose"], r["state"]) for r in rows] == [(114, 6), (None, state)]


def test_index_shows_banner_for_inactive_sensor_states(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    page = web(run, "/")[2].decode("ascii")
    run.close()
    hero_end = page.index("</section>", page.index('<section id="hero">'))
    controls = page.index('<div id="controls">')
    banner = page.index('id="expired-banner"')
    assert hero_end < banner < controls
    for used in ('role="alert"', 'id="pair-expired"', "pair new sensor",
                 "last reading ",
                 "waiting for new sensor", "expired-note"):
        assert used in page


def test_web_errors(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    assert web(run, "/nope")[0] == 404
    assert web(run, "/", "POST")[0] == 405
    run.close()
