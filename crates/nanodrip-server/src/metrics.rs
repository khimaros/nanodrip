//! compression-low auto-tagging, VictoriaMetrics push/resync, and VictoriaLogs export.

use std::io;

use nanodrip_analytics::{compression_lows, is_meal_note, Point, Stretch, FIRST_DAY_SECONDS};
use nanodrip_app::{hex_id, Entry, Kind, MqttCursor, PersonId, SensorId, Shared, Tag};

use crate::{http_client, tz};

const VM_CHUNK_LINES: usize = 5000;
const OK_STATE: u8 = 6;
const NEEDS_CAL_STATE: u8 = 7;
const SENSOR_ERROR: u8 = 18;
const COMPRESSION_TAG_NAME: &str = "compression";

pub fn is_usable_state(state: u8) -> bool {
    matches!(state, OK_STATE | NEEDS_CAL_STATE)
}

pub fn is_clean_reading(entry: &Entry, stretches: &[Stretch]) -> bool {
    let (Some(time), Some(_)) = (entry.time, entry.glucose) else {
        return false;
    };
    is_usable_state(entry.state)
        && entry.clock >= FIRST_DAY_SECONDS
        && !stretches.iter().any(|s| time >= s.start && time <= s.end)
}

pub fn person_sensors(shared: &Shared, person: PersonId) -> Vec<SensorId> {
    let store = shared.store.lock().unwrap();
    let settings = shared.settings.lock().unwrap();
    store
        .sensors()
        .into_iter()
        .filter(|s| settings.people.owner(&s.id) == person)
        .map(|s| s.id)
        .collect()
}

pub fn unreliable_stretches(shared: &Shared, person: PersonId) -> Vec<Stretch> {
    shared
        .tags
        .lock()
        .unwrap()
        .all()
        .iter()
        .filter(|t| t.person == person && t.kind == Kind::Unreliable)
        .map(|t| Stretch {
            start: u64::from(t.time),
            end: u64::from(t.end.unwrap_or(t.time)),
        })
        .collect()
}

pub fn unreliable_snapshot(shared: &Shared, person: PersonId) -> Vec<(u32, Option<u32>)> {
    shared
        .tags
        .lock()
        .unwrap()
        .all()
        .iter()
        .filter(|t| t.person == person && t.kind == Kind::Unreliable)
        .map(|t| (t.time, t.end))
        .collect()
}

/// detects nighttime compression lows for `person` and persists new ones as
/// `unreliable` tags. returns whether at least one new tag was saved.
pub fn detect_and_tag_compression_lows(
    shared: &Shared,
    person: PersonId,
    dismissed: &[u64],
) -> io::Result<bool> {
    let owned = person_sensors(shared, person);
    let entries = shared.store.lock().unwrap().person_entries(&owned);
    if entries.len() < 2 {
        return Ok(false);
    }
    let (stretches, meal_times): (Vec<Stretch>, Vec<u64>) = {
        let tags = shared.tags.lock().unwrap();
        let stretches = tags
            .all()
            .iter()
            .filter(|t| t.person == person && t.kind == Kind::Unreliable)
            .map(|t| Stretch {
                start: u64::from(t.time),
                end: u64::from(t.end.unwrap_or(t.time)),
            })
            .collect();
        let meals = tags
            .all()
            .iter()
            .filter(|t| t.person == person && t.kind == Kind::Note && is_meal_note(&t.name))
            .map(|t| u64::from(t.time))
            .collect();
        (stretches, meals)
    };
    let errors: Vec<u64> = entries
        .iter()
        .filter(|e| e.state == SENSOR_ERROR)
        .filter_map(|e| e.time)
        .collect();
    let points: Vec<Point> = entries
        .iter()
        .filter_map(|e| {
            let (time, glucose) = (e.time?, e.glucose?);
            let excluded = e.clock < FIRST_DAY_SECONDS
                || stretches.iter().any(|s| time >= s.start && time <= s.end);
            Some(Point {
                time,
                glucose: f64::from(glucose),
                trend: e.trend.map(f64::from),
                local_hour: tz::local_hour(time),
                excluded,
            })
        })
        .collect();
    let found = compression_lows(&points, &errors, &stretches, &meal_times, dismissed);
    if found.is_empty() {
        return Ok(false);
    }
    let mut tags = shared.tags.lock().unwrap();
    let before = tags.revision();
    for low in found {
        let tag = Tag {
            time: low.start as u32,
            end: Some(low.stretch_end() as u32),
            kind: Kind::Unreliable,
            value: None,
            name: COMPRESSION_TAG_NAME.to_string(),
            person,
        };
        tags.add(tag)?;
    }
    Ok(tags.revision() != before)
}

