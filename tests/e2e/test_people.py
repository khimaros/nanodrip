"""several people on one device, each with their own sensors, tags and range."""

import http.client
import json
from urllib.parse import urlencode

import pytest
from cryptography.hazmat.primitives.asymmetric import ec
from harness import CODE, NOW, Broker, Run, evaluate, saved_key
from sensor import ADDRESS, Sensor

OTHER_CODE = "7319"
OTHER_ADDRESS = bytes.fromhex("c0ffee000002")
OTHER_NAME = "DX0202"
FIRST = "me"
TIME = NOW - 3600
EVERYTHING = "since=0&until=4294967295"


@pytest.fixture
def signer():
    return ec.generate_private_key(ec.SECP256R1())


def start(tmp_path, signer, sensor=None, code=CODE, args=()):
    sensor = sensor or Sensor(CODE, signer.public_key(), glucose=140)
    return Run(sensor, tmp_path, signer, code=code,
               args=["--http", "127.0.0.1:0", "--history-dir", str(tmp_path / "history"), *args])


def post(run, path, **fields):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("POST", path, urlencode(fields), {"x-nanodrip": "1"})
    response = conn.getresponse()
    response.read()
    return response.status


def get(run, path):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", path)
    return json.loads(conn.getresponse().read())


def people(run):
    return get(run, "/api/status")["people"]


def names(run):
    return [person["name"] for person in people(run)]


def glucose(run, query):
    return [row["glucose"] for row in get(run, f"/api/readings?{query}")]


def sams_sensor(signer, glucose=95):
    return Sensor(OTHER_CODE, signer.public_key(), glucose=glucose, address=OTHER_ADDRESS,
                  name=OTHER_NAME)


def add_sam(run):
    assert post(run, "/api/person", name="Sam") == 200
    assert post(run, "/api/pair", code=OTHER_CODE, person=1) == 200


def both_read(tmp_path, signer, args=()):
    """my sensor and then sam's, each through its own pairing."""
    run = start(tmp_path, signer, args=args).session()
    add_sam(run)
    run.sensor = sams_sensor(signer)
    return run.session()


def test_a_device_starts_with_one_person(tmp_path, signer):
    run = start(tmp_path, signer)
    found = [(p["id"], p["name"], p["target_low"], p["target_high"]) for p in people(run)]
    assert found == [(0, FIRST, 63, 140)]
    run.close()


def test_people_can_be_added_and_renamed(tmp_path, signer):
    run = start(tmp_path, signer)
    assert post(run, "/api/person", name=" Sam ") == 200
    assert names(run) == [FIRST, "Sam"]
    assert post(run, "/api/person", id=1, name="Alex") == 200
    assert post(run, "/api/person", id=0, name="Robin") == 200
    assert names(run) == ["Robin", "Alex"]
    run.close()


@pytest.mark.parametrize("name", ["", "   ", "a/b", "a+b", "a#b", "x" * 25, "a\nb", "ME"])
def test_bad_or_taken_names_are_refused(tmp_path, signer, name):
    run = start(tmp_path, signer)
    assert post(run, "/api/person", name=name) == 400
    assert names(run) == [FIRST]
    run.close()


def test_renaming_someone_who_is_not_there_is_refused(tmp_path, signer):
    run = start(tmp_path, signer)
    assert post(run, "/api/person", id=4, name="Sam") == 400
    assert names(run) == [FIRST]
    run.close()


def test_existing_history_belongs_to_the_first_person(tmp_path, signer):
    run = start(tmp_path, signer).session()
    assert people(run)[0]["count"] == 1
    assert [s["person"] for s in get(run, "/api/status")["sensors"]] == [0]
    run.close()


def test_two_people_are_read_side_by_side(tmp_path, signer):
    run = both_read(tmp_path, signer)
    assert run.errors == []
    assert glucose(run, "person=0") == [140]
    assert glucose(run, "person=1") == [95]
    assert glucose(run, "person=1&limit=1") == [95]
    found = people(run)
    assert [p["count"] for p in found] == [1, 1]
    assert [p["latest"]["glucose"] for p in found] == [140, 95]
    assert [p["pairings"][0]["sensor"] for p in found] == [
        run.readings[0]["sensor"], OTHER_ADDRESS.hex()]
    run.close()


def test_a_new_sensor_is_tried_against_each_waiting_code(tmp_path, signer):
    run = start(tmp_path, signer, sensor=sams_sensor(signer), code=None)
    assert post(run, "/api/pair", code=CODE) == 200
    add_sam(run)
    run.session()
    assert run.errors, "sam's sensor cannot know my code"
    run.sensor = sams_sensor(signer)
    run.session()
    run.sensor = Sensor(CODE, signer.public_key(), glucose=140)
    run.session()
    assert glucose(run, "person=0") == [140]
    assert glucose(run, "person=1") == [95]
    run.close()


