//! one-shot importer for exported nanodrip status.json, readings.json, and tags.json.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use nanodrip_analytics::{ols_trend, OLS_WINDOW_SECONDS};
use nanodrip_app::{
    clean_name, nightscout_sensor_id, sensor_from_hex, Entry, Feed, Kind, MqttCursor, PersonId,
    SensorId, SensorName, Tag, NIGHTSCOUT_BASE, NIGHTSCOUT_NAME,
};

use crate::storage::DataDir;

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        self.as_f64()
            .filter(|n| *n >= 0.0)
            .map(|n| n.round() as u64)
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|b| b.is_ascii_whitespace())
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> io::Result<()> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected json token",
            ))
        }
    }

    fn parse_string(&mut self) -> io::Result<String> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            if byte == b'"' {
                return String::from_utf8(out)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8"));
            }
            if byte != b'\\' {
                out.push(byte);
                continue;
            }
            let esc = *self
                .bytes
                .get(self.pos)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated escape"))?;
            self.pos += 1;
            match esc {
                b'"' | b'\\' | b'/' => out.push(esc),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    let hex = self.bytes.get(self.pos..self.pos + 4).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "truncated unicode escape")
                    })?;
                    self.pos += 4;
                    let text = std::str::from_utf8(hex).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "bad unicode escape")
                    })?;
                    let code = u32::from_str_radix(text, 16).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "bad unicode hex")
                    })?;
                    if let Some(ch) = char::from_u32(code) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad escape")),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated string",
        ))
    }

    fn parse_number(&mut self) -> io::Result<f64> {
        self.skip_ws();
        let start = self.pos;
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad number"))?;
        text.parse::<f64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid number"))
    }

    fn take_literal(&mut self, literal: &[u8]) -> io::Result<()> {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid literal",
            ))
        }
    }

    fn parse_value(&mut self) -> io::Result<JsonValue> {
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b't') => self.take_literal(b"true").map(|()| JsonValue::Bool(true)),
            Some(b'f') => self.take_literal(b"false").map(|()| JsonValue::Bool(false)),
            Some(b'n') => self.take_literal(b"null").map(|()| JsonValue::Null),
            Some(_) => self.parse_number().map(JsonValue::Number),
            None => Err(io::Error::new(io::ErrorKind::InvalidData, "empty json")),
        }
    }

    fn parse_array(&mut self) -> io::Result<JsonValue> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad array")),
            }
        }
    }

    fn parse_object(&mut self) -> io::Result<JsonValue> {
        self.expect(b'{')?;
        let mut pairs = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(pairs));
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            let val = self.parse_value()?;
            pairs.push((key, val));
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(pairs));
                }
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad object")),
            }
        }
    }
}

fn parse_json_file(path: &Path) -> io::Result<JsonValue> {
    let raw = fs::read(path)?;
    let mut parser = Parser {
        bytes: &raw,
        pos: 0,
    };
    parser.parse_value()
}

fn pack_name(text: &str) -> SensorName {
    let mut name = [0u8; 8];
    let bytes = text.as_bytes();
    let len = bytes.len().min(name.len());
    name[..len].copy_from_slice(&bytes[..len]);
    name
}

struct ImportedReading {
    entry: Entry,
    name: SensorName,
    base: u32,
    person: Option<PersonId>,
}

fn parse_reading(
    obj: &JsonValue,
    names: &HashMap<SensorId, SensorName>,
) -> Option<ImportedReading> {
    if let Some(sensor_hex) = obj.get("sensor").and_then(JsonValue::as_str) {
        let sensor = sensor_from_hex(sensor_hex)?;
        let clock = obj.get("clock").and_then(JsonValue::as_u64)? as u32;
        let time = obj.get("time").and_then(JsonValue::as_u64);
        let glucose = obj
            .get("glucose")
            .and_then(JsonValue::as_u64)
            .map(|g| g as u16);
        let state = obj.get("state").and_then(JsonValue::as_u64).unwrap_or(6) as u8;
        let trend = obj
            .get("trend")
            .and_then(JsonValue::as_f64)
            .map(|t| t as f32);
        let backfill = obj
            .get("backfill")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let base = time
            .and_then(|t| t.checked_sub(u64::from(clock)))
            .map_or(0, |b| b as u32);
        let name = names.get(&sensor).copied().unwrap_or_else(|| {
            if sensor[..2] == *b"NS" {
                NIGHTSCOUT_NAME
            } else {
                [0; 8]
            }
        });
        let person = obj
            .get("person")
            .and_then(JsonValue::as_u64)
            .map(|p| p as PersonId);
        return Some(ImportedReading {
            entry: Entry {
                sensor,
                clock,
                time,
                glucose,
                state,
                trend,
                backfill,
            },
            name,
            base,
            person,
        });
    }
    // raw nightscout entry fallback
    let sgv = obj.get("sgv").and_then(JsonValue::as_f64)?.round() as u16;
    let date_ms = obj.get("date").and_then(JsonValue::as_f64)?;
    let secs = (date_ms / 1000.0).round() as u64;
    let clock = u32::try_from(secs.checked_sub(u64::from(NIGHTSCOUT_BASE))?).ok()?;
    let person = obj.get("person").and_then(JsonValue::as_u64).unwrap_or(0) as PersonId;
    let sensor = nightscout_sensor_id(person);
    let trend = obj
        .get("trend")
        .and_then(JsonValue::as_f64)
        .map(|t| t as f32);
    Some(ImportedReading {
        entry: Entry {
            sensor,
            clock,
            time: Some(secs),
            glucose: Some(sgv),
            state: 6,
            trend,
            backfill: false,
        },
        name: NIGHTSCOUT_NAME,
        base: NIGHTSCOUT_BASE,
        person: Some(person),
    })
}

