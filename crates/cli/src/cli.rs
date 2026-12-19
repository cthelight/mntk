//! The command-line interface, as parsed by clap.
//!
//! Keeping the arg model in its own module lets tests exercise argument
//! parsing without running any command.

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use clap::{Args, Parser, Subcommand, ValueEnum};
use mntk_core::config::Config;

/// Media Naming Toolkit: name local media files after their metadata.
#[derive(Debug, Parser)]
#[command(name = "mntk", version, about, arg_required_else_help = true)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalOpts,

    #[command(subcommand)]
    pub command: Command,
}

/// Metadata sources.
///
/// OMDB covers movies and (plot-free) episode listings; TMDB adds episode
/// plots, which the `tv` command's LLM matcher leans on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Source {
    /// The OMDB API (http://www.omdbapi.com).
    Omdb,
    /// The TMDB API (https://www.themoviedb.org).
    Tmdb,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Omdb => "omdb",
            Source::Tmdb => "tmdb",
        }
    }
}

/// The source to use: the `--source` flag when given, else the config
/// file's `source` (which defaults to OMDB).
pub fn resolve_source(global: &GlobalOpts, config: &Config) -> Result<Source> {
    if let Some(source) = global.source {
        return Ok(source);
    }
    Source::from_str(&config.source, true).map_err(|_| {
        anyhow!(
            "unknown metadata source {:?} in config file (expected \"omdb\" or \"tmdb\")",
            config.source
        )
    })
}

/// Options accepted at every level (global or per-subcommand).
#[derive(Debug, Clone, Args)]
pub struct GlobalOpts {
    /// Metadata source to use (default: the config file's `source`).
    #[arg(long, value_enum, global = true)]
    pub source: Option<Source>,

    /// Path to a config file (default: ~/.config/mntk/config.yaml).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// API key for the metadata source.
    ///
    /// Overrides OMDB_API_KEY, OMDB_ID, TMDB_API_KEY, and the config
    /// file's `omdb.api_key` / `tmdb.api_key`.
    #[arg(long, global = true)]
    pub api_key: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Search for a movie and rename the file into "<Title (Year)>/".
    Movie(MovieOpts),
    /// Match MKV subtitle text to episodes and rename into the TV layout.
    Tv(Box<TvOpts>),
}

/// Options for `mntk movie`.
#[derive(Debug, Args)]
pub struct MovieOpts {
    /// The media file to rename.
    pub file: PathBuf,

    /// Search term. In a terminal this prefills the input box (still
    /// editable); outside a terminal it is used directly.
    #[arg(long, conflicts_with = "guess")]
    pub search: Option<String>,

    /// Guess the search term from the file name.
    ///
    /// Bracketed release tags are dropped and the tokens stop after the
    /// first year-like one, so `The.Matrix.1999.1080p.mkv` becomes
    /// `The Matrix 1999`. In a terminal this prefills the input box (still
    /// editable); outside a terminal the guess is used directly.
    #[arg(long)]
    pub guess: bool,

    /// Pick result N (1-based) without prompting — the result resolves
    /// directly even in a terminal.
    #[arg(long)]
    pub select: Option<u32>,

    /// Print the rename plan instead of moving the file.
    #[arg(long)]
    pub dry_run: bool,

    /// Overwrite an existing file at the destination.
    #[arg(long)]
    pub force: bool,

    /// Do not embed the "[imdbid-ttXXXXXXX]" tag in the file name.
    #[arg(long)]
    pub no_imdb_id: bool,
}

/// File-name density for `mntk tv` renames.
///
/// The ladder runs from [`NameDensity::SuperVerbose`] (show, year, code,
/// title, IMDB id) down to [`NameDensity::SuperDense`] (just `Episode
/// S01E02`); the show and season directories are the same at every level.
/// The names double as the config file's `tv.name_density` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NameDensity {
    /// `Breaking Bad (2008) - S01E02 - Pilot [imdbid-tt0903747].mkv`
    #[value(name = "superverbose", alias = "super-verbose")]
    SuperVerbose,
    /// `Breaking Bad (2008) - S01E02 - Pilot.mkv`
    #[value(name = "verbose")]
    Verbose,
    /// `Breaking Bad - S01E02 - Pilot.mkv`
    #[value(name = "standard")]
    Standard,
    /// `Breaking Bad - S01E02.mkv`
    #[value(name = "dense")]
    Dense,
    /// `Episode S01E02.mkv` (the default)
    #[value(name = "superdense", alias = "super-dense")]
    SuperDense,
}