fn escape_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

fn escape_json(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn format_prom_lines(
    person_name: &str,
    site: &str,
    entries: &[Entry],
    stretches: &[Stretch],
) -> Vec<String> {
    let p = escape_label(person_name);
    let s = escape_label(site);
    let mut lines = Vec::new();
    for entry in entries {
        if !is_clean_reading(entry, stretches) {
            continue;
        }
        let time_ms = entry.time.unwrap() * 1000;
        let glucose = entry.glucose.unwrap();
        lines.push(format!(
            r#"nanodrip_person_glucose{{person="{p}",site="{s}"}} {glucose} {time_ms}"#
        ));
        if let Some(trend) = entry.trend {
            lines.push(format!(
                r#"nanodrip_person_trend{{person="{p}",site="{s}"}} {trend:.1} {time_ms}"#
            ));
        }
    }
    lines
}

pub fn push_vm_lines(import_url: &str, lines: &[String]) -> io::Result<()> {
    for chunk in lines.chunks(VM_CHUNK_LINES) {
        let mut body = chunk.join("\n");
        body.push('\n');
        http_client::post(import_url, "text/plain", body.as_bytes())?;
    }
    Ok(())
}

pub fn delete_vm_person(delete_url: &str, person_name: &str, site: &str) -> io::Result<()> {
    let p = escape_label(person_name);
    let s = escape_label(site);
    let matcher =
        format!(r#"{{__name__=~"nanodrip_person_(glucose|trend)",person="{p}",site="{s}"}}"#);
    let body = format!("match[]={}", url_encode(&matcher));
    http_client::post(
        delete_url,
        "application/x-www-form-urlencoded",
        body.as_bytes(),
    )
}

pub struct VmTarget<'a> {
    pub site: &'a str,
    pub import_url: &'a str,
    pub delete_url: &'a str,
}

pub fn resync_vm_person(
    shared: &Shared,
    person: PersonId,
    vm: &VmTarget<'_>,
    vm_cursor: &mut MqttCursor,
) -> io::Result<()> {
    let person_name = shared
        .settings
        .lock()
        .unwrap()
        .people
        .person(person)
        .map(|p| p.name.clone())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown person"))?;
    let owned = person_sensors(shared, person);
    let entries = shared.store.lock().unwrap().person_entries(&owned);
    let stretches = unreliable_stretches(shared, person);
    let lines = format_prom_lines(&person_name, vm.site, &entries, &stretches);
    delete_vm_person(vm.delete_url, &person_name, vm.site)?;
    if !lines.is_empty() {
        push_vm_lines(vm.import_url, &lines)?;
    }
    let store = shared.store.lock().unwrap();
    for id in owned {
        if let Some(clock) = store.latest_clock(&id) {
            vm_cursor.advance(id, clock);
        }
    }
    Ok(())
}

pub fn push_vl_entries(
    vl_url: &str,
    device: &str,
    site: &str,
    shared: &Shared,
    entries: &[Entry],
) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let settings = shared.settings.lock().unwrap();
    let mut body = String::new();
    for entry in entries {
        let Some(time) = entry.time else {
            continue;
        };
        let owner = settings.people.owner(&entry.sensor);
        let person = settings
            .people
            .person(owner)
            .map_or("", |p| p.name.as_str());
        let glucose = entry
            .glucose
            .map_or_else(|| "null".to_string(), |g| g.to_string());
        let trend = entry
            .trend
            .map_or_else(|| "null".to_string(), |t| format!("{t:.1}"));
        body.push_str(&format!(
            r#"{{"_time":{},"_msg":"glucose reading","app":"nanodrip","device":{},"site":{},"person":{},"sensor":"{}","glucose":{glucose},"trend":{trend},"state":{}}}"#,
            time * 1000,
            escape_json(device),
            escape_json(site),
            escape_json(person),
            hex_id(&entry.sensor),
            entry.state,
        ));
        body.push('\n');
    }
    drop(settings);
    if !body.is_empty() {
        http_client::post(vl_url, "application/stream+json", body.as_bytes())?;
    }
    Ok(())
}
