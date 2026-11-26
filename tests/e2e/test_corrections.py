"""readings the sensor got wrong: stretches marked unreliable and each
sensor's first day are left out of what the page works out, night drops that
bounce back are offered as compression lows, and the + box sends each kind."""

import json

from harness import NOW, evaluate

MIDNIGHT = NOW - NOW % 86400
DAY = 86400
STEP = 300


def reading(time, glucose, clock=10 * DAY, sensor="s"):
    return {"time": time, "glucose": glucose, "clock": clock, "sensor": sensor, "state": 6}


def run(page, readings, tags, expression, setup=""):
    return evaluate(page, f"(() => {{ readings = {json.dumps(readings)}; tags = {json.dumps(tags)}; {setup} "
                          f"return {expression} }})()")


def note(time, name, end=None):
    return {"time": time, "end": end, "kind": "note", "value": None, "name": name, "person": 0}


def unreliable(time, end, name="unreliable"):
    return {"time": time, "end": end, "kind": "unreliable", "value": None, "name": name, "person": 0}


def flat(start, count, glucose=100, clock=10 * DAY):
    return [reading(start + i * STEP, glucose, clock + i * STEP) for i in range(count)]


def times(page, readings, tags, setup=""):
    return run(page, readings, tags, "counted(timeline()).map(p => p.time)", setup)


def test_readings_in_an_unreliable_stretch_are_left_out(page):
    points = flat(MIDNIGHT, 10)
    marked = [unreliable(MIDNIGHT + 2 * STEP, MIDNIGHT + 4 * STEP)]
    kept = times(page, points, marked)
    assert kept == [p["time"] for p in points if not MIDNIGHT + 2 * STEP <= p["time"] <= MIDNIGHT + 4 * STEP]


def test_a_note_with_an_end_leaves_nothing_out(page):
    points = flat(MIDNIGHT, 10)
    assert times(page, points, [note(MIDNIGHT, "walk", MIDNIGHT + 4 * STEP)]) == [p["time"] for p in points]


def test_each_sensors_first_day_is_left_out(page):
    young = flat(MIDNIGHT, 4, clock=DAY - 2 * STEP)
    assert times(page, young, []) == [MIDNIGHT + 2 * STEP, MIDNIGHT + 3 * STEP]


def test_both_can_be_switched_back_on(page):
    points = flat(MIDNIGHT, 6, clock=DAY - 3 * STEP)
    marked = [unreliable(MIDNIGHT + 4 * STEP, MIDNIGHT + 5 * STEP)]
    setup = "leaveOut.marked = false; leaveOut.firstDay = false;"
    assert times(page, points, marked, setup) == [p["time"] for p in points]


def test_the_choices_are_remembered(page):
    got = evaluate(page, '(() => { setLeaveOut("firstDay", false); '
                         'return [leaveOut.firstDay, leaveOut.marked, storedLeaveOut("firstDay")] })()')
    assert got == [False, True, False]


def dip(start, top=95, low=30, fall=6, rise=6):
    """a night drop from top to low over `fall` readings and back over `rise`."""
    down = [round(top - (top - low) * i / fall) for i in range(fall + 1)]
    up = [round(low + (top - low) * i / rise) for i in range(1, rise + 1)]
    return [reading(start + i * STEP, g) for i, g in enumerate(down + up)]


def lows(page, readings, tags, setup=""):
    return run(page, readings, tags, "compressionLows(timeline()).map(c => [c.start, c.end, c.top, c.low])", setup)


def test_a_night_drop_that_bounces_back_is_offered(page):
    start = MIDNIGHT + 3600
    points = flat(start - 6 * STEP, 6, 95) + dip(start) + flat(start + 13 * STEP, 6, 95)
    got = lows(page, points, [])
    assert len(got) == 1
    begin, end, top, low = got[0]
    assert top == 95 and low == 30
    assert begin <= start + STEP and start + 6 * STEP < end <= start + 13 * STEP


