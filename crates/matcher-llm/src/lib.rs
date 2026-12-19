//! Local LLM subtitle-to-episode matcher for mntk.
//!
//! The `tv` command extracts subtitle text from a video file and asks a
//! local LLM (any OpenAI-compatible chat endpoint — Ollama, llama.cpp,
//! vLLM, LM Studio, ...) which episode(s) the file contains, including
//! the multi-episode case where one file holds two or more episodes.
//!
//! The endpoint must be configured; mntk has no default. All network I/O
//! goes through [`mntk_core::Transport`], so the matcher is testable
//! without an endpoint.
//!
//! The same client also answers summarize runs (`mntk tv --summarize`):
//! [`LlmMatcher::summarize`] asks for a short summary of the subtitle
//! text instead of an episode identification, at a chosen
//! [`SummaryLevel`], for the reader to match to episode descriptions by
//! hand. And [`LlmMatcher::match_together`] matches a batch of those
//! summaries against the episode list in a single pass, assigning every
//! episode to the file that describes it best.
//!
//! ```no_run
//! use mntk_core::source::EpisodeInfo;
//! use mntk_matcher_llm::{LlmMatcher, MatchRequest};
//!
//! let episodes: Vec<EpisodeInfo> = Vec::new(); // from the metadata source
//! let matcher = LlmMatcher::new("http://localhost:11434/v1", "llama3", None);
//! let result = matcher
//!     .match_subtitles(&MatchRequest {
//!         show: "Breaking Bad",
//!         year: Some(2008),
//!         season: 1,
//!         episodes: &episodes,
//!         file_duration: None,
//!         subtitles: "I am the one who knocks.",
//!     })
//!     .unwrap();
//! println!("episodes: {:?}", result.episodes);
//! ```

mod matcher;
mod prompt;

pub use matcher::{FileMatch, LlmMatcher, MatchError, MatchResult};
pub use prompt::{
    DEFAULT_SUBTITLE_CHAR_CAP, FileSummary, GlobalMatchRequest, MatchRequest, SummaryLevel,
    build_global_prompt, build_prompt, build_summary_prompt, truncate_subtitle,
};
