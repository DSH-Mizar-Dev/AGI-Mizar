//! Grok Build CLI, hosted as an AGI Mizar engine.
//!
//! The phone still talks only to AGI Mizar. This adapter speaks the Agent
//! Client Protocol to a long-lived `grok agent stdio` process, and reads the
//! sessions that process persists under `~/.grok/sessions`.

mod acp;
mod engine;
mod project;
mod store;

pub use engine::{GrokConfig, GrokEngine};
pub use store::find_binary;