def test_a_daytime_drop_is_not_offered(page):
    start = MIDNIGHT + 13 * 3600
    assert lows(page, dip(start), []) == []


def test_a_drop_that_stays_down_is_not_offered(page):
    start = MIDNIGHT + 3600
    points = dip(start, rise=1)[:7] + flat(start + 7 * STEP, 20, 40)
    assert lows(page, points, []) == []


def test_a_drop_with_a_tag_around_it_is_not_offered(page):
    start = MIDNIGHT + 3600
    assert lows(page, dip(start), [note(start - 1800, "insulin")]) == []


def test_a_drop_already_marked_or_dismissed_is_not_offered_again(page):
    start = MIDNIGHT + 3600
    points = dip(start)
    assert lows(page, points, [unreliable(start, start + 12 * STEP)]) == []
    found = lows(page, points, [])
    assert lows(page, points, [], f"dismissLow({found[0][0]});") == []


def series(start, values):
    return [reading(start + i * STEP, g) for i, g in enumerate(values)]


def test_a_slow_night_fall_is_not_offered(page):
    points = series(MIDNIGHT + 3600, [84, 85, 83, 82, 82, 91, 93, 89, 80, 84, 84, 82, 80, 76, 72, 65, 59, 57, 52,
                                      66, 62, 66, 72, 54, 58, 55, 55, 60, 60, 60, 62, 58, 63, 68])
    assert lows(page, points, []) == []


def test_a_recovery_that_does_not_hold_is_not_offered(page):
    points = series(MIDNIGHT + 3600, [100, 82, 88, 102, 90, 87, 86, 85, 84, 84, 83, 82, 81, 83, 89, 77, 76, 68, 56,
                                      63, 67, 66, 63, 64, 63, 63, 74, 75, 66, 65, 65, 64, 63, 63, 64, 64, 60, 70, 68])
    assert lows(page, points, []) == []


def test_a_low_that_lasts_for_hours_is_not_offered(page):
    points = series(MIDNIGHT + 3600, [84, 84, 83, 82, 81, 83, 89, 77, 76, 68, 56, 63, 67, 66, 63, 64, 63, 63, 74, 75,
                                      66, 65, 65, 64, 63, 63, 64, 64, 60, 70, 68, 66, 67, 70, 67, 69, 66, 65, 64, 79,
                                      80, 78, 88, 83, 81, 80, 78, 74, 71, 74, 76, 79, 74, 72, 74])
    assert lows(page, points, []) == []


def test_a_low_that_creeps_back_is_not_offered(page):
    points = series(MIDNIGHT + 3600, [101, 99, 97, 94, 92, 91, 93, 95, 93, 94, 94, 94, 94, 94, 92, 89, 89, 74, 68, 68,
                                      68, 68, 70, 72, 71, 70, 70, 73, 70, 68, 71, 71, 71, 72, 72, 71, 72, 74, 74, 75,
                                      76, 75, 75, 82, 81, 79, 75, 80, 78, 77, 76, 81, 83, 84])
    assert lows(page, points, []) == []


def test_a_fall_from_before_night_is_measured_from_where_it_started(page):
    before = [103, 102, 101, 99, 97, 95, 99, 103, 105, 104, 106, 100]
    dip = [79, 70, 62, 51, 42, 35, 47, 48, 42, 41, 43, 61, 71, 68, 65, 66, 65, 64, 62, 55, 51, 49, 48, 48, 48, 48]
    after = [92, 88, 83, 84, 85, 87, 88, 90]
    start = MIDNIGHT - 2 * 3600 + 240 - len(before) * STEP
    got = lows(page, series(start, before + dip + after), [])
    first = start + len(before) * STEP
    assert got == [[first, first + (len(dip) - 1) * STEP, 106, 35]]


def test_a_fast_dip_that_settles_a_little_lower_is_offered(page):
    values = [92, 88, 83, 84, 85, 87, 88, 90, 91, 92, 98, 101, 74, 59, 53, 82, 86, 78, 73, 72, 73, 77, 88, 81, 77,
              77, 66, 65]
    start = MIDNIGHT + 3600
    assert lows(page, series(start, values), []) == [[start + 12 * STEP, start + 14 * STEP, 101, 53]]


