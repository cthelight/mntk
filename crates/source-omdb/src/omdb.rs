//! The OMDB provider.

use mntk_core::source::{
    EpisodeInfo, MovieSearchResult, MovieSource, SeriesSearchResult, SeriesSource, SourceError,
    SourceId,
};
use mntk_core::transport::{Transport, TransportError, UreqTransport};

use crate::models::{SearchResponse, SeasonResponse, TitleResponse};

/// The OMDB metadata source (http://www.omdbapi.com).
///
/// A title search costs exactly one HTTP request.
pub struct OmdbSource {
    api_key: String,
    base_url: String,
    transport: Box<dyn Transport>,
}

impl OmdbSource {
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

    fn search_url(&self, query: &str) -> String {
        self.url(&[("apikey", self.api_key.as_str()), ("s", query)])
    }

    fn id_url(&self, imdb_id: &str) -> String {
        self.url(&[("apikey", self.api_key.as_str()), ("i", imdb_id)])
    }

    fn season_url(&self, imdb_id: &str, season: u32) -> String {
        let season = season.to_string();
        self.url(&[
            ("apikey", self.api_key.as_str()),
            ("t", imdb_id),
            ("Season", &season),
        ])
    }

    /// Builds a base URL with a form-encoded query string.
    ///
    /// Trailing slashes are trimmed from the base, then exactly one `/?` is
    /// added, so `"http://host"` and `"http://host/"` both yield a
    /// well-formed URL.
    fn url(&self, pairs: &[(&str, &str)]) -> String {
        let mut query_string = String::new();
        let mut serializer = form_urlencoded::Serializer::new(&mut query_string);
        for (name, value) in pairs {
            serializer.append_pair(name, value);
        }
        format!("{}/?{}", self.base_url.trim_end_matches('/'), query_string)
    }
}

impl SeriesSource for OmdbSource {
    fn search_series(&self, query: &str) -> Result<Vec<SeriesSearchResult>, SourceError> {
        if query.trim().is_empty() {
            return Err(SourceError::NotFound("empty search query".to_string()));
        }

        let response = self
            .transport
            .get(&self.search_url(query))
            .map_err(|error: TransportError| SourceError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(SourceError::Http(response.status, None));
        }

        let parsed: SearchResponse = serde_json::from_str(&response.body)
            .map_err(|error| SourceError::Parse(error.to_string()))?;
        if parsed.response != "True" {
            let detail = parsed.error.unwrap_or_else(|| "no results".to_string());
            return Err(SourceError::NotFound(detail));
        }

        Ok(parsed
            .results
            .into_iter()
            // OMDB's search endpoint mixes movies and episodes in; the TV
            // flow only wants series entries.
            .filter(|entry| entry.r#type.eq_ignore_ascii_case("series"))
            .map(|entry| SeriesSearchResult {
                // On OMDB the canonical id *is* the IMDB id.
                id: SourceId::new(entry.imdb_id.clone()),
                imdb_id: Some(entry.imdb_id),
                title: entry.title,
                year: parse_year(&entry.year),
            })
            .collect())
    }

    fn by_imdb_id(&self, imdb_id: &str) -> Result<SeriesSearchResult, SourceError> {
        let response = self
            .transport
            .get(&self.id_url(imdb_id))
            .map_err(|error: TransportError| SourceError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(SourceError::Http(response.status, None));
        }

        let parsed: TitleResponse = serde_json::from_str(&response.body)
            .map_err(|error| SourceError::Parse(error.to_string()))?;
        if parsed.response != "True" {
            let detail = parsed.error.unwrap_or_else(|| "no results".to_string());
            return Err(SourceError::NotFound(detail));
        }
        // The lookup answers for movies and episodes too; the tv command
        // only renames into the TV layout, so anything else is a miss
        // worth explaining.
        if !parsed.r#type.eq_ignore_ascii_case("series") {
            let reported = parsed.r#type.to_ascii_lowercase();
            let kind = if reported.is_empty() {
                "title"
            } else {
                reported.as_str()
            };
            return Err(SourceError::NotFound(format!(
                "{imdb_id} is a {kind} on OMDB, not a series"
            )));
        }

        Ok(SeriesSearchResult {
            // On OMDB the canonical id *is* the IMDB id.
            id: SourceId::new(imdb_id.to_string()),
            imdb_id: Some(imdb_id.to_string()),
            title: parsed.title,
            // Series report a run range ("2008–2013"), which parse_year
            // does not read — same as on the search endpoint.
            year: parse_year(&parsed.year),
        })
    }