def test_a_bound_sensor_is_never_tried_with_another_code(tmp_path, signer):
    run = both_read(tmp_path, signer)
    assert post(run, "/api/pair", code="1111", person=1) == 200
    run.errors = []
    run.sensor = Sensor(CODE, bonded=True, glucose=150, clock=864300)
    run.sensor.key = saved_key(tmp_path, ADDRESS)
    run.session()
    assert run.errors == []
    assert glucose(run, "person=0") == [140, 150]
    run.close()


def test_tags_belong_to_a_person(tmp_path, signer):
    run = start(tmp_path, signer)
    add_sam(run)
    assert post(run, "/api/tag", time=TIME, name="lunch") == 200
    assert post(run, "/api/tag", time=TIME, name="dinner", person=1) == 200
    assert [(t["name"], t["person"]) for t in get(run, "/api/tags")] == [
        ("lunch", 0), ("dinner", 1)]
    run.close()
    run = start(tmp_path, signer)
    assert [t["name"] for t in get(run, "/api/tags?person=0")] == ["lunch"]
    assert [t["name"] for t in get(run, "/api/tags?person=1")] == ["dinner"]
    assert post(run, "/api/tag/remove", time=TIME, name="dinner") == 400
    assert post(run, "/api/tag", time=TIME, name="supper", old="dinner") == 400
    assert post(run, "/api/tag", time=TIME, name="supper", old="dinner", person=1) == 200
    assert post(run, "/api/tag/remove", time=TIME, name="supper", person=1) == 200
    assert [t["name"] for t in get(run, "/api/tags")] == ["lunch"]
    run.close()


def test_tags_for_someone_who_is_not_there_are_refused(tmp_path, signer):
    run = start(tmp_path, signer)
    assert post(run, "/api/tag", time=TIME, name="lunch", person=3) == 400
    assert get(run, "/api/tags") == []
    run.close()


def test_each_person_has_their_own_range(tmp_path, signer):
    run = start(tmp_path, signer)
    add_sam(run)
    assert post(run, "/api/target", low=70, high=180, person=1) == 200
    assert post(run, "/api/target", low=70, high=180, person=2) == 400
    assert [(p["target_low"], p["target_high"]) for p in people(run)] == [(63, 140), (70, 180)]
    run.close()
    run = start(tmp_path, signer)
    assert people(run)[1]["target_low"] == 70
    run.close()


def test_summary_follows_the_persons_sensors_and_range(tmp_path, signer):
    run = both_read(tmp_path, signer)
    assert post(run, "/api/target", low=100, high=180, person=1) == 200
    mine = get(run, f"/api/summary?{EVERYTHING}&person=0")
    sams = get(run, f"/api/summary?{EVERYTHING}&person=1")
    assert (mine["in_range_seconds"], mine["below_seconds"]) == (300, 0)
    assert (sams["in_range_seconds"], sams["below_seconds"]) == (0, 300)
    run.close()


def test_a_sensor_can_be_given_to_someone_else(tmp_path, signer):
    run = start(tmp_path, signer).session()
    assert post(run, "/api/person", name="Sam") == 200
    sensor = run.readings[0]["sensor"]
    assert post(run, "/api/assign", sensor=sensor, person=2) == 400
    assert post(run, "/api/assign", sensor="nothex", person=1) == 400
    assert post(run, "/api/assign", sensor=sensor, person=1) == 200
    assert glucose(run, "person=0") == []
    assert glucose(run, "person=1") == [140]
    run.close()
    run = start(tmp_path, signer)
    assert glucose(run, "person=1") == [140]
    run.close()


def test_a_third_sensor_replaces_the_oldest(tmp_path, signer):
    run = start(tmp_path, signer).session()
    for code in ["1111", "2222"]:
        assert post(run, "/api/pair", code=code) == 200
    pairings = people(run)[0]["pairings"]
    assert [p["sensor"] for p in pairings] == [None, None]
    run.close()


def test_pairing_someone_who_is_not_there_is_refused(tmp_path, signer):
    run = start(tmp_path, signer)
    assert post(run, "/api/pair", code=OTHER_CODE, person=1) == 400
    assert len(people(run)[0]["pairings"]) == 1
    run.close()


def test_forgetting_one_sensor_keeps_the_others(tmp_path, signer):
    run = both_read(tmp_path, signer)
    sams = people(run)[1]["pairings"][0]["id"]
    assert post(run, "/api/forget", pairing=sams) == 200
    found = people(run)
    assert found[1]["pairings"] == []
    assert len(found[0]["pairings"]) == 1
    assert get(run, "/api/status")["paired"] is True
    assert glucose(run, "person=1") == [95], "forgetting keeps the history"
    run.close()


