//! file-backed flash rings and atomic text state in the server data directory.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use nanodrip_app::{Flash, Log, MqttConfig, MqttCursor, People, SECTOR_SIZE};

pub const DEFAULT_LOG_SECTORS: u32 = 4096;
pub const DEFAULT_TAG_SECTORS: u32 = 64;
const ERASED: u8 = 0xFF;

/// flash ring backed by a fixed-size file via pread/pwrite.
pub struct FileFlash {
    file: File,
    sectors: u32,
}

impl FileFlash {
    pub fn open(path: &Path, sectors: u32) -> io::Result<Self> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let size = sectors as usize * SECTOR_SIZE;
        let held = file.seek(SeekFrom::End(0))? as usize;
        let total = held.max(size);
        let actual_sectors = (total / SECTOR_SIZE) as u32;
        if total > held {
            let mut remaining = total - held;
            let buf = [ERASED; SECTOR_SIZE];
            while remaining > 0 {
                let n = remaining.min(SECTOR_SIZE);
                file.write_all(&buf[..n])?;
                remaining -= n;
            }
        }
        Ok(Self {
            file,
            sectors: actual_sectors,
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
        self.file.write_all_at(data, u64::from(at))
    }

    fn erase(&mut self, sector: u32) -> io::Result<()> {
        let at = u64::from(sector) * SECTOR_SIZE as u64;
        self.file.write_all_at(&[ERASED; SECTOR_SIZE], at)
    }
}

pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)
}

pub struct DataDir {
    pub root: PathBuf,
    pub log_sectors: u32,
    pub tag_sectors: u32,
}

impl DataDir {
    pub fn new(root: PathBuf, log_sectors: u32, tag_sectors: u32) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            log_sectors,
            tag_sectors,
        })
    }

    pub fn open_log(&self) -> io::Result<Log<Box<dyn Flash + Send>>> {
        let flash = FileFlash::open(&self.root.join("log.bin"), self.log_sectors)?;
        Ok(Log::new(Box::new(flash) as Box<dyn Flash + Send>))
    }

    pub fn open_tags_flash(&self) -> io::Result<Box<dyn Flash + Send>> {
        let flash = FileFlash::open(&self.root.join("tags.bin"), self.tag_sectors)?;
        Ok(Box::new(flash))
    }

    pub fn load_people(&self) -> People {
        fs::read_to_string(self.root.join("people.tsv"))
            .map(|text| People::decode(&text))
            .unwrap_or_default()
    }

    pub fn save_people(&self, people: &People) -> io::Result<()> {
        write_atomic(&self.root.join("people.tsv"), &people.encode())
    }

    pub fn load_mqtt(&self) -> Option<MqttConfig> {
        let text = fs::read_to_string(self.root.join("mqtt.tsv")).ok()?;
        let line = text.lines().next()?;
        let mut parts = line.split('\t');
        let address = parts.next()?.trim();
        if address.is_empty() {
            return None;
        }
        let field = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Some(MqttConfig {
            address: address.to_string(),
            user: field(parts.next()),
            password: field(parts.next()),
        })
    }

    pub fn save_mqtt(&self, mqtt: &Option<MqttConfig>) -> io::Result<()> {
        let path = self.root.join("mqtt.tsv");
        match mqtt {
            Some(cfg) => {
                let user = cfg.user.as_deref().unwrap_or("");
                let pass = cfg.password.as_deref().unwrap_or("");
                write_atomic(&path, &format!("{}\t{user}\t{pass}\n", cfg.address))
            }
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            },
        }
    }

    pub fn load_cursor(&self, name: &str) -> MqttCursor {
        fs::read_to_string(self.root.join(name))
            .map(|text| MqttCursor::decode(&text))
            .unwrap_or_default()
    }

    pub fn save_cursor(&self, name: &str, cursor: &MqttCursor) -> io::Result<()> {
        write_atomic(&self.root.join(name), &cursor.encode())
    }

    pub fn load_dismissed(&self) -> Vec<(u8, u64)> {
        let Ok(text) = fs::read_to_string(self.root.join("dismissed.tsv")) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| {
                let (p, t) = line.split_once('\t')?;
                Some((p.parse().ok()?, t.parse().ok()?))
            })
            .collect()
    }

    pub fn save_dismissed(&self, items: &[(u8, u64)]) -> io::Result<()> {
        let mut out = String::new();
        for &(person, time) in items {
            out.push_str(&format!("{person}\t{time}\n"));
        }
        write_atomic(&self.root.join("dismissed.tsv"), &out)
    }
}
