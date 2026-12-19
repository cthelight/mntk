//! The TMDB provider.
//!
//! TMDB speaks two API generations: v3 (an `api_key` query parameter) and
//! v4 (a JWT read-access token in an `Authorization: Bearer` header). The
//! key's shape tells them apart — v4 tokens contain dots, v3 keys are
//! opaque hex strings — so one [`TmdbSource`] handles both.

use mntk_core::source::{
    EpisodeInfo, MovieSearchResult, MovieSource, SeriesSearchResult, SeriesSource, SourceError,
    SourceId,
};
use mntk_core::transport::{Transport, TransportError, TransportResponse, UreqTransport};

use crate::models::{
    ErrorResponse, ExternalIdsResponse, FindResponse, SearchMovieResponse, SearchTvResponse,
    SeasonResponse,
};

/// The TMDB metadata source (https://www.themoviedb.org).
///
/// A series search costs exactly one HTTP request; episode listings and the
/// IMDB id cost one more each.
pub struct TmdbSource {
    api_key: String,
    base_url: String,
    transport: Box<dyn Transport>,
}

impl TmdbSource {
    /// Create a source using the production ureq transport.
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self::with_transport(api_key, base_url, Box::new(UreqTransport::new()))
    }

    /// Create a source with a custom transport (used by tests).
    pub(crate) fn with_transport(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            transport,
        }
    }

    /// Whether the key is a v4 read-access token (a JWT: three
    /// dot-separated segments) rather than a v3 key.
    fn uses_bearer_token(&self) -> bool {
        self.api_key.contains('.')
    }

    /// Builds a URL under the base, with a form-encoded query string.
    ///
    /// Trailing slashes are trimmed from the base, then exactly one `?` is
    /// added, so `"https://host/3"` and `"https://host/3/"` both yield a
    /// well-formed URL. v3 keys travel as an `api_key` parameter; v4 tokens
    /// go in the header instead.
    fn url(&self, path: &str, pairs: &[(&str, &str)]) -> String {
        let mut query_string = String::new();
        let mut serializer = form_urlencoded::Serializer::new(&mut query_string);
        for (name, value) in pairs {
            serializer.append_pair(name, value);
        }
        if !self.uses_bearer_token() {
            serializer.append_pair("api_key", &self.api_key);
        }

        let base = self.base_url.trim_end_matches('/');
        if query_string.is_empty() {
            format!("{base}{path}")
        } else {
            format!("{base}{path}?{query_string}")
        }
    }

    /// Performs a GET and returns the response body.
    ///
    /// Non-2xx statuses are turned into errors: TMDB sends a JSON envelope
    /// (`status_message`) with its explanations, which is more useful than
    /// the bare status code.
    fn get(&self, path: &str, pairs: &[(&str, &str)]) -> Result<String, SourceError> {
        let url = self.url(path, pairs);

        let bearer = self
            .uses_bearer_token()
            .then(|| format!("Bearer {}", self.api_key));
        let mut headers: Vec<(&str, &str)> = vec![("accept", "application/json")];
        if let Some(bearer) = bearer.as_deref() {
            headers.push(("authorization", bearer));
        }

        let response = self
            .transport
            .request("GET", &url, &headers, None)
            .map_err(|error: TransportError| SourceError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(error_for(&response));
        }
        Ok(response.body)
    }

    /// Performs a GET and deserializes the JSON body.
    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> Result<T, SourceError> {
        let body = self.get(path, pairs)?;
        serde_json::from_str(&body).map_err(|error| SourceError::Parse(error.to_string()))
    }
}

/// Turns a non-2xx response into the most informative error: TMDB's own
/// `status_message` rides along as detail — a rate limit or an invalid
/// key is an HTTP error, not "no results". The exception is 404, whose
/// "could not be found" message reads better as a plain NotFound.
fn error_for(response: &TransportResponse) -> SourceError {
    let detail = serde_json::from_str::<ErrorResponse>(&response.body)
        .ok()
        .and_then(|parsed| parsed.status_message)
        .filter(|message| !message.trim().is_empty());
    match (response.status, detail) {
        (404, Some(message)) => SourceError::NotFound(message),
        (_, detail) => SourceError::Http(response.status, detail),
    }
}

