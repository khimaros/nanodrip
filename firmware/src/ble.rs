//! ble glue: finds a paired sensor, then runs a nanodrip-core session over gatt.
//! write pacing and subscription order follow xdrip, as sensors are picky.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bstr::ByteSlice;
use esp32_nimble::enums::{AuthReq, SecurityIOCap};
use esp32_nimble::utilities::BleUuid;
use esp32_nimble::{uuid128, BLEClient, BLEDevice, BLERemoteCharacteristic, BLEScan};
use esp_idf_svc::hal::task::block_on;
use esp_idf_svc::sys::{
    esp_get_free_heap_size, esp_restart, esp_timer_get_time, heap_caps_get_free_size,
    heap_caps_get_largest_free_block, MALLOC_CAP_INTERNAL,
};
use nanodrip_app::{Feed, MqttCursor, Pairing, People, SensorId, SensorName, Settings};
use nanodrip_core::{Action, Channel, Session};
use rand_core::OsRng;

use crate::net::Network;
use crate::persist::Persist;

const SERVICE: BleUuid = uuid128!("f8083532-849e-531c-c594-30f1f86a4ea5");
const CONTROL: BleUuid = uuid128!("f8083534-849e-531c-c594-30f1f86a4ea5");
const AUTH: BleUuid = uuid128!("f8083535-849e-531c-c594-30f1f86a4ea5");
const BACKFILL: BleUuid = uuid128!("f8083536-849e-531c-c594-30f1f86a4ea5");
const EXTRA: BleUuid = uuid128!("f8083538-849e-531c-c594-30f1f86a4ea5");
const NAME_PREFIXES: [&str; 3] = ["DXCM", "DX01", "DX02"];

/// bounds how long a change made in the web ui waits for a scan to end.
const SCAN_MS: i32 = 10_000;
const SCAN_INTERVAL_MS: u16 = 100;
const SCAN_WINDOW_MS: u16 = 99;
const CHUNK_GAP: Duration = Duration::from_millis(40);
const AFTER_DATA_GAP: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(250);
/// time allowed for the sensor to answer while authenticating.
const HANDSHAKE_IDLE: Duration = Duration::from_secs(15);
/// silence after a reading means the sensor has nothing more to send.
const DATA_IDLE: Duration = Duration::from_secs(3);
/// a sensor stops advertising for a while once it has been served, so it is
/// left alone while scans go on for anyone else's.
const AFTER_SESSION: Duration = Duration::from_secs(60);
/// a sensor that failed a waiting code is likely someone else's new one, so
/// that code is not tried on it again for this long.
const AFTER_REFUSAL: Duration = Duration::from_secs(900);
const UNPAIRED_WAIT: Duration = Duration::from_secs(5);

/// a session and a full walk back take a few minutes at most.
const WATCHDOG_LIMIT_SECONDS: u32 = 600;
/// the sensor sends every 5 minutes. scans have gone on missing it for most of
/// an hour while a reboot found it within seconds.
const READING_LIMIT_SECONDS: u32 = 1800;
const WATCHDOG_POLL: Duration = Duration::from_secs(30);
const WATCHDOG_STACK: usize = 3072;

type Event = (Channel, Vec<u8>);

static LAST_CYCLE_SECONDS: AtomicU32 = AtomicU32::new(0);
static LAST_READING_SECONDS: AtomicU32 = AtomicU32::new(0);

fn uptime_seconds() -> u32 {
    (unsafe { esp_timer_get_time() } / 1_000_000) as u32
}

fn mark(moment: &AtomicU32) {
    moment.store(uptime_seconds(), Ordering::Relaxed);
}

/// saturates, as the loop may mark a moment after the watchdog read the time.
fn seconds_since(moment: &AtomicU32) -> u32 {
    uptime_seconds().saturating_sub(moment.load(Ordering::Relaxed))
}

