//! host binary exposing nanodrip over stdin/stdout, which is the seam the
//! python end-to-end tests drive. each command is answered with zero or more
//! event lines followed by "ok".

use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::{self, BufRead, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use nanodrip_app::{
    serve, Feed, Flash, Log, MqttConfig, MqttCursor, Pairing, People, SensorId, SensorName,
    Settings, SECTOR_SIZE,
};
use nanodrip_core::{Action, Channel, Session};
use rand_core::OsRng;

const DEFAULT_DEVICE: &str = "sim";
const DEFAULT_LOG_SECTORS: u32 = 64;
const DEFAULT_TAG_SECTORS: u32 = 4;
const ERASED: u8 = 0xFF;

/// flash emulated by a file, padded out so a shorter image can be used as one.
struct FileFlash {
    file: File,
    sectors: u32,
    fail_writes: bool,
}

impl FileFlash {
    fn open(path: &Path, sectors: u32) -> io::Result<Self> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let size = sectors as usize * SECTOR_SIZE;
        let held = file.seek(SeekFrom::End(0))? as usize;
        file.write_all(&vec![ERASED; size.saturating_sub(held)])?;
        Ok(Self {
            file,
            sectors,
            fail_writes: false,
        })
    }
}

impl Flash for FileFlash {
    fn sectors(&self) -> u32 {
        self.sectors
    }

    fn read(&self, at: u32, data: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(data, u64::from(at))
    }

    fn write(&mut self, at: u32, data: &[u8]) -> io::Result<()> {
        if self.fail_writes {
            return Err(io::Error::other("simulated write failure"));
        }
        self.file.write_all_at(data, u64::from(at))
    }

    fn erase(&mut self, sector: u32) -> io::Result<()> {
        if self.fail_writes {
            return Err(io::Error::other("simulated erase failure"));
        }
        let at = u64::from(sector) * SECTOR_SIZE as u64;
        self.file.write_all_at(&[ERASED; SECTOR_SIZE], at)
    }
}

fn to_hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).expect("hex input"))
        .collect()
}

fn parse_args() -> HashMap<String, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (pairs, _) = args.as_chunks::<2>();
    pairs
        .iter()
        .map(|[name, value]| (name.trim_start_matches('-').to_string(), value.clone()))
        .collect()
}

/// people saved by an earlier run, as the board keeps them in nvs, or else a
/// first person paired with `--code`.
fn initial_people(args: &HashMap<String, String>) -> People {
    let saved = args
        .get("settings-file")
        .and_then(|path| fs::read_to_string(path).ok());
    saved.map_or_else(
        || {
            let mut people = People::default();
            if let Some(code) = args.get("code") {
                people.pair(0, code);
            }
            people
        },
        |text| People::decode(&text),
    )
}

fn initial_settings(args: &HashMap<String, String>) -> Settings {
    let part = |name: &str| args.get(name).map(|hex| from_hex(hex)).unwrap_or_default();
    Settings {
        people: initial_people(args),
        part_a: part("part-a"),
        part_b: part("part-b"),
        part_c: part("part-c"),
        mqtt: args.get("mqtt").map(|address| MqttConfig {
            address: address.clone(),
            user: args.get("mqtt-user").cloned(),
            password: args.get("mqtt-pass").cloned(),
        }),
        ..Settings::default()
    }
}

fn build_feed(args: &HashMap<String, String>) -> Feed {
    let device = args.get("device").map_or(DEFAULT_DEVICE, String::as_str);
    let feed = Feed::new(device);
    *feed.shared().settings.lock().unwrap() = initial_settings(args);
    if let Some(capacity) = args.get("history-capacity") {
        let capacity = capacity.parse().expect("history-capacity");
        feed.shared().store.lock().unwrap().set_capacity(capacity);
    }
    feed
}

