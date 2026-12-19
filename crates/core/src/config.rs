//! Configuration for mntk.
//!
//! Settings come from a YAML file, by default located at
//! `$XDG_CONFIG_HOME/mntk/config.yaml` (or `~/.config/mntk/config.yaml`).
//! A missing config file is not an error: every setting has a default.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

/// The default metadata source name.
pub const DEFAULT_SOURCE: &str = "omdb";
/// The default OMDB API base URL (the free API endpoint).
pub const OMDB_DEFAULT_BASE_URL: &str = "http://www.omdbapi.com";
/// The default TMDB API base URL (the public REST API v3).
pub const TMDB_DEFAULT_BASE_URL: &str = "https://api.themoviedb.org/3";

/// Environment variables that may carry the OMDB API key, in priority order.
pub const OMDB_API_KEY_ENV: &str = "OMDB_API_KEY";
/// Legacy environment variable name, kept for compatibility with the
/// original bash scripts.
pub const OMDB_API_KEY_ENV_LEGACY: &str = "OMDB_ID";
/// Environment variable that may carry the TMDB API key (v3 key or v4 read
/// access token).
pub const TMDB_API_KEY_ENV: &str = "TMDB_API_KEY";
/// Environment variable that may carry the local LLM's OpenAI-compatible
/// base URL. There is no default: the endpoint must be configured.
pub const LLM_BASE_URL_ENV: &str = "MNTK_LLM_BASE_URL";
/// Environment variable that may carry the LLM model name. There is no
/// default: the model must be configured.
pub const LLM_MODEL_ENV: &str = "MNTK_LLM_MODEL";
/// Environment variable that may carry the API key for the LLM endpoint.
/// Optional: local endpoints (Ollama, llama.cpp, ...) need no auth.
pub const LLM_API_KEY_ENV: &str = "MNTK_LLM_API_KEY";

/// The fully resolved mntk configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The default metadata source name. May be overridden by a CLI flag.
    pub source: String,
    /// Whether file names should embed a `[imdbid-...]` tag.
    pub embed_imdb_id: bool,
    /// OMDB-specific settings.
    pub omdb: OmdbConfig,
    /// TMDB-specific settings.
    pub tmdb: TmdbConfig,
    /// Local LLM settings (no defaults: the endpoint must be configured).
    pub llm: LlmConfig,
    /// `mntk tv`-specific settings.
    pub tv: TvConfig,
}

/// OMDB-specific settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmdbConfig {
    /// The OMDB API key, if set in the config file.
    pub api_key: Option<String>,
    /// The OMDB API base URL.
    pub base_url: String,
}

/// TMDB-specific settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbConfig {
    /// The TMDB API key (v3 key or v4 read access token), if set in the
    /// config file.
    pub api_key: Option<String>,
    /// The TMDB API base URL.
    pub base_url: String,
}

/// Local LLM settings for the `tv` command's subtitle matching.
///
/// There are no defaults for the endpoint and model: both must come from
/// the CLI, the environment, or the config file. The API key is optional
/// — local endpoints need no auth.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LlmConfig {
    /// The OpenAI-compatible base URL (e.g. `http://localhost:11434/v1`).
    pub base_url: Option<String>,
    /// The model name to request.
    pub model: Option<String>,
    /// The API key for the endpoint, sent as an `Authorization: Bearer`
    /// header, if set.
    pub api_key: Option<String>,
    /// The total time budget in seconds for one LLM request, when set in
    /// the config file. The `--llm-timeout` flag overrides it; with
    /// neither set, the transport's 30-second default applies.
    pub timeout_secs: Option<u64>,
}

