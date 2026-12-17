//! dst-accurate local timezone lookup via posix tzset/localtime_r.

use std::env;
use std::mem::MaybeUninit;

extern "C" {
    fn tzset();
}

/// applies an explicit IANA timezone (e.g. `America/Los_Angeles`) before any
/// worker threads spawn, then initializes libc's timezone tables.
pub fn init(tz: Option<&str>) {
    if let Some(value) = tz.filter(|s| !s.is_empty()) {
        // called once on the main thread before spawning workers
        unsafe { env::set_var("TZ", value) };
    }
    unsafe { tzset() };
}

/// local wall-clock hour (0..=23) for `unix_secs` in the active timezone.
pub fn local_hour(unix_secs: u64) -> u8 {
    let time = unix_secs as libc::time_t;
    let mut tm = MaybeUninit::<libc::tm>::zeroed();
    let ptr = unsafe { libc::localtime_r(&time, tm.as_mut_ptr()) };
    if ptr.is_null() {
        return ((unix_secs / 3600) % 24) as u8;
    }
    let tm = unsafe { tm.assume_init() };
    tm.tm_hour.clamp(0, 23) as u8
}
