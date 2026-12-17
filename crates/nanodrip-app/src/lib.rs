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
pub use people::{Pairing, People, PersonId, KEY_SIZE};
pub use settings::{MqttConfig, Settings};
pub use store::{Entry, SensorId, SensorName, Store};
pub use tags::Tags;
pub use web::serve;