impl SeriesSource for TmdbSource {
    fn search_series(&self, query: &str) -> Result<Vec<SeriesSearchResult>, SourceError> {
        if query.trim().is_empty() {
            return Err(SourceError::NotFound("empty search query".to_string()));
        }

        let parsed: SearchTvResponse = self.get_json("/search/tv", &[("query", query)])?;
        Ok(parsed
            .results
            .into_iter()
            .map(|entry| SeriesSearchResult {
                // TMDB's numeric id is the canonical handle: the season and
                // external-ids endpoints hang off it.
                id: SourceId::new(entry.id.to_string()),
                // The search endpoint does not report IMDB ids;
                // [`SeriesSource::imdb_id`] resolves them separately.
                imdb_id: None,
                title: entry.name,
                year: parse_year(&entry.first_air_date),
            })
            .collect())
    }

    fn list_episodes(
        &self,
        series: &SeriesSearchResult,
        season: u32,
    ) -> Result<Vec<EpisodeInfo>, SourceError> {
        let path = format!("/tv/{}/season/{}", series.id.as_str(), season);
        let parsed: SeasonResponse = self.get_json(&path, &[])?;

        let mut episodes: Vec<EpisodeInfo> = parsed
            .episodes
            .into_iter()
            .map(|entry| EpisodeInfo {
                season,
                number: entry.episode_number,
                title: nonempty(entry.name),
                // TMDB episode listings carry plots — the whole reason the
                // tv command prefers TMDB over the free OMDB API.
                plot: nonempty(entry.overview),
                // TMDB reports 0 (not null) for runtimes it never filled
                // in; treat those as unknown.
                runtime_minutes: entry.runtime.filter(|minutes| *minutes > 0),
            })
            .collect();
        episodes.sort_by_key(|episode| episode.number);
        Ok(episodes)
    }

    fn imdb_id(&self, series: &SeriesSearchResult) -> Option<String> {
        // Best-effort enrichment: a failure here only means the renamed
        // file will lack its [imdbid-...] tag.
        let path = format!("/tv/{}/external_ids", series.id.as_str());
        let parsed: ExternalIdsResponse = self.get_json(&path, &[]).ok()?;
        parsed.imdb_id.filter(|id| !id.trim().is_empty())
    }

    fn by_imdb_id(&self, imdb_id: &str) -> Result<SeriesSearchResult, SourceError> {
        let path = format!("/find/{imdb_id}");
        let parsed: FindResponse = self.get_json(&path, &[("external_source", "imdb_id")])?;

        if let Some(entry) = parsed.tv_results.into_iter().next() {
            return Ok(SeriesSearchResult {
                // TMDB's numeric id is the canonical handle, as everywhere.
                id: SourceId::new(entry.id.to_string()),
                // The id we were asked about: no external-ids round trip.
                imdb_id: Some(imdb_id.to_string()),
                title: entry.name,
                year: parse_year(&entry.first_air_date),
            });
        }
        // A movie carrying the id is a miss worth explaining — the tv
        // command only renames into the TV layout.
        if let Some(movie) = parsed.movie_results.first() {
            return Err(SourceError::NotFound(format!(
                "{imdb_id} is the movie {} on TMDB, not a series",
                movie.title
            )));
        }
        Err(SourceError::NotFound(format!(
            "no series with IMDb id {imdb_id} on TMDB"
        )))
    }
}

impl MovieSource for TmdbSource {
    fn name(&self) -> &'static str {
        "tmdb"
    }

    fn search_movies(&self, query: &str) -> Result<Vec<MovieSearchResult>, SourceError> {
        if query.trim().is_empty() {
            return Err(SourceError::NotFound("empty search query".to_string()));
        }

        let parsed: SearchMovieResponse = self.get_json("/search/movie", &[("query", query)])?;
        Ok(parsed
            .results
            .into_iter()
            .map(|entry| MovieSearchResult {
                id: SourceId::new(entry.id.to_string()),
                // The search endpoint does not report IMDB ids, and unlike
                // series there is no batch way to resolve them.
                imdb_id: None,
                title: entry.title,
                year: parse_year(&entry.release_date),
            })
            .collect())
    }
}

/// Extracts the year from a TMDB date string (`"2008-01-20"`).
///
/// TMDB reports `null` or `""` when it does not know the date.
fn parse_year(date: &Option<String>) -> Option<u16> {
    let date = date.as_deref()?.trim();
    if date.len() < 4 {
        return None;
    }
    date.get(..4)?
        .parse::<u16>()
        .ok()
        .filter(|year| *year >= 1800)
}

