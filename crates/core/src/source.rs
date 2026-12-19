//! The metadata source abstraction.
//!
//! A [`MovieSource`] is anything that can answer "which movies match this
//! title?". Concrete providers (OMDB today, TVDB/TMDB in the future) live in
//! their own crates and implement this trait; the rest of mntk only ever
//! deals in [`MovieSearchResult`] values.

use thiserror::Error;

/// A movie search result in provider-agnostic terms.
#[derive(Debug, Clone)]
pub struct MovieSearchResult {
    /// The source's canonical id for this movie (e.g. `"tt0133093"` on OMDB).
    pub id: SourceId,
    /// The IMDB id, when the provider knows it.
    ///
    /// Used to embed a Jellyfin-recognizable `[imdbid-ttXXXXXXX]` tag in file
    /// names.
    pub imdb_id: Option<String>,
    /// The movie title as reported by the source.
    pub title: String,
    /// The release year, when the source reports one.
    pub year: Option<u16>,
}

/// A provider-native movie id.
///
/// A newtype so that ids from different providers can never be confused with
/// each other (or with, say, IMDB ids) at the type level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceId(String);

impl SourceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A metadata source that can search for movies.
pub trait MovieSource {
    /// A stable, human-readable name for this source (e.g. `"omdb"`).
    fn name(&self) -> &'static str;

    /// Search for movies whose title matches `query`.
    ///
    /// Implementations should make as few network requests as necessary and
    /// return results in the source's own ranking order.
    fn search_movies(&self, query: &str) -> Result<Vec<MovieSearchResult>, SourceError>;
}

/// A series (TV show) search result in provider-agnostic terms.
#[derive(Debug, Clone)]
pub struct SeriesSearchResult {
    /// The source's canonical id for this series (e.g. the TMDB id, or the
    /// IMDB id on OMDB).
    pub id: SourceId,
    /// The IMDB id, when the provider knows it.
    ///
    /// Used to embed a Jellyfin-recognizable `[imdbid-ttXXXXXXX]` tag in
    /// file names. Sources that do not report it with the search hit may
    /// resolve it later via [`SeriesSource::imdb_id`].
    pub imdb_id: Option<String>,
    /// The series title as reported by the source.
    pub title: String,
    /// The first-air year, when the source reports one.
    pub year: Option<u16>,
}

/// One episode of a series, in provider-agnostic terms.
#[derive(Debug, Clone)]
pub struct EpisodeInfo {
    /// The season this episode belongs to.
    pub season: u32,
    /// The episode number within the season (1-based).
    pub number: u32,
    /// The episode title, when the source has one.
    pub title: Option<String>,
    /// A plot summary, when the source has one.
    ///
    /// OMDB episode listings do not carry plots; TMDB does. The LLM matcher
    /// leans on this to identify episodes from subtitle text.
    pub plot: Option<String>,
    /// The episode's running time in whole minutes, when the source knows
    /// it.
    ///
    /// Matching context: the LLM uses it to sanity-check that the episodes
    /// it claims actually fit into the video file's length.
    pub runtime_minutes: Option<u32>,
}

/// A metadata source that can search for TV series and list their episodes.
///
/// Kept separate from [`MovieSource`] so a provider can implement either,
/// both, or neither.
pub trait SeriesSource {
    /// Search for series whose title matches `query`.
    ///
    /// Implementations should make as few network requests as necessary and
    /// return results in the source's own ranking order.
    fn search_series(&self, query: &str) -> Result<Vec<SeriesSearchResult>, SourceError>;

    /// List the episodes of `series` in `season`, in episode-number order.
    fn list_episodes(
        &self,
        series: &SeriesSearchResult,
        season: u32,
    ) -> Result<Vec<EpisodeInfo>, SourceError>;

    /// Resolve the IMDB id for `series`, if the source can.
    ///
    /// An extra request on some sources (TMDB resolves it through the
    /// external-ids endpoint); returns `None` when unavailable. The default
    /// implementation answers `None`.
    fn imdb_id(&self, series: &SeriesSearchResult) -> Option<String> {
        let _ = series;
        None
    }

