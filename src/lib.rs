//! NT Bridge: keeps the USB MIDI connection to disting NTs and makes them
//! usable from elsewhere. See `docs/spec/v1.md`.

pub mod codec;
pub mod config;
pub mod discovery;
pub mod edit;
pub mod guide;
pub mod hotplug;
pub(crate) mod mcp;
pub mod model;
pub mod openapi;
pub(crate) mod ops;
pub mod platform;
pub mod protocol;
pub mod reader;
pub mod registry;
pub(crate) mod routing;
pub mod sd;
pub mod server;
pub mod session;
pub mod tracker;
pub(crate) mod tunnel;
pub mod view;
