//! tiny http server for the status page and its json api.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nanodrip_analytics::{ols_trend, OLS_WINDOW_SECONDS};

use crate::feed::{Ingested, Shared, MIN_VALID_UNIX};
use crate::nightscout::{parse_entries, sensor_id, NIGHTSCOUT_BASE, NIGHTSCOUT_NAME};
use crate::people::{sensor_from_hex, People, PersonId};
use crate::settings::Settings;
use crate::store::{hex_id, name_text, Entry, SensorId, Store};
use crate::tags::{clean_name, Kind, Tag};

const INDEX: &str = include_str!(concat!(env!("OUT_DIR"), "/index.html"));
const INDEX_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/index.html.gz"));
const INDEX_ETAG: &str = include_str!(concat!(env!("OUT_DIR"), "/index.etag"));
const READ_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// the timeouts above bound one read or write, so a client trickling bytes
/// could hold a connection forever without these.
const REQUEST_LIMIT: Duration = Duration::from_secs(5);
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(300);
/// a failing accept, as when sockets run out, returns at once and would spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(200);
const MAX_CONNECTIONS: usize = 4;
/// a slow client can hold a history download for minutes, so these never take
/// every connection and the status and page stay reachable.
const MAX_DOWNLOADS: usize = 2;
const BUSY: &str = "503 Service Unavailable";
const PAGE_ROWS: usize = 128;
const DEFAULT_SUMMARY_HOURS: u32 = 24;
const MAX_SUMMARY_HOURS: usize = 168;
const SECONDS_PER_HOUR: u32 = 3600;
/// holds the request buffers and the rendered reading history.
#[cfg(target_os = "espidf")]
const CONNECTION_STACK: usize = 8192;
#[cfg(not(target_os = "espidf"))]
const CONNECTION_STACK: usize = 256 * 1024;
/// fits hex certificate uploads and multi-hour nightscout entry batches.
#[cfg(target_os = "espidf")]
const MAX_REQUEST: usize = 65536;
#[cfg(not(target_os = "espidf"))]
const MAX_REQUEST: usize = 4 * 1024 * 1024;
/// browsers cannot add this header cross-origin without a preflight we never
/// answer, which keeps other sites from changing the pairing.
const GUARD_HEADER: &str = "x-nanodrip:";
const HEAD_END: &[u8] = b"\r\n\r\n";
const JSON: &str = "application/json";
const HTML: &str = "text/html; charset=utf-8";
const TEXT: &str = "text/plain";

enum Body {
    Text(String),
    /// the page itself, gzipped when accepted and validated by etag.
    Page {
        gzip: bool,
        not_modified: bool,
    },
    /// written as it is read: years of history do not fit in memory as json.
    Readings(usize, Option<Vec<SensorId>>),
    Tags(Option<PersonId>),
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Body,
}

fn text(status: &'static str, body: &str) -> Response {
    Response {
        status,
        content_type: TEXT,
        body: Body::Text(body.to_string()),
    }
}

fn json(body: Body) -> Response {
    Response {
        status: "200 OK",
        content_type: JSON,
        body,
    }
}

fn number_param(query: &str, name: &str) -> Option<usize> {
    text_param(query, name)?.parse().ok()
}

fn exact_param(query: &str, start: &str, end: &str) -> Option<(u64, u64)> {
    let range = number_param(query, start).zip(number_param(query, end))?;
    Some((range.0 as u64, range.1 as u64))
}

fn text_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn person_param(query: &str) -> Option<PersonId> {
    text_param(query, "person")?.parse().ok()
}

/// the sensors of one person, held at the time of asking.
fn sensors_of(shared: &Shared, person: PersonId) -> Vec<SensorId> {
    let people = shared.settings.lock().unwrap().people.clone();
    let sensors = shared.store.lock().unwrap().sensors();
    let owned = sensors.iter().filter(|s| people.owner(&s.id) == person);
    owned.map(|s| s.id).collect()
}

/// narrows history to one sensor or one person; none means everything.
fn filter_param(shared: &Shared, query: &str) -> Option<Vec<SensorId>> {
    if let Some(sensor) = text_param(query, "sensor") {
        return Some(sensor_from_hex(sensor).into_iter().collect());
    }
    person_param(query).map(|person| sensors_of(shared, person))
}