    /// Resolves the series carrying the IMDb id `imdb_id`.
    ///
    /// The id is expected pre-validated (`tt` followed by digits) —
    /// sources may embed it into request paths. `NotFound` when no series
    /// carries the id, including when the id belongs to a movie: the tv
    /// command only renames into the TV layout.
    fn by_imdb_id(&self, imdb_id: &str) -> Result<SeriesSearchResult, SourceError>;
}

/// Errors returned by a metadata source.
#[derive(Debug, Error)]
pub enum SourceError {
    /// A transport-level failure (DNS, connection refused, timeout, TLS...).
    #[error("network error while contacting the metadata source: {0}")]
    Transport(String),

    /// The source answered with a non-2xx HTTP status.
    ///
    /// `detail` carries the source's own explanation when it has one (e.g.
    /// TMDB's `status_message` for rate limits or invalid keys), so the
    /// status alone is never the whole story.
    #[error(
        "metadata source returned HTTP status {status}{detail}",
        status = .0,
        detail = .1
            .as_deref()
            .map_or(String::new(), |detail| format!(": {detail}"))
    )]
    Http(u16, Option<String>),

    /// The source's response could not be parsed.
    #[error("could not parse metadata source response: {0}")]
    Parse(String),

    /// The search completed but found nothing.
    ///
    /// `detail` carries the source's own explanation when it has one (e.g.
    /// OMDB's `"Invalid API key!"`).
    #[error("metadata source found no results: {0}")]
    NotFound(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubSource;

    impl MovieSource for StubSource {
        fn name(&self) -> &'static str {
            "stub"
        }

        fn search_movies(&self, _query: &str) -> Result<Vec<MovieSearchResult>, SourceError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn trait_is_object_safe() {
        let source: Box<dyn MovieSource> = Box::new(StubSource);
        assert_eq!(source.name(), "stub");
        assert!(source.search_movies("anything").unwrap().is_empty());
    }

    struct StubSeriesSource;

    impl SeriesSource for StubSeriesSource {
        fn search_series(&self, _query: &str) -> Result<Vec<SeriesSearchResult>, SourceError> {
            Ok(Vec::new())
        }

        fn list_episodes(
            &self,
            _series: &SeriesSearchResult,
            _season: u32,
        ) -> Result<Vec<EpisodeInfo>, SourceError> {
            Ok(Vec::new())
        }

        fn by_imdb_id(&self, _imdb_id: &str) -> Result<SeriesSearchResult, SourceError> {
            Err(SourceError::NotFound("stub".to_string()))
        }
    }

    #[test]
    fn series_trait_is_object_safe() {
        let source: Box<dyn SeriesSource> = Box::new(StubSeriesSource);
        assert!(source.search_series("anything").unwrap().is_empty());
        assert!(source.by_imdb_id("tt0903747").is_err());
        // The default imdb_id implementation answers None.
        let series = SeriesSearchResult {
            id: SourceId::new("533"),
            imdb_id: None,
            title: "Breaking Bad".to_string(),
            year: Some(2008),
        };
        assert_eq!(source.imdb_id(&series), None);
    }

    #[test]
    fn source_id_round_trips() {
        let id = SourceId::new("tt0133093");
        assert_eq!(id.as_str(), "tt0133093");
        assert_eq!(id.to_string(), "tt0133093");
        assert_eq!(id, SourceId::new("tt0133093"));
    }

    #[test]
    fn source_error_display() {
        let err = SourceError::NotFound("Invalid API key!".to_string());
        assert_eq!(
            err.to_string(),
            "metadata source found no results: Invalid API key!"
        );

        let err = SourceError::Http(404, None);
        assert_eq!(err.to_string(), "metadata source returned HTTP status 404");

        let err = SourceError::Http(
            429,
            Some("Your request count (51) is over the allowed limit of 50.".to_string()),
        );
        assert_eq!(
            err.to_string(),
            "metadata source returned HTTP status 429: Your request count (51) is over the allowed limit of 50."
        );
    }
}
