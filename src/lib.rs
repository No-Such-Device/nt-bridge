//! NT Bridge: keeps the USB MIDI connection to disting NTs and makes them
//! usable from elsewhere. See `docs/spec/v1.md`.

pub mod codec;
pub mod discovery;
pub mod model;
pub mod platform;
pub mod protocol;
pub mod reader;
pub mod session;
pub mod tracker;
