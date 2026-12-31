//! Resonare: multi-provider media resolution.
//!
//! The crate resolves queries and links into [`TrackInfo`] metadata and, lazily,
//! into [`MediaSource`] descriptors. It has no dependency on Discord, persistence
//! or voice transport.
//!
//! Start at [`Resonare`]. Configuration structs are `#[non_exhaustive]`: take
//! the default and change fields.
//!
//! ```no_run
//! use resonare::{ProviderId, Resonare, ResonareConfig};
//!
//! # fn main() -> resonare::Result<()> {
//! let mut config = ResonareConfig::default();
//! config.search_order = vec![ProviderId::Deezer, ProviderId::YouTube];
//! let resolver = Resonare::new(config)?;
//! # Ok(())
//! # }
//! ```

mod cache;
pub mod config;
mod error;
pub mod html;
mod limit;
#[cfg(feature = "lyrics")]
pub mod lyrics;
pub mod matching;
mod metrics;
pub mod net;
pub mod provider;
mod providers;
mod resolver;
mod types;

pub use config::{ClientTuning, RequestRates, ResonareConfig};
pub use error::{Error, Result};
pub use matching::{MatchMode, Verdict};
pub use metrics::{CacheCounts, Metrics, RequestCounts};
pub use provider::{Capabilities, Provider};
pub use resolver::{
    AudioResolution, CacheStats, HealthState, Offline, Operation, ProviderStatus, Resolution,
    ResolveOptions, Resonare,
};
pub use types::*;
// Both are part of the `Provider` trait.
pub use async_trait::async_trait;
pub use url::Url;

// Keeps the examples in the README compiling. They need the default features.
#[cfg(all(doctest, feature = "lyrics"))]
#[doc = include_str!("../README.md")]
struct Readme;