fn summary_json(shared: &Shared, query: &str) -> String {
    let hours = number_param(query, "hours").map_or(DEFAULT_SUMMARY_HOURS, |hours| {
        hours.min(MAX_SUMMARY_HOURS) as u32
    });
    let filter = filter_param(shared, query);
    let filter = filter.as_deref();
    let timed = exact_param(query, "since", "until");
    let clocks = exact_param(query, "from", "to");
    let person = person_param(query).unwrap_or_default();
    let target = shared.settings.lock().unwrap().people.target(person);
    let store = shared.store.lock().unwrap();
    let base = store.latest(filter).and_then(|e| e.time).map_or(0, |t| {
        let clock = store.latest(filter).map_or(0, |e| e.clock);
        t - u64::from(clock)
    });
    let exact = timed.or(clocks.map(|(from, to)| (from + base, to + base)));
    let range = exact.unwrap_or_else(|| store.recent_range(hours * SECONDS_PER_HOUR, filter));
    let totals = store.range_totals(range, target, filter);
    let mean = totals
        .mean()
        .map_or("null".to_string(), |mean| format!("{mean:.1}"));
    let hours = exact.map_or(hours.to_string(), |_| "null".to_string());
    format!(
        concat!(
            r#"{{"hours":{},"above_seconds":{},"below_seconds":{},"#,
            r#""in_range_seconds":{},"mean":{}}}"#
        ),
        hours, totals.above, totals.below, totals.within, mean,
    )
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// undoes form encoding; a malformed escape is kept as written.
fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escape = (bytes[at] == b'%' && at + 2 < bytes.len())
            .then(|| Some(hex_digit(bytes[at + 1])? << 4 | hex_digit(bytes[at + 2])?))
            .flatten();
        match (escape, bytes[at]) {
            (Some(byte), _) => {
                out.push(byte);
                at += 3;
            }
            (None, b'+') => {
                out.push(b' ');
                at += 1;
            }
            (None, byte) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form_value(body: &str, name: &str) -> String {
    body.split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
        .map(url_decode)
        .unwrap_or_default()
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn optional_json(entry: Option<Entry>) -> String {
    entry.map_or("null".to_string(), |e| e.to_json())
}

/// each person with their range, history and pairings. a pairing shows only
/// its sensor: codes and keys never leave.
fn people_json(store: &Store, people: &People) -> String {
    let sensors = store.sensors();
    let listed: Vec<String> = people.people.iter().enumerate().map(|(at, person)| {
        let id = at as PersonId;
        let owned: Vec<_> = sensors.iter().filter(|s| people.owner(&s.id) == id).collect();
        let count: usize = owned.iter().map(|s| s.count).sum();
        let owned: Vec<SensorId> = owned.iter().map(|s| s.id).collect();
        let pairings: Vec<String> = people.pairings.iter().enumerate()
            .filter(|(_, p)| p.person == id)
            .map(|(at, p)| {
                let sensor = p.sensor.map_or("null".to_string(), |s| format!(r#""{}""#, hex_id(&s)));
                format!(r#"{{"id":{at},"sensor":{sensor}}}"#)
            })
            .collect();
        let (low, high) = people.target(id);
        format!(
            r#"{{"id":{id},"name":{},"target_low":{low},"target_high":{high},"count":{count},"latest":{},"pairings":[{}],"nightscout":{}}}"#,
            json_string(&person.name),
            optional_json(store.latest(Some(&owned))),
            pairings.join(","),
            person.nightscout_secret.is_some(),
        )
    }).collect();
    listed.join(",")
}

/// reports pairing as flags only: the code, certificates and wifi password
/// never leave.
fn status_json(shared: &Shared) -> String {
    let store = shared.store.lock().unwrap();
    let settings = shared.settings.lock().unwrap();
    let latest = optional_json(store.latest(None));
    let sensors: Vec<String> = store
        .sensors()
        .iter()
        .filter(|sensor| sensor.count > 0)
        .map(|sensor| {
            format!(
                r#"{{"id":"{}","name":{},"count":{},"person":{}}}"#,
                hex_id(&sensor.id),
                json_string(&name_text(&sensor.name)),
                sensor.count,
                settings.people.owner(&sensor.id),
            )
        })
        .collect();
    let tag_revision = shared.tags.lock().unwrap().revision();
    let last_error = shared.last_error.lock().unwrap();
    let last_error = last_error.map_or("null".to_string(), json_string);
    let mqtt_broker = settings
        .mqtt
        .as_ref()
        .map_or("null".to_string(), |mqtt| json_string(&mqtt.address));
    let wifi_ssid = settings
        .wifi_ssid
        .as_deref()
        .map_or("null".to_string(), json_string);
    let mqtt_pending = shared.pending.load(Ordering::Relaxed)
        + if settings.mqtt.is_some() {
            shared.ingested.lock().unwrap().len() * 2
        } else {
            0
        };
    format!(
        concat!(
            r#"{{"device":{},"ble":{},"latest":{},"count":{},"capacity":{},"free_memory":{},"free_internal":{},"#,
            r#""sensors":[{}],"people":[{}],"mqtt_pending":{},"#,
            r#""paired":{},"certificates":{},"wifi_ssid":{},"last_error":{},"#,
            r#""target_low":{},"target_high":{},"mqtt_broker":{},"tag_revision":{}}}"#
        ),
        json_string(&shared.device),
        shared.ble.load(Ordering::Relaxed),
        latest,
        store.len(),
        store.capacity(),
        shared.free_memory.load(Ordering::Relaxed),
        shared.free_internal.load(Ordering::Relaxed),
        sensors.join(","),
        people_json(&store, &settings.people),
        mqtt_pending,
        settings.paired(),
        settings.has_certificates(),
        wifi_ssid,
        last_error,
        settings.people.target(0).0,
        settings.people.target(0).1,
        mqtt_broker,
        tag_revision,
    )
}

fn applied(ok: bool) -> Response {
    if ok {
        text("200 OK", "ok\n")
    } else {
        text("400 Bad Request", "invalid value\n")
    }
}

/// a flash failure is reported, as the browser still holds what was typed.
fn tag_result(result: std::io::Result<bool>) -> Response {
    match result {
        Ok(done) => applied(done),
        Err(_) => text("500 Internal Server Error", "could not save\n"),
    }
}

/// the person a change is for, the first one unless named; none if there is
/// no such person.
fn person_field(body: &str, shared: &Shared) -> Option<PersonId> {
    let text = form_value(body, "person");
    let person = if text.is_empty() {
        0
    } else {
        text.parse().ok()?
    };
    shared
        .settings
        .lock()
        .unwrap()
        .people
        .exists(person)
        .then_some(person)
}

/// none when a field is left out, and nothing at all when it does not parse.
fn optional_field<T: std::str::FromStr>(body: &str, field: &str) -> Option<Option<T>> {
    match form_value(body, field).as_str() {
        "" => Some(None),
        text => text.parse().ok().map(Some),
    }
}

/// a tag from the form's time, kind and value, and the given name and end
/// fields. an end, when there is one, must come after the time, and a tag
/// that is not a note may leave its name to its kind.
fn tag_field(body: &str, name: &str, end: &str, person: PersonId) -> Option<Tag> {
    let time: u32 = form_value(body, "time").parse().ok()?;
    let kind = match form_value(body, "kind").as_str() {
        "" => Kind::Note,
        text => Kind::named(text)?,
    };
    let name = match form_value(body, name) {
        text if text.trim().is_empty() && kind != Kind::Note => kind.name().to_string(),
        text => clean_name(&text)?,
    };
    let end: Option<u32> = optional_field(body, end)?;
    let tag = Tag {
        time,
        name,
        person,
        end,
        kind,
        value: optional_field(body, "value")?,
    };
    let ordered = end.is_none_or(|end| end > time);
    (u64::from(time) >= MIN_VALID_UNIX && ordered && tag.valid()).then_some(tag)
}

/// `old` and `old_end` turn adding into changing a tag, as one change to the log.
fn post_tag(body: &str, shared: &Shared) -> Response {
    let person = person_field(body, shared);
    let Some(tag) = person.and_then(|person| tag_field(body, "name", "end", person)) else {
        return applied(false);
    };
    let mut tags = shared.tags.lock().unwrap();
    tag_result(if form_value(body, "old").is_empty() {
        tags.add(tag).map(|_| true)
    } else {
        match tag_field(body, "old", "old_end", tag.person) {
            Some(old) => tags.change(&old, tag.name, tag.end),
            None => Ok(false),
        }
    })
}

fn post_tag_removal(body: &str, shared: &Shared) -> Response {
    let person = person_field(body, shared);
    let Some(tag) = person.and_then(|person| tag_field(body, "name", "end", person)) else {
        return applied(false);
    };
    tag_result(shared.tags.lock().unwrap().remove(&tag))
}

/// a name adds a person, and with `id` renames one.
fn post_person(body: &str, people: &mut People) -> bool {
    let name = form_value(body, "name");
    match form_value(body, "id").as_str() {
        "" => people.add(&name),
        id => id.parse().is_ok_and(|id| people.rename(id, &name)),
    }
}

fn delete_targets(
    at: Option<usize>,
    person: PersonId,
    people: &People,
    store: &Store,
) -> Vec<SensorId> {
    if let Some(at) = at {
        return people.pairings[at].sensor.into_iter().collect();
    }
    let mut ids: Vec<SensorId> = people
        .pairings
        .iter()
        .filter(|p| p.person == person)
        .filter_map(|p| p.sensor)
        .collect();
    for sensor in store.sensors() {
        if people.owner(&sensor.id) == person && !ids.contains(&sensor.id) {
            ids.push(sensor.id);
        }
    }
    ids
}

/// `pairing` forgets one sensor; without it, all of a person's go.
/// `history=delete` drops their stored readings and flash sectors too.
fn post_forget(body: &str, shared: &Shared) -> Response {
    let Some(person) = person_field(body, shared) else {
        return applied(false);
    };
    let delete = match form_value(body, "history").as_str() {
        "" | "keep" => false,
        "delete" => true,
        _ => return applied(false),
    };
    let pairing = form_value(body, "pairing");
    let at = if pairing.is_empty() {
        None
    } else if let Ok(at) = pairing.parse::<usize>() {
        Some(at)
    } else {
        return applied(false);
    };
    let mut store = shared.store.lock().unwrap();
    let mut settings = shared.settings.lock().unwrap();
    let mut history = shared.log.lock().unwrap();
    if at.is_some_and(|at| at >= settings.people.pairings.len()) {
        return applied(false);
    }
    let ids = if delete {
        delete_targets(at, person, &settings.people, &store)
    } else {
        Vec::new()
    };
    if !ids.is_empty() {
        if let Some(ring) = history.ring.as_mut() {
            if ring.erase_sensors(&ids).is_err() {
                return text("500 Internal Server Error", "could not delete\n");
            }
        }
        history.unsaved.retain(|entry| !ids.contains(&entry.sensor));
        store.remove_sensors(&ids);
        shared.history_epoch.fetch_add(1, Ordering::Relaxed);
    }
    match at {
        Some(at) => {
            settings.people.forget(at);
        }
        None => settings.people.forget_all(person),
    }
    if !ids.is_empty() {
        settings.people.drop_owners(&ids);
    }
    applied(true)
}

fn route_post(path: &str, body: &str, shared: &Shared) -> Response {
    let response = match path {
        "/api/tag" => post_tag(body, shared),
        "/api/tag/remove" => post_tag_removal(body, shared),
        "/api/forget" => post_forget(body, shared),
        _ => {
            let person = person_field(body, shared);
            let mut settings = shared.settings.lock().unwrap();
            let people = &mut settings.people;
            match (path, person) {
                ("/api/person", _) => applied(post_person(body, people)),
                ("/api/assign", Some(person)) => {
                    let sensor = sensor_from_hex(&form_value(body, "sensor"));
                    applied(sensor.is_some_and(|sensor| people.assign(sensor, person)))
                }
                ("/api/pair", Some(person)) => {
                    applied(people.pair(person, &form_value(body, "code")))
                }
                ("/api/target", Some(person)) => applied(people.set_target(
                    person,
                    &form_value(body, "low"),
                    &form_value(body, "high"),
                )),
                ("/api/nightscout", Some(person)) => {
                    applied(people.set_nightscout_secret(person, &form_value(body, "secret")))
                }
                ("/api/assign" | "/api/pair" | "/api/target" | "/api/nightscout", None) => {
                    applied(false)
                }
                _ => route_settings(path, body, &mut settings),
            }
        }
    };
    if response.status == "200 OK" {
        shared.notify_change();
    }
    response
}

fn nightscout_person(request: &Request, shared: &Shared) -> Option<PersonId> {
    let header = request.api_secret.as_deref()?;
    shared
        .settings
        .lock()
        .unwrap()
        .people
        .person_for_nightscout(header)
}

fn ingest_nightscout(body: &str, person: PersonId, shared: &Shared) -> Response {
    let Ok(mut entries) = parse_entries(body, person) else {
        return text("400 Bad Request", "invalid json\n");
    };
    if !entries.is_empty() {
        entries.sort_unstable_by_key(|entry| (entry.instant(), entry.clock));
        let id = sensor_id(person);
        let mut added = Vec::new();
        {
            let mut store = shared.store.lock().unwrap();
            let mut settings = shared.settings.lock().unwrap();
            let mut history = shared.log.lock().unwrap();
            store.identify(id, NIGHTSCOUT_NAME, NIGHTSCOUT_BASE);
            settings.people.assign(id, person);
            let owned: Vec<SensorId> = store
                .sensors()
                .into_iter()
                .filter(|s| settings.people.owner(&s.id) == person)
                .map(|s| s.id)
                .collect();
            for mut entry in entries {
                if let (Some(time), Some(glucose)) = (entry.time, entry.glucose) {
                    let mut window = store.window_points(
                        &owned,
                        time.saturating_sub(OLS_WINDOW_SECONDS),
                        time.saturating_sub(1),
                    );
                    window.push((time, f64::from(glucose)));
                    if let Some(slope) = ols_trend(&window, OLS_WINDOW_SECONDS) {
                        entry.trend = Some(slope);
                    }
                }
                let prior = store.latest_clock(&id);
                if store.insert(&entry) {
                    if history.ring.is_some() {
                        history.unsaved.push(entry.clone());
                    }
                    added.push(Ingested { entry, prior });
                }
            }
        }
        let _ = shared.save_history();
        if !added.is_empty() {
            if shared.track_recent.load(Ordering::Relaxed) {
                let mut recent = shared.recent.lock().unwrap();
                recent.extend(added.iter().map(|item| item.entry.clone()));
            }
            shared.ingested.lock().unwrap().extend(added);
            shared.notify_change();
        }
    }
    json(Body::Text("[]".to_string()))
}

fn route_nightscout(request: &Request, path: &str, shared: &Shared) -> Response {
    match (request.method.as_str(), path) {
        ("GET", "/api/v1/status" | "/api/v1/status.json") => json(Body::Text(format!(
            r#"{{"status":"ok","apiEnabled":true,"name":{}}}"#,
            json_string(&shared.device),
        ))),
        ("GET", "/api/v1/experiments/test") => {
            if nightscout_person(request, shared).is_some() {
                json(Body::Text(r#"{"status":200}"#.to_string()))
            } else {
                text("401 Unauthorized", "unauthorized\n")
            }
        }
        ("GET" | "POST", "/api/v1/treatments" | "/api/v1/treatments.json") => {
            if nightscout_person(request, shared).is_some() {
                json(Body::Text("[]".to_string()))
            } else {
                text("401 Unauthorized", "unauthorized\n")
            }
        }
        ("POST", "/api/v1/entries" | "/api/v1/entries.json") => {
            match nightscout_person(request, shared) {
                Some(person) => ingest_nightscout(&request.body, person, shared),
                None => text("401 Unauthorized", "unauthorized\n"),
            }
        }
        ("POST", "/api/v1/devicestatus" | "/api/v1/devicestatus.json") => {
            if nightscout_person(request, shared).is_some() {
                json(Body::Text("[]".to_string()))
            } else {
                text("401 Unauthorized", "unauthorized\n")
            }
        }
        ("GET", _) => text("404 Not Found", "not found\n"),
        _ => text("405 Method Not Allowed", "method not allowed\n"),
    }
}

fn route_settings(path: &str, body: &str, settings: &mut Settings) -> Response {
    match path {
        "/api/certificates" => applied(settings.set_certificates(
            &form_value(body, "p1"),
            &form_value(body, "p2"),
            &form_value(body, "p3"),
        )),
        "/api/wifi" => {
            applied(settings.set_wifi(&form_value(body, "ssid"), &form_value(body, "password")))
        }
        "/api/mqtt" => applied(settings.set_mqtt(
            &form_value(body, "address"),
            &form_value(body, "user"),
            &form_value(body, "password"),
        )),
        _ => text("405 Method Not Allowed", "method not allowed\n"),
    }
}

fn route(request: &Request, shared: &Shared, nightscout_only: bool) -> Response {
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((&request.target, ""));
    if path.starts_with("/api/v1/") {
        return route_nightscout(request, path, shared);
    }
    if nightscout_only {
        return text("404 Not Found", "not found\n");
    }
    if request.method == "POST" && path.starts_with("/api/") {
        return if request.guarded {
            route_post(path, &request.body, shared)
        } else {
            text("403 Forbidden", "missing x-nanodrip header\n")
        };
    }
    if request.method != "GET" {
        return text("405 Method Not Allowed", "method not allowed\n");
    }
    match path {
        "/" => Response {
            status: "200 OK",
            content_type: HTML,
            body: Body::Page {
                gzip: request.accepts_gzip,
                not_modified: request
                    .if_none_match
                    .as_deref()
                    .is_some_and(|header| etag_matches(header, INDEX_ETAG)),
            },
        },
        "/api/status" => json(Body::Text(status_json(shared))),
        "/api/summary" => json(Body::Text(summary_json(shared, query))),
        "/api/readings" => json(Body::Readings(
            number_param(query, "limit").unwrap_or(usize::MAX),
            filter_param(shared, query),
        )),
        "/api/tags" => json(Body::Tags(person_param(query))),
        _ => text("404 Not Found", "not found\n"),
    }
}

struct Request {
    method: String,
    target: String,
    guarded: bool,
    accepts_gzip: bool,
    if_none_match: Option<String>,
    api_secret: Option<String>,
    body: String,
}

fn head_end(data: &[u8]) -> Option<usize> {
    data.windows(HEAD_END.len())
        .position(|window| window == HEAD_END)
        .map(|at| at + HEAD_END.len())
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn content_length(head: &str) -> usize {
    header_value(head, "content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn etag_matches(header: &str, etag: &str) -> bool {
    header.split(',').any(|part| {
        let token = part.trim().trim_start_matches("W/");
        token == "*" || token == etag
    })
}

fn is_chunked(head: &str) -> bool {
    header_value(head, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
}

fn decode_chunked(raw: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&raw[pos..pos + rel]).map_err(|_| ())?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16).map_err(|_| ())?;
        let data_start = pos + rel + 2;
        if size == 0 {
            if raw[data_start..].starts_with(b"\r\n") {
                return Ok(Some(out));
            }
            if raw[data_start..].windows(4).any(|w| w == HEAD_END) {
                return Ok(Some(out));
            }
            return Ok(None);
        }
        let data_end = data_start.checked_add(size).ok_or(())?;
        let next = data_end.checked_add(2).ok_or(())?;
        if raw.len() < next {
            return Ok(None);
        }
        if &raw[data_end..next] != b"\r\n" {
            return Err(());
        }
        out.extend_from_slice(&raw[data_start..data_end]);
        pos = next;
    }
}

fn parse_request(head: &str, body: Vec<u8>) -> Option<Request> {
    let body = String::from_utf8(body).ok()?;
    let mut parts = head.split_whitespace();
    let guarded = head
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with(GUARD_HEADER));
    let accepts_gzip = header_value(head, "accept-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("gzip"));
    let if_none_match = header_value(head, "if-none-match").map(str::to_string);
    let api_secret = header_value(head, "api-secret").map(str::to_string);
    Some(Request {
        method: parts.next()?.to_string(),
        target: parts.next()?.to_string(),
        guarded,
        accepts_gzip,
        if_none_match,
        api_secret,
        body,
    })
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 512];
    let deadline = Instant::now() + REQUEST_LIMIT;
    while data.len() < MAX_REQUEST && Instant::now() < deadline {
        if let Some(end) = head_end(&data) {
            let head = std::str::from_utf8(&data[..end]).ok()?;
            if is_chunked(head) {
                if let Some(body) = decode_chunked(&data[end..]).ok()? {
                    return parse_request(head, body);
                }
            } else {
                let expected = content_length(head);
                if data.len() >= end + expected {
                    return parse_request(head, data[end..end + expected].to_vec());
                }
            }
        }
        let size = stream.read(&mut chunk).ok()?;
        if size == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..size]);
    }
    None
}

/// one of the `MAX_DOWNLOADS` history downloads, given back when dropped.
struct Download<'a>(&'a AtomicUsize);

impl<'a> Download<'a> {
    /// a refused slot is dropped at once, which gives it back.
    fn take(downloads: &'a AtomicUsize) -> Option<Self> {
        let taken = downloads.fetch_add(1, Ordering::Relaxed);
        let slot = Self(downloads);
        (taken < MAX_DOWNLOADS).then_some(slot)
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn handle(
    mut stream: TcpStream,
    shared: &Shared,
    downloads: &AtomicUsize,
    nightscout_only: bool,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let Some(request) = read_request(&mut stream) else {
        return Ok(());
    };
    let response = route(&request, shared, nightscout_only);
    let download = matches!(response.body, Body::Readings(..)).then(|| Download::take(downloads));
    if let Some(None) = download {
        return write_body(&mut stream, BUSY, TEXT, "busy, try again\n");
    }
    let (status, content_type) = (response.status, response.content_type);
    match response.body {
        Body::Text(body) => write_body(&mut stream, status, content_type, &body),
        Body::Page { gzip, not_modified } => write_page(&mut stream, gzip, not_modified),
        Body::Readings(limit, filter) => {
            write_open_head(&mut stream, status, content_type)?;
            stream_readings(&mut stream, shared, limit, filter.as_deref())
        }
        Body::Tags(person) => {
            write_open_head(&mut stream, status, content_type)?;
            stream_tags(&mut stream, shared, person)
        }
    }
}

/// a head for a body whose length is not known up front.
fn write_open_head(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n"
    )
}

fn write_page(stream: &mut TcpStream, gzip: bool, not_modified: bool) -> std::io::Result<()> {
    if not_modified {
        return write!(
            stream,
            "HTTP/1.1 304 Not Modified\r\netag: {INDEX_ETAG}\r\ncache-control: no-cache\r\nvary: accept-encoding\r\nconnection: close\r\n\r\n"
        );
    }
    let body = if gzip { INDEX_GZ } else { INDEX.as_bytes() };
    let encoding = if gzip {
        "content-encoding: gzip\r\n"
    } else {
        ""
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: {HTML}\r\n{encoding}etag: {INDEX_ETAG}\r\ncache-control: no-cache\r\nvary: accept-encoding\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn write_body(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n",
        body.len()
    )?;
    stream.write_all(b"connection: close\r\n\r\n")?;
    stream.write_all(body.as_bytes())
}

/// writes the newest `limit` readings as a json array, a page at a time and
/// without holding the store while a slow client catches up.
fn stream_readings(
    stream: &mut TcpStream,
    shared: &Shared,
    limit: usize,
    filter: Option<&[SensorId]>,
) -> std::io::Result<()> {
    let mut instant = shared.store.lock().unwrap().tail_start(limit, filter);
    let mut remaining = limit;
    let mut separator = "[";
    let deadline = Instant::now() + DOWNLOAD_LIMIT;
    while remaining > 0 {
        if Instant::now() > deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let count = PAGE_ROWS.min(remaining);
        let page = shared.store.lock().unwrap().page(instant, count, filter);
        let Some(last) = page.last() else { break };
        instant = last.instant() + 1;
        remaining = remaining.saturating_sub(page.len());
        let mut chunk = String::new();
        for entry in &page {
            chunk.push_str(separator);
            chunk.push_str(&entry.to_json());
            separator = ",";
        }
        stream.write_all(chunk.as_bytes())?;
    }
    stream.write_all(if separator == "[" { b"[]" } else { b"]" })
}

/// writes every tag, or one person's, as a json array, without holding them
/// for a slow client.
fn stream_tags(
    stream: &mut TcpStream,
    shared: &Shared,
    person: Option<PersonId>,
) -> std::io::Result<()> {
    let mut from = 0;
    let mut separator = "[";
    loop {
        let mut chunk = String::new();
        let tags = shared.tags.lock().unwrap();
        let page = tags.page(from, PAGE_ROWS);
        if page.is_empty() {
            break;
        }
        from += page.len();
        for tag in page
            .iter()
            .filter(|tag| person.is_none_or(|p| tag.person == p))
        {
            let name = json_string(&tag.name);
            let or_null = |n: Option<u32>| n.map_or("null".to_string(), |n| n.to_string());
            let (end, value) = (or_null(tag.end), or_null(tag.value.map(u32::from)));
            chunk.push_str(&format!(
                r#"{separator}{{"time":{},"end":{end},"kind":"{}","value":{value},"name":{name},"person":{}}}"#,
                tag.time,
                tag.kind.name(),
                tag.person
            ));
            separator = ",";
        }
        drop(tags);
        stream.write_all(chunk.as_bytes())?;
    }
    stream.write_all(if separator == "[" { b"[]" } else { b"]" })
}

struct PoolState {
    queue: VecDeque<TcpStream>,
    busy: usize,
}

/// fixed queue of connections handed to long-lived worker threads. spawning a
/// thread per request leaks 160 bytes of internal RAM per thread on ESP-IDF
/// because its pthread TLS cleanup drops Rust's thread handle before std's
/// deferred destructor can free it.
struct Pool {
    state: Mutex<PoolState>,
    wake: Condvar,
}

struct Busy<'a>(&'a Pool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().busy -= 1;
    }
}

impl Pool {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(PoolState {
                queue: VecDeque::with_capacity(capacity),
                busy: 0,
            }),
            wake: Condvar::new(),
        }
    }

    fn push(&self, stream: TcpStream, workers: usize) {
        let mut state = self.state.lock().unwrap();
        if state.busy + state.queue.len() >= workers {
            return;
        }
        state.queue.push_back(stream);
        drop(state);
        self.wake.notify_one();
    }

    fn take(&self) -> (Busy<'_>, TcpStream) {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(stream) = state.queue.pop_front() {
                state.busy += 1;
                return (Busy(self), stream);
            }
            state = self.wake.wait(state).unwrap();
        }
    }
}

