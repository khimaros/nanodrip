//! names put on moments, or stretches, of time. changes are appended to their
//! own ring of flash sectors and replayed at boot, so a tag is on flash before
//! anyone is told it was saved. the ring overwrites its oldest sector when full.

use std::io;

use crate::log::{word, Flash, SECTOR_SIZE};
use crate::people::PersonId;

pub const MAX_NAME: usize = 32;
const MAGIC: &[u8; 4] = b"NDTG";
const HEADER_SIZE: usize = 16;
const ERASED: u8 = 0xFF;
const CHECK_SEED: u8 = 0xA5;
const OP_ADD: u8 = 1;
const OP_REMOVE: u8 = 2;
/// zero in the end field: a moment, not a stretch.
const NO_END: u32 = 0;

/// where a record's fields sit. each sector says which layout it holds, so
/// sectors written before tags had an end are read as they are, and new
/// changes go to sectors of the newest layout.
struct Layout {
    version: u8,
    record_size: usize,
    name_at: usize,
    end_at: Option<usize>,
    /// the kind byte, then a 16 bit value.
    kind_at: Option<usize>,
}

impl Layout {
    fn records_per_sector(&self) -> usize {
        (SECTOR_SIZE - HEADER_SIZE) / self.record_size
    }

    /// the byte after the longest name, zero in records from before there
    /// were people, which gives those tags to the first person.
    fn person_at(&self) -> usize {
        self.name_at + MAX_NAME
    }
}

const FIRST: Layout = Layout {
    version: 1,
    record_size: 40,
    name_at: 6,
    end_at: None,
    kind_at: None,
};
const CURRENT: Layout = Layout {
    version: 2,
    record_size: 48,
    name_at: 10,
    end_at: Some(6),
    kind_at: Some(43),
};

fn layout(version: u8) -> Option<&'static Layout> {
    [&FIRST, &CURRENT]
        .into_iter()
        .find(|layout| layout.version == version)
}

/// what a tag says. a note names what happened; an unreliable stretch holds
/// readings the sensor got wrong; a meter reading is a fingerstick to compare
/// the sensor with.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Note = 0,
    Unreliable = 1,
    Meter = 2,
}

const KINDS: [(Kind, &str); 3] = [
    (Kind::Note, "note"),
    (Kind::Unreliable, "unreliable"),
    (Kind::Meter, "meter"),
];

/// what a meter can read, in mg/dL.
pub const METER_RANGE: std::ops::RangeInclusive<u16> = 20..=600;

impl Kind {
    pub fn name(self) -> &'static str {
        KINDS.iter().find(|(kind, _)| *kind == self).unwrap().1
    }

    pub fn named(name: &str) -> Option<Kind> {
        KINDS
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(kind, _)| *kind)
    }

    fn from_byte(byte: u8) -> Option<Kind> {
        KINDS
            .iter()
            .find(|(kind, _)| *kind as u8 == byte)
            .map(|(kind, _)| *kind)
    }
}

#[derive(Clone, PartialEq)]
pub struct Tag {
    pub time: u32,
    pub name: String,
    pub person: PersonId,
    /// when a stretch ends, after `time`; none for a moment.
    pub end: Option<u32>,
    pub kind: Kind,
    /// a meter reading's mg/dL.
    pub value: Option<u16>,
}

impl Tag {
    /// a stretch of unreliable readings needs an end, a meter reading needs a
    /// value a meter can show and no end, and a note may have an end only.
    pub fn valid(&self) -> bool {
        match self.kind {
            Kind::Note => self.value.is_none(),
            Kind::Unreliable => self.end.is_some() && self.value.is_none(),
            Kind::Meter => {
                self.end.is_none() && self.value.is_some_and(|v| METER_RANGE.contains(&v))
            }
        }
    }
}

/// trims and lowercases a name, so one tag cannot split by spelling.
pub fn clean_name(name: &str) -> Option<String> {
    let clean = name.trim().to_lowercase();
    let valid = !clean.is_empty() && clean.len() <= MAX_NAME;
    (valid && !clean.chars().any(char::is_control)).then_some(clean)
}

