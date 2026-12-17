//! shared glucose analytics: 15 minute OLS trends, compression low detection,
//! 30 minute ridge and line-outcome forecasts, and glycemia risk index.
//! compiled natively for the server and to wasm for the browser page.

pub const READING_SECONDS: u64 = 300;
pub const FRESH_SECONDS: u64 = 900;
pub const STALE_SECONDS: u64 = 1200;
pub const FIT_SECONDS: u64 = 1800;
pub const SOON_SECONDS: u64 = 1800;
pub const SOON_SPREAD: f64 = 15.0;
pub const MIN_FIT_POINTS: usize = 4;
pub const WINDOW_SHARES: [f64; 3] = [0.1, 0.5, 0.9];
pub const WINDOW_STEPS: [u64; 3] = [600, 1200, 1800];
pub const SPEED_EDGES: [f64; 4] = [-1.0 / 60.0, -0.3 / 60.0, 0.3 / 60.0, 1.0 / 60.0];
pub const MIN_OUTCOMES: usize = 20;
pub const FALLING_SPEEDS: usize = 2;
pub const MIN_AHEAD: usize = 5;
pub const SENSOR_MIN: f64 = 40.0;
pub const SENSOR_MAX: f64 = 400.0;
pub const FIT_LOOKBACK: usize = 12;
pub const RIDGE_LAGS: usize = 24;
pub const RIDGE_ALPHA: f64 = 1.0;
pub const MIN_RIDGE_MOMENTS: usize = 288;
pub const NUDGE_AFTER_MEAL: u64 = 7200;
pub const FIRST_DAY_SECONDS: u32 = 86_400;
pub const MIN_STRETCH_SECONDS: u64 = 60;
pub const COMPRESSION_SPEED: f64 = 2.0;
pub const ERROR_COMPRESSION_SPEED: f64 = 1.0;
pub const COMPRESSION_DROP: f64 = 25.0;
pub const ERROR_COMPRESSION_DROP: f64 = 18.0;
pub const COMPRESSION_LEAD: u64 = 900;
pub const COMPRESSION_FALL: u64 = 1800;
pub const COMPRESSION_BACK: f64 = 0.5;
pub const COMPRESSION_HOLD: u64 = 600;
pub const COMPRESSION_RECOVERY: u64 = 7200;
pub const NIGHT_FROM: u8 = 22;
pub const NIGHT_UNTIL: u8 = 7;
pub const EXPLAINED_BEFORE: u64 = 7200;
pub const EXPLAINED_AFTER: u64 = 3600;
pub const OLS_WINDOW_SECONDS: u64 = 900;
pub const OLS_MAX_CLAMP: f64 = 5.0;
pub const NOT_MEALS: &[&str] = &["walk", "nursing", "shower", "bath", "sauna", "train"];