impl From<NameDensity> for mntk_core::naming::NameDensity {
    fn from(density: NameDensity) -> Self {
        match density {
            NameDensity::SuperVerbose => mntk_core::naming::NameDensity::SuperVerbose,
            NameDensity::Verbose => mntk_core::naming::NameDensity::Verbose,
            NameDensity::Standard => mntk_core::naming::NameDensity::Standard,
            NameDensity::Dense => mntk_core::naming::NameDensity::Dense,
            NameDensity::SuperDense => mntk_core::naming::NameDensity::SuperDense,
        }
    }
}

/// Brevity of the `--summarize` summaries: from one sentence (`terse`) up
/// to several paragraphs (`detailed`). The names double as the config
/// file's `tv.summary_level` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SummaryLevel {
    /// One sentence (about 20 words).
    Terse,
    /// Two or three sentences (about 50 words) — the default.
    Short,
    /// One short paragraph (about 100 words).
    Medium,
    /// Several paragraphs (about 200 words) covering the main scenes.
    Detailed,
}

impl From<SummaryLevel> for mntk_matcher_llm::SummaryLevel {
    fn from(level: SummaryLevel) -> Self {
        match level {
            SummaryLevel::Terse => mntk_matcher_llm::SummaryLevel::Terse,
            SummaryLevel::Short => mntk_matcher_llm::SummaryLevel::Short,
            SummaryLevel::Medium => mntk_matcher_llm::SummaryLevel::Medium,
            SummaryLevel::Detailed => mntk_matcher_llm::SummaryLevel::Detailed,
        }
    }
}

/// Options for `mntk tv`.
///
/// The command takes one or more MKV files or directories (scanned
/// recursively); each file's subtitle text is matched against the chosen
/// series' episode list by a local LLM, and the file is renamed into
/// `<Show (Year)>/Season NN/<Show (Year)> - S01E02 - <Title>.<ext>`.
#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("summary_mode").args(["summarize", "match_together"]))]
pub struct TvOpts {
    /// MKV files, or directories to scan recursively for them.
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// The series' IMDb id (e.g. `tt0903747`), resolved directly.
    ///
    /// Skips the series search — and the picker, terminal or not. Unlike
    /// `--search` plus `--select`, the identification cannot be perturbed
    /// by a changed result ranking: the id is the title's stable identity.
    /// Mutually exclusive with the search flags.
    #[arg(long, value_name = "ID", conflicts_with_all = ["search", "guess", "select"])]
    pub imdb_id: Option<String>,

    /// Search term for the series. In a terminal this prefills the input
    /// box (still editable); outside a terminal it is used directly.
    #[arg(long, conflicts_with = "guess")]
    pub search: Option<String>,

    /// Guess the series from the first file name.
    ///
    /// Bracketed release tags and episode markers (`S01E02`, `1x02`) are
    /// dropped, and the tokens stop after the first year-like one.
    #[arg(long)]
    pub guess: bool,

    /// Pick series result N (1-based) without prompting — the series
    /// resolves directly even in a terminal.
    #[arg(long)]
    pub select: Option<u32>,

    /// The season the files belong to.
    ///
    /// Without this, a terminal prompts for it (prefilled from an `Sxx`
    /// hint in the file names, else 1); a non-interactive session falls
    /// back to the hint and otherwise fails.
    #[arg(long)]
    pub season: Option<u32>,

    /// Print the rename plans instead of moving the files.
    #[arg(long)]
    pub dry_run: bool,

    /// Overwrite an existing file at a destination.
    #[arg(long)]
    pub force: bool,

    /// Do not embed the "[imdbid-ttXXXXXXX]" tag in the file name.
    #[arg(long)]
    pub no_imdb_id: bool,

    /// Summarize each file's episode(s) instead of matching and renaming.
    ///
    /// Skips the series search, the episode listing, the LLM match, and
    /// the rename — no metadata source or API key is involved. Each
    /// file's subtitle text goes to the LLM, which writes a summary (see
    /// `--summary-level`) for the reader to match to episode descriptions
    /// by hand. Summaries print to stdout, one block per file.
    /// Mutually exclusive with `--match-together`.
    #[arg(long)]
    pub summarize: bool,

