"""the everyone view: each person's readings on one chart, and their statistics
side by side, each with their own range and their own readings left out."""

import json

from harness import NOW, evaluate

MIDNIGHT = NOW - NOW % 86400
DAY = 86400
STEP = 300


def reading(time, glucose, clock=10 * DAY):
    return {"time": time, "glucose": glucose, "clock": clock, "sensor": "s", "state": 6}


def unreliable(time, end):
    return {"time": time, "end": end, "kind": "unreliable", "value": None, "name": "heat", "person": 1}


def person(id, name, rows, marked=(), low=63, high=140):
    who = {"id": id, "name": name, "target_low": low, "target_high": high}
    return {"who": who, "readings": rows, "tags": list(marked)}


def run(page, people, expression, setup=""):
    entries = json.dumps([[p["who"]["id"], p] for p in people])
    return evaluate(page, f"(() => {{ crowd = new Map({entries}); {setup} return {expression} }})()")


def test_a_summary_of_known_readings(page):
    values = [50, 60, 100, 120, 150, 200, 260, 100, 100, 100]
    rows = [reading(MIDNIGHT + i * STEP, v) for i, v in enumerate(values)]
    got = evaluate(page, f"summaryOf({json.dumps(rows)}, [63, 140])")
    assert got["mean"] == 124
    assert got["lowest"] == 50 and got["highest"] == 260
    assert got["common"] == 60
    assert got["own"] == 50
    assert got["below70"] == 20 and got["below54"] == 10
    assert got["above180"] == 20
    assert round(got["gri"], 1) == round(3 * 10 + 2.4 * 10 + 1.6 * 10 + 0.8 * 10, 1)
    assert got["count"] == 10


def test_an_empty_window_has_no_summary(page):
    assert evaluate(page, "summaryOf([], [63, 140])") is None


def test_each_person_leaves_out_their_own_stretches(page):
    rows = [reading(MIDNIGHT + i * STEP, 100) for i in range(10)]
    marked = [unreliable(MIDNIGHT + 2 * STEP, MIDNIGHT + 5 * STEP)]
    people = [person(0, "a", rows), person(1, "b", rows, marked)]
    got = run(page, people, "[...crowd.values()].map(c => counted(c.readings, c.tags).length)")
    assert got == [10, 6]


def test_the_shown_persons_tags_do_not_leave_out_anyone_elses(page):
    rows = [reading(MIDNIGHT + i * STEP, 100) for i in range(10)]
    people = [person(0, "a", rows)]
    setup = f"tags = {json.dumps([unreliable(MIDNIGHT, MIDNIGHT + 9 * STEP)])};"
    assert run(page, people, "[...crowd.values()].map(c => counted(c.readings, c.tags).length)", setup) == [10]


def test_at_most_three_people_share_the_chart(page):
    people = [{"id": i, "name": f"p{i}"} for i in range(5)]
    assert evaluate(page, f"togetherShown({json.dumps(people)}).map(p => p.id)") == [0, 1, 2]


def test_end_labels_keep_apart_in_order(page):
    assert evaluate(page, "labelPlaces([100, 104, 300], 15)") == [100, 115, 300]
    assert evaluate(page, "labelPlaces([200, 50], 15)") == [200, 50]


def test_the_tip_holds_each_persons_nearest_reading(page):
    a = [reading(MIDNIGHT + i * STEP, 100 + i) for i in range(10)]
    b = [reading(MIDNIGHT + 20 * STEP, 90)]
    lines = "[...crowd.values()].map(c => timeline(c.readings))"
    got = run(page, [person(0, "a", a), person(1, "b", b)], f"crowdAt({lines}, {MIDNIGHT + 3 * STEP + 10})")
    assert [p and p["glucose"] for p in got] == [103, None]


def test_the_choice_is_remembered(page):
    got = evaluate(page, '(() => { chooseEveryone(); const on = [together, localStorage.getItem("together")]; '
                         'choosePerson(person); return on.concat([together, localStorage.getItem("together")]) })()')
    assert got == [True, "true", False, "false"]


def test_the_table_has_a_column_per_person_with_their_own_range(page):
    rows = [reading(MIDNIGHT + i * STEP, v) for i, v in enumerate([100, 150, 170, 100])]
    people = [person(0, "a", rows), person(1, "b", rows, low=70, high=180)]
    got = run(page, people, f"crowdSummaries({MIDNIGHT}, {MIDNIGHT + DAY}).map(s => [s.who.name, s.own, s.range])")
    assert got == [["a", 50, [63, 140]], ["b", 100, [70, 180]]]