def test_a_dip_that_comes_back_across_missing_readings_is_offered(page):
    start = MIDNIGHT + 3600
    points = series(start, [92, 98, 101, 74, 59, 53]) + series(start + 13 * STEP, [82, 86, 78, 73, 72, 73])
    assert lows(page, points, []) == [[start + 3 * STEP, start + 5 * STEP, 101, 53]]


def test_a_missing_reading_while_it_holds_still_counts(page):
    start = MIDNIGHT + 3600
    points = series(start, [74, 71, 74, 76, 79, 74, 72, 74, 61, 50, 48, 47, 46, 48, 48, 48, 57, 70, 66]) + \
        series(start + 20 * STEP, [78, 79, 68])
    assert lows(page, points, []) == [[start + 8 * STEP, start + 16 * STEP, 79, 46]]


def test_only_the_readings_that_fell_are_offered(page):
    values = [98, 98, 98, 98, 99, 98, 97, 98, 97, 99, 101, 100, 99, 98, 97, 96, 93, 55, 87, 95, 88, 86, 86, 86, 85]
    start = MIDNIGHT + 3600
    assert lows(page, series(start, values), []) == [[start + 17 * STEP, start + 17 * STEP, 98, 55]]


def chart_paths(page, readings, tags):
    return run(page, readings, tags, f"splitPaths(timeline(), t => t - {MIDNIGHT}, v => v)")


def test_left_out_readings_are_bridged_to_the_next_good_one(page):
    points = flat(MIDNIGHT, 8)
    got = chart_paths(page, points, [unreliable(MIDNIGHT + 3 * STEP, MIDNIGHT + 5 * STEP)])
    assert got["path"] == "M0.0 100.0L300.0 100.0L600.0 100.0M1800.0 100.0L2100.0 100.0"
    assert got["bridge"] == "M600.0 100.0L1800.0 100.0"
    assert got["out"] == "M900.0 100.0h0M1200.0 100.0h0M1500.0 100.0h0"


def test_missing_readings_are_bridged_too(page):
    points = flat(MIDNIGHT, 2) + flat(MIDNIGHT + 3600, 2)
    got = chart_paths(page, points, [])
    assert got["path"] == "M0.0 100.0L300.0 100.0M3600.0 100.0L3900.0 100.0"
    assert got["bridge"] == "M300.0 100.0L3600.0 100.0"
    assert got["out"] == ""


def meter(time, value):
    return {"time": time, "end": None, "kind": "meter", "value": value, "name": "meter", "person": 0}


def table(page, readings, tags, start, end, limit=1000):
    return run(page, readings, tags, f"tableEntries({start}, {end}, {limit})"
                                     ".map(e => e.tag ? ['tag', e.tag.time, e.tag.kind] : ['reading', e.reading.time])")


def test_the_table_holds_the_window_with_every_kind_of_tag(page):
    points = flat(MIDNIGHT, 12 * 24)
    marks = [note(MIDNIGHT + 30, "dinner"), meter(MIDNIGHT + 3 * STEP, 106),
             unreliable(MIDNIGHT + 5 * STEP + 30, MIDNIGHT + 7 * STEP), note(MIDNIGHT - DAY, "before")]
    got = table(page, points, marks, MIDNIGHT, MIDNIGHT + DAY)
    assert len([e for e in got if e[0] == "reading"]) == 12 * 24
    assert got[-10:] == [["reading", MIDNIGHT + 6 * STEP], ["tag", MIDNIGHT + 5 * STEP + 30, "unreliable"],
                         ["reading", MIDNIGHT + 5 * STEP], ["reading", MIDNIGHT + 4 * STEP],
                         ["tag", MIDNIGHT + 3 * STEP, "meter"], ["reading", MIDNIGHT + 3 * STEP],
                         ["reading", MIDNIGHT + 2 * STEP], ["reading", MIDNIGHT + STEP],
                         ["tag", MIDNIGHT + 30, "note"], ["reading", MIDNIGHT]]