    /// Summarize every file, then match all summaries against the season's
    /// episode list in a single LLM pass.
    ///
    /// The summarize pass runs first (at `--summary-level` brevity,
    /// printed to stdout like `--summarize`), then one prompt carries
    /// every summary plus the episode list, and the model assigns the
    /// episodes across all files at once: every episode to the file that
    /// describes it best, no episode claimed twice, highest overall
    /// confidence. Files are renamed as in the normal flow, with the same
    /// guard rails. Mutually exclusive with `--summarize`.
    #[arg(long)]
    pub match_together: bool,

    /// Brevity of the summaries: `terse`, `short` (default), `medium`, or
    /// `detailed`.
    ///
    /// Overrides the config file's `tv.summary_level`. Requires
    /// `--summarize` or `--match-together`.
    #[arg(long, value_enum, requires = "summary_mode")]
    pub summary_level: Option<SummaryLevel>,

    /// File-name density for the renamed episodes.
    ///
    /// From `superverbose` (`Breaking Bad (2008) - S01E02 - Pilot
    /// [imdbid-…].mkv`) down to `superdense` (`Episode S01E02.mkv`, the
    /// default). Overrides the config file's `tv.name_density`; the IMDB
    /// id tag only appears at `superverbose`.
    #[arg(long, value_enum)]
    pub name_density: Option<NameDensity>,

    /// OpenAI-compatible LLM base URL (e.g. `http://localhost:11434/v1`).
    ///
    /// Overrides MNTK_LLM_BASE_URL and the config file's `llm.base_url`.
    /// There is no default: the endpoint must be configured.
    #[arg(long)]
    pub llm_base_url: Option<String>,

    /// LLM model name to request.
    ///
    /// Overrides MNTK_LLM_MODEL and the config file's `llm.model`. There
    /// is no default.
    #[arg(long)]
    pub llm_model: Option<String>,

    /// API key for the OpenAI-compatible LLM endpoint.
    ///
    /// Sent as an `Authorization: Bearer` header — what hosted
    /// endpoints expect. Overrides MNTK_LLM_API_KEY and the config
    /// file's `llm.api_key`. Optional: local endpoints (Ollama,
    /// llama.cpp, ...) need no auth.
    #[arg(long)]
    pub llm_api_key: Option<String>,

    /// Total seconds to wait for the LLM endpoint to answer one request.
    ///
    /// Overrides llm.timeout_secs in the config file; each retry attempt
    /// gets the full budget. Raise it for slow local models with long
    /// prompts; the default is 30 seconds.
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub llm_timeout: Option<u64>,

    /// Maximum subtitle characters sent to the LLM.
    ///
    /// Longer text is trimmed head and tail (both ends identify an
    /// episode); the middle is replaced by an omission marker. Overrides
    /// the config file's `tv.subtitle_chars`; with neither set, a
    /// built-in cap applies.
    #[arg(long)]
    pub subtitle_chars: Option<usize>,

    /// Path to the rustitles binary used for bitmap subtitles and audio.
    ///
    /// Files whose only subtitles are bitmaps (PGS/VobSub) are converted
    /// with rustitles' OCR (needs Tesseract); files with no subtitles at
    /// all have an audio track transcribed with rustitles'
    /// speech-to-text (Whisper). Both are matched like any other text.
    /// Without this flag, `rustitles` is looked up on the PATH.
    #[arg(long, value_name = "PATH")]
    pub rustitles: Option<PathBuf>,

    /// Whisper model preset for the audio fallback: tiny, base, small,
    /// medium, large, or turbo.
    ///
    /// Passed to rustitles as --model-size; rustitles downloads the
    /// preset to its cache on first use (its own default is base). Only
    /// meaningful for files matched via speech-to-text.
    #[arg(long, value_name = "SIZE")]
    pub rustitles_model_size: Option<String>,

    /// Threads for the rustitles subprocess (--workers): whisper
    /// inference threads when transcribing, Tesseract workers when
    /// OCRing bitmap subtitles.
    ///
    /// rustitles clamps to the logical core count — its spin-waiting
    /// threads thrash when oversubscribed. Without this flag, rustitles'
    /// own default applies (the core count, capped at 8).
    #[arg(long, value_name = "N")]
    pub rustitles_workers: Option<usize>,

