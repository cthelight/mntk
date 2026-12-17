//! OMDB metadata source for mntk.
//!
//! Implements the [`mntk_core::MovieSource`] and [`mntk_core::SeriesSource`]
//! traits against the OMDB REST API (http://www.omdbapi.com). All network
//! I/O is isolated behind [`mntk_core::Transport`] so the provider is
//! testable without a network.

pub(crate) mod models;

mod omdb;

pub use omdb::OmdbSource;
