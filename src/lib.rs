//! luxord: FX Luminaire Luxor controller bridge — MQTT/Home Assistant,
//! Prometheus exporter, and protocol tooling.
//!
//! See `docs/design.md` (the implementation contract) and
//! `docs/luxor-protocol.md` (the wire protocol, reverse-engineered and
//! live-validated).

pub mod bridge;
pub mod client;
pub mod config;
pub mod http;
pub mod metrics;
pub mod mqtt;
pub mod palette;
pub mod schedule;
pub mod sim;
pub mod state;
pub mod status;
pub mod transport;
pub mod types;
pub mod wire;
