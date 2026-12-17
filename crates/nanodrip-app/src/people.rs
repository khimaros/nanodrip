//! who wears which sensor. readings stay per sensor and a person owns the
//! sensors they paired, so their history follows them from sensor to sensor.
//! a sensor nobody owns belongs to the first person, which is where history
//! from before there were people goes.

use nanodrip_core::Config;

use crate::nightscout::{ct_eq, sha1_hex};
use crate::store::{hex_id, SensorId};

pub type PersonId = u8;
pub const KEY_SIZE: usize = 16;
pub const MAX_PEOPLE: usize = 8;
/// one sensor worn, and the next one while it warms up. pairing a third
/// forgets the oldest, so changing sensors needs no clean up.
const PAIRINGS_PER_PERSON: usize = 2;
const MAX_NAME: usize = 24;
const MAX_SECRET: usize = 64;
const SHA1_HEX_LEN: usize = 40;
/// names are used in mqtt topics, where these are separators and wildcards.
const TOPIC_CHARACTERS: [char; 3] = ['/', '+', '#'];
const FIRST_PERSON: &str = "me";
const OWNER: PersonId = 0;
const DEFAULT_TARGET: (u16, u16) = (63, 140);
/// what dexcom sensors report, in mg/dL.
const GLUCOSE_LIMITS: std::ops::RangeInclusive<u16> = 40..=400;
const UNSET: &str = "-";

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub name: String,
    /// unset until a range is chosen, so the default can apply.
    pub target_range: Option<(u16, u16)>,
    /// lowercase 40-char sha-1 hex of this person's nightscout api secret.
    pub nightscout_secret: Option<String>,
}

/// a pairing code, and once a sensor has accepted it, that sensor and its key.
#[derive(Clone, Debug, PartialEq)]
pub struct Pairing {
    pub person: PersonId,
    pub code: String,
    pub sensor: Option<SensorId>,
    pub key: Option<[u8; KEY_SIZE]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct People {
    pub people: Vec<Person>,
    pub pairings: Vec<Pairing>,
    owners: Vec<(SensorId, PersonId)>,
}

impl Default for People {
    fn default() -> Self {
        Self {
            people: vec![Person {
                name: FIRST_PERSON.to_string(),
                target_range: None,
                nightscout_secret: None,
            }],
            pairings: Vec::new(),
            owners: Vec::new(),
        }
    }
}

fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name
            .chars()
            .any(|c| c.is_control() || TOPIC_CHARACTERS.contains(&c));
    valid.then(|| name.to_string())
}

/// a sensor address written as hex, as the api and the saved settings do.
pub fn sensor_from_hex(text: &str) -> Option<SensorId> {
    let digits: Vec<u8> = text
        .chars()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    let (pairs, rest) = digits.as_chunks::<2>();
    let bytes: Vec<u8> = pairs.iter().map(|[high, low]| high << 4 | low).collect();
    bytes.try_into().ok().filter(|_| rest.is_empty())
}

