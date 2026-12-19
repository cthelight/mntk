//! TMDB JSON response shapes.
//!
//! Only the fields mntk needs are deserialized; everything else (overviews,
//! poster paths, vote counts, ...) is ignored.

use serde::Deserialize;

/// The response to a `/search/tv` query.
#[derive(Debug, Deserialize)]
pub(crate) struct SearchTvResponse {
    #[serde(default)]
    pub results: Vec<TvEntry>,
}

/// One series row of a `/search/tv` response.
#[derive(Debug, Deserialize)]
pub(crate) struct TvEntry {
    /// TMDB's numeric id; the canonical handle for further requests.
    pub id: u64,
    #[serde(default)]
    pub name: String,
    /// The first-air date (`"2008-01-20"`), or `null`/`""` for unknown.
    #[serde(default)]
    pub first_air_date: Option<String>,
}

/// The response to a `/search/movie` query.
#[derive(Debug, Deserialize)]
pub(crate) struct SearchMovieResponse {
    #[serde(default)]
    pub results: Vec<MovieEntry>,
}

/// One movie row of a `/search/movie` response.
#[derive(Debug, Deserialize)]
pub(crate) struct MovieEntry {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    /// The release date (`"1999-03-31"`), or `null`/`""` for unknown.
    #[serde(default)]
    pub release_date: Option<String>,
}

/// The response to a `/tv/{id}/season/{n}` query.
#[derive(Debug, Deserialize)]
pub(crate) struct SeasonResponse {
    #[serde(default)]
    pub episodes: Vec<EpisodeEntry>,
}

/// One episode row of a season query.
#[derive(Debug, Deserialize)]
pub(crate) struct EpisodeEntry {
    /// The 1-based episode number within the season.
    pub episode_number: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    /// The running time in minutes; TMDB reports `null` when it does not
    /// know one.
    #[serde(default)]
    pub runtime: Option<u32>,
}

/// The response to a `/tv/{id}/external_ids` query.
#[derive(Debug, Deserialize)]
pub(crate) struct ExternalIdsResponse {
    /// TMDB reports `null` when it does not know the IMDB id.
    #[serde(default)]
    pub imdb_id: Option<String>,
}

/// The response to a `/find/{imdb_id}?external_source=imdb_id` query.
///
/// Only the two lists the tv flow cares about are deserialized; person,
/// episode, and season hits are ignored. The entries carry the same
/// shapes as the search endpoints'.
#[derive(Debug, Deserialize)]
pub(crate) struct FindResponse {
    #[serde(default)]
    pub tv_results: Vec<TvEntry>,
    #[serde(default)]
    pub movie_results: Vec<MovieEntry>,
}

/// TMDB's error envelope, sent alongside non-2xx statuses
/// (e.g. `{"status_code": 7, "status_message": "Invalid API key..."}`).
#[derive(Debug, Deserialize)]
pub(crate) struct ErrorResponse {
    #[serde(default)]
    pub status_message: Option<String>,
}
