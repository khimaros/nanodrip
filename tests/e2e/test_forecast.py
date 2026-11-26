"""the 30 minute forecast in the served page, checked against a ridge fit
written here independently."""

import json
import math
import random
import re

import pytest
from harness import NOW, evaluate

STEP = 300
LAGS = 24
AHEAD = [600, 1200, 1800]
SHARES = [0.1, 0.5, 0.9]
ALPHA = 1.0
SENSOR_RANGE = (40, 400)
RIDGE_TEXT = "8 in 10 past forecasts from your last 2 hours landed in this range"
LINE_TEXT = "8 in 10 past readings at this speed landed in this range"


def test_no_page_function_is_declared_twice(page):
    names = re.findall(r"^(?:async )?function (\w+)", page.read_text(), re.MULTILINE)
    assert sorted({n for n in names if names.count(n) > 1}) == [], "a later declaration silently replaces the first"


def window(page, points):
    return evaluate(page, f"(() => {{ const p = {json.dumps(points)}; return windowOf(p, soonFit(p, p.at(-1).time)) }})()")


def history(hours, seed=7):
    """a day-like trace on the sensor's 5 minute grid, with slow swings, meals and noise."""
    rng = random.Random(seed)
    points = []
    for i in range(hours * 3600 // STEP):
        t = NOW - (hours * 3600) + i * STEP
        value = 120 + 35 * math.sin(2 * math.pi * t / 21600) + 15 * math.sin(2 * math.pi * t / 5820)
        points.append({"time": t, "glucose": round(value + rng.uniform(-4, 4))})
    return points


def near(points, t):
    found = next((p for p in points if p["time"] >= t - STEP / 2), None)
    return found if found and abs(found["time"] - t) <= STEP / 2 else None


def features(points, i):
    last, row = points[i]["glucose"], [points[i]["glucose"]]
    for k in range(1, LAGS):
        p = near(points, points[i]["time"] - k * STEP)
        if not p:
            return None
        row.append(p["glucose"] - last)
    return row


def solve(matrix, vector):
    a = [row[:] + [v] for row, v in zip(matrix, vector)]
    n = len(a)
    for c in range(n):
        pivot = max(range(c, n), key=lambda r: abs(a[r][c]))
        a[c], a[pivot] = a[pivot], a[c]
        for r in range(c + 1, n):
            f = a[r][c] / a[c][c]
            for k in range(c, n + 1):
                a[r][k] -= f * a[c][k]
    x = [0.0] * n
    for r in reversed(range(n)):
        x[r] = (a[r][n] - sum(a[r][k] * x[k] for k in range(r + 1, n))) / a[r][r]
    return x


def quantile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, math.floor(share * len(ordered)))]


def ridge_window(points):
    """T1DMAI's direct ridge AR: one regression per step on the change from the
    newest reading, then the spread of its misses on the same history."""
    rows, targets = [], []
    for i, p in enumerate(points):
        later = [near(points, p["time"] + step) for step in AHEAD]
        row = features(points, i)
        if None in later or row is None:
            continue
        rows.append(row)
        targets.append([q["glucose"] - p["glucose"] for q in later])
    n, width = len(rows), len(rows[0])
    mean = [sum(r[j] for r in rows) / n for j in range(width)]
    sd = [math.sqrt(sum((r[j] - mean[j]) ** 2 for r in rows) / n) + 1e-6 for j in range(width)]
    scaled = [[1.0] + [(v - mean[j]) / sd[j] for j, v in enumerate(r)] for r in rows]
    gram = [[sum(z[a] * z[b] for z in scaled) + (ALPHA if a == b and a else 0) for b in range(width + 1)]
            for a in range(width + 1)]
    weights = [solve(gram, [sum(z[a] * t[k] for z, t in zip(scaled, targets)) for a in range(width + 1)])
               for k in range(len(AHEAD))]

    def predict(row):
        z = [1.0] + [(v - mean[j]) / sd[j] for j, v in enumerate(row)]
        return [sum(c * x for c, x in zip(w, z)) for w in weights]

    guesses = [predict(r) for r in rows]
    newest = points[-1]
    ahead = predict(features(points, len(points) - 1))
    steps = []
    for k, step in enumerate(AHEAD):
        misses = [t[k] - g[k] for t, g in zip(targets, guesses)]
        low, middle, high = (min(SENSOR_RANGE[1], max(SENSOR_RANGE[0], newest["glucose"] + ahead[k] +
                                                       quantile(misses, s))) for s in SHARES)
        steps.append({"time": newest["time"] + step, "low": low, "middle": middle, "high": high})
    return steps


def test_the_window_comes_from_a_ridge_fit_on_this_history(page):
    points = history(48)
    got = window(page, points)
    assert got["text"] == RIDGE_TEXT
    for shown, expected in zip(got["steps"], ridge_window(points), strict=True):
        assert shown["time"] == expected["time"]
        for key in ("low", "middle", "high"):
            assert shown[key] == pytest.approx(expected[key], abs=1e-6), (shown["time"], key)


def test_backfill_logged_last_is_forecast_in_time_order(page):
    points = history(48)
    logged = points[:200] + points[300:] + points[200:300]
    got = evaluate(page, f"(() => {{ readings = {json.dumps(logged)}; const p = timeline(); "
                         "return windowOf(p, soonFit(p, p.at(-1).time)) })()")
    assert got["steps"] == window(page, points)["steps"]


def test_a_short_history_keeps_the_line(page):
    got = window(page, history(10))
    assert got["text"] == LINE_TEXT
    assert len(got["steps"]) == len(AHEAD)


def test_a_gap_in_the_last_two_hours_keeps_the_line(page):
    points = history(48)
    newest = points[-1]["time"]
    points = [p for p in points if not newest - 4800 < p["time"] < newest - 3000]
    got = window(page, points)
    assert got["text"] == LINE_TEXT
    assert [s["time"] for s in got["steps"]] == [newest + step for step in AHEAD]
