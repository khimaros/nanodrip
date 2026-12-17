//! turns session results into history and queued mqtt messages.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use nanodrip_core::{BackfillRecord, Reading};

use crate::log::{Flash, Log};
use crate::mqtt::{Connection, Message};
use crate::people::sensor_from_hex;
use crate::settings::{MqttConfig, Settings};
use crate::store::{hex_id, Entry, SensorId, SensorName, Store, DUPLICATE_WINDOW_SECONDS};
use crate::tags::Tags;

/// three days at the five minute cadence, enough for a full sensor walk-back
/// or a long broker outage; older unsent readings are dropped.
const MAX_PENDING_READINGS: usize = 864;
/// a wall clock before this has not been set yet.
pub(crate) const MIN_VALID_UNIX: u64 = 1_600_000_000;
const TOPIC_GLUCOSE: &str = "glucose";

#[derive(Default)]
pub struct HistoryLog {
    pub(crate) ring: Option<Log<Box<dyn Flash + Send>>>,
    pub(crate) unsaved: Vec<Entry>,
}

impl HistoryLog {
    pub fn record(&mut self, entry: Entry) {
        if self.ring.is_some() {
            self.unsaved.push(entry);
        }
    }
}

/// a reading accepted over http (such as nightscout upload) waiting to be
/// picked up by the mqtt feed, with the sensor's prior newest clock so cursor
/// seeding works the same as for ble sessions.
pub(crate) struct Ingested {
    pub entry: Entry,
    pub prior: Option<u32>,
}

/// state read by the web ui while the ble side keeps writing.
#[derive(Default)]
pub struct Shared {
    pub device: String,
    pub ble: AtomicBool,
    pub track_recent: AtomicBool,
    pub store: Mutex<Store>,
    pub log: Mutex<HistoryLog>,
    pub tags: Mutex<Tags>,
    pub(crate) ingested: Mutex<Vec<Ingested>>,
    pub(crate) recent: Mutex<Vec<Entry>>,
    changes: (Mutex<u64>, Condvar),
    pub history_epoch: AtomicUsize,
    pub pending: AtomicUsize,
    pub free_memory: AtomicUsize,
    pub free_internal: AtomicUsize,
    pub settings: Mutex<Settings>,
    pub last_error: Mutex<Option<&'static str>>,
}

impl Shared {
    pub fn notify_change(&self) {
        let mut seq = self.changes.0.lock().unwrap();
        *seq = seq.wrapping_add(1);
        self.changes.1.notify_all();
    }

    pub fn wait_change(&self, seen: u64, timeout: Duration) -> u64 {
        let seq = self.changes.0.lock().unwrap();
        if *seq != seen {
            return *seq;
        }
        let (seq, _) = self.changes.1.wait_timeout(seq, timeout).unwrap();
        *seq
    }

    pub fn take_recent(&self) -> Vec<Entry> {
        self.recent.lock().unwrap().drain(..).collect()
    }

    pub fn attach_log(&self, log: Log<Box<dyn Flash + Send>>) {
        self.log.lock().unwrap().ring = Some(log);
    }

    /// writes readings recorded since the last save to the flash log.
    pub fn save_history(&self) -> std::io::Result<()> {
        let store = self.store.lock().unwrap();
        let mut history = self.log.lock().unwrap();
        if history.unsaved.is_empty() {
            return Ok(());
        }
        let changes: Vec<Logged> = history
            .unsaved
            .drain(..)
            .map(|entry| {
                let info = store.info(&entry.sensor);
                let (name, base) = info.map_or(([0; 8], 0), |info| (info.name, info.base));
                Logged { entry, name, base }
            })
            .collect();
        drop(store);
        match history.ring.as_mut() {
            Some(ring) => ring.save(changes),
            None => Ok(()),
        }
    }
}

/// a reading the host has yet to save, with the sensor details stored with it.
pub struct Logged {
    pub entry: Entry,
    pub name: SensorName,
    pub base: u32,
}

/// newest sensor clock confirmed by the mqtt broker for each sensor, kept
/// across reboots so unsent readings still go out when the broker returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MqttCursor {
    sensors: Vec<(SensorId, u32)>,
}

impl MqttCursor {
    pub fn get(&self, sensor: &SensorId) -> Option<u32> {
        self.sensors
            .iter()
            .find(|(id, _)| id == sensor)
            .map(|(_, clock)| *clock)
    }

    fn seed(&mut self, sensor: SensorId, clock: u32) {
        if self.get(&sensor).is_none() {
            self.sensors.push((sensor, clock));
        }
    }

    pub fn advance(&mut self, sensor: SensorId, clock: u32) {
        if let Some((_, held)) = self.sensors.iter_mut().find(|(id, _)| *id == sensor) {
            *held = (*held).max(clock);
        } else {
            self.sensors.push((sensor, clock));
        }
    }

    pub fn sensors(&self) -> &[(SensorId, u32)] {
        &self.sensors
    }

    fn retain_sensors(&mut self, known: &[SensorId]) {
        self.sensors.retain(|(id, _)| known.contains(id));
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        for (sensor, clock) in &self.sensors {
            out.push_str(&format!("{}\t{clock}\n", hex_id(sensor)));
        }
        out
    }

