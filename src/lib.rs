//! PureTorrent — BitTorrent-движок на Rust.
//!
//! Структура движка:
//! `bcode` → `torrent` → `tracker`/`dht`/`mse` → `peer` → `picker`/`storage` → `engine`.

pub mod bcode;
pub mod dht;
pub mod engine;
pub mod mse;
pub mod peer;
pub mod picker;
pub mod storage;
pub mod torrent;
pub mod tracker;
pub mod ui;
pub mod util;