    fn list_episodes(
        &self,
        series: &SeriesSearchResult,
        season: u32,
    ) -> Result<Vec<EpisodeInfo>, SourceError> {
        let response = self
            .transport
            .get(&self.season_url(series.id.as_str(), season))
            .map_err(|error: TransportError| SourceError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(SourceError::Http(response.status, None));
        }

        let parsed: SeasonResponse = serde_json::from_str(&response.body)
            .map_err(|error| SourceError::Parse(error.to_string()))?;
        if parsed.response != "True" {
            let detail = parsed.error.unwrap_or_else(|| "no episodes".to_string());
            return Err(SourceError::NotFound(detail));
        }

        let mut episodes: Vec<EpisodeInfo> = parsed
            .episodes
            .into_iter()
            .filter_map(|entry| {
                let number = entry.episode.trim().parse().ok()?;
                Some(EpisodeInfo {
                    season,
                    number,
                    // The free API carries titles but no plots.
                    title: not_applicable(&entry.title),
                    plot: None,
                    runtime_minutes: entry
                        .runtime
                        .as_deref()
                        .and_then(not_applicable)
                        .as_deref()
                        .and_then(parse_runtime),
                })
            })
            .collect();
        episodes.sort_by_key(|episode| episode.number);
        Ok(episodes)
    }

    fn imdb_id(&self, series: &SeriesSearchResult) -> Option<String> {
        // OMDB ids are IMDB ids by construction.
        Some(series.id.as_str().to_string())
    }
}