def test_forgetting_a_sensor_can_delete_its_history(tmp_path, signer):
    run = both_read(tmp_path, signer)
    sams = people(run)[1]["pairings"][0]["id"]
    assert post(run, "/api/forget", pairing=sams, history="bogus") == 400
    assert glucose(run, "person=1") == [95]
    assert post(run, "/api/forget", pairing=sams, history="delete") == 200
    found = people(run)
    assert found[1]["pairings"] == []
    assert found[1]["count"] == 0 and found[1]["latest"] is None
    assert glucose(run, "person=1") == []
    assert glucose(run, "person=0") == [140]
    assert [s["id"] for s in get(run, "/api/status")["sensors"]] == [ADDRESS.hex()]
    run.close()
    run = start(tmp_path, signer)
    assert glucose(run, "person=1") == [], "deleted readings stay gone after restart"
    assert glucose(run, "person=0") == [140]
    assert [s["id"] for s in get(run, "/api/status")["sensors"]] == [ADDRESS.hex()]
    assert post(run, "/api/pair", code=OTHER_CODE, person=1) == 200
    second = sams_sensor(signer, glucose=108)
    second.clock += 300
    run.sensor = second
    run.session()
    assert glucose(run, "person=1") == [108]
    run.close()


def test_forgetting_all_of_a_person_can_delete_history(tmp_path, signer):
    run = both_read(tmp_path, signer)
    assert post(run, "/api/tag", time=TIME, name="lunch", person=1) == 200
    assert post(run, "/api/pair", code="1111", person=1) == 200
    assert post(run, "/api/forget", person=1, history="delete") == 200
    found = people(run)
    assert found[1]["pairings"] == []
    assert glucose(run, "person=1") == []
    assert glucose(run, "person=0") == [140]
    assert [t["name"] for t in get(run, "/api/tags?person=1")] == ["lunch"]
    run.close()
    run = start(tmp_path, signer)
    assert glucose(run, "person=1") == []
    assert glucose(run, "person=0") == [140]
    run.close()


def test_forgetting_waiting_pairing_with_delete_history(tmp_path, signer):
    run = start(tmp_path, signer).session()
    assert post(run, "/api/pair", code=OTHER_CODE) == 200
    waiting = people(run)[0]["pairings"][1]
    assert waiting["sensor"] is None
    assert post(run, "/api/forget", pairing=waiting["id"], history="delete") == 200
    assert len(people(run)[0]["pairings"]) == 1
    assert glucose(run, "person=0") == [140]
    run.close()


def test_people_and_pairings_survive_a_restart(tmp_path, signer):
    run = both_read(tmp_path, signer)
    sams = run.sensor
    run.close()
    run = start(tmp_path, signer)
    assert names(run) == [FIRST, "Sam"]
    assert people(run)[1]["pairings"][0]["sensor"] == OTHER_ADDRESS.hex()
    sams.clock += 300
    run.sensor = sams
    run.session()
    assert run.errors == []
    assert glucose(run, "person=1") == [95, 95]
    run.close()


def test_status_never_reveals_codes_or_keys(tmp_path, signer):
    run = both_read(tmp_path, signer)
    text = json.dumps(get(run, "/api/status"))
    assert CODE not in text and OTHER_CODE not in text
    assert run.sensor.key.hex() not in text
    run.close()


def test_page_shows_one_person_at_a_time(tmp_path, signer):
    run = start(tmp_path, signer)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode()
    run.close()
    assert 'id="people"' in page and 'id="person-form"' in page
    assert '"/api/person"' in page and '"/api/forget", {pairing' in page
    assert 'localStorage.setItem("person"' in page
    assert "person=${id}" in page and "(path, id = person)" in page


def test_inactive_person_is_highlighted_apart(tmp_path, signer):
    run = start(tmp_path, signer).session()
    add_sam(run)
    run.sensor = Sensor(OTHER_CODE, signer.public_key(), state=24, address=OTHER_ADDRESS,
                        name=OTHER_NAME)
    run.session()
    found = people(run)
    assert found[0]["latest"]["glucose"] == 140
    assert found[1]["latest"]["state"] == 24 and found[1]["latest"]["glucose"] is None
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    assert "button.expired" in page
    assert "isInactive(who.latest)" in page


def test_index_asks_before_deleting_history_on_unpair(tmp_path, signer):
    run = start(tmp_path, signer)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    for expected in ('id="forget-dialog"', 'id="forget-keep"', 'id="forget-delete"',
                     'id="forget-cancel"', 'keep history', 'delete history',
                     '"delete"'):
        assert expected in page
    assert "forget ${label}? the history on this device is kept." not in page


