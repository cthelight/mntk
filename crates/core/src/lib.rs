//! Core library for mntk.
//!
//! Provides the source-agnostic building blocks shared by all mntk tools:
//! the metadata source abstraction, file naming rules, configuration
//! loading, and the HTTP transport seam.

pub mod config;
pub mod naming;
pub mod source;
pub mod transport;

pub use source::{
    EpisodeInfo, MovieSearchResult, MovieSource, SeriesSearchResult, SeriesSource, SourceError,
    SourceId,
};
pub use transport::{Transport, TransportError, TransportResponse, UreqTransport};
