//! reading history, mqtt feed and web ui, built on std::net so the same code
//! runs on the host and under esp-idf.

mod feed;
mod log;
mod mqtt;
mod nightscout;
mod people;
mod settings;
mod store;
mod tags;
mod web;

pub use feed::{Feed, Logged, MqttCursor, Shared};
pub use log::{Flash, Log, SECTOR_SIZE};
pub use nightscout::{sensor_id as nightscout_sensor_id, NIGHTSCOUT_BASE, NIGHTSCOUT_NAME};
pub use people::{sensor_from_hex, Pairing, People, PersonId, KEY_SIZE};
pub use settings::{MqttConfig, Settings};
pub use store::{hex_id, name_text, Entry, SensorId, SensorInfo, SensorName, Store};
pub use tags::{clean_name, Kind, Tag, Tags};
pub use web::{serve, serve_nightscout, serve_sized};