def test_the_table_stops_at_its_limit_newest_first(page):
    points = flat(MIDNIGHT, 10)
    got = table(page, points, [], MIDNIGHT, MIDNIGHT + DAY, 3)
    assert got == [["reading", MIDNIGHT + 9 * STEP], ["reading", MIDNIGHT + 8 * STEP], ["reading", MIDNIGHT + 7 * STEP]]


def fields(page, box):
    return evaluate(page, f"tagFields({json.dumps(box)})")


def test_the_note_tab_sends_a_name_and_maybe_an_end(page):
    assert fields(page, {"kind": "note", "time": NOW, "name": "walk"}) == {"time": NOW, "name": "walk"}
    assert fields(page, {"kind": "note", "time": NOW, "name": "walk", "end": NOW + 1800}) == \
        {"time": NOW, "name": "walk", "end": NOW + 1800}


def test_the_meter_tab_sends_a_value(page):
    assert fields(page, {"kind": "meter", "time": NOW, "value": 106, "name": ""}) == \
        {"time": NOW, "kind": "meter", "value": 106}
    assert fields(page, {"kind": "meter", "time": NOW, "value": 106, "name": "after shower"}) == \
        {"time": NOW, "kind": "meter", "value": 106, "name": "after shower"}


def test_the_unreliable_tab_sends_a_stretch_and_a_reason(page):
    assert fields(page, {"kind": "unreliable", "time": NOW, "end": NOW + 1800, "name": "heat"}) == \
        {"time": NOW, "kind": "unreliable", "end": NOW + 1800, "name": "heat"}


def test_changing_a_tag_names_the_old_one(page):
    box = {"kind": "unreliable", "time": NOW, "end": NOW + 2400, "name": "heat",
           "old": {"name": "unreliable", "end": NOW + 1800}}
    assert fields(page, box) == {"time": NOW, "kind": "unreliable", "end": NOW + 2400, "name": "heat",
                                 "old": "unreliable", "old_end": NOW + 1800}


def test_sensor_states_are_named_as_xdrip_names_them(page):
    got = evaluate(page, "[18, 17, 3, 11, 30, 26, 6].map(stateName)")
    assert got == ["sensor error", "transmitter problem", "excess noise", "failed", "failed", "stopped", "ok"]


def test_failed_sensors_end_like_expired_ones(page):
    ending = [1, 11, 12, 15, 16, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30]
    got = evaluate(page, "[...Array(32).keys()].filter(state => isInactive({state}))")
    assert got == ending


def sensor_error(time):
    return {"time": time, "glucose": None, "clock": 10 * DAY, "sensor": "s", "state": 18}


SLOW_DIP = [95, 95, 95, 95, 88, 81, 74, 67, 60, 60, 60, 92, 94, 95, 95]


def test_a_slow_dip_with_a_sensor_error_in_it_is_offered(page):
    start = MIDNIGHT + 3600
    points = series(start, SLOW_DIP) + [sensor_error(start + 10 * STEP + 150)]
    assert lows(page, points, []) == [[start + 4 * STEP, start + 10 * STEP, 95, 60]]


def test_a_slow_dip_without_a_sensor_error_is_not_offered(page):
    assert lows(page, series(MIDNIGHT + 3600, SLOW_DIP), []) == []


def test_only_notes_count_as_meals(page):
    tags = [note(NOW - 600, "lunch"), {**unreliable(NOW - 300, NOW), "name": "heat"},
            {"time": NOW - 200, "end": None, "kind": "meter", "value": 106, "name": "meter", "person": 0}]
    assert run(page, [], tags, f"mealBefore({NOW})?.name") == "lunch"