const SECONDS_PER_MINUTE: f64 = 60.0;
const HALF_READING: u64 = READING_SECONDS / 2;
const SD_EPSILON: f64 = 1e-6;
const SPEED_BINS: usize = SPEED_EDGES.len() + 1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub time: u64,
    pub glucose: f64,
    pub trend: Option<f64>,
    pub local_hour: u8,
    pub excluded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stretch {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompressionLow {
    pub start: u64,
    pub end: u64,
    pub top: f64,
    pub low: f64,
    pub bottom: u64,
}

impl CompressionLow {
    pub fn stretch_end(&self) -> u64 {
        self.end.max(self.start + MIN_STRETCH_SECONDS)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoonFit {
    pub newest_time: u64,
    pub newest_glucose: f64,
    pub slope: f64,
}

impl SoonFit {
    pub fn at(&self, time: u64) -> f64 {
        self.newest_glucose + self.slope * (time as f64 - self.newest_time as f64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoonProblem {
    NoReadings,
    Stale,
    TooFewPoints,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepRange {
    pub time: u64,
    pub low: f64,
    pub middle: f64,
    pub high: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ForecastWindow {
    pub is_ridge: bool,
    pub steps: [StepRange; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    pub is_down: bool,
    pub low: f64,
    pub middle: f64,
    pub high: f64,
    pub time: u64,
}

pub fn is_meal_note(name: &str) -> bool {
    !NOT_MEALS.iter().any(|word| name.contains(word))
}

/// trailing ordinary least squares slope in mg/dL per minute, rounded to 0.1
/// and clamped to +/-5.0. expects points sorted by time with the target last.
pub fn ols_trend(points: &[(u64, f64)], window_secs: u64) -> Option<f32> {
    let &(last_t, _) = points.last()?;
    let cutoff = last_t.saturating_sub(window_secs);
    let start = points.partition_point(|&(t, _)| t < cutoff);
    let window = &points[start..];
    if window.len() < 2 {
        return None;
    }
    let first_t = window[0].0;
    if last_t <= first_t {
        return None;
    }
    let n = window.len() as f64;
    let mean_x = window
        .iter()
        .map(|&(t, _)| (t - first_t) as f64 / SECONDS_PER_MINUTE)
        .sum::<f64>()
        / n;
    let mean_y = window.iter().map(|&(_, g)| g).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(t, g) in window {
        let dx = (t - first_t) as f64 / SECONDS_PER_MINUTE - mean_x;
        num += dx * (g - mean_y);
        den += dx * dx;
    }
    if den <= 0.0 {
        return None;
    }
    let clamped = (num / den).clamp(-OLS_MAX_CLAMP, OLS_MAX_CLAMP);
    let rounded = (clamped * 10.0).round() / 10.0;
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    Some(clean as f32)
}

fn lower_bound(points: &[Point], time: u64) -> usize {
    points.partition_point(|p| p.time < time)
}

fn between(points: &[Point], start: u64, end: u64) -> &[Point] {
    if start >= end {
        return &[];
    }
    let from = lower_bound(points, start);
    let to = lower_bound(points, end);
    &points[from..to.max(from)]
}

fn lowest_of(points: &[Point]) -> Option<&Point> {
    points
        .iter()
        .reduce(|a, b| if b.glucose < a.glucose { b } else { a })
}

fn speed_into(points: &[Point], index: usize) -> Option<f64> {
    if index == 0 {
        return None;
    }
    let before = &points[index - 1];
    let gap = points[index].time.saturating_sub(before.time);
    (gap > 0 && gap <= STALE_SECONDS)
        .then(|| (points[index].glucose - before.glucose) * SECONDS_PER_MINUTE / gap as f64)
}

fn bounce_from(points: &[Point], index: usize, errors: &[u64]) -> Option<CompressionLow> {
    let speed = speed_into(points, index).unwrap_or(0.0);
    if speed > -ERROR_COMPRESSION_SPEED {
        return None;
    }
    let before = points[index - 1];
    let first = points[index];
    let lead = between(
        points,
        before.time.saturating_sub(COMPRESSION_LEAD),
        before.time + 1,
    );
    let top = lead
        .iter()
        .map(|p| p.glucose)
        .fold(f64::NEG_INFINITY, f64::max);
    let fall_slice = between(points, first.time, before.time + COMPRESSION_FALL + 1);
    let bottom = *lowest_of(fall_slice)?;
    let rebound = if speed > -COMPRESSION_SPEED {
        first.glucose
    } else {
        before.glucose
    };
    if between(points, first.time + 1, bottom.time)
        .iter()
        .any(|p| p.glucose >= rebound)
    {
        return None;
    }
    let initial_drop = top - bottom.glucose;
    let level = bottom.glucose + initial_drop.max(0.0) * COMPRESSION_BACK;
    let back_at = |k: usize| -> bool {
        let p = points[k];
        let prev = (k > 0).then(|| points[k - 1]);
        let hold = between(points, p.time, p.time + COMPRESSION_HOLD + 1);
        let across_error = prev.is_some_and(|pr| errors.iter().any(|&t| t > pr.time && t < p.time));
        let fast = if across_error {
            p.glucose > prev.unwrap().glucose
        } else {
            speed_into(points, k).unwrap_or(COMPRESSION_SPEED) >= COMPRESSION_SPEED
        };
        fast && hold.len() > 1 && hold.iter().all(|q| q.glucose >= level)
    };
    let from = lower_bound(points, bottom.time + 1);
    let to = lower_bound(points, bottom.time + COMPRESSION_RECOVERY + 1);
    let back = (from..to).find(|&k| back_at(k)).map(|k| points[k])?;
    let flagged = errors.iter().any(|&t| t >= before.time && t <= back.time);
    let drop = if flagged {
        top.max(back.glucose) - bottom.glucose
    } else {
        initial_drop
    };
    let min_drop = if flagged {
        ERROR_COMPRESSION_DROP
    } else {
        COMPRESSION_DROP
    };
    if drop < min_drop || (speed > -COMPRESSION_SPEED && !flagged) {
        return None;
    }
    let fell = between(points, first.time, back.time);
    let low = *lowest_of(fell)?;
    let end = fell.last()?.time;
    Some(CompressionLow {
        start: first.time,
        end,
        top: top.max(back.glucose),
        low: low.glucose,
        bottom: low.time,
    })
}

/// fast night drops that recovered on their own without an explanatory meal
/// note around them, newest first.
pub fn compression_lows(
    points: &[Point],
    errors: &[u64],
    stretches: &[Stretch],
    meal_times: &[u64],
    dismissed: &[u64],
) -> Vec<CompressionLow> {
    let mut found = Vec::new();
    let mut i = 1;
    while i < points.len() {
        let hour = points[i].local_hour;
        if (NIGHT_UNTIL..NIGHT_FROM).contains(&hour) || points[i].excluded {
            i += 1;
            continue;
        }
        let Some(dip) = bounce_from(points, i, errors) else {
            i += 1;
            continue;
        };
        if stretches
            .iter()
            .any(|s| s.start <= dip.end && s.end >= dip.start)
        {
            i += 1;
            continue;
        }
        i = lower_bound(points, dip.end);
        let explained = meal_times.iter().any(|&t| {
            t >= dip.bottom.saturating_sub(EXPLAINED_BEFORE) && t <= dip.bottom + EXPLAINED_AFTER
        });
        let already = between(points, dip.start, dip.end + 1)
            .iter()
            .all(|p| p.excluded);
        if !explained && !already && !dismissed.contains(&dip.start) {
            found.push(dip);
        }
        i += 1;
    }
    found.reverse();
    found
}

/// 30 minute linear slope anchored at the newest reading, when fresh and dense.
pub fn soon_fit(points: &[Point], now: u64) -> Result<SoonFit, SoonProblem> {
    let Some(newest) = points.last() else {
        return Err(SoonProblem::NoReadings);
    };
    if now.saturating_sub(newest.time) > FRESH_SECONDS {
        return Err(SoonProblem::Stale);
    }
    let recent = between(
        points,
        newest.time.saturating_sub(FIT_SECONDS),
        newest.time + 1,
    );
    if recent.len() < MIN_FIT_POINTS {
        return Err(SoonProblem::TooFewPoints);
    }
    let n = recent.len() as f64;
    let base_t = recent[0].time as f64;
    let mean_t = recent.iter().map(|p| p.time as f64 - base_t).sum::<f64>() / n;
    let mean_g = recent.iter().map(|p| p.glucose).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for p in recent {
        let dt = p.time as f64 - base_t - mean_t;
        num += dt * (p.glucose - mean_g);
        den += dt * dt;
    }
    let slope = if den > 0.0 { num / den } else { 0.0 };
    Ok(SoonFit {
        newest_time: newest.time,
        newest_glucose: newest.glucose,
        slope,
    })
}

fn quantile(values: &[f64], share: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let at = ((share * sorted.len() as f64).floor() as usize).min(sorted.len() - 1);
    sorted[at]
}

fn spread_of(values: &[f64]) -> Option<[f64; 3]> {
    (values.len() >= MIN_OUTCOMES).then(|| {
        [
            quantile(values, WINDOW_SHARES[0]),
            quantile(values, WINDOW_SHARES[1]),
            quantile(values, WINDOW_SHARES[2]),
        ]
    })
}

fn speed_of(slope: f64) -> usize {
    SPEED_EDGES.iter().filter(|&&edge| slope >= edge).count()
}

fn in_sensor_range(value: f64) -> f64 {
    value.clamp(SENSOR_MIN, SENSOR_MAX)
}

fn point_near(points: &[Point], time: u64) -> Option<Point> {
    let at = lower_bound(points, time.saturating_sub(HALF_READING));
    let found = *points.get(at)?;
    (found.time.abs_diff(time) <= HALF_READING).then_some(found)
}

fn ridge_features(points: &[Point], point: Point) -> Option<[f64; RIDGE_LAGS]> {
    let mut row = [0.0; RIDGE_LAGS];
    row[0] = point.glucose;
    for (k, slot) in row.iter_mut().enumerate().skip(1) {
        let earlier = point_near(points, point.time.checked_sub(k as u64 * READING_SECONDS)?)?;
        *slot = earlier.glucose - point.glucose;
    }
    Some(row)
}

fn solve(matrix: &[Vec<f64>], vector: &[f64]) -> Vec<f64> {
    let n = matrix.len();
    let mut a: Vec<Vec<f64>> = matrix
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut r = Vec::with_capacity(n + 1);
            r.extend_from_slice(row);
            r.push(vector[i]);
            r
        })
        .collect();
    for c in 0..n {
        let mut pivot = c;
        for r in (c + 1)..n {
            if a[r][c].abs() > a[pivot][c].abs() {
                pivot = r;
            }
        }
        a.swap(c, pivot);
        for r in (c + 1)..n {
            let factor = a[r][c] / a[c][c];
            let pivot_row = a[c][c..=n].to_vec();
            for (dst, &src) in a[r][c..=n].iter_mut().zip(&pivot_row) {
                *dst -= factor * src;
            }
        }
    }
    let mut x = vec![0.0; n];
    for r in (0..n).rev() {
        let mut sum = a[r][n];
        for k in (r + 1)..n {
            sum -= a[r][k] * x[k];
        }
        x[r] = sum / a[r][r];
    }
    x
}

fn fit_ridge(
    rows: &[[f64; RIDGE_LAGS]],
    targets: &[[f64; 3]],
    query: &[f64; RIDGE_LAGS],
) -> ([f64; 3], [[f64; 3]; 3]) {
    let n = rows.len() as f64;
    let width = RIDGE_LAGS + 1;
    let mut mean = [0.0; RIDGE_LAGS];
    for row in rows {
        for j in 0..RIDGE_LAGS {
            mean[j] += row[j];
        }
    }
    for m in &mut mean {
        *m /= n;
    }
    let mut sd = [0.0; RIDGE_LAGS];
    for row in rows {
        for j in 0..RIDGE_LAGS {
            let d = row[j] - mean[j];
            sd[j] += d * d;
        }
    }
    for s in &mut sd {
        *s = (*s / n).sqrt() + SD_EPSILON;
    }
    let scale = |row: &[f64; RIDGE_LAGS]| -> [f64; RIDGE_LAGS + 1] {
        let mut z = [1.0; RIDGE_LAGS + 1];
        for j in 0..RIDGE_LAGS {
            z[j + 1] = (row[j] - mean[j]) / sd[j];
        }
        z
    };
    let mut gram = vec![vec![0.0; width]; width];
    let mut sums = vec![vec![0.0; width]; 3];
    for (row, target) in rows.iter().zip(targets) {
        let z = scale(row);
        for a in 0..width {
            for b in 0..width {
                gram[a][b] += z[a] * z[b];
            }
            for k in 0..3 {
                sums[k][a] += z[a] * target[k];
            }
        }
    }
    for (a, row) in gram.iter_mut().enumerate().skip(1) {
        row[a] += RIDGE_ALPHA;
    }
    let weights: Vec<Vec<f64>> = sums.iter().map(|sum| solve(&gram, sum)).collect();
    let predict = |row: &[f64; RIDGE_LAGS]| -> [f64; 3] {
        let z = scale(row);
        let mut out = [0.0; 3];
        for k in 0..3 {
            out[k] = weights[k].iter().zip(&z).map(|(c, x)| c * x).sum();
        }
        out
    };
    let mut misses = [
        Vec::with_capacity(rows.len()),
        Vec::with_capacity(rows.len()),
        Vec::with_capacity(rows.len()),
    ];
    for (row, target) in rows.iter().zip(targets) {
        let guess = predict(row);
        for k in 0..3 {
            misses[k].push(target[k] - guess[k]);
        }
    }
    let mut spreads = [[0.0; 3]; 3];
    for k in 0..3 {
        for s in 0..3 {
            spreads[k][s] = quantile(&misses[k], WINDOW_SHARES[s]);
        }
    }
    (predict(query), spreads)
}

fn line_step_spreads(points: &[Point], speed: usize) -> [Option<[f64; 3]>; 3] {
    let mut buckets: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for i in MIN_FIT_POINTS..points.len() {
        let now = points[i];
        let from = i.saturating_sub(FIT_LOOKBACK);
        let Ok(fit) = soon_fit(&points[from..=i], now.time) else {
            continue;
        };
        if speed_of(fit.slope) != speed {
            continue;
        }
        for (k, &step) in WINDOW_STEPS.iter().enumerate() {
            if let Some(later) = point_near(points, now.time + step) {
                buckets[k].push(later.glucose - fit.at(later.time));
            }
        }
    }
    [
        spread_of(&buckets[0]),
        spread_of(&buckets[1]),
        spread_of(&buckets[2]),
    ]
}

/// 30 minute likely window: direct ridge AR when enough 2 hour history exists,
/// otherwise the 30 minute line adjusted by past outcomes at this speed.
pub fn forecast_window(points: &[Point], fit: &SoonFit) -> ForecastWindow {
    let newest = Point {
        time: fit.newest_time,
        glucose: fit.newest_glucose,
        trend: None,
        local_hour: 0,
        excluded: false,
    };
    if let Some(query) = ridge_features(points, newest) {
        let mut rows = Vec::new();
        let mut targets = Vec::new();
        for &point in points {
            let l0 = point_near(points, point.time + WINDOW_STEPS[0]);
            let l1 = point_near(points, point.time + WINDOW_STEPS[1]);
            let l2 = point_near(points, point.time + WINDOW_STEPS[2]);
            let (Some(p0), Some(p1), Some(p2)) = (l0, l1, l2) else {
                continue;
            };
            let Some(row) = ridge_features(points, point) else {
                continue;
            };
            rows.push(row);
            targets.push([
                p0.glucose - point.glucose,
                p1.glucose - point.glucose,
                p2.glucose - point.glucose,
            ]);
        }
        if rows.len() >= MIN_RIDGE_MOMENTS {
            let (ahead, spreads) = fit_ridge(&rows, &targets, &query);
            let steps = std::array::from_fn(|k| {
                let base = fit.newest_glucose + ahead[k];
                StepRange {
                    time: fit.newest_time + WINDOW_STEPS[k],
                    low: in_sensor_range(base + spreads[k][0]),
                    middle: in_sensor_range(base + spreads[k][1]),
                    high: in_sensor_range(base + spreads[k][2]),
                }
            });
            return ForecastWindow {
                is_ridge: true,
                steps,
            };
        }
    }
    let spreads = line_step_spreads(points, speed_of(fit.slope));
    let steps = std::array::from_fn(|k| {
        let step = WINDOW_STEPS[k];
        let guess = SOON_SPREAD * step as f64 / SOON_SECONDS as f64;
        let [lo, mid, hi] = spreads[k].unwrap_or([-guess, 0.0, guess]);
        let base = fit.at(fit.newest_time + step);
        StepRange {
            time: fit.newest_time + step,
            low: in_sensor_range(base + lo),
            middle: in_sensor_range(base + mid),
            high: in_sensor_range(base + hi),
        }
    });
    ForecastWindow {
        is_ridge: false,
        steps,
    }
}

fn has_meal_before(meal_times: &[u64], time: u64) -> bool {
    meal_times
        .iter()
        .any(|&t| t <= time && time - t <= NUDGE_AFTER_MEAL)
}

#[derive(Default)]
struct TurnBucket {
    up: Vec<f64>,
    up_at: Vec<f64>,
    down: Vec<f64>,
    down_at: Vec<f64>,
}

/// likely extreme (peak when rising/flat, trough when falling) within 30 min,
/// split by meal context when enough matching moments exist.
pub fn forecast_turn(
    points: &[Point],
    fit: &SoonFit,
    meal_times: &[u64],
    newest_trend: Option<f64>,
) -> Option<Turn> {
    let rate = newest_trend.unwrap_or(fit.slope * SECONDS_PER_MINUTE);
    let speed = speed_of(rate / SECONDS_PER_MINUTE);
    let is_down = speed < FALLING_SPEEDS;
    let meal_ctx = has_meal_before(meal_times, fit.newest_time);

    let mut any: [TurnBucket; SPEED_BINS] = std::array::from_fn(|_| TurnBucket::default());
    let mut matched: [TurnBucket; SPEED_BINS] = std::array::from_fn(|_| TurnBucket::default());
    for i in MIN_FIT_POINTS..points.len() {
        let now = points[i];
        let from = i.saturating_sub(FIT_LOOKBACK);
        let Ok(past_fit) = soon_fit(&points[from..=i], now.time) else {
            continue;
        };
        let ahead = between(points, now.time + 1, now.time + SOON_SECONDS + HALF_READING);
        if ahead.len() < MIN_AHEAD {
            continue;
        }
        let top = ahead
            .iter()
            .reduce(|a, b| if b.glucose > a.glucose { b } else { a })?;
        let bottom = ahead
            .iter()
            .reduce(|a, b| if b.glucose < a.glucose { b } else { a })?;
        let past_rate = now.trend.unwrap_or(past_fit.slope * SECONDS_PER_MINUTE);
        let past_speed = speed_of(past_rate / SECONDS_PER_MINUTE);
        let past_meal = has_meal_before(meal_times, now.time);
        let record = |bucket: &mut TurnBucket| {
            bucket.up.push(top.glucose - now.glucose);
            bucket.up_at.push((top.time - now.time) as f64);
            bucket.down.push(bottom.glucose - now.glucose);
            bucket.down_at.push((bottom.time - now.time) as f64);
        };
        record(&mut any[past_speed]);
        if past_meal == meal_ctx {
            record(&mut matched[past_speed]);
        }
    }
    let pick = |b: &TurnBucket| -> Option<([f64; 3], f64)> {
        if is_down {
            Some((spread_of(&b.down)?, quantile(&b.down_at, 0.5)))
        } else {
            Some((spread_of(&b.up)?, quantile(&b.up_at, 0.5)))
        }
    };
    let (spread, offset_at) = pick(&matched[speed]).or_else(|| pick(&any[speed]))?;
    Some(Turn {
        is_down,
        low: in_sensor_range(fit.newest_glucose + spread[0]),
        middle: in_sensor_range(fit.newest_glucose + spread[1]),
        high: in_sensor_range(fit.newest_glucose + spread[2]),
        time: fit.newest_time + offset_at.round() as u64,
    })
}

/// glycemia risk index (Klonoff 2022) on a slice of glucose values in mg/dL.
pub fn gri(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let n = values.len() as f64;
    let share = |pred: fn(&f64) -> bool| -> f64 {
        values.iter().filter(|g| pred(g)).count() as f64 / n * 100.0
    };
    let raw = 3.0 * share(|&g| g < 54.0)
        + 2.4 * share(|&g| (54.0..70.0).contains(&g))
        + 1.6 * share(|&g| g > 250.0)
        + 0.8 * share(|&g| g > 180.0 && g <= 250.0);
    raw.min(100.0)
}