/// Trims a TMDB string; empty and whitespace-only strings become `None`.
fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mntk_core::transport::TransportResponse;
    use std::cell::RefCell;

    /// What a [`MockTransport`] hands back for every request.
    #[derive(Default)]
    struct MockState {
        response: Option<TransportResponse>,
        error: Option<String>,
        last_url: Option<String>,
        last_headers: Vec<(String, String)>,
    }

    /// In-memory transport for tests.
    ///
    /// Clones share state, so a test can keep a handle to inspect the last
    /// request after the source has consumed its own clone.
    #[derive(Clone, Default)]
    struct MockTransport {
        state: std::rc::Rc<RefCell<MockState>>,
    }

    impl MockTransport {
        fn json(body: &str) -> Self {
            let transport = Self::default();
            transport.state.borrow_mut().response = Some(TransportResponse {
                status: 200,
                body: body.into(),
            });
            transport
        }

        fn status(code: u16, body: &str) -> Self {
            let transport = Self::default();
            transport.state.borrow_mut().response = Some(TransportResponse {
                status: code,
                body: body.into(),
            });
            transport
        }

        fn failing(message: &str) -> Self {
            let transport = Self::default();
            transport.state.borrow_mut().error = Some(message.to_string());
            transport
        }

        fn last_url(&self) -> Option<String> {
            self.state.borrow().last_url.clone()
        }

        fn last_headers(&self) -> Vec<(String, String)> {
            self.state.borrow().last_headers.clone()
        }
    }

    impl Transport for MockTransport {
        fn request(
            &self,
            _method: &str,
            url: &str,
            headers: &[(&str, &str)],
            _body: Option<&str>,
        ) -> Result<TransportResponse, TransportError> {
            self.state.borrow_mut().last_url = Some(url.to_string());
            self.state.borrow_mut().last_headers = headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect();
            let state = self.state.borrow();
            if let Some(error) = state.error.clone() {
                return Err(TransportError(error));
            }
            Ok(state.response.clone().expect("no response configured"))
        }
    }

    fn source(transport: MockTransport) -> TmdbSource {
        TmdbSource::with_transport(
            "v3key1234567890abcdef1234567890",
            "https://api.themoviedb.org/3",
            Box::new(transport),
        )
    }

    // The shape of a real `/search/tv` response.
    const SEARCH_TV_OK: &str = r##"
    {
        "page": 1,
        "results": [
            { "id": 1396, "name": "Breaking Bad", "original_name": "Breaking Bad", "first_air_date": "2008-01-20", "overview": "A chemistry teacher..." },
            { "id": 1398, "name": "Breaking Bad: Interview", "first_air_date": null },
            { "id": 2744, "name": "Better Call Saul", "first_air_date": "" }
        ],
        "total_results": 3,
        "total_pages": 1
    }
    "##;

    // The shape of a real `/tv/{id}/season/{n}` response: episodes arrive
    // out of order, with empty names, null overviews, null runtimes, and
    // zero runtimes sprinkled in.
    const SEASON_OK: &str = r##"
    {
        "_id": "3572",
        "name": "Season 1",
        "episode_count": 4,
        "episodes": [
            { "episode_number": 2, "name": "The Cat's in the Bag...", "overview": "Walt and Jesse dispose of the bodies.", "runtime": 47 },
            { "episode_number": 1, "name": "Pilot", "overview": "Walter White, a high school chemistry teacher, learns he has cancer.", "runtime": 57 },
            { "episode_number": 10, "name": "   ", "overview": null, "runtime": null },
            { "episode_number": 11, "name": "...Or No One Got Hurt", "overview": "No one got hurt.", "runtime": 0 }
        ]
    }
    "##;

    const EXTERNAL_IDS_OK: &str = r##"
    {
        "imdb_id": "tt0903747",
        "tvdb_id": 81189,
        "facebook_id": null
    }
    "##;

    fn series() -> SeriesSearchResult {
        SeriesSearchResult {
            id: SourceId::new("1396"),
            imdb_id: None,
            title: "Breaking Bad".to_string(),
            year: Some(2008),
        }
    }

    #[test]
    fn name_is_tmdb() {
        let source = source(MockTransport::default());
        assert_eq!(source.name(), "tmdb");
    }

    #[test]
    fn search_series_maps_results() {
        let source = source(MockTransport::json(SEARCH_TV_OK));
        let results = source.search_series("breaking bad").unwrap();

        assert_eq!(results.len(), 3);
        // The TMDB numeric id is the canonical handle, as a string.
        assert_eq!(results[0].id.as_str(), "1396");
        // The search endpoint does not report IMDB ids.
        assert_eq!(results[0].imdb_id, None);
        assert_eq!(results[0].title, "Breaking Bad");
        assert_eq!(results[0].year, Some(2008));
        // null and "" first-air dates map to None.
        assert_eq!(results[1].year, None);
        assert_eq!(results[2].year, None);
    }

    #[test]
    fn v3_key_travels_in_the_query_string() {
        let mock = MockTransport::json(SEARCH_TV_OK);
        let source = source(mock.clone());
        source.search_series("breaking bad & more").unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some(
                "https://api.themoviedb.org/3/search/tv?query=breaking+bad+%26+more&api_key=v3key1234567890abcdef1234567890"
            )
        );
        let headers = mock.last_headers();
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
            "v3 keys must not use the bearer header: {headers:?}"
        );
    }

    #[test]
    fn v4_token_travels_in_the_authorization_header() {
        let mock = MockTransport::json(SEARCH_TV_OK);
        let source = TmdbSource::with_transport(
            "eyJhbGci.token-part.signature",
            "https://api.themoviedb.org/3",
            Box::new(mock.clone()),
        );
        source.search_series("breaking bad").unwrap();

        // No api_key in the query string...
        assert!(
            !mock.last_url().unwrap().contains("api_key="),
            "{:?}",
            mock.last_url()
        );
        // ...but the bearer header carries the token.
        let headers = mock.last_headers();
        assert!(
            headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == "Bearer eyJhbGci.token-part.signature"),
            "{headers:?}"
        );
    }

    #[test]
    fn list_episodes_maps_titles_plots_runtimes_and_sorts() {
        let source = source(MockTransport::json(SEASON_OK));
        let episodes = source.list_episodes(&series(), 1).unwrap();

        assert_eq!(episodes.len(), 4);
        // Sorted by episode number regardless of API order.
        assert_eq!(
            episodes
                .iter()
                .map(|episode| episode.number)
                .collect::<Vec<_>>(),
            vec![1, 2, 10, 11]
        );
        assert_eq!(episodes[0].season, 1);
        assert_eq!(episodes[0].title.as_deref(), Some("Pilot"));
        assert_eq!(
            episodes[0].plot.as_deref(),
            Some("Walter White, a high school chemistry teacher, learns he has cancer.")
        );
        // Runtimes carry through as whole minutes.
        assert_eq!(episodes[0].runtime_minutes, Some(57));
        assert_eq!(episodes[1].runtime_minutes, Some(47));
        // Whitespace-only names, null overviews, null runtimes, and zero
        // runtimes map to None.
        assert_eq!(episodes[2].title, None);
        assert_eq!(episodes[2].plot, None);
        assert_eq!(episodes[2].runtime_minutes, None);
        assert_eq!(episodes[3].runtime_minutes, None);
    }

    #[test]
    fn list_episodes_url_carries_id_and_season() {
        let mock = MockTransport::json(SEASON_OK);
        let source = source(mock.clone());
        source.list_episodes(&series(), 2).unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some(
                "https://api.themoviedb.org/3/tv/1396/season/2?api_key=v3key1234567890abcdef1234567890"
            )
        );
    }

    #[test]
    fn imdb_id_comes_from_the_external_ids_endpoint() {
        let mock = MockTransport::json(EXTERNAL_IDS_OK);
        let source = source(mock.clone());
        assert_eq!(source.imdb_id(&series()).as_deref(), Some("tt0903747"));
        assert_eq!(
            mock.last_url().as_deref(),
            Some(
                "https://api.themoviedb.org/3/tv/1396/external_ids?api_key=v3key1234567890abcdef1234567890"
            )
        );
    }

    #[test]
    fn null_imdb_id_is_none() {
        let source = source(MockTransport::json(r#"{"imdb_id": null}"#));
        assert_eq!(source.imdb_id(&series()), None);
    }

    #[test]
    fn imdb_id_lookup_failures_are_none() {
        // Best-effort: a transport failure only loses the [imdbid-...] tag.
        let source = source(MockTransport::failing("dns lookup failed"));
        assert_eq!(source.imdb_id(&series()), None);
    }

    // The shape of a real `/find/tt0903747?external_source=imdb_id`
    // response: the tv hit carries the same shape as a search entry.
    const FIND_SERIES_OK: &str = r##"
    {
        "movie_results": [],
        "tv_results": [
            { "id": 1396, "name": "Breaking Bad", "original_name": "Breaking Bad", "first_air_date": "2008-01-20" }
        ],
        "person_results": [],
        "tv_episode_results": [],
        "tv_season_results": []
    }
    "##;

    #[test]
    fn by_imdb_id_resolves_a_series() {
        let source = source(MockTransport::json(FIND_SERIES_OK));
        let resolved = source.by_imdb_id("tt0903747").unwrap();

        assert_eq!(resolved.title, "Breaking Bad");
        assert_eq!(resolved.id.as_str(), "1396");
        // The id we were asked about rides along: no external-ids trip.
        assert_eq!(resolved.imdb_id.as_deref(), Some("tt0903747"));
        assert_eq!(resolved.year, Some(2008));
    }

    #[test]
    fn by_imdb_id_url_is_the_find_endpoint() {
        let mock = MockTransport::json(FIND_SERIES_OK);
        let source = source(mock.clone());
        source.by_imdb_id("tt0903747").unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some(
                "https://api.themoviedb.org/3/find/tt0903747?external_source=imdb_id&api_key=v3key1234567890abcdef1234567890"
            )
        );
    }

    #[test]
    fn by_imdb_id_explains_a_movie_id() {
        let source = source(MockTransport::json(
            r#"{"movie_results": [{"id": 272, "title": "Batman"}], "tv_results": []}"#,
        ));
        let err = source.by_imdb_id("tt0036805").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("Batman"), "{err}");
    }

    #[test]
    fn by_imdb_id_unknown_id_is_not_found() {
        let source = source(MockTransport::json(
            r#"{"tv_results": [], "movie_results": []}"#,
        ));
        let err = source.by_imdb_id("tt9999999").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("tt9999999"), "{err}");
    }

    #[test]
    fn error_envelope_message_surfaces_as_an_http_error() {
        let source = source(MockTransport::status(
            401,
            r#"{"status_code": 7, "status_message": "Invalid API key: You must be granted a valid key."}"#,
        ));
        let err = source.search_series("anything").unwrap_err();
        match err {
            SourceError::Http(401, Some(detail)) => {
                assert!(detail.starts_with("Invalid API key"), "{detail}");
            }
            other => panic!("expected Http(401, ..), got {other:?}"),
        }
    }

    #[test]
    fn rate_limits_are_http_errors_not_not_found() {
        let source = source(MockTransport::status(
            429,
            r#"{"status_code": 28, "status_message": "Your request count (51) is over the allowed limit of 50."}"#,
        ));
        let err = source.search_series("anything").unwrap_err();
        match err {
            SourceError::Http(429, Some(detail)) => {
                assert!(detail.contains("allowed limit"), "{detail}");
            }
            other => panic!("expected Http(429, ..), got {other:?}"),
        }
    }

    #[test]
    fn not_found_with_an_envelope_reads_as_no_results() {
        let source = source(MockTransport::status(
            404,
            r#"{"status_code": 34, "status_message": "The resource you requested could not be found."}"#,
        ));
        let err = source.list_episodes(&series(), 99).unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
    }

    #[test]
    fn non_2xx_without_an_envelope_is_an_http_error() {
        let source = source(MockTransport::status(500, "<html>oops</html>"));
        let err = source.search_series("anything").unwrap_err();
        assert!(matches!(err, SourceError::Http(500, None)), "{err:?}");
    }

    #[test]
    fn transport_failure_is_a_transport_error() {
        let source = source(MockTransport::failing("connection refused"));
        let err = source.list_episodes(&series(), 1).unwrap_err();
        match err {
            SourceError::Transport(detail) => assert_eq!(detail, "connection refused"),
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        let source = source(MockTransport::json("{not json"));
        let err = source.search_series("anything").unwrap_err();
        assert!(matches!(err, SourceError::Parse(_)), "{err:?}");
    }

    #[test]
    fn empty_query_is_rejected_without_network() {
        let mock = MockTransport::json(SEARCH_TV_OK);
        let source = source(mock.clone());
        let err = source.search_series("   ").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(mock.last_url().is_none(), "no request may be sent");
    }

    #[test]
    fn search_movies_maps_results() {
        let source = source(MockTransport::json(
            r#"{"results": [
                { "id": 603, "title": "The Matrix", "release_date": "1999-03-31" },
                { "id": 604, "title": "The Matrix Reloaded", "release_date": null }
            ]}"#,
        ));
        let results = source.search_movies("the matrix").unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id.as_str(), "603");
        assert_eq!(results[0].imdb_id, None);
        assert_eq!(results[0].title, "The Matrix");
        assert_eq!(results[0].year, Some(1999));
        assert_eq!(results[1].year, None);
    }

    #[test]
    fn parse_year_rejects_garbage() {
        assert_eq!(parse_year(&Some("2008-01-20".to_string())), Some(2008));
        assert_eq!(parse_year(&None), None);
        assert_eq!(parse_year(&Some(String::new())), None);
        assert_eq!(parse_year(&Some("20".to_string())), None);
        assert_eq!(parse_year(&Some("12".to_string())), None);
    }
}
