//! OMDB JSON response shapes.
//!
//! Only the fields mntk needs are deserialized; everything else (Posters,
//! totalResults, ...) is ignored.

use serde::Deserialize;

/// The response to a `s=<title>` search query.
#[derive(Debug, Deserialize)]
pub(crate) struct SearchResponse {
    /// OMDB uses the strings `"True"`/`"False"` here, not JSON booleans.
    #[serde(rename = "Response")]
    pub response: String,
    /// Present when `response` is `"False"`; carries OMDB's explanation
    /// (e.g. `"Invalid API key!"`).
    #[serde(rename = "Error", default)]
    pub error: Option<String>,
    /// Present when `response` is `"True"`.
    ///
    /// The free API (www.omdbapi.com) names this array `Search`; the paid
    /// API (api.omdbapi.com) names it `Results`. Both spellings are
    /// accepted. `totalResults` sits next to it at the root level.
    #[serde(rename = "Search", alias = "Results", default)]
    pub results: Vec<SearchEntry>,
}

/// One row of a search result.
#[derive(Debug, Deserialize)]
pub(crate) struct SearchEntry {
    #[serde(rename = "Title")]
    pub title: String,
    /// OMDB uses `"N/A"` when it does not know the year.
    #[serde(rename = "Year")]
    pub year: String,
    #[serde(rename = "imdbID")]
    pub imdb_id: String,
    /// Lowercase `"movie"`, `"series"` or `"episode"` on the search endpoint
    /// (the detail endpoint capitalizes the first letter), so callers must
    /// compare case-insensitively.
    #[serde(rename = "Type")]
    pub r#type: String,
}

/// The response to an `i=<imdbID>` title lookup.
#[derive(Debug, Deserialize)]
pub(crate) struct TitleResponse {
    /// OMDB uses the strings `"True"`/`"False"` here, not JSON booleans.
    #[serde(rename = "Response")]
    pub response: String,
    /// Present when `response` is `"False"`; carries OMDB's explanation
    /// (e.g. `"Item not found!"`).
    #[serde(rename = "Error", default)]
    pub error: Option<String>,
    /// Absent when the id is unknown.
    #[serde(rename = "Title", default)]
    pub title: String,
    /// A series reports its run range (`"2008–2013"`); OMDB uses `"N/A"`
    /// when it does not know the year.
    #[serde(rename = "Year", default)]
    pub year: String,
    /// `"Series"` or `"Movie"` — the detail endpoint capitalizes the
    /// first letter, so callers compare case-insensitively.
    #[serde(rename = "Type", default)]
    pub r#type: String,
}

/// The response to a `t=<imdbID>&Season=<n>` season query.
///
/// Note: the free API's episode entries carry titles and numbers but **no
/// plots**, so the LLM matcher has to work from titles alone on OMDB.
#[derive(Debug, Deserialize)]
pub(crate) struct SeasonResponse {
    /// OMDB uses the strings `"True"`/`"False"` here, not JSON booleans.
    #[serde(rename = "Response")]
    pub response: String,
    /// Present when `response` is `"False"`; carries OMDB's explanation
    /// (e.g. `"Season not found!"`).
    #[serde(rename = "Error", default)]
    pub error: Option<String>,
    #[serde(rename = "Episodes", default)]
    pub episodes: Vec<EpisodeEntry>,
}

/// One episode row of a season query.
#[derive(Debug, Deserialize)]
pub(crate) struct EpisodeEntry {
    /// OMDB uses `"N/A"` when it does not know the title.
    #[serde(rename = "Title")]
    pub title: String,
    /// The episode number as a string (e.g. `"2"`).
    #[serde(rename = "Episode")]
    pub episode: String,
    /// The running time as a string (e.g. `"23 min"`); OMDB uses `"N/A"`
    /// when it does not know one, and some responses omit the field.
    #[serde(rename = "Runtime", default)]
    pub runtime: Option<String>,
}