    pub fn decode(text: &str) -> Self {
        let mut sensors = Vec::new();
        for line in text.lines() {
            let Some((hex, clock)) = line.split_once('\t') else {
                continue;
            };
            if let (Some(sensor), Ok(clock)) = (sensor_from_hex(hex), clock.parse()) {
                sensors.push((sensor, clock));
            }
        }
        Self { sensors }
    }
}

struct Pending {
    entry: Entry,
    sensor_sent: bool,
}

pub struct Feed {
    shared: Arc<Shared>,
    pending: Vec<Pending>,
    cursor: MqttCursor,
    sensor: SensorId,
    /// the sensor had nothing before this reading. kept in memory only, since
    /// finding out again after a reboot costs one empty request.
    history_floor: Option<(SensorId, u32, usize)>,
}

impl Feed {
    pub fn new(device: &str) -> Self {
        let shared = Shared {
            device: device.to_string(),
            ble: AtomicBool::new(true),
            ..Shared::default()
        };
        Self {
            shared: Arc::new(shared),
            pending: Vec::new(),
            cursor: MqttCursor::default(),
            sensor: [0; 6],
            history_floor: None,
        }
    }

    pub fn mqtt_cursor(&self) -> &MqttCursor {
        &self.cursor
    }

    /// restores the saved broker cursor and queues any stored readings newer
    /// than it so an outage across a reboot still delivers them in order.
    pub fn load_mqtt_cursor(&mut self, cursor: MqttCursor) {
        self.cursor = cursor;
        if self.mqtt_config().is_none() {
            return;
        }
        let store = self.shared.store.lock().unwrap();
        let mut recovered = Vec::new();
        for (sensor, after) in &self.cursor.sensors {
            recovered.extend(store.entries_after(sensor, *after));
        }
        drop(store);
        recovered.sort_by_key(|entry| (entry.instant(), entry.clock));
        let skip = recovered.len().saturating_sub(MAX_PENDING_READINGS);
        for entry in recovered.into_iter().skip(skip) {
            self.queue_entry(entry);
        }
    }

    fn mqtt_config(&self) -> Option<MqttConfig> {
        self.shared.settings.lock().unwrap().mqtt.clone()
    }

    /// writes readings recorded since the last call to the attached flash log.
    pub fn save_history(&self) -> std::io::Result<()> {
        self.shared.save_history()
    }

    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    pub fn set_error(&self, error: Option<&'static str>) {
        *self.shared.last_error.lock().unwrap() = error;
    }

    /// names the sensor the next readings come from.
    pub fn select_sensor(&mut self, id: SensorId, name: SensorName) {
        self.sensor = id;
        self.shared.store.lock().unwrap().identify(id, name, 0);
    }

    pub fn last_seen(&self) -> Option<u32> {
        self.shared.store.lock().unwrap().resume_point(&self.sensor)
    }

    /// the reading to look further back from, if that is still worth trying.
    pub fn oldest(&self) -> Option<u32> {
        let oldest = self.shared.store.lock().unwrap().oldest(&self.sensor);
        let epoch = self.shared.history_epoch.load(Ordering::Relaxed);
        oldest.filter(|clock| Some((self.sensor, *clock, epoch)) != self.history_floor)
    }

    /// records that the sensor holds nothing older than what is stored now.
    pub fn history_exhausted(&mut self) {
        let oldest = self.shared.store.lock().unwrap().oldest(&self.sensor);
        let epoch = self.shared.history_epoch.load(Ordering::Relaxed);
        self.history_floor = oldest.map(|clock| (self.sensor, clock, epoch));
    }

    fn time_of(&self, clock: u32) -> Option<u64> {
        let store = self.shared.store.lock().unwrap();
        let base = store.info(&self.sensor).map_or(0, |info| info.base);
        (base != 0).then(|| u64::from(base) + u64::from(clock))
    }

    /// stores an entry, reporting whether it was new.
    fn store(&mut self, entry: &Entry) -> bool {
        let added = self.shared.store.lock().unwrap().insert(entry);
        if added {
            let mut history = self.shared.log.lock().unwrap();
            if history.ring.is_some() {
                history.unsaved.push(entry.clone());
            }
        }
        added
    }

    /// the topic of a sensor, or with `person` set, of whoever owns it, which
    /// stays the same when they change sensors.
    fn topic(shared: &Shared, entry: &Entry, person: bool) -> String {
        let device = &shared.device;
        if !person {
            return format!(
                "nanodrip/{device}/{}/{TOPIC_GLUCOSE}",
                hex_id(&entry.sensor)
            );
        }
        let settings = shared.settings.lock().unwrap();
        let people = &settings.people;
        let name = people
            .person(people.owner(&entry.sensor))
            .map_or("", |p| &p.name);
        format!("nanodrip/{device}/person/{name}/{TOPIC_GLUCOSE}")
    }

    fn update_pending_count(&self) {
        let count: usize = self
            .pending
            .iter()
            .map(|item| if item.sensor_sent { 1 } else { 2 })
            .sum();
        self.shared.pending.store(count, Ordering::Relaxed);
    }