/// opens the log in `--history-dir` and loads what it holds into the feed.
fn open_log(args: &HashMap<String, String>, feed: &Feed) {
    let Some(dir) = args.get("history-dir").map(Path::new) else {
        return;
    };
    fs::create_dir_all(dir).expect("create history dir");
    let sectors = args
        .get("log-sectors")
        .map_or(DEFAULT_LOG_SECTORS, |v| v.parse().expect("log-sectors"));
    let flash = FileFlash::open(&dir.join("log.bin"), sectors).expect("open log");
    let mut log = Log::new(Box::new(flash) as Box<dyn Flash + Send>);
    let shared = feed.shared();
    log.load(&mut shared.store.lock().unwrap())
        .expect("load log");
    shared.attach_log(log);
    let sectors = args
        .get("tag-sectors")
        .map_or(DEFAULT_TAG_SECTORS, |v| v.parse().expect("tag-sectors"));
    let mut flash = FileFlash::open(&dir.join("tags.bin"), sectors).expect("open tags");
    flash.fail_writes = args.get("tags-fail-write").is_some_and(|v| v == "true");
    let mut tags = shared.tags.lock().unwrap();
    tags.attach(Box::new(flash)).expect("load tags");
}

fn parse_id(text: Option<&str>) -> SensorId {
    text.map_or([0; 6], |hex| from_hex(hex).try_into().expect("sensor id"))
}

fn parse_name(text: Option<&str>) -> SensorName {
    let mut name = [0; 8];
    let text = text.unwrap_or("").as_bytes();
    name[..text.len()].copy_from_slice(text);
    name
}

fn channel_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Auth => "auth",
        Channel::Extra => "extra",
        Channel::Control => "control",
        Channel::Backfill => "backfill",
    }
}

fn channel_from(name: &str) -> Channel {
    match name {
        "auth" => Channel::Auth,
        "extra" => Channel::Extra,
        "control" => Channel::Control,
        "backfill" => Channel::Backfill,
        other => panic!("unknown channel {other}"),
    }
}

struct Host {
    feed: Feed,
    session: Option<Session>,
    settings_file: Option<String>,
    saved: People,
    cursor_file: Option<PathBuf>,
    saved_cursor: MqttCursor,
    /// the pairing and sensor of the current session.
    pairing: Option<(Pairing, SensorId)>,
    /// sensors that refused a waiting pairing's code.
    tried: Vec<(SensorId, Pairing)>,
    last_seen: Option<u32>,
    now: Option<u64>,
}

impl Host {
    fn with_people<T>(&self, change: impl FnOnce(&mut People) -> T) -> T {
        change(&mut self.feed.shared().settings.lock().unwrap().people)
    }

    fn save_people(&mut self) {
        let people = self.with_people(|people| people.clone());
        if people != self.saved {
            if let Some(path) = &self.settings_file {
                fs::write(path, people.encode()).expect("write settings file");
            }
            self.saved = people;
        }
    }

    fn save_mqtt_cursor(&mut self) {
        let cursor = self.feed.mqtt_cursor();
        if *cursor != self.saved_cursor {
            if let Some(path) = &self.cursor_file {
                fs::write(path, cursor.encode()).expect("write mqtt cursor");
            }
            self.saved_cursor = cursor.clone();
        }
    }

    fn save_history(&mut self) {
        self.feed.save_history().expect("write log");
    }

