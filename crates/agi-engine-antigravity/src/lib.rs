//! Antigravity (App + CLI), hosted as an AGI Mizar engine.
//!
//! The phone still talks only to AGI Mizar. This adapter speaks the Agent
//! Client Protocol to a long-lived `agy acp --stdio` process, projecting its
//! session updates into the host's records, and observes the desktop App's
//! SQLite/transcript storage read-only when it is present.

mod acp;
pub mod app_store;
mod engine;
mod project;
pub mod proto_wire;
mod store;
pub mod sync;

pub use engine::{AntigravityConfig, AntigravityEngine};
pub use store::find_binary;
