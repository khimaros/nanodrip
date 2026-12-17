//! thin wasm c-abi wrapper around `nanodrip-analytics` with zero external
//! dependencies. inputs and outputs pass through flat f64 arrays in linear
//! memory so the browser page needs no json parser inside wasm.

#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;

use nanodrip_analytics::{
    compression_lows, forecast_turn, forecast_window, gri, soon_fit, Point, SoonFit, SoonProblem,
    Stretch,
};

thread_local! {
    static OUTPUT: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
}

fn write_output(values: Vec<f64>) -> usize {
    let len = values.len();
    OUTPUT.with(|cell| *cell.borrow_mut() = values);
    len
}

/// allocates `len` f64 slots in wasm linear memory for the caller to fill.
#[no_mangle]
pub extern "C" fn alloc_f64(len: usize) -> *mut f64 {
    let mut buf = Vec::<f64>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// frees a buffer previously allocated by `alloc_f64`.
///
/// # safety
/// `ptr` and `len` must match an earlier `alloc_f64` call and not be reused.
#[no_mangle]
pub unsafe extern "C" fn free_f64(ptr: *mut f64, len: usize) {
    if !ptr.is_null() {
        drop(unsafe { Vec::from_raw_parts(ptr, 0, len) });
    }
}

#[no_mangle]
pub extern "C" fn out_ptr() -> *const f64 {
    OUTPUT.with(|cell| cell.borrow().as_ptr())
}

#[no_mangle]
pub extern "C" fn out_len() -> usize {
    OUTPUT.with(|cell| cell.borrow().len())
}

unsafe fn slice_f64<'a>(ptr: *const f64, len: usize) -> &'a [f64] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

/// decodes 5-field point records: `[time, glucose, trend_or_nan, local_hour, excluded_0_or_1]`.
fn decode_points(raw: &[f64]) -> Vec<Point> {
    raw.as_chunks::<5>()
        .0
        .iter()
        .map(|c| Point {
            time: c[0] as u64,
            glucose: c[1],
            trend: (!c[2].is_nan()).then_some(c[2]),
            local_hour: c[3] as u8,
            excluded: c[4] != 0.0,
        })
        .collect()
}

/// detects compression lows and writes 5 f64 values per low:
/// `[start, end, top, low, bottom]`. returns the number of lows found.
///
/// # safety
/// each pointer/length pair must point to valid f64 memory allocated in wasm.
#[no_mangle]
pub unsafe extern "C" fn wasm_compression_lows(
    pts_ptr: *const f64,
    pts_len: usize,
    err_ptr: *const f64,
    err_len: usize,
    str_ptr: *const f64,
    str_len: usize,
    meal_ptr: *const f64,
    meal_len: usize,
    dis_ptr: *const f64,
    dis_len: usize,
) -> usize {
    let points = decode_points(unsafe { slice_f64(pts_ptr, pts_len) });
    let errors: Vec<u64> = unsafe { slice_f64(err_ptr, err_len) }
        .iter()
        .map(|&v| v as u64)
        .collect();
    let stretches: Vec<Stretch> = unsafe { slice_f64(str_ptr, str_len) }
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| Stretch {
            start: c[0] as u64,
            end: c[1] as u64,
        })
        .collect();
    let meals: Vec<u64> = unsafe { slice_f64(meal_ptr, meal_len) }
        .iter()
        .map(|&v| v as u64)
        .collect();
    let dismissed: Vec<u64> = unsafe { slice_f64(dis_ptr, dis_len) }
        .iter()
        .map(|&v| v as u64)
        .collect();
    let lows = compression_lows(&points, &errors, &stretches, &meals, &dismissed);
    let mut out = Vec::with_capacity(lows.len() * 5);
    for low in &lows {
        out.extend_from_slice(&[
            low.start as f64,
            low.end as f64,
            low.top,
            low.low,
            low.bottom as f64,
        ]);
    }
    write_output(out);
    lows.len()
}

/// computes the 30 minute linear fit. returns 0 on success (output `[time, glucose, slope]`),
/// 1 if no readings, 2 if stale, 3 if too few points.
///
/// # safety
/// `pts_ptr` must point to `pts_len` valid f64 values.
#[no_mangle]
pub unsafe extern "C" fn wasm_soon_fit(pts_ptr: *const f64, pts_len: usize, now: f64) -> i32 {
    let points = decode_points(unsafe { slice_f64(pts_ptr, pts_len) });
    match soon_fit(&points, now.max(0.0) as u64) {
        Ok(fit) => {
            write_output(vec![fit.newest_time as f64, fit.newest_glucose, fit.slope]);
            0
        }
        Err(SoonProblem::NoReadings) => 1,
        Err(SoonProblem::Stale) => 2,
        Err(SoonProblem::TooFewPoints) => 3,
    }
}

/// computes the 30 minute forecast window. returns 1 if ridge was used, 0 if line.
/// writes 12 f64 values: 3 steps of `[time, low, middle, high]`.
///
/// # safety
/// `pts_ptr` must point to `pts_len` valid f64 values.
#[no_mangle]
pub unsafe extern "C" fn wasm_forecast_window(
    pts_ptr: *const f64,
    pts_len: usize,
    newest_time: f64,
    newest_glucose: f64,
    slope: f64,
) -> i32 {
    let points = decode_points(unsafe { slice_f64(pts_ptr, pts_len) });
    let fit = SoonFit {
        newest_time: newest_time as u64,
        newest_glucose,
        slope,
    };
    let window = forecast_window(&points, &fit);
    let mut out = Vec::with_capacity(12);
    for step in window.steps {
        out.extend_from_slice(&[step.time as f64, step.low, step.middle, step.high]);
    }
    write_output(out);
    i32::from(window.is_ridge)
}

/// computes the likely 30 minute turning point. returns 1 if found (output
/// `[is_down, low, middle, high, time]`), 0 otherwise.
///
/// # safety
/// pointer/length pairs must point to valid f64 memory.
#[no_mangle]
pub unsafe extern "C" fn wasm_forecast_turn(
    pts_ptr: *const f64,
    pts_len: usize,
    newest_time: f64,
    newest_glucose: f64,
    slope: f64,
    newest_trend: f64,
    meal_ptr: *const f64,
    meal_len: usize,
) -> i32 {
    let points = decode_points(unsafe { slice_f64(pts_ptr, pts_len) });
    let meals: Vec<u64> = unsafe { slice_f64(meal_ptr, meal_len) }
        .iter()
        .map(|&v| v as u64)
        .collect();
    let fit = SoonFit {
        newest_time: newest_time as u64,
        newest_glucose,
        slope,
    };
    let trend = (!newest_trend.is_nan()).then_some(newest_trend);
    match forecast_turn(&points, &fit, &meals, trend) {
        Some(turn) => {
            write_output(vec![
                if turn.is_down { 1.0 } else { 0.0 },
                turn.low,
                turn.middle,
                turn.high,
                turn.time as f64,
            ]);
            1
        }
        None => 0,
    }
}

/// computes the glycemia risk index for a slice of glucose readings.
///
/// # safety
/// `vals_ptr` must point to `vals_len` valid f64 values.
#[no_mangle]
pub unsafe extern "C" fn wasm_gri(vals_ptr: *const f64, vals_len: usize) -> f64 {
    gri(unsafe { slice_f64(vals_ptr, vals_len) })
}