fn serve_mode(
    listener: TcpListener,
    shared: Arc<Shared>,
    max_workers: usize,
    nightscout_only: bool,
) {
    let pool = Arc::new(Pool::new(max_workers));
    let downloads = Arc::new(AtomicUsize::new(0));
    let mut workers = 0;
    for _ in 0..max_workers {
        let (worker_pool, worker_shared, worker_downloads) = (
            Arc::clone(&pool),
            Arc::clone(&shared),
            Arc::clone(&downloads),
        );
        let spawned = thread::Builder::new()
            .stack_size(CONNECTION_STACK)
            .spawn(move || loop {
                let (_busy, stream) = worker_pool.take();
                let _ = handle(stream, &worker_shared, &worker_downloads, nightscout_only);
            });
        if spawned.is_ok() {
            workers += 1;
        }
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(ACCEPT_BACKOFF);
            continue;
        };
        if workers == 0 {
            let _ = handle(stream, &shared, &downloads, nightscout_only);
        } else {
            pool.push(stream, workers);
        }
    }
}

/// answers requests forever; run this on its own thread. a fixed pool of
/// worker threads handles connections so a silent one, like a browser's
/// speculative socket, cannot hold up the rest and no thread is spawned per
/// request. past the limit, connections are dropped to protect the heap.
pub fn serve(listener: TcpListener, shared: Arc<Shared>) {
    serve_mode(listener, shared, MAX_CONNECTIONS, false);
}

/// answers requests with a custom worker pool size, optionally restricted to
/// write-only nightscout `/api/v1/` endpoints.
pub fn serve_sized(
    listener: TcpListener,
    shared: Arc<Shared>,
    workers: usize,
    nightscout_only: bool,
) {
    serve_mode(listener, shared, workers.max(1), nightscout_only);
}

/// serves only the write-only nightscout `/api/v1/` endpoints on a separate
/// listener; every other path returns 404.
pub fn serve_nightscout(listener: TcpListener, shared: Arc<Shared>) {
    serve_mode(listener, shared, MAX_CONNECTIONS, true);
}
