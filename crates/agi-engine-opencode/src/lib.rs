//! The OpenCode engine adapter.
//!
//! OpenCode is a local HTTP service shared by its own desktop app, TUI and AGI
//! Mizar. This crate attaches to that service and projects it onto
//! [`agi_engine::Engine`]:
//!
//! - [`engine`] owns the session/record/prompt surface and the supervisor that
//!   turns `/api/event` into [`agi_engine::EngineEvent`];
//! - [`mapping`] is the pure JSON-to-domain mapping (sessions, models,
//!   permission presets, forms, workspaces);
//! - [`projection`] turns ordered messages into stable `seq`/`turn` records;
//! - [`permission`] maps approvals to the host's cards;
//! - [`service`] is the local HTTP/SSE client and service discovery;
//! - [`probe`] and `src/bin/opencode-probe.rs` remain the development harness
//!   that first proved the projection and approval mapping.
//!
//! The phone still talks only to AGI Mizar. This crate opens no port.

pub mod engine;
pub mod mapping;
pub mod permission;
pub mod probe;
pub mod projection;
pub mod service;

pub use engine::{OpenCodeConfig, OpenCodeEngine};
pub use probe::{ProbeConfig, ProbeReport};
pub use projection::{Projection, SeqMode};
pub use service::Service;