fn check(data: &[u8]) -> u8 {
    data.iter().fold(CHECK_SEED, |sum, byte| sum ^ byte)
}

fn encode_header(seq: u32) -> [u8; HEADER_SIZE] {
    let mut header = [ERASED; HEADER_SIZE];
    header[..4].copy_from_slice(MAGIC);
    header[4] = CURRENT.version;
    header[8..12].copy_from_slice(&seq.to_le_bytes());
    header[HEADER_SIZE - 1] = check(&header[..HEADER_SIZE - 1]);
    header
}

fn decode_header(data: &[u8]) -> Option<(u32, &'static Layout)> {
    let valid = data[..4] == *MAGIC && data[HEADER_SIZE - 1] == check(&data[..HEADER_SIZE - 1]);
    let found = layout(data[4]).filter(|_| valid)?;
    Some((word(data, 8), found))
}

fn encode_record(op: u8, tag: &Tag) -> Vec<u8> {
    let (name, at) = (tag.name.as_bytes(), CURRENT.name_at);
    let mut record = vec![0u8; CURRENT.record_size];
    record[0] = op;
    record[1] = name.len() as u8;
    record[2..6].copy_from_slice(&tag.time.to_le_bytes());
    if let Some(end_at) = CURRENT.end_at {
        let end = tag.end.unwrap_or(NO_END);
        record[end_at..end_at + 4].copy_from_slice(&end.to_le_bytes());
    }
    if let Some(kind_at) = CURRENT.kind_at {
        record[kind_at] = tag.kind as u8;
        record[kind_at + 1..kind_at + 3].copy_from_slice(&tag.value.unwrap_or(0).to_le_bytes());
    }
    record[at..at + name.len()].copy_from_slice(name);
    record[CURRENT.person_at()] = tag.person;
    let last = record.len() - 1;
    record[last] = check(&record[..last]);
    record
}

fn decode_record(layout: &Layout, record: &[u8]) -> Option<(u8, Tag)> {
    let last = layout.record_size - 1;
    if record[last] != check(&record[..last]) {
        return None;
    }
    let size = usize::from(record[1]).min(MAX_NAME);
    let name = std::str::from_utf8(&record[layout.name_at..layout.name_at + size]).ok()?;
    let end = layout
        .end_at
        .map(|at| word(record, at))
        .filter(|end| *end != NO_END);
    let (kind, value) = match layout.kind_at {
        Some(at) => {
            let value = u16::from_le_bytes([record[at + 1], record[at + 2]]);
            (Kind::from_byte(record[at])?, (value != 0).then_some(value))
        }
        None => (Kind::Note, None),
    };
    Some((
        record[0],
        Tag {
            time: word(record, 2),
            name: name.to_string(),
            person: record[layout.person_at()],
            end,
            kind,
            value,
        },
    ))
}

/// the flash side of [`Tags`]: where the next change goes.
struct Ring {
    flash: Box<dyn Flash + Send>,
    newest: u32,
    used: usize,
    seq: u32,
}

impl Ring {
    fn sector_at(sector: u32) -> u32 {
        sector * SECTOR_SIZE as u32
    }

    /// every sector of ours with its layout, oldest first.
    fn scan(&self) -> io::Result<Vec<(u32, u32, &'static Layout)>> {
        let mut header = [0u8; HEADER_SIZE];
        let mut found = Vec::new();
        for sector in 0..self.flash.sectors() {
            self.flash.read(Self::sector_at(sector), &mut header)?;
            if let Some((seq, layout)) = decode_header(&header) {
                found.push((seq, sector, layout));
            }
        }
        found.sort_unstable_by_key(|(seq, sector, _)| (*seq, *sector));
        Ok(found)
    }

    /// claims the next sector. whatever it held may not be ours.
    fn advance(&mut self) -> io::Result<()> {
        let next = (self.newest + 1) % self.flash.sectors();
        self.flash.erase(next)?;
        self.seq += 1;
        self.flash
            .write(Self::sector_at(next), &encode_header(self.seq))?;
        self.newest = next;
        self.used = 0;
        Ok(())
    }