    fn now(&self) -> u64 {
        self.now.unwrap_or_else(|| {
            let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
            elapsed.expect("clock after epoch").as_secs()
        })
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Write(channel, data) => {
                println!("tx {} {}", channel_name(channel), to_hex(&data))
            }
            Action::RequestBond => println!("bond"),
            Action::SaveKey(key) => {
                if let Some((pairing, sensor)) = self.pairing.clone() {
                    self.with_people(|people| people.bind(&pairing, sensor, key));
                }
            }
            Action::ClearKey => {
                if let Some((pairing, _)) = self.pairing.clone() {
                    self.with_people(|people| people.clear_key(&pairing));
                }
            }
            Action::Reading(reading) => {
                let now = self.now();
                let entry = self.feed.record_reading(&reading, now);
                println!("reading {}", entry.to_json());
            }
            Action::Backfill(record) => {
                println!("backfill {}", self.feed.record_backfill(&record).to_json())
            }
            Action::HistoryExhausted => self.feed.history_exhausted(),
            Action::Fail(error) => self.report(error.name()),
            Action::Disconnect => println!("disconnect"),
        }
    }

    /// a waiting pairing that fails on a sensor is not tried on it again, as
    /// the sensor may be someone else's.
    fn report(&mut self, error: &'static str) {
        self.feed.set_error(Some(error));
        if let Some((pairing, sensor)) = self.pairing.clone() {
            if pairing.sensor.is_none() {
                self.tried.push((sensor, pairing));
            }
        }
        println!("fail {error}");
    }

    /// starts a connection to a sensor with the pairing that fits it.
    fn connect(&mut self, id: SensorId, name: SensorName) -> Vec<Action> {
        let settings = self.feed.shared().settings.lock().unwrap().clone();
        let people = &settings.people;
        let tried = |p: &Pairing| self.tried.iter().any(|t| t.0 == id && t.1 == *p);
        let pairing = people
            .pairing_for(&id, tried)
            .map(|at| people.pairings[at].clone());
        self.pairing = None;
        self.session = None;
        let Some(pairing) = pairing else {
            self.report(if settings.paired() {
                "not-found"
            } else {
                "unpaired"
            });
            return Vec::new();
        };
        self.feed.select_sensor(id, name);
        self.feed.set_error(None);
        let Some(mut config) = settings.config(&pairing) else {
            return Vec::new();
        };
        self.pairing = Some((pairing, id));
        config.last_seen = self.last_seen.or(self.feed.last_seen());
        config.oldest = self.feed.oldest();
        let session = self.session.insert(Session::new(config));
        session.on_connected(&mut OsRng)
    }

    fn dispatch(&mut self, line: &str) -> Vec<Action> {
        let mut words = line.split_whitespace();
        let command = (words.next(), words.next(), words.next());
        if command.0 == Some("connected") {
            return self.connect(parse_id(command.1), parse_name(command.2));
        }
        let Some(session) = self.session.as_mut() else {
            return Vec::new();
        };
        match command {
            (Some("bonded"), ..) => session.on_bonded(),
            (Some("idle"), ..) => session.on_idle(),
            (Some("rx"), Some(channel), Some(data)) => {
                session.on_rx(&mut OsRng, channel_from(channel), &from_hex(data))
            }
            _ => Vec::new(),
        }
    }
}

fn start_web(args: &HashMap<String, String>, host: &Host) {
    let Some(address) = args.get("http") else {
        return;
    };
    let listener = TcpListener::bind(address).expect("bind http");
    println!("http {}", listener.local_addr().expect("http addr").port());
    let shared = host.feed.shared();
    thread::spawn(move || serve(listener, shared));
}

fn main() {
    let args = parse_args();
    let mut feed = build_feed(&args);
    open_log(&args, &feed);
    let cursor_file = args
        .get("history-dir")
        .map(|dir| Path::new(dir).join("mqtt.cursor"));
    let saved_cursor = cursor_file
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .map(|text| MqttCursor::decode(&text))
        .unwrap_or_default();
    feed.load_mqtt_cursor(saved_cursor.clone());
    let mut host = Host {
        feed,
        session: None,
        saved: People::default(),
        settings_file: args.get("settings-file").cloned(),
        cursor_file,
        saved_cursor,
        pairing: None,
        tried: Vec::new(),
        last_seen: args.get("last-seen").map(|v| v.parse().expect("last-seen")),
        now: args.get("now").map(|v| v.parse().expect("now")),
    };
    start_web(&args, &host);
    for line in io::stdin().lock().lines() {
        let line = line.expect("stdin");
        let actions = host.dispatch(&line);
        let ended = actions
            .iter()
            .any(|action| matches!(action, Action::Disconnect | Action::Fail(_)));
        for action in actions {
            host.apply(action);
        }
        host.save_history();
        host.save_people();
        if ended || line.trim() == "flush" {
            host.feed.flush();
        }
        host.save_mqtt_cursor();
        println!("ok");
        io::stdout().flush().expect("stdout");
    }
    // changes made over http while no command came in
    host.save_people();
    host.save_mqtt_cursor();
}
