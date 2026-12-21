//! Types shared by every AGI Mizar component.
//!
//! Three layers, in dependency order:
//!
//! - [`engine`] — which products exist and what each can do.
//! - [`domain`] — the engine-neutral conversation model everything above reads.
//! - [`link`] and [`api`] — the two wires: to the DSH helper plugin, and to
//!   whatever is drawing the UI.
//!
//! Nothing here performs I/O. That is deliberate: this crate is the contract, and
//! a contract that can open a socket is a contract that is hard to test.

pub mod account;
pub mod api;
pub mod b64;
pub mod catalog;
pub mod domain;
pub mod engine;
pub mod link;
pub mod narrative;
pub mod session_state;
pub mod settings;
pub mod skills;
pub mod state_frame;
pub mod usage;

pub use account::{AccountDesktop, AccountDevice, AccountUser};
pub use api::{NarratorPrefs, NarratorTier};
pub use domain::{
    AttachmentKind, Interaction, InteractionKind, PromptAttachment, Record, RecordKind, Session,
    SessionKey, ToolInfo,
};
pub use engine::{Capabilities, EngineId};
pub use narrative::{
    DelegationProvenance, DelegationTarget, NarrativeAction, NarrativeActionKind,
    NarrativeActionStatus, NarrativeActiveAnswer, NarrativeAnswerEvent, NarrativeLocale,
    NarrativePhase, NarrativeThinking, NarrativeUpdateEvent, SessionNarrativeSnapshot,
    TurnNarrativeSegment,
};
pub use session_state::{SessionState, SessionStateFrame, StateKind, UnknownState};
pub use state_frame::{StateChannel, StateFrame};
pub use usage::SessionUsage;