    /// Concurrent voice-activity window workers for transcription
    /// (--asr-parallel).
    ///
    /// Without this flag, rustitles splits its thread budget
    /// automatically, keeping at least 4 threads per worker.
    #[arg(long, value_name = "K")]
    pub rustitles_asr_parallel: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie_cli(args: &[&str]) -> (GlobalOpts, MovieOpts) {
        let cli = Cli::parse_from(std::iter::once("mntk").chain(args.iter().copied()));
        let Command::Movie(opts) = cli.command else {
            panic!("expected the movie subcommand");
        };
        (cli.global, opts)
    }

    fn tv_cli(args: &[&str]) -> (GlobalOpts, TvOpts) {
        let cli = Cli::parse_from(std::iter::once("mntk").chain(args.iter().copied()));
        let Command::Tv(opts) = cli.command else {
            panic!("expected the tv subcommand");
        };
        (cli.global, *opts)
    }

    #[test]
    fn movie_defaults() {
        let (global, opts) = movie_cli(&["movie", "the matrix (1999) [imdbid-tt0133093].mkv"]);

        assert_eq!(
            opts.file,
            PathBuf::from("the matrix (1999) [imdbid-tt0133093].mkv")
        );
        assert!(opts.search.is_none());
        assert!(opts.select.is_none());
        assert!(!opts.guess);
        assert!(!opts.dry_run);
        assert!(!opts.force);
        assert!(!opts.no_imdb_id);
        // No flag means "ask the config file", not a built-in default.
        assert_eq!(global.source, None);
        assert!(global.config.is_none());
        assert!(global.api_key.is_none());
    }

    #[test]
    fn movie_guess_flag() {
        let (_global, opts) = movie_cli(&["movie", "The.Matrix.1999.1080p.mkv", "--guess"]);

        assert!(opts.guess);
        assert!(opts.search.is_none());
    }

    #[test]
    fn movie_search_and_guess_conflict() {
        let result = Cli::try_parse_from([
            "mntk",
            "movie",
            "m.mkv",
            "--search",
            "the matrix",
            "--guess",
        ]);
        assert!(
            result.is_err(),
            "--search and --guess must be mutually exclusive"
        );
    }

    #[test]
    fn movie_flags() {
        let (_global, opts) = movie_cli(&[
            "movie",
            "movie.mkv",
            "--search",
            "the matrix",
            "--select",
            "2",
            "--dry-run",
            "--force",
            "--no-imdb-id",
        ]);

        assert_eq!(opts.search.as_deref(), Some("the matrix"));
        assert_eq!(opts.select, Some(2));
        assert!(opts.dry_run);
        assert!(opts.force);
        assert!(opts.no_imdb_id);
    }

    #[test]
    fn global_flags_work_before_and_after_the_subcommand() {
        let (global, _) = movie_cli(&[
            "--api-key",
            "from-before",
            "movie",
            "movie.mkv",
            "--source",
            "omdb",
        ]);

        assert_eq!(global.api_key.as_deref(), Some("from-before"));
        assert_eq!(global.source, Some(Source::Omdb));
    }

    #[test]
    fn unknown_source_is_rejected() {
        let result = Cli::try_parse_from(["mntk", "--source", "tvdb", "movie", "m.mkv"]);
        assert!(result.is_err(), "unknown sources must not parse");
    }

    #[test]
    fn movie_requires_a_file() {
        let result = Cli::try_parse_from(["mntk", "movie"]);
        assert!(result.is_err(), "the file argument is required");
    }

    #[test]
    fn source_round_trips_through_its_cli_name() {
        assert_eq!(Source::from_str("omdb", true).unwrap(), Source::Omdb);
        assert_eq!(Source::from_str("tmdb", true).unwrap(), Source::Tmdb);
        assert_eq!(Source::from_str("TMDB", true).unwrap(), Source::Tmdb);
        assert!(Source::from_str("tvdb", true).is_err());
    }

