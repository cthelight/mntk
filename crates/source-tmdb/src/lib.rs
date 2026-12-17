//! TMDB metadata source for mntk.
//!
//! Implements the [`mntk_core::SeriesSource`] and [`mntk_core::MovieSource`]
//! traits against The Movie Database API (https://www.themoviedb.org). TMDB
//! is the source the `tv` command prefers: unlike the free OMDB API, its
//! episode listings carry plot summaries, which the LLM matcher needs to
//! identify episodes from subtitle text.
//!
//! All network I/O is isolated behind [`mntk_core::Transport`] so the
//! provider is testable without a network.

pub(crate) mod models;

mod tmdb;

pub use tmdb::TmdbSource;