pub fn run_import(
    data: &DataDir,
    status_path: Option<&Path>,
    reading_paths: &[&Path],
    tags_path: Option<&Path>,
) -> io::Result<()> {
    let feed = Feed::new("import");
    let shared = feed.shared();
    let mut people = data.load_people();
    let mut sensor_names: HashMap<SensorId, SensorName> = HashMap::new();

    if let Some(path) = status_path {
        let doc = parse_json_file(path)?;
        if let Some(list) = doc.get("people").and_then(JsonValue::as_array) {
            for item in list {
                let Some(id) = item
                    .get("id")
                    .and_then(JsonValue::as_u64)
                    .map(|v| v as PersonId)
                else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("person");
                while !people.exists(id) {
                    if !people.add(name) {
                        break;
                    }
                }
                people.rename(id, name);
                if let (Some(low), Some(high)) = (
                    item.get("target_low").and_then(JsonValue::as_u64),
                    item.get("target_high").and_then(JsonValue::as_u64),
                ) {
                    people.set_target(id, &low.to_string(), &high.to_string());
                }
            }
        }
        if let Some(sensors) = doc.get("sensors").and_then(JsonValue::as_array) {
            for item in sensors {
                let Some(id) = item
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .and_then(sensor_from_hex)
                else {
                    continue;
                };
                if let Some(name) = item.get("name").and_then(JsonValue::as_str) {
                    sensor_names.insert(id, pack_name(name));
                }
                if let Some(owner) = item.get("person").and_then(JsonValue::as_u64) {
                    people.assign(id, owner as PersonId);
                }
            }
        }
    }

    let mut log = data.open_log()?;
    {
        let mut store = shared.store.lock().unwrap();
        store.set_capacity(log.capacity());
        log.load(&mut store)?;
    }
    shared.attach_log(log);
    shared
        .tags
        .lock()
        .unwrap()
        .attach(data.open_tags_flash()?)?;

    let mut imported = Vec::new();
    for path in reading_paths {
        let doc = parse_json_file(path)?;
        let Some(items) = doc.as_array() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "readings must be a json array",
            ));
        };
        for item in items {
            if let Some(reading) = parse_reading(item, &sensor_names) {
                imported.push(reading);
            }
        }
    }
    imported.sort_by_key(|r| (r.entry.instant(), r.entry.clock));

    let mut added_readings = 0usize;
    {
        let mut store = shared.store.lock().unwrap();
        let mut history = shared.log.lock().unwrap();
        for mut item in imported {
            store.identify(item.entry.sensor, item.name, item.base);
            if let Some(owner) = item.person {
                people.assign(item.entry.sensor, owner);
            }
            if item.entry.sensor[..2] == *b"NS" && item.entry.trend.is_none() {
                if let (Some(time), Some(glucose)) = (item.entry.time, item.entry.glucose) {
                    let owner = people.owner(&item.entry.sensor);
                    let owned: Vec<SensorId> = store
                        .sensors()
                        .into_iter()
                        .filter(|s| people.owner(&s.id) == owner)
                        .map(|s| s.id)
                        .collect();
                    let start = time.saturating_sub(OLS_WINDOW_SECONDS);
                    let mut window = store.window_points(&owned, start, time);
                    window.retain(|&(t, _)| t < time);
                    window.push((time, f64::from(glucose)));
                    item.entry.trend = ols_trend(&window, OLS_WINDOW_SECONDS);
                }
            }
            if store.insert(&item.entry) {
                history.record(item.entry);
                added_readings += 1;
            }
        }
    }
    shared.save_history()?;

    let mut added_tags = 0usize;
    if let Some(path) = tags_path {
        let doc = parse_json_file(path)?;
        let Some(items) = doc.as_array() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tags must be a json array",
            ));
        };
        let mut tags = shared.tags.lock().unwrap();
        for item in items {
            let Some(time) = item
                .get("time")
                .and_then(JsonValue::as_u64)
                .map(|t| t as u32)
            else {
                continue;
            };
            let kind = item
                .get("kind")
                .and_then(JsonValue::as_str)
                .and_then(Kind::named)
                .unwrap_or(Kind::Note);
            let raw_name = item
                .get("name")
                .and_then(JsonValue::as_str)
                .unwrap_or_else(|| kind.name());
            let Some(name) = clean_name(raw_name) else {
                continue;
            };
            let end = item
                .get("end")
                .and_then(JsonValue::as_u64)
                .map(|e| e as u32);
            let value = item
                .get("value")
                .and_then(JsonValue::as_u64)
                .map(|v| v as u16);
            let person = item.get("person").and_then(JsonValue::as_u64).unwrap_or(0) as PersonId;
            let tag = Tag {
                time,
                name,
                person,
                end,
                kind,
                value,
            };
            if tag.valid() {
                let before = tags.revision();
                tags.add(tag)?;
                if tags.revision() != before {
                    added_tags += 1;
                }
            }
        }
    }

    data.save_people(&people)?;
    // seed mqtt.cursor so enabling mqtt never replays imported history
    let mut cursor = MqttCursor::default();
    let store = shared.store.lock().unwrap();
    for sensor in store.sensors() {
        if let Some(clock) = store.latest_clock(&sensor.id) {
            cursor.advance(sensor.id, clock);
        }
    }
    data.save_cursor("mqtt.cursor", &cursor)?;
    eprintln!("imported {added_readings} readings and {added_tags} tags");
    Ok(())
}