def test_non_meal_activity_notes_do_not_count_as_meals(page):
    for name in ("walk", "nursing", "shower", "train", "bath", "sauna"):
        assert run(page, [], [note(NOW - 600, name)], f"mealBefore({NOW}) ?? null") is None


def test_a_smaller_dip_across_sensor_errors_is_offered(page):
    start = MIDNIGHT + 3600
    points = (series(start, [76, 78, 82, 58]) +
              [sensor_error(start + 5 * STEP), sensor_error(start + 6 * STEP)] +
              series(start + 7 * STEP, [82, 86, 83, 86]))
    assert lows(page, points, []) == [[start + 3 * STEP, start + 3 * STEP, 82, 58]]


def test_a_slow_error_dip_trims_baseline_before_the_fall(page):
    start = MIDNIGHT + 3600
    points = (series(start, [104, 105, 100, 99, 100, 90, 78, 68, 68, 65]) +
              [sensor_error(start + 10 * STEP), sensor_error(start + 11 * STEP)] +
              series(start + 12 * STEP, [110, 103, 100, 101]))
    assert lows(page, points, []) == [[start + 5 * STEP, start + 9 * STEP, 110, 65]]


def test_an_unmarked_continuation_after_a_marked_stretch_is_offered(page):
    start = MIDNIGHT + 3600
    first_half = [104, 106, 100, 79, 70, 62, 51, 42, 35, 47, 48, 42, 41, 43, 61, 71]
    second_half = [68, 65, 66, 65, 64, 62, 55, 51, 49, 48, 48, 48]
    after = [92, 88, 83, 84]
    n1, n2 = len(first_half), len(second_half)
    points = (series(start, first_half + second_half) +
              [sensor_error(start + (n1 + n2) * STEP), sensor_error(start + (n1 + n2 + 1) * STEP)] +
              series(start + (n1 + n2 + 2) * STEP, after))
    marked = [unreliable(start + 3 * STEP, start + (n1 - 1) * STEP)]
    assert lows(page, points, marked) == [[start + (n1 + 6) * STEP, start + (n1 + n2 - 1) * STEP, 92, 48]]


def test_non_meal_notes_do_not_hide_a_compression_low(page):
    start = MIDNIGHT + 3600
    points = series(start, [81, 81, 81, 67, 60, 62, 62, 56, 55, 55, 56, 57, 58, 59, 56]) + \
        series(start + 16 * STEP, [85, 85, 79, 79])
    assert lows(page, points, [note(start - 3600, "nursing")]) == [[start + 3 * STEP, start + 14 * STEP, 85, 55]]


def test_single_reading_suggestion_uses_an_end_after_its_start(page):
    start = MIDNIGHT + 3600
    assert evaluate(page, f"suggestionFields({{start: {start}, end: {start}}})") == {
        "time": start, "kind": "unreliable", "end": start + 60, "name": "compression"
    }


def test_compression_low_suggestion_waits_for_tags_to_load(page):
    start = MIDNIGHT + 3600
    points = flat(start - 6 * STEP, 6, 95) + dip(start) + flat(start + 13 * STEP, 6, 95)
    marked = [unreliable(start, start + 12 * STEP)]
    got = evaluate(page, f"""(() => {{
      const points = {json.dumps(points)}
      readings = points
      renderChart()
      const beforeTags = $("suggestion").hidden
      tagRevision = 1
      renderChart()
      const afterUnmarked = $("suggestion").hidden
      choosePerson(1)
      const rightAfterSwitch = $("suggestion").hidden
      readings = points
      renderChart()
      const cachedBeforeTags = $("suggestion").hidden
      tags = {json.dumps(marked)}
      tagRevision = 1
      renderChart()
      const afterMarked = $("suggestion").hidden
      return {{beforeTags, afterUnmarked, rightAfterSwitch, cachedBeforeTags, afterMarked}}
    }})()""")
    assert got == {
        "beforeTags": True,
        "afterUnmarked": False,
        "rightAfterSwitch": True,
        "cachedBeforeTags": True,
        "afterMarked": True,
    }
