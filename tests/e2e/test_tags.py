"""tags on moments in time, kept on the device."""

import http.client
import json
from urllib.parse import urlencode

import pytest
from harness import CODE, NOW, Run, evaluate
from sensor import Sensor

SECTOR_SIZE = 4096
HEADER_SIZE = 16
RECORD_SIZE = 48
RECORDS_PER_SECTOR = (SECTOR_SIZE - HEADER_SIZE) // RECORD_SIZE
MAX_NAME = 32
TIME = NOW - 3600
FIRST_RECORD_SIZE = 40
CHECK_SEED = 0xA5


def start(tmp_path, *args):
    return Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0",
                                             "--history-dir", str(tmp_path / "history"), *args])


def post(run, path, guarded=True, **fields):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("POST", path, urlencode(fields), {"x-nanodrip": "1"} if guarded else {})
    response = conn.getresponse()
    response.read()
    return response.status


def add(run, time, name):
    return post(run, "/api/tag", time=time, name=name)


def get(run, path):
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", path)
    return json.loads(conn.getresponse().read())


def listed(run):
    return [(tag["time"], tag["name"]) for tag in get(run, "/api/tags")]


def restarted(run, tmp_path, *args):
    run.close()
    return start(tmp_path, *args)


def spans(run):
    return [(tag["time"], tag["end"], tag["name"]) for tag in get(run, "/api/tags")]


def check(data):
    total = CHECK_SEED
    for byte in data:
        total ^= byte
    return total


def first_format_sector(seq, tags):
    """a sector as the device wrote it before tags had an end: 40 byte records
    of op, name size, time, name and person, under a version 1 header."""
    header = bytearray(b"\xff" * HEADER_SIZE)
    header[:4] = b"NDTG"
    header[4] = 1
    header[8:12] = seq.to_bytes(4, "little")
    header[-1] = check(header[:-1])
    sector = bytearray(b"\xff" * SECTOR_SIZE)
    sector[:HEADER_SIZE] = header
    for at, (time, name) in enumerate(tags):
        record = bytearray(FIRST_RECORD_SIZE)
        record[0] = 1
        record[1] = len(name)
        record[2:6] = time.to_bytes(4, "little")
        record[6:6 + len(name)] = name.encode()
        record[-1] = check(record[:-1])
        offset = HEADER_SIZE + at * FIRST_RECORD_SIZE
        sector[offset:offset + FIRST_RECORD_SIZE] = record
    return sector


def test_no_tags_to_begin_with(tmp_path):
    run = start(tmp_path)
    assert listed(run) == []
    run.close()


def test_tags_are_listed_by_time(tmp_path):
    run = start(tmp_path)
    assert add(run, TIME, "lunch") == 200
    assert add(run, TIME - 600, "coffee") == 200
    assert listed(run) == [(TIME - 600, "coffee"), (TIME, "lunch")]
    run.close()


