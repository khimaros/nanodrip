//! headless linux server for nanodrip: nightscout upload ingest, full web ui,
//! file-backed persistence, rust compression-low auto-exclusion, and direct
//! VictoriaMetrics / VictoriaLogs export.

mod http_client;
mod import;
mod metrics;
mod storage;
mod tz;

use std::collections::HashSet;
use std::env;
use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use nanodrip_app::{serve_sized, Entry, Feed, MqttConfig, MqttCursor, People, PersonId, Shared};

const SERVER_WORKERS: usize = 16;

use crate::storage::{DataDir, DEFAULT_LOG_SECTORS, DEFAULT_TAG_SECTORS};

const DEFAULT_DEVICE: &str = "nanodrip";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_SITE: &str = "home";
const DEFAULT_DATA_DIR: &str = "./data";
const LOOP_WAKE: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL: Duration = Duration::from_millis(200);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
    }
}

const USAGE: &str = "\
usage: nanodrip-server <subcommand> [options]

subcommands:
  serve       run http listeners, compression-low auto-tagging, and metrics push
  import      import exported status.json, readings.json, and tags.json
  resync-vm   delete and re-import clean VictoriaMetrics series
  set-secret  set or clear a person's Nightscout API secret
  help        print this message

options (also via NANODRIP_* env vars and TZ):
  --data-dir <path>           state directory (default ./data)
  --device <name>             device name shown in status (default nanodrip)
  --site <name>               VictoriaMetrics site label (default home)
  --tz <iana>                 local timezone for nighttime compression lows
  --ui-listen <addr>          full web ui + /api/* listener (default 127.0.0.1:8160)
  --nightscout-listen <addr>  write-only /api/v1/* Nightscout listener
  --vm-import-url <url>       VictoriaMetrics Prometheus import endpoint
  --vm-delete-url <url>       VictoriaMetrics delete_series endpoint
  --vl-import-url <url>       VictoriaLogs jsonline ingest endpoint
  --log-sectors <n>           log.bin sector count (default 4096)
  --tag-sectors <n>           tags.bin sector count (default 64)
  -V, --version               print version and exit
";

fn wants_help() -> bool {
    env::args()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "help"))
}

fn wants_version() -> bool {
    env::args()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "-V" | "--version"))
}

struct Flags {
    subcommand: String,
    values: Vec<(String, String)>,
}

impl Flags {
    fn parse() -> io::Result<Self> {
        let mut args = env::args().skip(1).peekable();
        let subcommand = match args.peek() {
            Some(first) if !first.starts_with('-') => args.next().unwrap(),
            _ => "serve".to_string(),
        };
        let mut values = Vec::new();
        while let Some(flag) = args.next() {
            let key = flag.trim_start_matches('-').to_string();
            let val = args.next().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("missing value for {flag}"),
                )
            })?;
            values.push((key, val));
        }
        Ok(Self { subcommand, values })
    }

    fn get(&self, key: &str) -> Option<String> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    fn get_or_env(&self, key: &str, env_key: &str) -> Option<String> {
        self.get(key)
            .or_else(|| env::var(env_key).ok().filter(|v| !v.is_empty()))
    }

    fn all(&self, key: &str) -> Vec<String> {
        self.values
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

fn parse_u32(val: Option<String>, default: u32) -> io::Result<u32> {
    match val {
        Some(text) => text.parse::<u32>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid number: {text}"),
            )
        }),
        None => Ok(default),
    }
}

fn open_data_dir(flags: &Flags) -> io::Result<DataDir> {
    let dir = flags
        .get_or_env("data-dir", "NANODRIP_DATA_DIR")
        .unwrap_or_else(|| DEFAULT_DATA_DIR.to_string());
    let log_sectors = parse_u32(
        flags.get_or_env("log-sectors", "NANODRIP_LOG_SECTORS"),
        DEFAULT_LOG_SECTORS,
    )?;
    let tag_sectors = parse_u32(
        flags.get_or_env("tag-sectors", "NANODRIP_TAG_SECTORS"),
        DEFAULT_TAG_SECTORS,
    )?;
    DataDir::new(PathBuf::from(dir), log_sectors, tag_sectors)
}

fn resolve_person(people: &People, selector: &str) -> io::Result<PersonId> {
    if let Ok(id) = selector.parse::<PersonId>() {
        if people.exists(id) {
            return Ok(id);
        }
    }
    for (at, p) in people.people.iter().enumerate() {
        if p.name.eq_ignore_ascii_case(selector) {
            return Ok(at as PersonId);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("unknown person: {selector}"),
    ))
}

fn open_feed(data: &DataDir, device: &str, env_mqtt: Option<MqttConfig>) -> io::Result<Feed> {
    let mut feed = Feed::new(device);
    let shared = feed.shared();
    shared.ble.store(false, Ordering::Relaxed);
    shared.track_recent.store(true, Ordering::Relaxed);
    {
        let mut settings = shared.settings.lock().unwrap();
        settings.people = data.load_people();
        settings.mqtt = data.load_mqtt().or(env_mqtt);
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
    feed.load_mqtt_cursor(data.load_cursor("mqtt.cursor"));
    Ok(feed)
}

fn env_mqtt_config(flags: &Flags) -> Option<MqttConfig> {
    let address = flags.get_or_env("mqtt", "NANODRIP_MQTT")?;
    Some(MqttConfig {
        address,
        user: flags.get_or_env("mqtt-user", "NANODRIP_MQTT_USER"),
        password: flags.get_or_env("mqtt-pass", "NANODRIP_MQTT_PASS"),
    })
}

fn cmd_set_secret(flags: &Flags, data: &DataDir) -> io::Result<()> {
    let selector = flags.get("person").unwrap_or_else(|| "0".to_string());
    let secret = flags
        .get("secret")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --secret"))?;
    let mut people = data.load_people();
    let person = resolve_person(&people, &selector)?;
    if !people.set_nightscout_secret(person, &secret) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or duplicate secret",
        ));
    }
    data.save_people(&people)?;
    eprintln!("updated nightscout secret for person {person}");
    Ok(())
}

fn cmd_resync_vm(flags: &Flags, data: &DataDir) -> io::Result<()> {
    let site = flags
        .get_or_env("site", "NANODRIP_SITE")
        .unwrap_or_else(|| DEFAULT_SITE.to_string());
    let import_url = flags
        .get_or_env("vm-import-url", "NANODRIP_VM_IMPORT_URL")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --vm-import-url"))?;
    let delete_url = flags
        .get_or_env("vm-delete-url", "NANODRIP_VM_DELETE_URL")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --vm-delete-url"))?;
    let feed = open_feed(data, DEFAULT_DEVICE, None)?;
    let shared = feed.shared();
    let mut vm_cursor = data.load_cursor("vm.cursor");
    let targets: Vec<PersonId> = match flags.get("person") {
        Some(sel) => vec![resolve_person(
            &shared.settings.lock().unwrap().people,
            &sel,
        )?],
        None => {
            let count = shared.settings.lock().unwrap().people.people.len();
            (0..count as PersonId).collect()
        }
    };
    let dismissed_all = data.load_dismissed();
    let vm = metrics::VmTarget {
        site: &site,
        import_url: &import_url,
        delete_url: &delete_url,
    };
    for person in targets {
        let dismissed: Vec<u64> = dismissed_all
            .iter()
            .filter(|&&(p, _)| p == person)
            .map(|&(_, t)| t)
            .collect();
        metrics::detect_and_tag_compression_lows(&shared, person, &dismissed)?;
        metrics::resync_vm_person(&shared, person, &vm, &mut vm_cursor)?;
    }
    data.save_cursor("vm.cursor", &vm_cursor)?;
    eprintln!(
        "resynced VictoriaMetrics for {} people",
        shared.settings.lock().unwrap().people.people.len()
    );
    Ok(())
}

struct SyncState {
    site: String,
    device: String,
    vm_import_url: Option<String>,
    vm_delete_url: Option<String>,
    vl_import_url: Option<String>,
    saved_people: People,
    saved_mqtt: Option<MqttConfig>,
    saved_mqtt_cursor: MqttCursor,
    vm_cursor: MqttCursor,
    saved_vm_cursor: MqttCursor,
    unreliable: Vec<Vec<(u32, Option<u32>)>>,
    dismissed: Vec<(PersonId, u64)>,
    pending_vm: Vec<Entry>,
}

impl SyncState {
    fn snapshot_all(shared: &Shared) -> Vec<Vec<(u32, Option<u32>)>> {
        let count = shared.settings.lock().unwrap().people.people.len();
        (0..count as PersonId)
            .map(|p| metrics::unreliable_snapshot(shared, p))
            .collect()
    }

    fn dismissed_for(&self, person: PersonId) -> Vec<u64> {
        self.dismissed
            .iter()
            .filter(|&&(p, _)| p == person)
            .map(|&(_, t)| t)
            .collect()
    }

    fn record_manual_removals(&mut self, data: &DataDir, current: &[Vec<(u32, Option<u32>)>]) {
        let mut changed = false;
        for (at, prev) in self.unreliable.iter().enumerate() {
            let now = current.get(at).map_or(&[][..], Vec::as_slice);
            let person = at as PersonId;
            for item in prev {
                if !now.contains(item) {
                    let entry = (person, u64::from(item.0));
                    if !self.dismissed.contains(&entry) {
                        self.dismissed.push(entry);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            if let Err(err) = data.save_dismissed(&self.dismissed) {
                eprintln!("save dismissed.tsv failed: {err}");
            }
        }
    }

    fn persist_settings(&mut self, data: &DataDir, shared: &Shared) {
        let (people, mqtt) = {
            let settings = shared.settings.lock().unwrap();
            (settings.people.clone(), settings.mqtt.clone())
        };
        if people != self.saved_people {
            if let Err(err) = data.save_people(&people) {
                eprintln!("save people failed: {err}");
            } else {
                self.saved_people = people;
            }
        }
        if mqtt != self.saved_mqtt {
            if let Err(err) = data.save_mqtt(&mqtt) {
                eprintln!("save mqtt failed: {err}");
            } else {
                self.saved_mqtt = mqtt;
            }
        }
    }

    fn sync_once(&mut self, data: &DataDir, feed: &mut Feed) {
        let shared = feed.shared();
        self.persist_settings(data, &shared);

        let recent = shared.take_recent();
        if let Some(vl_url) = &self.vl_import_url {
            if let Err(err) =
                metrics::push_vl_entries(vl_url, &self.device, &self.site, &shared, &recent)
            {
                eprintln!("vl push failed: {err}");
            }
        }
        self.pending_vm.extend(recent);

        let before_detect = Self::snapshot_all(&shared);
        self.record_manual_removals(data, &before_detect);

        // run compression-low detection for all people respecting dismissed lows
        let person_count = shared.settings.lock().unwrap().people.people.len();
        for person in 0..person_count as PersonId {
            let dismissed = self.dismissed_for(person);
            if let Err(err) = metrics::detect_and_tag_compression_lows(&shared, person, &dismissed)
            {
                eprintln!("compression detection failed for person {person}: {err}");
            }
        }

        let current_unreliable = Self::snapshot_all(&shared);
        let mut resynced: HashSet<PersonId> = HashSet::new();
        if let (Some(import_url), Some(delete_url)) = (&self.vm_import_url, &self.vm_delete_url) {
            let vm = metrics::VmTarget {
                site: &self.site,
                import_url,
                delete_url,
            };
            for (at, snap) in current_unreliable.iter().enumerate() {
                let changed = self.unreliable.get(at).is_some_and(|prev| prev != snap);
                if changed {
                    let person = at as PersonId;
                    match metrics::resync_vm_person(&shared, person, &vm, &mut self.vm_cursor) {
                        Ok(()) => {
                            resynced.insert(person);
                        }
                        Err(err) => eprintln!("vm resync failed for person {person}: {err}"),
                    }
                }
            }
        }
        if resynced.len() == current_unreliable.len()
            || self.vm_delete_url.is_none()
            || self.vm_import_url.is_none()
        {
            self.unreliable = current_unreliable;
        } else {
            // keep failed resyncs dirty so the next cycle retries
            if self.unreliable.len() < current_unreliable.len() {
                self.unreliable
                    .resize_with(current_unreliable.len(), Vec::new);
            }
            for (at, snap) in current_unreliable.into_iter().enumerate() {
                if self.unreliable[at] == snap || resynced.contains(&(at as PersonId)) {
                    self.unreliable[at] = snap;
                }
            }
        }

        // drop pending entries for people just fully resynced
        if !resynced.is_empty() {
            let settings = shared.settings.lock().unwrap();
            self.pending_vm
                .retain(|e| !resynced.contains(&settings.people.owner(&e.sensor)));
        }

        if let Some(import_url) = &self.vm_import_url {
            if !self.pending_vm.is_empty() {
                let mut grouped: Vec<(PersonId, Vec<Entry>)> = Vec::new();
                {
                    let settings = shared.settings.lock().unwrap();
                    for entry in &self.pending_vm {
                        let owner = settings.people.owner(&entry.sensor);
                        if let Some((_, list)) = grouped.iter_mut().find(|(p, _)| *p == owner) {
                            list.push(entry.clone());
                        } else {
                            grouped.push((owner, vec![entry.clone()]));
                        }
                    }
                }
                let mut remaining = Vec::new();
                for (person, entries) in grouped {
                    let name = shared
                        .settings
                        .lock()
                        .unwrap()
                        .people
                        .person(person)
                        .map_or_else(String::new, |p| p.name.clone());
                    let stretches = metrics::unreliable_stretches(&shared, person);
                    let lines = metrics::format_prom_lines(&name, &self.site, &entries, &stretches);
                    let pushed = if lines.is_empty() {
                        Ok(())
                    } else {
                        metrics::push_vm_lines(import_url, &lines)
                    };
                    match pushed {
                        Ok(()) => {
                            for e in &entries {
                                self.vm_cursor.advance(e.sensor, e.clock);
                            }
                        }
                        Err(err) => {
                            eprintln!("vm push failed: {err}");
                            remaining.extend(entries);
                        }
                    }
                }
                self.pending_vm = remaining;
            }
        } else {
            self.pending_vm.clear();
        }

        if self.vm_cursor != self.saved_vm_cursor {
            if let Err(err) = data.save_cursor("vm.cursor", &self.vm_cursor) {
                eprintln!("save vm.cursor failed: {err}");
            } else {
                self.saved_vm_cursor = self.vm_cursor.clone();
            }
        }

        feed.flush();
        let mqtt_cursor = feed.mqtt_cursor().clone();
        if mqtt_cursor != self.saved_mqtt_cursor {
            if let Err(err) = data.save_cursor("mqtt.cursor", &mqtt_cursor) {
                eprintln!("save mqtt.cursor failed: {err}");
            } else {
                self.saved_mqtt_cursor = mqtt_cursor;
            }
        }
    }
}

fn cmd_serve(flags: &Flags, data: &DataDir) -> io::Result<()> {
    install_signals();
    let device = flags
        .get_or_env("device", "NANODRIP_DEVICE")
        .unwrap_or_else(|| DEFAULT_DEVICE.to_string());
    let site = flags
        .get_or_env("site", "NANODRIP_SITE")
        .unwrap_or_else(|| DEFAULT_SITE.to_string());
    let ui_addr = flags.get_or_env("ui-listen", "NANODRIP_UI_LISTEN");
    let ns_addr = flags.get_or_env("nightscout-listen", "NANODRIP_NIGHTSCOUT_LISTEN");
    let ui_addr = match (ui_addr, ns_addr.as_ref()) {
        (None, None) => Some("127.0.0.1:8160".to_string()),
        (ui, _) => ui,
    };

    let mut feed = open_feed(data, &device, env_mqtt_config(flags))?;
    let shared = feed.shared();

    let vm_cursor = data.load_cursor("vm.cursor");
    // recover any readings persisted after vm.cursor across a restart
    let mut pending_vm = Vec::new();
    {
        let store = shared.store.lock().unwrap();
        for &(sensor, after) in vm_cursor.sensors() {
            pending_vm.extend(store.entries_after(&sensor, after));
        }
    }

    let (saved_people, saved_mqtt) = {
        let settings = shared.settings.lock().unwrap();
        (settings.people.clone(), settings.mqtt.clone())
    };
    let mut state = SyncState {
        site,
        device: device.clone(),
        vm_import_url: flags.get_or_env("vm-import-url", "NANODRIP_VM_IMPORT_URL"),
        vm_delete_url: flags.get_or_env("vm-delete-url", "NANODRIP_VM_DELETE_URL"),
        vl_import_url: flags.get_or_env("vl-import-url", "NANODRIP_VL_IMPORT_URL"),
        saved_people,
        saved_mqtt,
        saved_mqtt_cursor: feed.mqtt_cursor().clone(),
        saved_vm_cursor: vm_cursor.clone(),
        vm_cursor,
        unreliable: SyncState::snapshot_all(&shared),
        dismissed: data.load_dismissed(),
        pending_vm,
    };

    if let Some(addr) = ui_addr {
        let listener = TcpListener::bind(&addr)?;
        let port = listener.local_addr()?.port();
        println!("ui {port}");
        io::stdout().flush()?;
        eprintln!("ui listening on {addr} (port {port})");
        let ui_shared = Arc::clone(&shared);
        thread::spawn(move || serve_sized(listener, ui_shared, SERVER_WORKERS, false));
    }
    if let Some(addr) = ns_addr {
        let listener = TcpListener::bind(&addr)?;
        let port = listener.local_addr()?.port();
        println!("nightscout {port}");
        io::stdout().flush()?;
        eprintln!("nightscout listening on {addr} (port {port})");
        let ns_shared = Arc::clone(&shared);
        thread::spawn(move || serve_sized(listener, ns_shared, SERVER_WORKERS, true));
    }

    let mut seen = 0u64;
    // initial pass catches any post-cursor readings or startup compression lows
    state.sync_once(data, &mut feed);
    while !STOP.load(Ordering::SeqCst) {
        let next = shared.wait_change(seen, SHUTDOWN_POLL);
        if next != seen {
            seen = next;
            state.sync_once(data, &mut feed);
        } else if !state.pending_vm.is_empty() {
            thread::sleep(LOOP_WAKE);
            state.sync_once(data, &mut feed);
        }
    }
    state.sync_once(data, &mut feed);
    let _ = feed.save_history();
    eprintln!("nanodrip-server stopped cleanly");
    Ok(())
}

fn main() -> io::Result<()> {
    if wants_version() {
        println!("nanodrip-server {APP_VERSION}");
        return Ok(());
    }
    if wants_help() {
        print!("{USAGE}");
        return Ok(());
    }
    let flags = Flags::parse()?;
    tz::init(flags.get("tz").as_deref());
    let data = open_data_dir(&flags)?;
    match flags.subcommand.as_str() {
        "serve" => cmd_serve(&flags, &data),
        "set-secret" => cmd_set_secret(&flags, &data),
        "resync-vm" => cmd_resync_vm(&flags, &data),
        "import" => {
            let status = flags.get("status").map(PathBuf::from);
            let readings: Vec<PathBuf> = flags
                .all("readings")
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let reading_refs: Vec<&Path> = readings.iter().map(PathBuf::as_path).collect();
            let tags = flags.get("tags").map(PathBuf::from);
            import::run_import(&data, status.as_deref(), &reading_refs, tags.as_deref())
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown subcommand: {other}"),
        )),
    }
}