    #[test]
    fn tv_defaults() {
        let (_global, opts) = tv_cli(&["tv", "episodes/"]);

        assert_eq!(opts.files, vec![PathBuf::from("episodes/")]);
        assert!(opts.imdb_id.is_none());
        assert!(opts.search.is_none());
        assert!(opts.select.is_none());
        assert!(opts.season.is_none());
        assert!(!opts.guess);
        assert!(!opts.dry_run);
        assert!(!opts.force);
        assert!(!opts.no_imdb_id);
        assert!(!opts.summarize);
        assert!(!opts.match_together);
        assert!(opts.summary_level.is_none());
        assert!(opts.llm_base_url.is_none());
        assert!(opts.llm_model.is_none());
        assert!(opts.llm_api_key.is_none());
        // Unset: the config file's `tv.subtitle_chars` (or the built-in
        // cap) applies.
        assert!(opts.subtitle_chars.is_none());
        // Unset: superdense applies.
        assert!(opts.name_density.is_none());
        // Unset: the transport's 30-second default applies.
        assert!(opts.llm_timeout.is_none());
        // Unset: rustitles is looked up on the PATH.
        assert!(opts.rustitles.is_none());
        // Unset: rustitles' own tuning defaults apply.
        assert!(opts.rustitles_model_size.is_none());
        assert!(opts.rustitles_workers.is_none());
        assert!(opts.rustitles_asr_parallel.is_none());
    }

