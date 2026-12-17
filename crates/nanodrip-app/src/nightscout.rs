//! nightscout v1 upload parsing and sha-1 api-secret verification.

use crate::feed::MIN_VALID_UNIX;
use crate::people::PersonId;
use crate::store::{Entry, SensorId, SensorName};

pub const NIGHTSCOUT_BASE: u32 = MIN_VALID_UNIX as u32;
pub const NIGHTSCOUT_NAME: SensorName = *b"upload\0\0";
const SENSOR_PREFIX: [u8; 2] = *b"NS";
const STATE_OK: u8 = 6;
const MIN_VALID_GLUCOSE: u16 = 14;
const MAX_VALID_GLUCOSE: u16 = 510;
const MS_PER_SECOND: f64 = 1000.0;
const SHA1_INIT: [u32; 5] = [
    0x6745_2301,
    0xEFCD_AB89,
    0x98BA_DCFE,
    0x1032_5476,
    0xC3D2_E1F0,
];

/// deterministic synthetic sensor address for a person's nightscout uploads.
pub fn sensor_id(person: PersonId) -> SensorId {
    [SENSOR_PREFIX[0], SENSOR_PREFIX[1], 0, 0, 0, person]
}

fn sha1_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 80];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, &word) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    for (slot, delta) in state.iter_mut().zip([a, b, c, d, e]) {
        *slot = slot.wrapping_add(delta);
    }
}

/// lowercase 40-char hex sha-1 digest matching nightscout's api-secret header.
pub fn sha1_hex(input: &[u8]) -> String {
    let mut padded = input.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((input.len() as u64) * 8).to_be_bytes());
    let mut state = SHA1_INIT;
    for block in padded.as_chunks::<64>().0 {
        sha1_compress(&mut state, block);
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

/// constant-time byte comparison for stored secret hashes.
pub fn ct_eq(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn direction_trend(direction: Option<&str>) -> Option<f32> {
    match direction? {
        "DoubleUp" => Some(3.5),
        "SingleUp" => Some(2.5),
        "FortyFiveUp" => Some(1.5),
        "Flat" => Some(0.0),
        "FortyFiveDown" => Some(-1.5),
        "SingleDown" => Some(-2.5),
        "DoubleDown" => Some(-3.5),
        _ => None,
    }
}

#[derive(Default)]
struct RawEntry {
    kind: Option<String>,
    sgv: Option<f64>,
    date: Option<f64>,
    direction: Option<String>,
}

impl RawEntry {
    fn into_entry(self, person: PersonId) -> Option<Entry> {
        if self.kind.as_deref().is_some_and(|kind| kind != "sgv") {
            return None;
        }
        let sgv = self.sgv?.round();
        if !(f64::from(MIN_VALID_GLUCOSE)..=f64::from(MAX_VALID_GLUCOSE)).contains(&sgv) {
            return None;
        }
        let secs = (self.date? / MS_PER_SECOND).round();
        if secs < MIN_VALID_UNIX as f64 {
            return None;
        }
        let secs = secs as u64;
        let clock = u32::try_from(secs.checked_sub(u64::from(NIGHTSCOUT_BASE))?).ok()?;
        Some(Entry {
            sensor: sensor_id(person),
            clock,
            time: Some(secs),
            glucose: Some(sgv as u16),
            state: STATE_OK,
            trend: direction_trend(self.direction.as_deref()),
            backfill: false,
        })
    }
}

struct Json<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Json<'a> {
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

    fn expect(&mut self, byte: u8) -> Result<(), ()> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            if byte == b'"' {
                return String::from_utf8(out).map_err(|_| ());
            }
            if byte != b'\\' {
                out.push(byte);
                continue;
            }
            let escaped = *self.bytes.get(self.pos).ok_or(())?;
            self.pos += 1;
            match escaped {
                b'"' | b'\\' | b'/' => out.push(escaped),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    let hex = self.bytes.get(self.pos..self.pos + 4).ok_or(())?;
                    self.pos += 4;
                    let text = std::str::from_utf8(hex).map_err(|_| ())?;
                    let code = u32::from_str_radix(text, 16).map_err(|_| ())?;
                    if let Some(ch) = char::from_u32(code) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                _ => return Err(()),
            }
        }
        Err(())
    }

    fn parse_number(&mut self) -> Result<f64, ()> {
        self.skip_ws();
        let start = self.pos;
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        text.parse::<f64>().map_err(|_| ())
    }

    fn skip_literal(&mut self, literal: &[u8]) -> Result<(), ()> {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn skip_value(&mut self) -> Result<(), ()> {
        match self.peek().ok_or(())? {
            b'"' => self.parse_string().map(|_| ()),
            b'{' => self.skip_object(),
            b'[' => self.skip_array(),
            b't' => self.skip_literal(b"true"),
            b'f' => self.skip_literal(b"false"),
            b'n' => self.skip_literal(b"null"),
            _ => self.parse_number().map(|_| ()),
        }
    }

    fn skip_object(&mut self) -> Result<(), ()> {
        self.expect(b'{')?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.parse_string()?;
            self.expect(b':')?;
            self.skip_value()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(()),
            }
        }
    }

    fn skip_array(&mut self) -> Result<(), ()> {
        self.expect(b'[')?;
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.skip_value()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_entry_object(&mut self) -> Result<RawEntry, ()> {
        self.expect(b'{')?;
        let mut raw = RawEntry::default();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(raw);
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            match key.as_str() {
                "type" if self.peek() == Some(b'"') => raw.kind = Some(self.parse_string()?),
                "direction" if self.peek() == Some(b'"') => {
                    raw.direction = Some(self.parse_string()?)
                }
                "sgv" if self.peek().is_some_and(|b| b != b'n') => {
                    raw.sgv = Some(self.parse_number()?)
                }
                "date" if self.peek().is_some_and(|b| b != b'n') => {
                    raw.date = Some(self.parse_number()?)
                }
                _ => self.skip_value()?,
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(raw);
                }
                _ => return Err(()),
            }
        }
    }
}

/// parses a nightscout `/api/v1/entries` json payload (array or single object)
/// into nanodrip entries for `person`.
pub fn parse_entries(body: &str, person: PersonId) -> Result<Vec<Entry>, ()> {
    let mut json = Json {
        bytes: body.as_bytes(),
        pos: 0,
    };
    let mut out = Vec::new();
    match json.peek().ok_or(())? {
        b'[' => {
            json.pos += 1;
            if json.peek() != Some(b']') {
                loop {
                    if let Some(entry) = json.parse_entry_object()?.into_entry(person) {
                        out.push(entry);
                    }
                    match json.peek() {
                        Some(b',') => json.pos += 1,
                        Some(b']') => break,
                        _ => return Err(()),
                    }
                }
            }
            json.pos += 1;
        }
        b'{' => {
            if let Some(entry) = json.parse_entry_object()?.into_entry(person) {
                out.push(entry);
            }
        }
        _ => return Err(()),
    }
    if json.peek().is_some() {
        return Err(());
    }
    Ok(out)
}