/// `mntk tv`-specific settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TvConfig {
    /// The subtitle-text budget per matching request, when set in the
    /// config file. The `--subtitle-chars` flag overrides it; with neither
    /// set, the CLI's built-in cap applies (core has no dependency on the
    /// matcher crate, so the default value itself lives there).
    pub subtitle_chars: Option<usize>,
    /// The file-name density for renamed episodes, when set in the config
    /// file: one of "superverbose", "verbose", "standard", "dense",
    /// "superdense". The `--name-density` flag overrides it; with neither
    /// set, superdense applies. Validated where it is used (the CLI), like
    /// `source`.
    pub name_density: Option<String>,
    /// The summary brevity for `--summarize` runs, when set in the config
    /// file: one of "terse", "short", "medium", "detailed". The
    /// `--summary-level` flag overrides it; with neither set, short
    /// applies. Validated where it is used (the CLI), like `source`.
    pub summary_level: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source: DEFAULT_SOURCE.to_string(),
            embed_imdb_id: true,
            omdb: OmdbConfig::default(),
            tmdb: TmdbConfig::default(),
            llm: LlmConfig::default(),
            tv: TvConfig::default(),
        }
    }
}

impl Default for OmdbConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: OMDB_DEFAULT_BASE_URL.to_string(),
        }
    }
}

impl Default for TmdbConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: TMDB_DEFAULT_BASE_URL.to_string(),
        }
    }
}

impl Config {
    /// Load the configuration.
    ///
    /// If `explicit` is `Some`, that file must exist and be valid. If it is
    /// `None`, the default location is used when it exists; otherwise the
    /// built-in defaults are returned.
    pub fn load(explicit: Option<&Path>) -> Result<Config, ConfigError> {
        match explicit {
            Some(path) => {
                let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                Self::parse(path, &contents)
            }
            None => match default_path() {
                Some(path) if path.is_file() => {
                    let contents =
                        std::fs::read_to_string(&path).map_err(|source| ConfigError::Io {
                            path: path.clone(),
                            source,
                        })?;
                    Self::parse(&path, &contents)
                }
                _ => Ok(Config::default()),
            },
        }
    }

    fn parse(path: &Path, contents: &str) -> Result<Config, ConfigError> {
        let raw: RawConfig =
            serde_yaml_ng::from_str(contents).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Config {
            source: nonempty(raw.source).unwrap_or_else(|| DEFAULT_SOURCE.to_string()),
            embed_imdb_id: raw.embed_imdb_id.unwrap_or(true),
            omdb: OmdbConfig {
                api_key: nonempty(raw.omdb.api_key),
                base_url: nonempty(raw.omdb.base_url)
                    .unwrap_or_else(|| OMDB_DEFAULT_BASE_URL.to_string()),
            },
            tmdb: TmdbConfig {
                api_key: nonempty(raw.tmdb.api_key),
                base_url: nonempty(raw.tmdb.base_url)
                    .unwrap_or_else(|| TMDB_DEFAULT_BASE_URL.to_string()),
            },
            llm: LlmConfig {
                base_url: nonempty(raw.llm.base_url),
                model: nonempty(raw.llm.model),
                api_key: nonempty(raw.llm.api_key),
                timeout_secs: raw.llm.timeout_secs,
            },
            tv: TvConfig {
                subtitle_chars: raw.tv.subtitle_chars,
                name_density: raw.tv.name_density,
                summary_level: raw.tv.summary_level,
            },
        })
    }
}

/// The default config file location, if the platform has one.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("mntk").join("config.yaml"))
}

/// Read the OMDB API key from the environment.
///
/// Checks [`OMDB_API_KEY_ENV`] first, then the legacy
/// [`OMDB_API_KEY_ENV_LEGACY`].
pub fn api_key_from_env() -> Option<String> {
    nonempty(std::env::var(OMDB_API_KEY_ENV).ok())
        .or_else(|| nonempty(std::env::var(OMDB_API_KEY_ENV_LEGACY).ok()))
}

/// Read the TMDB API key from the environment.
pub fn tmdb_api_key_from_env() -> Option<String> {
    nonempty(std::env::var(TMDB_API_KEY_ENV).ok())
}

/// Read the LLM base URL from the environment.
pub fn llm_base_url_from_env() -> Option<String> {
    nonempty(std::env::var(LLM_BASE_URL_ENV).ok())
}

