//! Resonare: multi-provider media resolution.
//!
//! The crate resolves queries and links into [`TrackInfo`] metadata and, lazily,
//! into [`MediaSource`] descriptors. It has no dependency on Discord, persistence
//! or voice transport.

pub mod cache;
pub mod config;
pub mod error;
#[cfg(any(feature = "bandcamp", feature = "lyrics"))]
mod html;
mod limit;
#[cfg(feature = "lyrics")]
pub mod lyrics;
pub mod matching;
pub mod metrics;
pub mod net;
pub mod provider;
pub mod providers;
pub mod resolver;
pub mod types;

pub use config::{ClientTuning, ResonareConfig};
pub use error::{Error, Result};
pub use matching::{MatchMode, Verdict};
pub use provider::{Capabilities, Provider};
pub use resolver::{Operation, Resolution, ResolveOptions, Resonare};
pub use types::*;