/// restarts the board if the radio loop stops, since some BLE calls can wait
/// forever, or if it runs without readings, as scans can stop seeing a sensor
/// that is there. readings are saved after each session, and the sensor
/// refills the rest. a sensor that is truly away costs a reboot per limit.
pub fn start_watchdog() -> Result<()> {
    mark(&LAST_CYCLE_SECONDS);
    mark(&LAST_READING_SECONDS);
    std::thread::Builder::new()
        .stack_size(WATCHDOG_STACK)
        .spawn(|| loop {
            sleep(WATCHDOG_POLL);
            let silent = seconds_since(&LAST_CYCLE_SECONDS);
            if silent > WATCHDOG_LIMIT_SECONDS {
                log::error!("radio loop silent for {silent} s, restarting");
                unsafe { esp_restart() };
            }
            let unread = seconds_since(&LAST_READING_SECONDS);
            if unread > READING_LIMIT_SECONDS {
                log::error!("no reading for {unread} s, restarting");
                unsafe { esp_restart() };
            }
        })?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

struct Link {
    auth: BLERemoteCharacteristic,
    extra: BLERemoteCharacteristic,
    control: BLERemoteCharacteristic,
    backfill: BLERemoteCharacteristic,
    events: Sender<Event>,
    secured: bool,
    data_ready: bool,
    sent_extra: bool,
}

async fn subscribe(
    characteristic: &mut BLERemoteCharacteristic,
    channel: Channel,
    events: &Sender<Event>,
) -> Result<()> {
    let events = events.clone();
    log::info!("subscribe {channel:?}: {:?}", characteristic.properties());
    characteristic.on_notify(move |data| {
        let _ = events.send((channel, data.to_vec()));
    });
    // the mode is fixed per channel, as xdrip does it, even where both exist
    match channel {
        Channel::Auth | Channel::Control => characteristic.subscribe_indicate(true).await?,
        Channel::Extra | Channel::Backfill => characteristic.subscribe_notify(true).await?,
    }
    Ok(())
}

impl Link {
    async fn open(client: &mut BLEClient, events: Sender<Event>) -> Result<Self> {
        let service = client.get_service(SERVICE).await?;
        let auth = service.get_characteristic(AUTH).await?.clone();
        let extra = service.get_characteristic(EXTRA).await?.clone();
        let control = service.get_characteristic(CONTROL).await?.clone();
        let backfill = service.get_characteristic(BACKFILL).await?.clone();
        let mut link = Self {
            auth,
            extra,
            control,
            backfill,
            events,
            secured: false,
            data_ready: false,
            sent_extra: false,
        };
        subscribe(&mut link.extra, Channel::Extra, &link.events).await?;
        subscribe(&mut link.auth, Channel::Auth, &link.events).await?;
        Ok(link)
    }

    /// the data characteristics require an encrypted link. android restores
    /// that by itself on a bonded device; here it has to be asked for.
    async fn prepare_data(&mut self, client: &mut BLEClient) -> Result<()> {
        if !self.secured {
            client.secure_connection().await?;
            self.secured = true;
        }
        subscribe(&mut self.control, Channel::Control, &self.events).await?;
        subscribe(&mut self.backfill, Channel::Backfill, &self.events).await?;
        self.data_ready = true;
        Ok(())
    }

    async fn write(&mut self, client: &mut BLEClient, channel: Channel, data: &[u8]) -> Result<()> {
        log::info!("tx {channel:?} {} bytes opcode {:02x}", data.len(), data[0]);
        match channel {
            Channel::Extra => {
                self.extra.write_value(data, false).await?;
                self.sent_extra = true;
                sleep(CHUNK_GAP);
            }
            Channel::Auth => {
                if self.sent_extra {
                    sleep(AFTER_DATA_GAP);
                    self.sent_extra = false;
                }
                self.auth.write_value(data, true).await?;
            }
            Channel::Control => {
                if !self.data_ready {
                    self.prepare_data(client).await?;
                }
                self.control.write_value(data, true).await?;
            }
            Channel::Backfill => return Err(anyhow!("backfill is read only")),
        }
        Ok(())
    }
}

pub struct Radio {
    ble: &'static mut BLEDevice,
    feed: Feed,
    persist: Persist,
    network: Network,
    saved: Settings,
    saved_cursor: MqttCursor,
    /// the pairing and sensor of the session under way.
    pairing: Option<(Pairing, SensorId)>,
    rested: Vec<(SensorId, Instant)>,
    refused: Vec<(SensorId, Pairing, Instant)>,
}

impl Radio {
    pub fn new(
        ble: &'static mut BLEDevice,
        feed: Feed,
        persist: Persist,
        network: Network,
        saved: Settings,
        saved_cursor: MqttCursor,
    ) -> Self {
        Self {
            ble,
            feed,
            persist,
            network,
            saved,
            saved_cursor,
            pairing: None,
            rested: Vec::new(),
            refused: Vec::new(),
        }
    }

    fn configure(&mut self) {
        self.ble
            .security()
            .set_auth(AuthReq::Bond | AuthReq::Sc)
            .set_io_cap(SecurityIOCap::NoInputNoOutput);
    }

    /// a failed save loses nothing for now: the sensor can backfill the gap.
    fn save_history(&mut self) {
        if let Err(error) = self.feed.save_history() {
            log::error!("saving history failed: {error}");
        }
    }

    fn save_mqtt_cursor(&mut self) {
        let cursor = self.feed.mqtt_cursor().clone();
        if cursor != self.saved_cursor {
            if let Err(error) = self.persist.save_mqtt_cursor(&cursor) {
                log::error!("saving mqtt cursor failed: {error}");
            } else {
                self.saved_cursor = cursor;
            }
        }
    }

    /// applies changes made through the web ui, returning the current settings.
    fn sync_settings(&mut self) -> Result<Settings> {
        let settings = self.feed.shared().settings.lock().unwrap().clone();
        if settings != self.saved {
            self.persist.save_settings(&settings)?;
            let wifi = (&settings.wifi_ssid, &settings.wifi_pass);
            if wifi != (&self.saved.wifi_ssid, &self.saved.wifi_pass) {
                self.network
                    .select(settings.wifi_ssid.as_deref(), &settings.wifi_pass)?;
            }
            self.forget_bonds(&settings);
            self.saved = settings.clone();
        }
        Ok(settings)
    }

    /// drops the bonds of sensors no pairing holds any more, so pairing one
    /// of them again starts clean.
    fn forget_bonds(&self, settings: &Settings) {
        let pairings = &settings.people.pairings;
        let held = |sensor: SensorId| pairings.iter().any(|p| p.sensor == Some(sensor));
        let Ok(bonded) = self.ble.bonded_addresses() else {
            return;
        };
        for address in bonded.iter().filter(|a| !held(a.as_be_bytes())) {
            if let Err(error) = self.ble.delete_bond(address) {
                log::warn!("dropping a bond failed: {error:?}");
            }
        }
    }

    /// scans for any paired sensor that is not resting, or for a new sensor
    /// while a code waits for one, with the pairing to try on it.
    async fn find_sensor(
        &mut self,
        people: &People,
    ) -> Result<Option<(esp32_nimble::BLEAddress, SensorName, Pairing)>> {
        self.rested.retain(|(_, at)| at.elapsed() < AFTER_SESSION);
        self.refused.retain(|(_, _, at)| at.elapsed() < AFTER_REFUSAL);
        let (rested, refused) = (&self.rested, &self.refused);
        let mut scan = BLEScan::new();
        // nothing promises the controller clears its duplicate list between
        // scans, and a sensor left on it is never reported. a few sensors are
        // all this looks for, so the extra reports cost little.
        let found = scan
            .active_scan(true)
            .filter_duplicates(false)
            .interval(SCAN_INTERVAL_MS)
            .window(SCAN_WINDOW_MS)
            .start(self.ble, SCAN_MS, |device, data| {
                let address = device.addr();
                let id = address.as_be_bytes();
                if rested.iter().any(|(sensor, _)| *sensor == id) {
                    return None;
                }
                let name = data.name();
                let bound = people.pairings.iter().any(|p| p.sensor == Some(id));
                let advertising = name.as_ref().is_some_and(|name| {
                    NAME_PREFIXES.iter().any(|prefix| name.starts_with_str(prefix))
                });
                if !bound && !advertising {
                    return None;
                }
                let tried = |p: &Pairing| refused.iter().any(|(s, held, _)| *s == id && held == p);
                let pairing = people.pairing_for(&id, tried)?;
                let mut sensor_name = [0; 8];
                if let Some(name) = &name {
                    let size = name.len().min(sensor_name.len());
                    sensor_name[..size].copy_from_slice(&name.as_bytes()[..size]);
                    if !bound {
                        log::info!("advertising sensor: {name} at {address:?}");
                    }
                }
                Some((address, sensor_name, people.pairings[pairing].clone()))
            })
            .await?;
        Ok(found)
    }

    /// how long nothing can be found: while every pairing has its sensor and
    /// all of them rest, scanning would only slow the WiFi down.
    fn idle(&self, people: &People) -> Duration {
        let rest_of = |p: &Pairing| {
            let rested = self.rested.iter().find(|(sensor, _)| p.sensor == Some(*sensor));
            rested.map(|(_, at)| AFTER_SESSION.saturating_sub(at.elapsed()))
        };
        let rests: Option<Vec<Duration>> = people.pairings.iter().map(rest_of).collect();
        rests.and_then(|rests| rests.into_iter().min()).unwrap_or(Duration::ZERO)
    }

    fn change_pairing(&self, change: impl FnOnce(&mut People, &Pairing, SensorId)) {
        if let Some((pairing, sensor)) = &self.pairing {
            change(&mut self.feed.shared().settings.lock().unwrap().people, pairing, *sensor);
        }
    }

    /// handles one action, returning follow-up actions and whether to stop.
    async fn apply(
        &mut self,
        action: Action,
        link: &mut Link,
        client: &mut BLEClient,
        session: &mut Session,
    ) -> Result<(Vec<Action>, bool)> {
        match action {
            Action::Write(channel, data) => link.write(client, channel, &data).await?,
            Action::RequestBond => {
                client.secure_connection().await?;
                link.secured = true;
                return Ok((session.on_bonded(), false));
            }
            Action::SaveKey(key) => {
                self.change_pairing(|people, pairing, sensor| people.bind(pairing, sensor, key))
            }
            Action::ClearKey => {
                self.change_pairing(|people, pairing, _| people.clear_key(pairing))
            }
            Action::Reading(reading) => {
                mark(&LAST_READING_SECONDS);
                let entry = self.feed.record_reading(&reading, unix_now());
                log::info!("reading {}", entry.to_json());
            }
            Action::Backfill(record) => {
                self.feed.record_backfill(&record);
            }
            Action::HistoryExhausted => {
                log::info!("no older history, oldest reading is {:?}", self.feed.oldest());
                self.feed.history_exhausted();
            }
            Action::Fail(error) => {
                log::warn!("session failed: {}", error.name());
                self.feed.set_error(Some(error.name()));
                if let Some((pairing, sensor)) = self.pairing.clone() {
                    if pairing.sensor.is_none() {
                        self.refused.push((sensor, pairing, Instant::now()));
                    }
                }
            }
            Action::Disconnect => return Ok((Vec::new(), true)),
        }
        Ok((Vec::new(), false))
    }

    async fn drive(
        &mut self,
        client: &mut BLEClient,
        link: &mut Link,
        session: &mut Session,
        events: &Receiver<Event>,
    ) -> Result<()> {
        let mut queue: VecDeque<Action> = session.on_connected(&mut OsRng).into();
        let mut last_activity = Instant::now();
        let mut idle_limit = HANDSHAKE_IDLE;
        while client.connected() {
            while let Some(action) = queue.pop_front() {
                if matches!(action, Action::Reading(_)) {
                    idle_limit = DATA_IDLE;
                }
                let (follow_up, stop) = self.apply(action, link, client, session).await?;
                if stop {
                    return Ok(());
                }
                queue.extend(follow_up);
            }
            match events.recv_timeout(POLL) {
                Ok((channel, data)) => {
                    let opcode = data.first().copied().unwrap_or(0);
                    if channel != Channel::Backfill {
                        log::info!("rx {channel:?} {} bytes opcode {opcode:02x}", data.len());
                    }
                    last_activity = Instant::now();
                    queue.extend(session.on_rx(&mut OsRng, channel, &data));
                }
                Err(RecvTimeoutError::Timeout) if last_activity.elapsed() > idle_limit => {
                    last_activity = Instant::now();
                    queue.extend(session.on_idle());
                }
                Err(_) => {}
            }
        }
        Err(anyhow!("sensor disconnected"))
    }

    async fn exchange(
        &mut self,
        address: &esp32_nimble::BLEAddress,
        session: &mut Session,
    ) -> Result<()> {
        let mut client = self.ble.new_client();
        client.connect(address).await?;
        let (sender, events) = channel();
        let mut link = Link::open(&mut client, sender).await?;
        let result = self.drive(&mut client, &mut link, session, &events).await;
        if client.connected() {
            let _ = client.disconnect();
        }
        result
    }

    async fn cycle(&mut self) -> Result<Duration> {
        let settings = self.sync_settings()?;
        if !settings.paired() {
            // nothing to read over ble yet, so pairing does not start out overdue
            mark(&LAST_READING_SECONDS);
            let error = (!settings.people.has_nightscout()).then_some("unpaired");
            self.feed.set_error(error);
            return Ok(UNPAIRED_WAIT);
        }
        let found = self.find_sensor(&settings.people).await?;
        let Some((address, name, pairing)) = found else {
            if self.rested.is_empty() {
                self.feed.set_error(Some("not-found"));
            }
            return Ok(self.idle(&settings.people));
        };
        let Some(mut config) = settings.config(&pairing) else {
            return Ok(UNPAIRED_WAIT);
        };
        log::info!("sensor found");
        let sensor = address.as_be_bytes();
        self.feed.set_error(None);
        self.feed.select_sensor(sensor, name);
        config.last_seen = self.feed.last_seen();
        config.oldest = self.feed.oldest();
        self.pairing = Some((pairing, sensor));
        let mut session = Session::new(config);
        if let Err(error) = self.exchange(&address, &mut session).await {
            log::warn!("session ended: {error}");
            self.feed.set_error(Some("ble"));
        }
        self.pairing = None;
        self.rested.push((sensor, Instant::now()));
        let people = self.feed.shared().settings.lock().unwrap().people.clone();
        Ok(self.idle(&people))
    }

    /// internal RAM is reported apart, as PSRAM would hide it running out.
    fn report_memory(&self) {
        let free = unsafe { esp_get_free_heap_size() } as usize;
        let internal = unsafe { heap_caps_get_free_size(MALLOC_CAP_INTERNAL) };
        let largest = unsafe { heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL) };
        log::info!("memory free {free}, internal {internal}, largest internal {largest}");
        let shared = self.feed.shared();
        shared.free_memory.store(free, Ordering::Relaxed);
        shared.free_internal.store(internal, Ordering::Relaxed);
    }

    /// serves sensors forever.
    pub fn run(mut self) -> ! {
        self.configure();
        loop {
            let wait = block_on(self.cycle()).unwrap_or_else(|error| {
                log::error!("cycle failed: {error}");
                UNPAIRED_WAIT
            });
            self.save_history();
            self.network.ensure();
            self.feed.flush();
            self.save_mqtt_cursor();
            self.report_memory();
            mark(&LAST_CYCLE_SECONDS);
            sleep(wait);
        }
    }
}
