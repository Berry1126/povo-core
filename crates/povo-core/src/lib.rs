//! Unofficial, cross-platform (Windows / Android / iOS via `uniffi`) client
//! library for the povo2.0 (`com.kddi.kdla.jp`, au/KDDI) account API.
//!
//! Reverse-engineered for personal account-management/interoperability
//! purposes. Not affiliated with, endorsed by, or supported by KDDI,
//! povo, or Circles.life. Endpoints, headers and payload shapes are subject
//! to change without notice; see `docs/API-REFERENCE.md` for the
//! project-owned request contract and verification boundaries.

pub mod ai;
mod client;
mod error;
mod jwt;
mod models;
mod url;

pub use ai::{
    AiStreamParser, PovoAiChatRequest, PovoAiChunk, PovoAiCompletion, POVO_AI_DEFAULT_BASE_URL,
    POVO_AI_DEFAULT_ORIGIN, POVO_AI_DEFAULT_REFERER,
};
pub use client::PovoClient;
pub use error::PovoError;
pub use models::*;

uniffi::setup_scaffolding!();
