//! Building metadata sources from the resolved configuration.
//!
//! The only place (besides [`crate::cli`]) that knows which concrete
//! source crate backs a [`Source`], shared by the `movie` and `tv`
//! commands.

use anyhow::{Result, anyhow};
use mntk_core::config::{self, Config};
use mntk_core::source::{MovieSource, SeriesSource};
use mntk_source_omdb::OmdbSource;
use mntk_source_tmdb::TmdbSource;

use crate::cli::{GlobalOpts, Source};

/// Builds the movie metadata source selected by `kind`.
pub fn build_movie_source(
    kind: Source,
    global: &GlobalOpts,
    config: &Config,
) -> Result<Box<dyn MovieSource>> {
    let (api_key, base_url) = credentials(kind, global, config)?;
    match kind {
        Source::Omdb => Ok(Box::new(OmdbSource::new(api_key, base_url))),
        Source::Tmdb => Ok(Box::new(TmdbSource::new(api_key, base_url))),
    }
}

/// Builds the series (TV) metadata source selected by `kind`.
pub fn build_series_source(
    kind: Source,
    global: &GlobalOpts,
    config: &Config,
) -> Result<Box<dyn SeriesSource>> {
    let (api_key, base_url) = credentials(kind, global, config)?;
    match kind {
        Source::Omdb => Ok(Box::new(OmdbSource::new(api_key, base_url))),
        Source::Tmdb => Ok(Box::new(TmdbSource::new(api_key, base_url))),
    }
}

/// Resolves the API key and base URL for `kind`, in the usual precedence:
/// CLI flag, environment, config file.
fn credentials(kind: Source, global: &GlobalOpts, config: &Config) -> Result<(String, String)> {
    // The environment key is read per source, so bind it before borrowing.
    let env_key = match kind {
        Source::Omdb => config::api_key_from_env(),
        Source::Tmdb => config::tmdb_api_key_from_env(),
    };
    let (config_key, base_url, missing) = match kind {
        Source::Omdb => (
            config.omdb.api_key.as_deref(),
            config.omdb.base_url.clone(),
            "no OMDB API key: set the OMDB_API_KEY environment variable, pass --api-key, or add omdb.api_key to the config file",
        ),
        Source::Tmdb => (
            config.tmdb.api_key.as_deref(),
            config.tmdb.base_url.clone(),
            "no TMDB API key: set the TMDB_API_KEY environment variable, pass --api-key, or add tmdb.api_key to the config file",
        ),
    };
    let api_key =
        config::resolve_api_key(global.api_key.as_deref(), env_key.as_deref(), config_key)
            .ok_or_else(|| anyhow!(missing))?;
    Ok((api_key, base_url))
}