    #[test]
    fn tv_takes_multiple_paths_and_all_flags() {
        let (_global, opts) = tv_cli(&[
            "tv",
            "one.mkv",
            "two.mkv",
            "dir/",
            "--search",
            "breaking bad",
            "--select",
            "2",
            "--season",
            "3",
            "--dry-run",
            "--force",
            "--no-imdb-id",
            "--name-density",
            "dense",
            "--llm-base-url",
            "http://localhost:11434/v1",
            "--llm-model",
            "llama3",
            "--llm-api-key",
            "sk-test-key",
            "--llm-timeout",
            "300",
            "--subtitle-chars",
            "8000",
            "--rustitles",
            "/usr/local/bin/rustitles",
            "--rustitles-model-size",
            "small",
            "--rustitles-workers",
            "6",
            "--rustitles-asr-parallel",
            "2",
        ]);

        assert_eq!(
            opts.files,
            vec![
                PathBuf::from("one.mkv"),
                PathBuf::from("two.mkv"),
                PathBuf::from("dir/"),
            ]
        );
        assert_eq!(opts.search.as_deref(), Some("breaking bad"));
        assert_eq!(opts.select, Some(2));
        assert_eq!(opts.season, Some(3));
        assert!(opts.dry_run);
        assert!(opts.force);
        assert!(opts.no_imdb_id);
        assert_eq!(opts.name_density, Some(NameDensity::Dense));
        assert_eq!(
            opts.llm_base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(opts.llm_model.as_deref(), Some("llama3"));
        assert_eq!(opts.llm_api_key.as_deref(), Some("sk-test-key"));
        assert_eq!(opts.llm_timeout, Some(300));
        assert_eq!(opts.subtitle_chars, Some(8000));
        assert_eq!(
            opts.rustitles,
            Some(PathBuf::from("/usr/local/bin/rustitles"))
        );
        assert_eq!(opts.rustitles_model_size.as_deref(), Some("small"));
        assert_eq!(opts.rustitles_workers, Some(6));
        assert_eq!(opts.rustitles_asr_parallel, Some(2));
    }

    #[test]
    fn tv_search_and_guess_conflict() {
        let result = Cli::try_parse_from(["mntk", "tv", "a.mkv", "--search", "x", "--guess"]);
        assert!(
            result.is_err(),
            "--search and --guess must be mutually exclusive"
        );
    }

    #[test]
    fn tv_imdb_id_flag() {
        let (_global, opts) = tv_cli(&["tv", "s01.mkv", "--imdb-id", "tt0903747"]);
        assert_eq!(opts.imdb_id.as_deref(), Some("tt0903747"));
    }

    #[test]
    fn tv_imdb_id_conflicts_with_the_search_flags() {
        for conflicting in [
            vec!["--search", "breaking bad"],
            vec!["--guess"],
            vec!["--select", "1"],
        ] {
            let mut args = vec!["mntk", "tv", "a.mkv", "--imdb-id", "tt0903747"];
            args.extend(conflicting.iter().copied());
            let result = Cli::try_parse_from(args.iter().copied());
            assert!(
                result.is_err(),
                "--imdb-id must be mutually exclusive with {conflicting:?}"
            );
        }
    }

    #[test]
    fn tv_requires_at_least_one_path() {
        let result = Cli::try_parse_from(["mntk", "tv"]);
        assert!(result.is_err(), "the path arguments are required");
    }

    #[test]
    fn tv_rejects_a_nonpositive_timeout() {
        let result = Cli::try_parse_from(["mntk", "tv", "a.mkv", "--llm-timeout", "0"]);
        assert!(result.is_err(), "the timeout must be at least one second");
    }

    #[test]
    fn tv_summarize_flags() {
        // The bare flag turns the mode on at the default brevity.
        let (_global, opts) = tv_cli(&["tv", "a.mkv", "--summarize"]);
        assert!(opts.summarize);
        assert!(!opts.match_together);
        assert!(opts.summary_level.is_none());

        // ...and the level flag picks the brevity.
        let (_global, opts) =
            tv_cli(&["tv", "a.mkv", "--summarize", "--summary-level", "detailed"]);
        assert!(opts.summarize);
        assert_eq!(opts.summary_level, Some(SummaryLevel::Detailed));
    }

    #[test]
    fn tv_match_together_flag() {
        let (_global, opts) = tv_cli(&["tv", "a.mkv", "--match-together"]);
        assert!(opts.match_together);
        assert!(!opts.summarize);
        assert!(opts.summary_level.is_none());

        // The summarize pass honors the level flag, as --summarize does.
        let (_global, opts) = tv_cli(&[
            "tv",
            "a.mkv",
            "--match-together",
            "--summary-level",
            "terse",
        ]);
        assert!(opts.match_together);
        assert_eq!(opts.summary_level, Some(SummaryLevel::Terse));
    }

    #[test]
    fn tv_summarize_and_match_together_conflict() {
        let result =
            Cli::try_parse_from(["mntk", "tv", "a.mkv", "--summarize", "--match-together"]);
        assert!(
            result.is_err(),
            "--summarize and --match-together are different terminal modes"
        );
    }

    #[test]
    fn tv_summary_level_requires_a_summary_mode() {
        // Neither --summarize nor --match-together: the level has nothing
        // to apply to.
        let result = Cli::try_parse_from(["mntk", "tv", "a.mkv", "--summary-level", "terse"]);
        assert!(
            result.is_err(),
            "--summary-level without a summary mode must not parse"
        );

        // With either mode, it parses.
        for mode in ["--summarize", "--match-together"] {
            let result =
                Cli::try_parse_from(["mntk", "tv", "a.mkv", mode, "--summary-level", "medium"]);
            assert!(
                result.is_ok(),
                "{mode} --summary-level must parse: {result:?}"
            );
        }
    }

    #[test]
    fn resolve_source_prefers_the_flag() {
        let global = GlobalOpts {
            source: Some(Source::Tmdb),
            config: None,
            api_key: None,
        };
        let config = Config {
            source: "omdb".to_string(),
            ..Config::default()
        };
        assert_eq!(resolve_source(&global, &config).unwrap(), Source::Tmdb);
    }

    #[test]
    fn resolve_source_falls_back_to_the_config() {
        let global = GlobalOpts {
            source: None,
            config: None,
            api_key: None,
        };
        let config = Config {
            source: "tmdb".to_string(),
            ..Config::default()
        };
        assert_eq!(resolve_source(&global, &config).unwrap(), Source::Tmdb);

        // The default config source is OMDB, even spelled differently.
        let config = Config::default();
        assert_eq!(resolve_source(&global, &config).unwrap(), Source::Omdb);
        let config = Config {
            source: "OMDB".to_string(),
            ..Config::default()
        };
        assert_eq!(resolve_source(&global, &config).unwrap(), Source::Omdb);
    }

    #[test]
    fn resolve_source_rejects_unknown_config_values() {
        let global = GlobalOpts {
            source: None,
            config: None,
            api_key: None,
        };
        let config = Config {
            source: "tvdb".to_string(),
            ..Config::default()
        };
        let error = resolve_source(&global, &config).unwrap_err();
        assert!(error.to_string().contains("tvdb"), "{error}");
    }
}