/// OMDB reports `"N/A"` for missing strings.
fn not_applicable(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("n/a") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl MovieSource for OmdbSource {
    fn name(&self) -> &'static str {
        "omdb"
    }

    fn search_movies(&self, query: &str) -> Result<Vec<MovieSearchResult>, SourceError> {
        if query.trim().is_empty() {
            return Err(SourceError::NotFound("empty search query".to_string()));
        }

        let response = self
            .transport
            .get(&self.search_url(query))
            .map_err(|error: TransportError| SourceError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(SourceError::Http(response.status, None));
        }

        let parsed: SearchResponse = serde_json::from_str(&response.body)
            .map_err(|error| SourceError::Parse(error.to_string()))?;
        if parsed.response != "True" {
            let detail = parsed.error.unwrap_or_else(|| "no results".to_string());
            return Err(SourceError::NotFound(detail));
        }

        Ok(parsed
            .results
            .into_iter()
            // mntk's movie tool only wants movies; OMDB mixes in series and
            // episodes for the same title. The search endpoint reports
            // lowercase type names; the comparison is case-insensitive so a
            // detail-endpoint shaped response ("Movie") works too.
            .filter(|entry| entry.r#type.eq_ignore_ascii_case("movie"))
            .map(|entry| MovieSearchResult {
                id: SourceId::new(entry.imdb_id.clone()),
                imdb_id: Some(entry.imdb_id),
                title: entry.title,
                year: parse_year(&entry.year),
            })
            .collect())
    }
}

fn parse_year(raw: &str) -> Option<u16> {
    // OMDB reports "N/A" when it does not know the year. The lower bound
    // rejects garbage like "0".
    raw.parse::<u16>().ok().filter(|year| *year >= 1800)
}

/// Parses OMDB's running-time strings (`"23 min"`) into whole minutes.
///
/// `"N/A"`, empty strings, and anything without a leading number map to
/// `None`.
fn parse_runtime(raw: &str) -> Option<u32> {
    let digits: String = raw
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|minutes| *minutes > 0)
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

        fn status(code: u16) -> Self {
            let transport = Self::default();
            transport.state.borrow_mut().response = Some(TransportResponse {
                status: code,
                body: String::new(),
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
    }

    impl Transport for MockTransport {
        fn request(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&str>,
        ) -> Result<TransportResponse, TransportError> {
            self.state.borrow_mut().last_url = Some(url.to_string());
            let state = self.state.borrow();
            if let Some(error) = state.error.clone() {
                return Err(TransportError(error));
            }
            Ok(state.response.clone().expect("no response configured"))
        }
    }

    fn source(transport: MockTransport) -> OmdbSource {
        OmdbSource::with_transport("secret", "http://omdb.example.com/", Box::new(transport))
    }

    // The shape of a real free-API `s=` response: a `Search` array and
    // lowercase `Type` values.
    const SEARCH_OK: &str = r##"
    {
        "Search": [
            { "Title": "The Matrix", "Year": "1999", "imdbID": "tt0133093", "Type": "movie", "Poster": "https://x/1.jpg" },
            { "Title": "The Matrix Revisited", "Year": "2023", "imdbID": "tt11000618", "Type": "movie", "Poster": "https://x/2.jpg" },
            { "Title": "The Matrix", "Year": "2021", "imdbID": "tt8986062", "Type": "episode", "Poster": "https://x/3.jpg" },
            { "Title": "The Matrix", "Year": "1999", "imdbID": "tt10000001", "Type": "series", "Poster": "https://x/4.jpg" },
            { "Title": "The Matrix: Unknown Year", "Year": "N/A", "imdbID": "tt10000002", "Type": "movie", "Poster": "https://x/5.jpg" }
        ],
        "totalResults": "5",
        "Response": "True"
    }
    "##;

    #[test]
    fn name_is_omdb() {
        let source = source(MockTransport::default());
        assert_eq!(source.name(), "omdb");
    }

    #[test]
    fn search_maps_movie_results_and_filters_other_types() {
        let source = source(MockTransport::json(SEARCH_OK));
        let results = source.search_movies("the matrix").unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].title, "The Matrix");
        assert_eq!(results[0].year, Some(1999));
        assert_eq!(results[0].id.as_str(), "tt0133093");
        assert_eq!(results[0].imdb_id.as_deref(), Some("tt0133093"));

        assert_eq!(results[1].title, "The Matrix Revisited");
        assert_eq!(results[1].year, Some(2023));

        // "N/A" year maps to None.
        assert_eq!(results[2].title, "The Matrix: Unknown Year");
        assert_eq!(results[2].year, None);
    }

    #[test]
    fn search_url_is_form_encoded() {
        let mock = MockTransport::json(SEARCH_OK);
        let source = OmdbSource::with_transport(
            "secret",
            "http://omdb.example.com/",
            Box::new(mock.clone()),
        );
        source.search_movies("The Matrix & The City").unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://omdb.example.com/?apikey=secret&s=The+Matrix+%26+The+City")
        );
    }

    #[test]
    fn search_type_filter_is_case_insensitive() {
        // Uses the paid-API `Results` key (alias) and capitalized type names
        // (detail-endpoint shape); both must be accepted.
        let source = source(MockTransport::json(
            r#"{"Response": "True", "Results": [
                { "Title": "A", "Year": "2000", "imdbID": "tt10000003", "Type": "Movie" },
                { "Title": "B", "Year": "2000", "imdbID": "tt10000004", "Type": "Series" }
            ]}"#,
        ));
        let results = source.search_movies("a").unwrap();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].id.as_str(), "tt10000003");
    }

    #[test]
    fn response_false_returns_not_found_with_detail() {
        let source = source(MockTransport::json(
            r#"{"Response": "False", "Error": "Movie not found!"}"#,
        ));
        let err = source.search_movies("nonexistent movie xyz").unwrap_err();
        match err {
            SourceError::NotFound(detail) => assert_eq!(detail, "Movie not found!"),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn invalid_api_key_detail_surfaces() {
        let source = source(MockTransport::json(
            r#"{"Response": "False", "Error": "Invalid API key! See https://www.omdbapi.com/err0b.php."}"#,
        ));
        let err = source.search_movies("the matrix").unwrap_err();
        match err {
            SourceError::NotFound(detail) => assert!(detail.starts_with("Invalid API key!")),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn non_2xx_status_is_an_http_error() {
        let source = source(MockTransport::status(404));
        let err = source.search_movies("the matrix").unwrap_err();
        assert!(matches!(err, SourceError::Http(404, None)), "{err:?}");
    }

    #[test]
    fn transport_failure_is_a_transport_error() {
        let source = source(MockTransport::failing("dns lookup failed"));
        let err = source.search_movies("the matrix").unwrap_err();
        match err {
            SourceError::Transport(detail) => assert_eq!(detail, "dns lookup failed"),
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        let source = source(MockTransport::json("{not json"));
        let err = source.search_movies("the matrix").unwrap_err();
        assert!(matches!(err, SourceError::Parse(_)), "{err:?}");
    }

    #[test]
    fn empty_query_is_rejected_without_network() {
        let mock = MockTransport::json(SEARCH_OK);
        let source = OmdbSource::with_transport("k", "http://x", Box::new(mock.clone()));
        let err = source.search_movies("   ").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(mock.last_url().is_none(), "no request may be sent");
    }

    #[test]
    fn parse_year_rejects_garbage() {
        assert_eq!(parse_year("1999"), Some(1999));
        assert_eq!(parse_year("N/A"), None);
        assert_eq!(parse_year("0"), None);
        assert_eq!(parse_year(""), None);
    }

    #[test]
    fn parse_runtime_reads_minute_counts() {
        assert_eq!(parse_runtime("23 min"), Some(23));
        assert_eq!(parse_runtime("57 min"), Some(57));
        // "N/A", blanks, and number-less strings map to None.
        assert_eq!(parse_runtime("N/A"), None);
        assert_eq!(parse_runtime(""), None);
        assert_eq!(parse_runtime("tbd"), None);
        // Zero is no runtime.
        assert_eq!(parse_runtime("0 min"), None);
    }

    // The shape of a real `s=` response filtered for series, and a real
    // `t=<id>&Season=<n>` response (titles and runtimes, no plots).
    const SERIES_SEARCH_OK: &str = r##"
    {
        "Search": [
            { "Title": "Breaking Bad", "Year": "2008", "imdbID": "tt0903747", "Type": "series", "Poster": "N/A" },
            { "Title": "Breaking Bad", "Year": "1999", "imdbID": "tt9999999", "Type": "movie", "Poster": "N/A" },
            { "Title": "Breaking Bad Ep", "Year": "2021", "imdbID": "tt8888888", "Type": "episode", "Poster": "N/A" }
        ],
        "totalResults": "3",
        "Response": "True"
    }
    "##;

    const SEASON_OK: &str = r##"
    {
        "Title": "Breaking Bad",
        "Season": "1",
        "totalSeasons": "5",
        "Episodes": [
            { "Title": "Pilot", "Released": "2008-01-20", "Episode": "1", "Runtime": "57 min", "imdbRating": "8.9", "imdbID": "tt0959626" },
            { "Title": "The Cat's in the Bag...", "Released": "2008-01-27", "Episode": "2", "Runtime": "47 min", "imdbRating": "8.7", "imdbID": "tt0959627" },
            { "Title": "N/A", "Released": "2008-02-10", "Episode": "10", "Runtime": "N/A", "imdbRating": "N/A", "imdbID": "tt1054724" },
            { "Title": "...Or No One Got Hurt", "Released": "2008-02-17", "Episode": "11", "imdbRating": "7.3", "imdbID": "tt1054725" }
        ],
        "Response": "True"
    }
    "##;

    #[test]
    fn search_series_keeps_only_series_entries() {
        let source = source(MockTransport::json(SERIES_SEARCH_OK));
        let results = source.search_series("breaking bad").unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Breaking Bad");
        assert_eq!(results[0].year, Some(2008));
        assert_eq!(results[0].id.as_str(), "tt0903747");
        assert_eq!(results[0].imdb_id.as_deref(), Some("tt0903747"));
    }

    #[test]
    fn search_series_empty_query_is_rejected_without_network() {
        let mock = MockTransport::json(SERIES_SEARCH_OK);
        let source = OmdbSource::with_transport("k", "http://x", Box::new(mock.clone()));
        let err = source.search_series("  ").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(mock.last_url().is_none(), "no request may be sent");
    }

    // The shape of a real `i=tt0903747` lookup: capitalized `Type`
    // (detail endpoint) and a series' run range as `Year`.
    const TITLE_SERIES_OK: &str = r##"
    {
        "Title": "Breaking Bad",
        "Year": "2008–2013",
        "imdbID": "tt0903747",
        "Type": "Series",
        "Response": "True"
    }
    "##;

    #[test]
    fn by_imdb_id_resolves_a_series() {
        let source = source(MockTransport::json(TITLE_SERIES_OK));
        let series = source.by_imdb_id("tt0903747").unwrap();

        assert_eq!(series.title, "Breaking Bad");
        assert_eq!(series.id.as_str(), "tt0903747");
        assert_eq!(series.imdb_id.as_deref(), Some("tt0903747"));
        // Series report a run range; the year stays unknown, as on search.
        assert_eq!(series.year, None);
    }

    #[test]
    fn by_imdb_id_url_uses_the_i_parameter() {
        let mock = MockTransport::json(TITLE_SERIES_OK);
        let source = source(mock.clone());
        source.by_imdb_id("tt0903747").unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://omdb.example.com/?apikey=secret&i=tt0903747")
        );
    }

    #[test]
    fn by_imdb_id_rejects_a_movie_id() {
        let source = source(MockTransport::json(
            r#"{"Title": "The Matrix", "Year": "1999", "Type": "Movie", "Response": "True"}"#,
        ));
        let err = source.by_imdb_id("tt0133093").unwrap_err();
        assert!(matches!(err, SourceError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("movie"), "{err}");
    }

    #[test]
    fn by_imdb_id_unknown_id_is_not_found() {
        let source = source(MockTransport::json(
            r#"{"Response": "False", "Error": "Item not found!"}"#,
        ));
        let err = source.by_imdb_id("tt9999999").unwrap_err();
        assert!(err.to_string().contains("Item not found"), "{err}");
    }

    #[test]
    fn list_episodes_maps_numbers_runtimes_and_drops_na() {
        let source = source(MockTransport::json(SEASON_OK));
        let series = SeriesSearchResult {
            id: SourceId::new("tt0903747"),
            imdb_id: Some("tt0903747".to_string()),
            title: "Breaking Bad".to_string(),
            year: Some(2008),
        };
        let episodes = source.list_episodes(&series, 1).unwrap();

        assert_eq!(episodes.len(), 4);
        assert_eq!(episodes[0].season, 1);
        assert_eq!(episodes[0].number, 1);
        assert_eq!(episodes[0].title.as_deref(), Some("Pilot"));
        // The free API has no plots.
        assert_eq!(episodes[0].plot, None);
        // "57 min" runtimes become whole minutes.
        assert_eq!(episodes[0].runtime_minutes, Some(57));
        assert_eq!(episodes[1].runtime_minutes, Some(47));
        // "N/A" titles and runtimes map to None...
        assert_eq!(episodes[2].number, 10);
        assert_eq!(episodes[2].title, None);
        assert_eq!(episodes[2].runtime_minutes, None);
        // ...and so does a missing Runtime field.
        assert_eq!(episodes[3].number, 11);
        assert_eq!(episodes[3].runtime_minutes, None);
    }

    #[test]
    fn list_episodes_url_carries_id_and_season() {
        let mock = MockTransport::json(SEASON_OK);
        let source =
            OmdbSource::with_transport("secret", "http://omdb.example.com", Box::new(mock.clone()));
        let series = SeriesSearchResult {
            id: SourceId::new("tt0903747"),
            imdb_id: None,
            title: "Breaking Bad".to_string(),
            year: None,
        };
        source.list_episodes(&series, 2).unwrap();

        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://omdb.example.com/?apikey=secret&t=tt0903747&Season=2")
        );
    }

    #[test]
    fn list_episodes_season_not_found() {
        let source = source(MockTransport::json(
            r#"{"Response": "False", "Error": "Season not found!"}"#,
        ));
        let series = SeriesSearchResult {
            id: SourceId::new("tt0903747"),
            imdb_id: None,
            title: "Breaking Bad".to_string(),
            year: None,
        };
        let err = source.list_episodes(&series, 99).unwrap_err();
        match err {
            SourceError::NotFound(detail) => assert_eq!(detail, "Season not found!"),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn imdb_id_is_the_omdb_id() {
        let source = source(MockTransport::default());
        let series = SeriesSearchResult {
            id: SourceId::new("tt0903747"),
            imdb_id: None,
            title: "Breaking Bad".to_string(),
            year: None,
        };
        assert_eq!(source.imdb_id(&series).as_deref(), Some("tt0903747"));
    }
}
