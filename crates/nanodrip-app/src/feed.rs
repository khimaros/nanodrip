//! turns session results into history and queued mqtt messages.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nanodrip_core::{BackfillRecord, Reading};

use crate::log::{Flash, Log};
use crate::mqtt::{Connection, Message};
use crate::settings::{MqttConfig, Settings};
use crate::store::{hex_id, Entry, SensorId, SensorName, Store};
use crate::tags::Tags;

/// one day at the five minute cadence; older unsent values are dropped.
const MAX_PENDING: usize = 288;
/// a wall clock before this has not been set yet.
pub(crate) const MIN_VALID_UNIX: u64 = 1_600_000_000;

#[derive(Default)]
pub struct HistoryLog {
    pub(crate) ring: Option<Log<Box<dyn Flash + Send>>>,
    pub(crate) unsaved: Vec<Entry>,
}

/// state read by the web ui while the ble side keeps writing.
#[derive(Default)]
pub struct Shared {
    pub device: String,
    pub store: Mutex<Store>,
    pub log: Mutex<HistoryLog>,
    pub tags: Mutex<Tags>,
    pub history_epoch: AtomicUsize,
    pub pending: AtomicUsize,
    pub free_memory: AtomicUsize,
    pub free_internal: AtomicUsize,
    pub settings: Mutex<Settings>,
    pub last_error: Mutex<Option<&'static str>>,
}

impl Shared {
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

pub struct Feed {
    shared: Arc<Shared>,
    queue: VecDeque<Message>,
    sensor: SensorId,
    /// the sensor had nothing before this reading. kept in memory only, since
    /// finding out again after a reboot costs one empty request.
    history_floor: Option<(SensorId, u32, usize)>,
}

impl Feed {
    pub fn new(device: &str) -> Self {
        let shared = Shared {
            device: device.to_string(),
            ..Shared::default()
        };
        Self {
            shared: Arc::new(shared),
            queue: VecDeque::new(),
            sensor: [0; 6],
            history_floor: None,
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
    fn topic(&self, entry: &Entry, kind: &str, person: bool) -> String {
        let device = &self.shared.device;
        if !person {
            return format!("nanodrip/{device}/{}/{kind}", hex_id(&entry.sensor));
        }
        let settings = self.shared.settings.lock().unwrap();
        let people = &settings.people;
        let name = people
            .person(people.owner(&entry.sensor))
            .map_or("", |p| &p.name);
        format!("nanodrip/{device}/person/{name}/{kind}")
    }

    fn enqueue(&mut self, entry: &Entry, topic: String, retain: bool) {
        if self.mqtt_config().is_none() {
            return;
        }
        if self.queue.len() == MAX_PENDING {
            self.queue.pop_front();
        }
        self.queue.push_back(Message {
            topic,
            payload: entry.to_json(),
            retain,
        });
        self.shared
            .pending
            .store(self.queue.len(), Ordering::Relaxed);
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
        if self.store(&entry) {
            for person in [false, true] {
                let topic = self.topic(&entry, "glucose", person);
                self.enqueue(&entry, topic, true);
            }
        }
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
        if self.store(&entry) {
            let topic = self.topic(&entry, "backfill", false);
            self.enqueue(&entry, topic, false);
        }
        entry
    }

    /// delivers queued messages in order. anything unconfirmed stays queued
    /// for the next flush, so a broker outage does not lose readings.
    pub fn flush(&mut self) {
        let Some(config) = self.mqtt_config() else {
            return;
        };
        if self.queue.is_empty() {
            return;
        }
        let client_id = format!("nanodrip-{}", self.shared.device);
        let opened = Connection::open(
            &config.address,
            &client_id,
            config.user.as_deref(),
            config.password.as_deref(),
        );
        if let Ok(mut connection) = opened {
            while let Some(message) = self.queue.front() {
                if connection.publish(message).is_err() {
                    break;
                }
                self.queue.pop_front();
            }
            connection.close();
        }
        self.shared
            .pending
            .store(self.queue.len(), Ordering::Relaxed);
    }
}