    fn append(&mut self, op: u8, tag: &Tag) -> io::Result<()> {
        if self.used == CURRENT.records_per_sector() {
            self.advance()?;
        }
        let offset = HEADER_SIZE + self.used * CURRENT.record_size;
        let at = Self::sector_at(self.newest) + offset as u32;
        self.used += 1;
        self.flash.write(at, &encode_record(op, tag))
    }
}

/// every tag, sorted by time. without flash they last until a restart.
#[derive(Default)]
pub struct Tags {
    held: Vec<Tag>,
    ring: Option<Ring>,
    revision: usize,
}

impl Tags {
    /// counts changes, so a page can tell its copy is out of date.
    pub fn revision(&self) -> usize {
        self.revision
    }

    pub fn page(&self, from: usize, count: usize) -> &[Tag] {
        let from = from.min(self.held.len());
        &self.held[from..self.held.len().min(from + count)]
    }

    pub fn all(&self) -> &[Tag] {
        &self.held
    }

    fn position(&self, tag: &Tag) -> Option<usize> {
        self.held.iter().position(|held| held == tag)
    }

    fn hold(&mut self, tag: Tag) {
        let at = self.held.partition_point(|held| held.time <= tag.time);
        self.held.insert(at, tag);
    }

    fn replay(&mut self, op: u8, tag: Tag) {
        match (op, self.position(&tag)) {
            (OP_ADD, None) => self.hold(tag),
            (OP_REMOVE, Some(at)) => {
                self.held.remove(at);
            }
            _ => {}
        }
    }

    /// replays what `flash` holds and keeps later changes there.
    pub fn attach(&mut self, flash: Box<dyn Flash + Send>) -> io::Result<()> {
        let full = CURRENT.records_per_sector();
        let mut ring = Ring {
            newest: flash.sectors() - 1,
            used: full,
            seq: 0,
            flash,
        };
        let mut data = vec![0u8; SECTOR_SIZE];
        for (seq, sector, layout) in ring.scan()? {
            ring.flash.read(Ring::sector_at(sector), &mut data)?;
            let records: Vec<&[u8]> = data[HEADER_SIZE..]
                .chunks_exact(layout.record_size)
                .collect();
            let used = records
                .iter()
                .position(|record| record.iter().all(|byte| *byte == ERASED))
                .unwrap_or(records.len());
            for (op, tag) in records[..used]
                .iter()
                .filter_map(|r| decode_record(layout, r))
            {
                self.replay(op, tag);
            }
            let current = std::ptr::eq(layout, &CURRENT);
            (ring.newest, ring.used, ring.seq) = (sector, if current { used } else { full }, seq);
        }
        self.ring = Some(ring);
        Ok(())
    }

    fn record(&mut self, op: u8, tag: &Tag) -> io::Result<()> {
        if let Some(ring) = self.ring.as_mut() {
            ring.append(op, tag)?;
        }
        self.revision += 1;
        Ok(())
    }

    pub fn add(&mut self, tag: Tag) -> io::Result<()> {
        if self.position(&tag).is_none() {
            self.record(OP_ADD, &tag)?;
            self.hold(tag);
        }
        Ok(())
    }

    /// reports whether there was such a tag.
    pub fn remove(&mut self, tag: &Tag) -> io::Result<bool> {
        let Some(at) = self.position(tag) else {
            return Ok(false);
        };
        self.record(OP_REMOVE, tag)?;
        self.held.remove(at);
        Ok(true)
    }

    /// changes a tag's name or end, adding the new one before removing the old
    /// so a restart between them cannot lose it. reports whether there was a
    /// tag to change.
    pub fn change(&mut self, old: &Tag, name: String, end: Option<u32>) -> io::Result<bool> {
        if self.position(old).is_none() {
            return Ok(false);
        }
        if old.name != name || old.end != end {
            self.add(Tag {
                name,
                end,
                ..old.clone()
            })?;
            self.remove(old)?;
        }
        Ok(true)
    }
}