    fn queue_entry(&mut self, entry: Entry) {
        self.pending.retain(|item| {
            item.entry.sensor != entry.sensor
                || item.entry.clock.abs_diff(entry.clock) >= DUPLICATE_WINDOW_SECONDS
        });
        self.pending.push(Pending {
            entry,
            sensor_sent: false,
        });
        if self.pending.len() > MAX_PENDING_READINGS {
            self.pending
                .sort_by_key(|item| (item.entry.instant(), item.entry.clock));
            let excess = self.pending.len() - MAX_PENDING_READINGS;
            self.pending.drain(..excess);
        }
        self.update_pending_count();
    }

    fn record_entry(&mut self, entry: &Entry) {
        let prior = self
            .shared
            .store
            .lock()
            .unwrap()
            .latest_clock(&entry.sensor);
        if self.store(entry) && self.mqtt_config().is_some() {
            self.cursor.seed(entry.sensor, prior.unwrap_or(0));
            self.queue_entry(entry.clone());
        }
    }

    /// records a live reading against the wall clock `now`.
    pub fn record_reading(&mut self, reading: &Reading, now: u64) -> Entry {
        if now >= MIN_VALID_UNIX {
            let base = (now - u64::from(reading.clock)) as u32;
            let mut store = self.shared.store.lock().unwrap();
            store.identify(self.sensor, [0; 8], base);
        }
        let clock = reading.measured_at();
        let entry = Entry {
            sensor: self.sensor,
            clock,
            time: self.time_of(clock),
            glucose: reading.glucose,
            state: reading.state,
            trend: reading.trend,
            backfill: false,
        };
        self.record_entry(&entry);
        entry
    }

    pub fn record_backfill(&mut self, record: &BackfillRecord) -> Entry {
        let entry = Entry {
            sensor: self.sensor,
            clock: record.clock,
            time: self.time_of(record.clock),
            glucose: Some(record.glucose),
            state: record.state,
            trend: record.trend,
            backfill: true,
        };
        self.record_entry(&entry);
        entry
    }

    /// whether `entry` is the newest stored reading for its sensor or owner,
    /// so backfilled readings never overwrite the broker's retained latest value.
    fn is_latest(shared: &Shared, entry: &Entry, person: bool) -> bool {
        let store = shared.store.lock().unwrap();
        if !person {
            return store.latest_clock(&entry.sensor) == Some(entry.clock);
        }
        let settings = shared.settings.lock().unwrap();
        let owner = settings.people.owner(&entry.sensor);
        let owned: Vec<SensorId> = store
            .sensors()
            .into_iter()
            .filter(|s| settings.people.owner(&s.id) == owner)
            .map(|s| s.id)
            .collect();
        store
            .latest(Some(&owned))
            .is_some_and(|latest| latest.sensor == entry.sensor && latest.clock == entry.clock)
    }

    fn publish_item(shared: &Shared, connection: &mut Connection, item: &mut Pending) -> bool {
        let payload = item.entry.to_mqtt_json();
        if !item.sensor_sent {
            let message = Message {
                topic: Self::topic(shared, &item.entry, false),
                payload: payload.clone(),
                retain: Self::is_latest(shared, &item.entry, false),
            };
            if connection.publish(&message).is_err() {
                return false;
            }
            item.sensor_sent = true;
        }
        let message = Message {
            topic: Self::topic(shared, &item.entry, true),
            payload,
            retain: Self::is_latest(shared, &item.entry, true),
        };
        connection.publish(&message).is_ok()
    }

    /// delivers queued readings in chronological order on the glucose topics.
    /// anything unconfirmed stays queued for the next flush, so a broker outage
    /// does not lose readings.
    pub fn flush(&mut self) {
        let ingested: Vec<Ingested> = self.shared.ingested.lock().unwrap().drain(..).collect();
        let Some(config) = self.mqtt_config() else {
            self.pending.clear();
            self.update_pending_count();
            return;
        };
        for item in ingested {
            self.cursor.seed(item.entry.sensor, item.prior.unwrap_or(0));
            self.queue_entry(item.entry);
        }
        let known: Vec<SensorId> = self
            .shared
            .store
            .lock()
            .unwrap()
            .sensors()
            .into_iter()
            .map(|s| s.id)
            .collect();
        self.pending
            .retain(|item| known.contains(&item.entry.sensor));
        self.cursor.retain_sensors(&known);
        if self.pending.is_empty() {
            self.update_pending_count();
            return;
        }
        self.pending
            .sort_by_key(|item| (item.entry.instant(), item.entry.clock));
        let client_id = format!("nanodrip-{}", self.shared.device);
        let opened = Connection::open(
            &config.address,
            &client_id,
            config.user.as_deref(),
            config.password.as_deref(),
        );
        if let Ok(mut connection) = opened {
            while !self.pending.is_empty() {
                if !Self::publish_item(&self.shared, &mut connection, &mut self.pending[0]) {
                    break;
                }
                let done = self.pending.remove(0);
                self.cursor.advance(done.entry.sensor, done.entry.clock);
            }
            connection.close();
        }
        self.update_pending_count();
    }
}