fn optional_hex(bytes: Option<&[u8]>) -> String {
    bytes.map_or(UNSET.to_string(), |bytes| {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

fn parse_range(low: &str, high: &str) -> Option<(u16, u16)> {
    let range = (low.parse::<u16>().ok()?, high.parse::<u16>().ok()?);
    let valid =
        range.0 < range.1 && GLUCOSE_LIMITS.contains(&range.0) && GLUCOSE_LIMITS.contains(&range.1);
    valid.then_some(range)
}

impl People {
    pub fn person(&self, id: PersonId) -> Option<&Person> {
        self.people.get(usize::from(id))
    }

    pub fn exists(&self, id: PersonId) -> bool {
        self.person(id).is_some()
    }

    fn taken(&self, name: &str, except: Option<PersonId>) -> bool {
        let others = self.people.iter().enumerate();
        others
            .filter(|(at, _)| Some(*at) != except.map(usize::from))
            .any(|(_, person)| person.name.to_lowercase() == name.to_lowercase())
    }

    pub fn add(&mut self, name: &str) -> bool {
        let Some(name) = clean_name(name).filter(|name| !self.taken(name, None)) else {
            return false;
        };
        if self.people.len() == MAX_PEOPLE {
            return false;
        }
        self.people.push(Person {
            name,
            target_range: None,
            nightscout_secret: None,
        });
        true
    }

    pub fn rename(&mut self, id: PersonId, name: &str) -> bool {
        let name = clean_name(name).filter(|name| !self.taken(name, Some(id)));
        match (name, self.people.get_mut(usize::from(id))) {
            (Some(name), Some(person)) => {
                person.name = name;
                true
            }
            _ => false,
        }
    }

    pub fn target(&self, id: PersonId) -> (u16, u16) {
        let range = self.person(id).and_then(|person| person.target_range);
        range.unwrap_or(DEFAULT_TARGET)
    }

    pub fn set_target(&mut self, id: PersonId, low: &str, high: &str) -> bool {
        match (parse_range(low, high), self.people.get_mut(usize::from(id))) {
            (Some(range), Some(person)) => {
                person.target_range = Some(range);
                true
            }
            _ => false,
        }
    }

    /// sets or clears a person's nightscout api secret, stored as sha-1 hex.
    /// refuses a secret already used by another person so each secret maps to
    /// one owner.
    pub fn set_nightscout_secret(&mut self, id: PersonId, secret: &str) -> bool {
        if !self.exists(id) {
            return false;
        }
        if secret.is_empty() {
            self.people[usize::from(id)].nightscout_secret = None;
            return true;
        }
        if secret.len() > MAX_SECRET || secret.chars().any(char::is_control) {
            return false;
        }
        let hash = sha1_hex(secret.as_bytes());
        let duplicate = self.people.iter().enumerate().any(|(at, person)| {
            at != usize::from(id)
                && person
                    .nightscout_secret
                    .as_deref()
                    .is_some_and(|held| ct_eq(held, &hash))
        });
        if duplicate {
            return false;
        }
        self.people[usize::from(id)].nightscout_secret = Some(hash);
        true
    }

    /// identifies the person matching a nightscout `api-secret` header (either
    /// its sha-1 hex digest or the plain secret).
    pub fn person_for_nightscout(&self, header: &str) -> Option<PersonId> {
        let value = header.trim();
        if value.is_empty() {
            return None;
        }
        let lower = value.to_ascii_lowercase();
        let hashed = sha1_hex(value.as_bytes());
        self.people.iter().enumerate().find_map(|(at, person)| {
            let held = person.nightscout_secret.as_deref()?;
            (ct_eq(held, &lower) || ct_eq(held, &hashed)).then_some(at as PersonId)
        })
    }

    pub fn has_nightscout(&self) -> bool {
        self.people
            .iter()
            .any(|person| person.nightscout_secret.is_some())
    }

    /// starts over with a code: a code already held for this person waits for
    /// a sensor again, as pairing the same sensor again would.
    pub fn pair(&mut self, id: PersonId, code: &str) -> bool {
        if Config::new(code).is_none() || !self.exists(id) {
            return false;
        }
        self.pairings.retain(|p| p.person != id || p.code != code);
        self.pairings.push(Pairing {
            person: id,
            code: code.to_string(),
            sensor: None,
            key: None,
        });
        while self.pairings.iter().filter(|p| p.person == id).count() > PAIRINGS_PER_PERSON {
            let oldest = self.pairings.iter().position(|p| p.person == id);
            self.pairings.remove(oldest.unwrap_or_default());
        }
        true
    }

    pub fn forget(&mut self, at: usize) -> bool {
        let found = at < self.pairings.len();
        if found {
            self.pairings.remove(at);
        }
        found
    }

    pub fn forget_all(&mut self, id: PersonId) {
        self.pairings.retain(|p| p.person != id);
    }

    /// drops ownership records of deleted sensors when no pairing holds them.
    pub fn drop_owners(&mut self, sensors: &[SensorId]) {
        self.owners.retain(|(held, _)| {
            !sensors.contains(held) || self.pairings.iter().any(|p| p.sensor == Some(*held))
        });
    }

    pub fn owner(&self, sensor: &SensorId) -> PersonId {
        let owned = self.owners.iter().find(|(held, _)| held == sensor);
        owned.map_or(OWNER, |(_, person)| *person)
    }

    pub fn assign(&mut self, sensor: SensorId, id: PersonId) -> bool {
        if !self.exists(id) {
            return false;
        }
        self.owners.retain(|(held, _)| *held != sensor);
        if id != OWNER {
            self.owners.push((sensor, id));
        }
        true
    }

    /// the pairing to try on an advertising sensor: the one it accepted, or
    /// else one still waiting for a sensor that `tried` has not ruled out.
    pub fn pairing_for(
        &self,
        sensor: &SensorId,
        tried: impl Fn(&Pairing) -> bool,
    ) -> Option<usize> {
        let bound = self.pairings.iter().position(|p| p.sensor == Some(*sensor));
        bound.or_else(|| {
            let waiting = |p: &Pairing| p.sensor.is_none() && !tried(p);
            self.pairings.iter().position(waiting)
        })
    }

    fn find_mut(&mut self, wanted: &Pairing) -> Option<&mut Pairing> {
        let same = |p: &&mut Pairing| p.person == wanted.person && p.code == wanted.code;
        self.pairings.iter_mut().find(same)
    }

    /// records the sensor that accepted a pairing; its history is the person's.
    pub fn bind(&mut self, pairing: &Pairing, sensor: SensorId, key: [u8; KEY_SIZE]) {
        if let Some(held) = self.find_mut(pairing) {
            held.sensor = Some(sensor);
            held.key = Some(key);
            self.assign(sensor, pairing.person);
        }
    }

    pub fn clear_key(&mut self, pairing: &Pairing) {
        if let Some(held) = self.find_mut(pairing) {
            held.key = None;
        }
    }

    /// one line per fact, in a form that is easy to read off the flash.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for person in &self.people {
            let (low, high) = person
                .target_range
                .map_or((UNSET.to_string(), UNSET.to_string()), |r| {
                    (r.0.to_string(), r.1.to_string())
                });
            out.push_str(&format!("person\t{}\t{low}\t{high}\n", person.name));
        }
        for p in &self.pairings {
            let sensor = optional_hex(p.sensor.as_ref().map(|s| s.as_slice()));
            let key = optional_hex(p.key.as_ref().map(|k| k.as_slice()));
            out.push_str(&format!(
                "pairing\t{}\t{}\t{sensor}\t{key}\n",
                p.person, p.code
            ));
        }
        for (sensor, person) in &self.owners {
            out.push_str(&format!("owner\t{}\t{person}\n", hex_id(sensor)));
        }
        for (at, person) in self.people.iter().enumerate() {
            if let Some(hash) = &person.nightscout_secret {
                out.push_str(&format!("nightscout\t{at}\t{hash}\n"));
            }
        }
        out
    }

    /// reads what `encode` wrote, skipping any line it cannot make sense of.
    pub fn decode(text: &str) -> Self {
        let mut people = Self {
            people: Vec::new(),
            ..Self::default()
        };
        for line in text.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields[..] {
                ["person", name, low, high] => people.people.push(Person {
                    name: name.to_string(),
                    target_range: parse_range(low, high),
                    nightscout_secret: None,
                }),
                ["pairing", person, code, sensor, key] => {
                    let Ok(person) = person.parse() else { continue };
                    people.pairings.push(Pairing {
                        person,
                        code: code.to_string(),
                        sensor: sensor_from_hex(sensor),
                        key: crate::settings::decode_part(key).try_into().ok(),
                    });
                }
                ["owner", sensor, person] => {
                    if let (Some(sensor), Ok(person)) = (sensor_from_hex(sensor), person.parse()) {
                        people.owners.push((sensor, person));
                    }
                }
                ["nightscout", person, hash] => {
                    let valid =
                        hash.len() == SHA1_HEX_LEN && hash.bytes().all(|b| b.is_ascii_hexdigit());
                    if let (Ok(id), true) = (person.parse::<usize>(), valid) {
                        if let Some(held) = people.people.get_mut(id) {
                            held.nightscout_secret = Some(hash.to_ascii_lowercase());
                        }
                    }
                }
                _ => {}
            }
        }
        if people.people.is_empty() {
            people.people = Self::default().people;
        }
        people
    }
}