def test_two_tags_can_share_a_moment(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    add(run, TIME, "coffee")
    assert sorted(listed(run)) == [(TIME, "coffee"), (TIME, "lunch")]
    run.close()


def test_the_same_tag_twice_is_one_tag(tmp_path):
    run = start(tmp_path)
    assert add(run, TIME, "lunch") == 200
    assert add(run, TIME, "lunch") == 200
    assert listed(run) == [(TIME, "lunch")]
    run.close()


def test_names_are_trimmed_and_lowercased(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "  Cold Brew ")
    assert listed(run) == [(TIME, "cold brew")]
    run.close()


@pytest.mark.parametrize("name", ['say "hi"', "back\\slash", f"caf{chr(0xe9)} + a&b=c",
                                  chr(0x4e2d) + chr(0x6587)])
def test_names_survive_the_trip(tmp_path, name):
    run = start(tmp_path)
    add(run, TIME, name)
    run = restarted(run, tmp_path)
    assert listed(run) == [(TIME, name)]
    run.close()


def test_longest_name_is_accepted(tmp_path):
    run = start(tmp_path)
    assert add(run, TIME, "x" * MAX_NAME) == 200
    assert listed(run) == [(TIME, "x" * MAX_NAME)]
    run.close()


@pytest.mark.parametrize("name", ["", "   ", "x" * (MAX_NAME + 1), "a\nb"])
def test_bad_names_are_refused(tmp_path, name):
    run = start(tmp_path)
    assert add(run, TIME, name) == 400
    assert listed(run) == []
    run.close()


@pytest.mark.parametrize("time", ["", "soon", "0", "-5", "99999999999"])
def test_bad_times_are_refused(tmp_path, time):
    run = start(tmp_path)
    assert add(run, time, "lunch") == 400
    assert listed(run) == []
    run.close()


def test_tags_survive_a_restart(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    add(run, TIME + 60, "walk")
    run = restarted(run, tmp_path)
    assert listed(run) == [(TIME, "lunch"), (TIME + 60, "walk")]
    run.close()


def test_a_tag_can_be_renamed(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    assert post(run, "/api/tag", time=TIME, name="brunch", old="lunch") == 200
    assert listed(run) == [(TIME, "brunch")]
    run = restarted(run, tmp_path)
    assert listed(run) == [(TIME, "brunch")]
    run.close()


def test_renaming_onto_a_tag_at_the_same_moment_merges_them(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    add(run, TIME, "brunch")
    assert post(run, "/api/tag", time=TIME, name="brunch", old="lunch") == 200
    assert listed(run) == [(TIME, "brunch")]
    run.close()


def test_a_tag_can_be_removed_for_good(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    add(run, TIME, "coffee")
    assert post(run, "/api/tag/remove", time=TIME, name="lunch") == 200
    assert listed(run) == [(TIME, "coffee")]
    run = restarted(run, tmp_path)
    assert listed(run) == [(TIME, "coffee")]
    run.close()


def test_changing_a_tag_that_is_not_there_is_refused(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag/remove", time=TIME, name="lunch") == 400
    assert post(run, "/api/tag", time=TIME, name="brunch", old="lunch") == 400
    assert listed(run) == []
    run.close()


def test_changing_tags_needs_the_guard_header(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag", guarded=False, time=TIME, name="lunch") == 403
    assert listed(run) == []
    run.close()


def test_status_shows_when_tags_change(tmp_path):
    run = start(tmp_path)
    revisions = [get(run, "/api/status")["tag_revision"]]
    add(run, TIME, "lunch")
    revisions.append(get(run, "/api/status")["tag_revision"])
    post(run, "/api/tag", time=TIME, name="brunch", old="lunch")
    revisions.append(get(run, "/api/status")["tag_revision"])
    post(run, "/api/tag/remove", time=TIME, name="brunch")
    revisions.append(get(run, "/api/status")["tag_revision"])
    assert len(set(revisions)) == 4
    run.close()


def test_forgetting_a_sensor_keeps_tags(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    assert post(run, "/api/forget") == 200
    assert listed(run) == [(TIME, "lunch")]
    run.close()


def test_a_full_ring_drops_the_oldest_tags(tmp_path):
    sectors = ["--tag-sectors", "2"]
    run = start(tmp_path, *sectors)
    total = RECORDS_PER_SECTOR * 3
    times = [TIME + at * 60 for at in range(total)]
    for time in times:
        assert add(run, time, "t") == 200
    assert len(listed(run)) == total, "the list is sent in pages"
    run = restarted(run, tmp_path, *sectors)
    kept = [time for time, _ in listed(run)]
    assert RECORDS_PER_SECTOR <= len(kept) <= 2 * RECORDS_PER_SECTOR
    assert kept == times[-len(kept):]
    add(run, TIME - 60, "older")
    run = restarted(run, tmp_path, *sectors)
    assert listed(run)[0] == (TIME - 60, "older")
    run.close()


def test_a_damaged_record_loses_only_itself(tmp_path):
    run = start(tmp_path)
    for at, name in enumerate(["coffee", "lunch", "dinner"]):
        add(run, TIME + at, name)
    run.close()
    image = tmp_path / "history" / "tags.bin"
    data = bytearray(image.read_bytes())
    data[HEADER_SIZE + RECORD_SIZE + 10] ^= 0xFF
    image.write_bytes(data)
    run = start(tmp_path)
    assert listed(run) == [(TIME, "coffee"), (TIME + 2, "dinner")]
    add(run, TIME + 3, "bed")
    run = restarted(run, tmp_path)
    assert [name for _, name in listed(run)] == ["coffee", "dinner", "bed"]
    run.close()


def test_a_foreign_sector_is_ignored_and_reused(tmp_path):
    run = start(tmp_path)
    run.close()
    image = tmp_path / "history" / "tags.bin"
    data = bytearray(image.read_bytes())
    data[:64] = b"NDLG" + b"\x01" * 60
    image.write_bytes(data)
    run = start(tmp_path)
    assert listed(run) == []
    assert add(run, TIME, "lunch") == 200
    run = restarted(run, tmp_path)
    assert listed(run) == [(TIME, "lunch")]
    run.close()


def test_a_tag_can_cover_a_stretch(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, name="shower", end=TIME + 1800) == 200
    add(run, TIME + 60, "lunch")
    assert spans(run) == [(TIME, TIME + 1800, "shower"), (TIME + 60, None, "lunch")]
    run = restarted(run, tmp_path)
    assert spans(run) == [(TIME, TIME + 1800, "shower"), (TIME + 60, None, "lunch")]
    run.close()


@pytest.mark.parametrize("end", [TIME, TIME - 60, "soon", "-5", "99999999999"])
def test_an_end_not_after_the_start_is_refused(tmp_path, end):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, name="shower", end=end) == 400
    assert spans(run) == []
    run.close()


def test_the_end_of_a_tag_can_change(tmp_path):
    run = start(tmp_path)
    post(run, "/api/tag", time=TIME, name="shower", end=TIME + 1800)
    assert post(run, "/api/tag", time=TIME, name="shower", end=TIME + 3600, old="shower",
                old_end=TIME + 1800) == 200
    assert spans(run) == [(TIME, TIME + 3600, "shower")]
    assert post(run, "/api/tag", time=TIME, name="shower", old="shower", old_end=TIME + 3600) == 200
    assert spans(run) == [(TIME, None, "shower")]
    run = restarted(run, tmp_path)
    assert spans(run) == [(TIME, None, "shower")]
    run.close()


def test_a_stretch_is_removed_by_its_start_name_and_end(tmp_path):
    run = start(tmp_path)
    post(run, "/api/tag", time=TIME, name="unreliable", end=TIME + 1800)
    assert post(run, "/api/tag/remove", time=TIME, name="unreliable") == 400
    assert post(run, "/api/tag/remove", time=TIME, name="unreliable", end=TIME + 1800) == 200
    assert spans(run) == []
    run.close()


def test_tags_from_before_there_were_ends_still_read(tmp_path):
    run = start(tmp_path)
    run.close()
    image = tmp_path / "history" / "tags.bin"
    data = bytearray(image.read_bytes())
    data[:SECTOR_SIZE] = first_format_sector(1, [(TIME, "lunch"), (TIME + 60, "walk")])
    image.write_bytes(data)
    run = start(tmp_path)
    assert spans(run) == [(TIME, None, "lunch"), (TIME + 60, None, "walk")]
    assert post(run, "/api/tag", time=TIME + 120, name="shower", end=TIME + 1800) == 200
    run = restarted(run, tmp_path)
    assert spans(run) == [(TIME, None, "lunch"), (TIME + 60, None, "walk"), (TIME + 120, TIME + 1800, "shower")]
    run.close()


def kinds(run):
    return [(tag["time"], tag["kind"], tag["name"], tag["end"], tag["value"]) for tag in get(run, "/api/tags")]


def test_a_tag_is_a_note_unless_told(tmp_path):
    run = start(tmp_path)
    add(run, TIME, "lunch")
    assert kinds(run) == [(TIME, "note", "lunch", None, None)]
    run.close()


def test_a_meter_reading_keeps_its_value(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, kind="meter", value=106) == 200
    assert post(run, "/api/tag", time=TIME + 60, kind="meter", name="after shower", value=98) == 200
    expected = [(TIME, "meter", "meter", None, 106), (TIME + 60, "meter", "after shower", None, 98)]
    assert kinds(run) == expected
    run = restarted(run, tmp_path)
    assert kinds(run) == expected
    run.close()


@pytest.mark.parametrize("fields", [{}, {"value": 0}, {"value": 19}, {"value": 601}, {"value": "high"},
                                    {"value": 106, "end": TIME + 600}])
def test_a_meter_reading_needs_a_plausible_value_and_no_end(tmp_path, fields):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, kind="meter", **fields) == 400
    assert kinds(run) == []
    run.close()


def test_an_unreliable_stretch_has_an_end_and_maybe_a_reason(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, kind="unreliable") == 400
    assert post(run, "/api/tag", time=TIME, kind="unreliable", value=100, end=TIME + 600) == 400
    assert post(run, "/api/tag", time=TIME, kind="unreliable", end=TIME + 1800) == 200
    assert post(run, "/api/tag", time=TIME + 60, kind="unreliable", name="shower", end=TIME + 900) == 200
    expected = [(TIME, "unreliable", "unreliable", TIME + 1800, None),
                (TIME + 60, "unreliable", "shower", TIME + 900, None)]
    assert kinds(run) == expected
    run = restarted(run, tmp_path)
    assert kinds(run) == expected
    run.close()


def test_an_unknown_kind_is_refused(tmp_path):
    run = start(tmp_path)
    assert post(run, "/api/tag", time=TIME, kind="guess", name="lunch") == 400
    assert kinds(run) == []
    run.close()


def test_a_stretch_keeps_its_kind_when_it_changes(tmp_path):
    run = start(tmp_path)
    post(run, "/api/tag", time=TIME, kind="unreliable", end=TIME + 1800)
    assert post(run, "/api/tag", time=TIME, kind="unreliable", name="compression", end=TIME + 2400,
                old="unreliable", old_end=TIME + 1800) == 200
    assert kinds(run) == [(TIME, "unreliable", "compression", TIME + 2400, None)]
    assert post(run, "/api/tag/remove", time=TIME, kind="unreliable", name="compression", end=TIME + 2400) == 200
    assert kinds(run) == []
    run.close()


def test_the_tag_box_names_the_reading_at_its_time(page):
    readings = [{"time": TIME + at * 300, "glucose": 100 + at, "sensor": "s", "clock": at} for at in range(5)]
    got = evaluate(page, f"(() => {{ readings = {json.dumps(readings)}; return readingText({TIME + 610}) }})()")
    assert got == "102 mg/dL at that time"


def test_tags_without_flash_stay_for_the_session(tmp_path):
    run = Run(Sensor(CODE), tmp_path, args=["--http", "127.0.0.1:0"])
    assert add(run, TIME, "lunch") == 200
    assert listed(run) == [(TIME, "lunch")]
    run.close()


def test_page_offers_tag_rows_and_an_add_button(tmp_path):
    run = start(tmp_path)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    hero = page[page.index('<section id="hero">'):page.index("</section>")]
    assert 'id="add-tag"' in hero
    assert "tag-row" in page and "tip-tag" in page
    assert '"datetime-local"' in page
    assert '["-15m", 900]' in page


def test_page_tracks_today_and_a_daily_score(tmp_path):
    run = start(tmp_path)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    stats = page.index('<dl class="stats">')
    assert stats < page.index('<details id="today"') < page.index('<details id="trend"') < page.index(
        '<details id="targets"')
    for used in ('id="today-bar"', 'id="typical-chart"', 'id="soon-chart"', 'id="trend-chart"',
                 'id="score"', "glycemia risk index", "10.1177/19322968221085273"):
        assert used in page


def test_page_shows_the_next_half_hour_and_a_walk_nudge(tmp_path):
    run = start(tmp_path)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    hero = page[page.index('<section id="hero">'):page.index("</section>")]
    assert 'id="soon"' in hero and 'id="nudge"' in hero
    for used in ("next 30 min: up to about", "next 30 min: down to about",
                 "a short walk now may soften the peak", "8 in 10 past readings"):
        assert used in page


def test_page_uses_tags_and_scroll_controls(tmp_path):
    run = start(tmp_path)
    conn = http.client.HTTPConnection("127.0.0.1", run.http_port, timeout=5)
    conn.request("GET", "/")
    page = conn.getresponse().read().decode("ascii")
    run.close()
    for used in ("/api/tags", "/api/tag/remove", "shift+scroll", "ctrl+scroll", '"wheel"',
                 "ctrl+drag to zoom", '["24h", 24], ["3d", 72], ["7d", 168]'):
        assert used in page


def test_a_failed_tag_write_does_not_bump_tag_revision(tmp_path):
    run = start(tmp_path, "--tags-fail-write", "true")
    before = get(run, "/api/status")["tag_revision"]
    assert add(run, TIME, "dinner") == 500
    assert get(run, "/api/status")["tag_revision"] == before
    assert listed(run) == []
    run.close()


def test_changing_a_tags_time_adds_new_before_removing_old(page):
    got = evaluate(page, f"""(() => {{
      const calls = []
      fetch = (path, init) => {{
        calls.push([path, init.body])
        return {{then: fn => fn({{ok: false, status: 500}})}}
      }}
      tagBox = {{kind: "note", time: {TIME + 60}, moment: {TIME + 60}, manual: false,
        old: {{time: {TIME}, name: "lunch", kind: "note", end: null, value: null}},
        value: null, end: null, name: "lunch"}}
      saveTagBox()
      const duringSave = Boolean(tagBox?.saving)
      return {{calls, duringSave}}
    }})()""")
    assert got["calls"][0][0] == "/api/tag"
    assert len(got["calls"]) == 1
    assert got["duringSave"] is True