def test_live_readings_are_also_published_per_person(tmp_path, signer):
    broker = Broker()
    run = both_read(tmp_path, signer, args=["--device", "kitchen", "--mqtt",
                                            f"127.0.0.1:{broker.port}"])
    run.close()
    broker.close()
    per_person = [(topic, payload["glucose"], retain) for topic, payload, retain in broker.messages
                  if "/person/" in topic]
    assert per_person == [("nanodrip/kitchen/person/me/glucose", 140, True),
                          ("nanodrip/kitchen/person/Sam/glucose", 95, True)]


def test_switching_people_remembers_each_persons_targets(page):
    got = evaluate(page, """(() => {
      const pick = value => { $("profile").value = value; $("profile").onchange({target: {value}}) }
      const snap = () => { renderChart(); return [person, profile, $("profile").value, target] }
      pick("pregnant")
      const zeroFirst = snap()
      choosePerson(1)
      const oneDefault = snap()
      pick("diabetes")
      const onePicked = snap()
      choosePerson(0)
      const backToZero = snap()
      choosePerson(1)
      const backToOne = snap()
      return {zeroFirst, oneDefault, onePicked, backToZero, backToOne}
    })()""")
    assert got["zeroFirst"] == [0, "pregnant", "pregnant", [63, 140]]
    assert got["oneDefault"] == [1, "typical", "typical", [70, 140]]
    assert got["onePicked"] == [1, "diabetes", "diabetes", [70, 180]]
    assert got["backToZero"] == [0, "pregnant", "pregnant", [63, 140]]
    assert got["backToOne"] == [1, "diabetes", "diabetes", [70, 180]]


def test_switching_people_uses_each_persons_own_device_range(page):
    status = {"people": [
        {"id": 0, "name": "me", "target_low": 65, "target_high": 135},
        {"id": 1, "name": "Sam", "target_low": 75, "target_high": 175},
    ]}
    got = evaluate(page, f"""(() => {{
      latestStatus = {json.dumps(status)}
      renderTarget(latestStatus.people[0])
      $("profile").value = "own"
      $("profile").onchange({{target: {{value: "own"}}}})
      const zero = [profile, target]
      choosePerson(1)
      $("profile").value = "own"
      $("profile").onchange({{target: {{value: "own"}}}})
      const one = [profile, target]
      choosePerson(0)
      renderChart()
      const backToZero = [profile, target]
      choosePerson(1)
      renderChart()
      const backToOne = [profile, target]
      return {{zero, one, backToZero, backToOne}}
    }})()""")
    assert got["zero"] == ["own", [65, 135]]
    assert got["one"] == ["own", [75, 175]]
    assert got["backToZero"] == ["own", [65, 135]]
    assert got["backToOne"] == ["own", [75, 175]]


def test_reload_restores_the_remembered_persons_targets(page):
    storage = {"person": "1", "profile:0": "pregnant", "profile:1": "diabetes"}
    got = evaluate(page, """(() => {
      renderChart()
      const onOne = [person, profile, $("profile").value, target]
      choosePerson(0)
      renderChart()
      const onZero = [person, profile, $("profile").value, target]
      return {onOne, onZero}
    })()""", storage=storage)
    assert got["onOne"] == [1, "diabetes", "diabetes", [70, 180]]
    assert got["onZero"] == [0, "pregnant", "pregnant", [63, 140]]


def test_legacy_shared_profile_still_applies_until_changed(page):
    got = evaluate(page, """(() => {
      renderChart()
      const zeroInitial = [profile, target]
      choosePerson(1)
      $("profile").value = "diabetes"
      $("profile").onchange({target: {value: "diabetes"}})
      const oneChanged = [profile, target]
      choosePerson(0)
      renderChart()
      const zeroStill = [profile, target]
      return {zeroInitial, oneChanged, zeroStill}
    })()""", storage={"person": "0", "profile": "pregnant"})
    assert got["zeroInitial"] == ["pregnant", [63, 140]]
    assert got["oneChanged"] == ["diabetes", [70, 180]]
    assert got["zeroStill"] == ["pregnant", [63, 140]]


def test_switching_people_remembers_each_persons_score(page):
    got = evaluate(page, """(() => {
      const pick = value => { $("score").value = value; $("score").onchange({target: {value}}) }
      pick("tir")
      const zeroFirst = [person, score, $("score").value]
      choosePerson(1)
      const oneDefault = [person, score, $("score").value]
      choosePerson(0)
      const backToZero = [person, score, $("score").value]
      return {zeroFirst, oneDefault, backToZero}
    })()""")
    assert got["zeroFirst"] == [0, "tir", "tir"]
    assert got["oneDefault"] == [1, "gri", "gri"]
    assert got["backToZero"] == [0, "tir", "tir"]
    reloaded = evaluate(page, '[person, score, $("score").value]',
                        storage={"person": "0", "score:0": "tir", "score:1": "gri"})
    assert reloaded == [0, "tir", "tir"]
