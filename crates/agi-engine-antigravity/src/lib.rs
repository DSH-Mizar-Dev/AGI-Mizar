//! Antigravity CLI, hosted as an AGI Mizar engine.
//!
//! The phone still talks only to AGI Mizar. This adapter speaks the Agent
//! Client Protocol to a long-lived `agy acp --stdio` process, projecting its
//! session updates into the host's records.

mod acp;
mod engine;
mod project;
mod store;

pub use engine::{AntigravityConfig, AntigravityEngine};
pub use store::find_binary;
