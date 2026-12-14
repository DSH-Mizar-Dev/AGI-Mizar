//! A probe for hosting OpenCode inside AGI Mizar.
//!
//! This crate is deliberately **not** wired into [`agi_protocol::engine::EngineId`]
//! yet. It answers two questions that decide whether the adapter is worth
//! building:
//!
//! - can OpenCode's message list be projected onto the host's stable `seq` /
//!   `turn` records without the numbering shifting when a turn grows?
//! - can an OpenCode permission request be mapped to the host's approval shape
//!   and answered over the local HTTP API?
//!
//! The live binary in [`bin/opencode-probe.rs`](../src/bin/opencode-probe.rs)
//! creates a scratch session in a temporary directory, asks the agent to run a
//! harmless shell command, answers the permission request, and prints a report.
//! It never reads or prints an existing session.

pub mod permission;
pub mod probe;
pub mod projection;
pub mod service;

pub use probe::{ProbeConfig, ProbeReport};
pub use projection::{Projection, SeqMode};
pub use service::Service;