/// Read the LLM model name from the environment.
pub fn llm_model_from_env() -> Option<String> {
    nonempty(std::env::var(LLM_MODEL_ENV).ok())
}

/// Read the LLM API key from the environment.
pub fn llm_api_key_from_env() -> Option<String> {
    nonempty(std::env::var(LLM_API_KEY_ENV).ok())
}

/// Combine API key sources in priority order: CLI flag, environment, config
/// file.
///
/// `env` is the value of [`api_key_from_env`], passed in by the caller so
/// that this function stays pure.
pub fn resolve_api_key(
    cli: Option<&str>,
    env: Option<&str>,
    config: Option<&str>,
) -> Option<String> {
    nonempty(cli.map(str::to_string))
        .or_else(|| nonempty(env.map(str::to_string)))
        .or_else(|| nonempty(config.map(str::to_string)))
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    source: Option<String>,
    embed_imdb_id: Option<bool>,
    omdb: RawOmdb,
    tmdb: RawTmdb,
    llm: RawLlm,
    tv: RawTv,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawOmdb {
    api_key: Option<String>,
    base_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTmdb {
    api_key: Option<String>,
    base_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawLlm {
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    timeout_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTv {
    subtitle_chars: Option<usize>,
    name_density: Option<String>,
    summary_level: Option<String>,
}

/// Errors from loading or parsing the configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config file {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_yaml_ng::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, contents: &str) -> Self {
            // Tests run in parallel threads, so the path must be unique
            // per call even when two tests share a name.
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mntk-config-test-{}-{name}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.yaml");
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(contents.as_bytes()).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[test]
    fn explicit_missing_file_is_an_io_error() {
        let path = Path::new("/nonexistent/mntk/config.yaml");
        let err = Config::load(Some(path)).expect_err("missing file must fail");
        assert!(matches!(err, ConfigError::Io { .. }), "{err}");
    }

    #[test]
    fn empty_file_yields_defaults() {
        let file = TempFile::new("empty", "");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn full_config_is_parsed() {
        let file = TempFile::new(
            "full",
            "source: omdb\nembed_imdb_id: false\nomdb:\n  api_key: key123\n  base_url: https://api.omdbbox.com\n",
        );
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.source, "omdb");
        assert!(!config.embed_imdb_id);
        assert_eq!(config.omdb.api_key.as_deref(), Some("key123"));
        assert_eq!(config.omdb.base_url, "https://api.omdbbox.com");
    }

    #[test]
    fn partial_config_keeps_defaults() {
        let file = TempFile::new("partial", "omdb:\n  api_key: key123\n");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.source, DEFAULT_SOURCE);
        assert!(config.embed_imdb_id);
        assert_eq!(config.omdb.api_key.as_deref(), Some("key123"));
        assert_eq!(config.omdb.base_url, OMDB_DEFAULT_BASE_URL);
    }

    #[test]
    fn tmdb_and_llm_sections_are_parsed() {
        let file = TempFile::new(
            "tmdb-llm",
            "tmdb:\n  api_key: tmdb-key\n  base_url: https://tmdb.example.com/3\nllm:\n  base_url: http://localhost:11434/v1\n  model: llama3\n  api_key: llm-key\n",
        );
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.tmdb.api_key.as_deref(), Some("tmdb-key"));
        assert_eq!(config.tmdb.base_url, "https://tmdb.example.com/3");
        assert_eq!(
            config.llm.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(config.llm.model.as_deref(), Some("llama3"));
        assert_eq!(config.llm.api_key.as_deref(), Some("llm-key"));
    }

    #[test]
    fn llm_has_no_defaults() {
        let config = Config::default();
        assert_eq!(config.llm, LlmConfig::default());
        assert!(config.llm.base_url.is_none());
        assert!(config.llm.model.is_none());
        // The API key is optional: a local endpoint needs no auth.
        assert!(config.llm.api_key.is_none());
        // Nor is the timeout: the transport's 30-second default applies.
        assert!(config.llm.timeout_secs.is_none());
    }

    #[test]
    fn llm_timeout_secs_is_parsed() {
        let file = TempFile::new("llm", "llm:\n  timeout_secs: 300\n");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.llm.timeout_secs, Some(300));
    }

    #[test]
    fn tv_subtitle_chars_is_parsed() {
        let file = TempFile::new("tv", "tv:\n  subtitle_chars: 60000\n");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.tv.subtitle_chars, Some(60_000));
    }

    #[test]
    fn tv_name_density_is_parsed() {
        let file = TempFile::new("tv", "tv:\n  name_density: dense\n");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.tv.name_density.as_deref(), Some("dense"));
    }

    #[test]
    fn tv_summary_level_is_parsed() {
        let file = TempFile::new("tv", "tv:\n  summary_level: detailed\n");
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.tv.summary_level.as_deref(), Some("detailed"));
    }

    #[test]
    fn tv_has_no_default_budget() {
        // Without config values the CLI applies its own built-ins.
        assert_eq!(Config::default().tv.subtitle_chars, None);
        assert_eq!(Config::default().tv.name_density, None);
        assert_eq!(Config::default().tv.summary_level, None);
    }

    #[test]
    fn tmdb_defaults_to_the_public_base_url() {
        let config = Config::default();
        assert_eq!(config.tmdb.base_url, TMDB_DEFAULT_BASE_URL);
        assert!(config.tmdb.api_key.is_none());
    }

    #[test]
    fn empty_strings_are_treated_as_unset() {
        let file = TempFile::new(
            "empty-strings",
            "source: \"\"\nomdb:\n  api_key: \"   \"\n  base_url: \"\"\n",
        );
        let config = Config::load(Some(file.path())).unwrap();
        assert_eq!(config.source, DEFAULT_SOURCE);
        assert!(config.omdb.api_key.is_none());
        assert_eq!(config.omdb.base_url, OMDB_DEFAULT_BASE_URL);
    }

    #[test]
    fn invalid_yaml_is_a_parse_error() {
        let file = TempFile::new("invalid", "source: [unclosed\n  omdb: : :");
        let err = Config::load(Some(file.path())).expect_err("invalid yaml must fail");
        assert!(matches!(err, ConfigError::Parse { .. }), "{err}");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let file = TempFile::new("unknown", "source: omdb\ntvdb: { api_key: xyz }\n");
        assert!(Config::load(Some(file.path())).is_ok());
    }

    #[test]
    fn api_key_precedence_is_cli_then_env_then_config() {
        assert_eq!(
            resolve_api_key(Some("cli"), Some("env"), Some("config")),
            Some("cli".to_string())
        );
        assert_eq!(
            resolve_api_key(None, Some("env"), Some("config")),
            Some("env".to_string())
        );
        assert_eq!(
            resolve_api_key(None, None, Some("config")),
            Some("config".to_string())
        );
        assert_eq!(resolve_api_key(Some(""), Some(""), Some("")), None);
        assert_eq!(resolve_api_key(None, None, None), None);
    }

    #[test]
    fn api_key_env_falls_back_to_legacy_name() {
        // SAFETY: these env vars are only touched by this test.
        unsafe {
            std::env::remove_var(OMDB_API_KEY_ENV);
            std::env::remove_var(OMDB_API_KEY_ENV_LEGACY);
            assert_eq!(api_key_from_env(), None);

            std::env::set_var(OMDB_API_KEY_ENV_LEGACY, "legacy-key");
            assert_eq!(api_key_from_env(), Some("legacy-key".to_string()));

            std::env::set_var(OMDB_API_KEY_ENV, "modern-key");
            assert_eq!(api_key_from_env(), Some("modern-key".to_string()));

            std::env::remove_var(OMDB_API_KEY_ENV);
            std::env::remove_var(OMDB_API_KEY_ENV_LEGACY);
        }
    }

    #[test]
    fn default_path_points_into_config_dir() {
        if let Some(path) = default_path() {
            let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(file_name, "config.yaml");
            let dir_name = path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert_eq!(dir_name, "mntk");
        }
    }
}
