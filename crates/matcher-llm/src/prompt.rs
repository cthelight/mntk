//! Building the matcher prompt and trimming long subtitle text.

use mntk_core::source::EpisodeInfo;

/// The default subtitle-text budget for one matching request.
///
/// Local models have finite context windows; 24k characters is a few
/// thousand tokens — enough dialogue to identify one or two episodes.
pub const DEFAULT_SUBTITLE_CHAR_CAP: usize = 24_000;

/// What the matcher needs to know about one video file.
#[derive(Debug, Clone)]
pub struct MatchRequest<'a> {
    /// The series title, e.g. `"Breaking Bad"`.
    pub show: &'a str,
    /// The first-air year, when known.
    pub year: Option<u16>,
    /// The season the file belongs to.
    pub season: u32,
    /// The episodes of that season, in episode-number order.
    pub episodes: &'a [EpisodeInfo],
    /// The length of the video file, when known.
    ///
    /// Matching context: together with the episode runtimes it lets the
    /// model tell that, say, a 25-minute file cannot hold two 25-minute
    /// episodes — or that a "Part 2" file mostly holds its own episode
    /// plus a recap.
    pub file_duration: Option<std::time::Duration>,
    /// The extracted subtitle text. Already cleaned of markup; may be
    /// long, so run it through [`truncate_subtitle`] first.
    pub subtitles: &'a str,
}

/// Builds the user prompt: series context, the season's episode list, and
/// the subtitle text between explicit markers.
pub fn build_prompt(request: &MatchRequest<'_>) -> String {
    let year = request
        .year
        .map(|year| format!(" ({year})"))
        .unwrap_or_default();

    let length = request
        .file_duration
        .map(|duration| format!(" The file is {} long.", describe_length(duration)))
        .unwrap_or_default();

    let mut prompt = format!(
        "The subtitle text below was extracted from one video file of the series \"{}\"{year}, season {}.{length}\n\n",
        request.show, request.season
    );

    push_episode_list(&mut prompt, request.episodes);

    prompt.push_str(
        "\nIdentify which episode number or numbers the subtitle text belongs to. \
One video file may contain more than one episode.\n\n\
Two cautions for multi-episode files:\n\
- A file named like a \"Part 2\" often opens with a recap of Part 1. Recap \
text is not new episode content: list only the episodes whose new content \
the file holds.\n\
- The runtimes must add up: the file's length has to cover every episode \
you list, plus any recap. A file cannot be shorter than the episodes it \
claims — when the lengths do not add up, prefer the fewer episodes that \
fit.\n\n\
Reply with ONLY one JSON object in this exact shape:\n\
{\"episodes\": [2], \"confidence\": 0.9, \"reason\": \"one short sentence\"}\n\n\
- \"episodes\": the episode numbers from the list above, in the order they \
appear in the file; an empty list when you cannot tell.\n\
- \"confidence\": 0.0 to 1.0, how sure you are.\n\
- \"reason\": one short sentence.\n\n\
Do not overthink: this is a quick lookup, not an analysis task. Decide \
from the dialogue and reply with the JSON object at once.\n\n\
Begin subtitle text.\n",
    );
    prompt.push_str(request.subtitles);
    prompt.push_str("\nEnd subtitle text.");
    prompt
}

/// Appends the season's episode list, one line per episode, as both the
/// per-file and the global prompt show it.
fn push_episode_list(prompt: &mut String, episodes: &[EpisodeInfo]) {
    prompt.push_str("The episodes of this season are:\n");
    for episode in episodes {
        let title = episode
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or("(untitled)");
        prompt.push_str(&format!(
            "- E{number}: \"{title}\"",
            number = episode.number
        ));
        if let Some(minutes) = episode.runtime_minutes {
            prompt.push_str(&format!(" ({minutes} min)"));
        }
        if let Some(plot) = episode
            .plot
            .as_deref()
            .map(str::trim)
            .filter(|plot| !plot.is_empty())
        {
            prompt.push_str(&format!(" — {plot}"));
        }
        prompt.push('\n');
    }
}

/// One file's summary, as the global matcher sees it.
///
/// The file's name is deliberately absent: an episode marker in a file
/// name is often the very thing that is wrong — the reason the file is
/// being matched at all — and showing it would anchor the model onto
/// that number. The matcher identifies files by an arbitrary label
/// instead, one that carries no information about episodes.
#[derive(Debug, Clone)]
pub struct FileSummary<'a> {
    /// The file's label in the prompt and in the reply.
    ///
    /// Deliberately arbitrary: derived from nothing the model could read
    /// an episode number into — not the file name, and not the file's
    /// position in the batch either.
    pub id: &'a str,
    /// The file's length, when known.
    ///
    /// Matching context, as in [`MatchRequest`]: together with the
    /// episode runtimes it lets the model tell that a short file cannot
    /// hold two long episodes.
    pub duration: Option<std::time::Duration>,
    /// The LLM-written summary of the file's episode(s).
    pub summary: &'a str,
}

/// What the global matcher needs to know about the batch of files.
#[derive(Debug, Clone)]
pub struct GlobalMatchRequest<'a> {
    /// The series title, e.g. `"Breaking Bad"`.
    pub show: &'a str,
    /// The first-air year, when known.
    pub year: Option<u16>,
    /// The season the files belong to.
    pub season: u32,
    /// The episodes of that season, in episode-number order.
    pub episodes: &'a [EpisodeInfo],
    /// The summarized files, in the order the files were handed over.
    ///
    /// A file's label — its [`FileSummary::id`] — is how it appears in
    /// the prompt and in the reply.
    pub files: &'a [FileSummary<'a>],
}

/// Builds the global matcher prompt: the season's episode list, every
/// file's summary, and the assignment contract.
///
/// The model sees all files at once, so it can assign each episode to the
/// file that describes it best — the per-file prompt matches one file
/// against the list in isolation and cannot weigh the batch.
///
/// File names never reach the prompt: an episode marker in a file name
/// is often wrong — the reason the file is being matched — and a wrong
/// marker would anchor the model onto it. Nor do the files' positions:
/// a batch sorted by name tracks episode order, and "the first file is
/// episode one" is exactly the easy wrong answer to avoid. Files are
/// identified by their arbitrary label alone, and the prompt says the
/// labels carry no episode information.
pub fn build_global_prompt(request: &GlobalMatchRequest<'_>) -> String {
    let year = request
        .year
        .map(|year| format!(" ({year})"))
        .unwrap_or_default();

    let mut prompt = format!(
        "The {} summaries below were each written from the subtitle text of \
one video file of the series \"{}\"{year}, season {}. Each file may contain \
more than one episode.\n\n",
        request.files.len(),
        request.show,
        request.season
    );

    push_episode_list(&mut prompt, request.episodes);

    prompt.push_str("\nThe summarized files are:\n");
    for file in request.files.iter() {
        let length = file
            .duration
            .map(|duration| format!(" ({})", describe_length(duration)))
            .unwrap_or_default();
        prompt.push_str(&format!("File {}{length}:\n{}\n\n", file.id, file.summary));
    }

    prompt.push_str(
        "Match each file to the episode or episodes its summary describes. \
Reply with ONLY one JSON object in this exact shape:\n\
{\"matches\": [{\"file\": \"kxt\", \"episodes\": [2], \"confidence\": 0.9, \"reason\": \"one short sentence\"}]}\n\n\
- One entry per file: \"file\" is the file's label above, and every file \
gets exactly one entry.\n\
- \"episodes\": the episode numbers from the list that the file's summary \
describes, in the order they appear in the file; an empty list when the \
summary does not identify them.\n\
- \"confidence\": 0.0 to 1.0, how sure you are about that file.\n\
- \"reason\": one short sentence.\n\n\
Matching rules:\n\
- A file's label is an arbitrary tag: it carries no information about \
episodes — never infer an episode number from a label.\n\
- Never assign the same episode number to two files: every episode belongs \
to at most one file.\n\
- When two files could fit the same episode, assign it to the file whose \
summary fits it best, and resolve the other file with its best alternative \
— choose the assignment with the highest overall confidence.\n\
- A file may hold more than one episode; list them in the order they \
appear in the file.\n\
- A summary may open with a recap of an episode already covered by another \
file; recap text is not new content — list only episodes whose new content \
the file holds.\n\
- The file's length has to cover the episodes you list, plus any recap; \
when the lengths do not add up, prefer the episodes that fit.\n\n\
Decide from the summaries and reply with the JSON object at once.\n",
    );
    prompt
}

/// A file length in whole minutes, rounded to the nearest: `"about 25
/// minutes"`, or `"about a minute"` for anything under 90 seconds.
fn describe_length(duration: std::time::Duration) -> String {
    let minutes = (duration.as_secs() + 30) / 60;
    if minutes <= 1 {
        "about a minute".to_string()
    } else {
        format!("about {minutes} minutes")
    }
}

/// How much detail a summary should carry.
///
/// The names double as the config file's `tv.summary_level` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SummaryLevel {
    /// One sentence.
    Terse,
    /// Two or three sentences — the default.
    #[default]
    Short,
    /// One short paragraph.
    Medium,
    /// Several paragraphs covering the main scenes.
    Detailed,
}

impl SummaryLevel {
    /// The length instruction for [`build_summary_prompt`].
    fn instruction(self) -> &'static str {
        match self {
            SummaryLevel::Terse => "one sentence (about 20 words)",
            SummaryLevel::Short => "two or three sentences (about 50 words)",
            SummaryLevel::Medium => "one short paragraph (about 100 words)",
            SummaryLevel::Detailed => {
                "two to four short paragraphs (about 200 words), covering the main scenes and character beats"
            }
        }
    }
}

impl std::str::FromStr for SummaryLevel {
    type Err = ();

    /// Accepts the canonical names case-insensitively, for config files.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "terse" => Ok(SummaryLevel::Terse),
            "short" => Ok(SummaryLevel::Short),
            "medium" => Ok(SummaryLevel::Medium),
            "detailed" => Ok(SummaryLevel::Detailed),
            _ => Err(()),
        }
    }
}

/// Builds the summarizer prompt: the level's length instruction, the
/// multi-episode caution, and the subtitle text between explicit markers.
///
/// The prompt deliberately withholds the episode list: the reader matches
/// the summary to episode descriptions by hand, so the model must not
/// guess episode numbers or titles.
pub fn build_summary_prompt(subtitles: &str, level: SummaryLevel) -> String {
    let mut prompt = format!(
        "The subtitle text below was extracted from one video file of a TV \
series. The file may contain more than one episode.\n\n\
Summarize what happens in the subtitle text in {}.\n\n",
        level.instruction()
    );
    prompt.push_str(
        "- Describe the plot: who does what, the main turns, and how it ends.\n\
- When the file holds more than one episode, summarize each in turn and say \
where one ends and the next begins.\n\
- Do not identify or guess episode numbers or titles: the reader matches the \
summary to episode descriptions by hand.\n\n\
Reply with the summary itself only: no title, no preamble, no markdown, no \
JSON.\n\n\
Begin subtitle text.\n",
    );
    prompt.push_str(subtitles);
    prompt.push_str("\nEnd subtitle text.");
    prompt
}

/// Trims `text` to at most `max_chars` characters, keeping the head and
/// the tail — subtitles usually identify an episode at both ends — and
/// marking the omission.
///
/// Text that already fits is returned unchanged.
pub fn truncate_subtitle(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }

    // Two thirds head, one third tail.
    let head_len = (max_chars * 2) / 3;
    let tail_len = max_chars - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total - tail_len).collect();
    let omitted = total - head_len - tail_len;

    format!("{head}\n\n[... {omitted} characters omitted ...]\n\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn episode(
        number: u32,
        title: Option<&str>,
        plot: Option<&str>,
        runtime: Option<u32>,
    ) -> EpisodeInfo {
        EpisodeInfo {
            season: 1,
            number,
            title: title.map(str::to_string),
            plot: plot.map(str::to_string),
            runtime_minutes: runtime,
        }
    }

    #[test]
    fn prompt_names_the_show_season_and_episodes() {
        let request = MatchRequest {
            show: "Breaking Bad",
            year: Some(2008),
            season: 1,
            episodes: &[
                episode(
                    1,
                    Some("Pilot"),
                    Some("A chemistry teacher cooks meth."),
                    None,
                ),
                episode(2, None, None, None),
            ],
            file_duration: None,
            subtitles: "- - -\nI am the one who knocks.\n- - -",
        };
        let prompt = build_prompt(&request);

        assert!(
            prompt.contains("\"Breaking Bad\" (2008), season 1"),
            "{prompt}"
        );
        assert!(
            prompt.contains("- E1: \"Pilot\" — A chemistry teacher cooks meth."),
            "{prompt}"
        );
        // Untitled episodes still get a line.
        assert!(prompt.contains("- E2: \"(untitled)\""), "{prompt}");
        // The subtitle text sits between the markers, unmodified.
        assert!(
            prompt.contains(
                "Begin subtitle text.\n- - -\nI am the one who knocks.\n- - -\nEnd subtitle text."
            ),
            "{prompt}"
        );
        // The reply contract is stated.
        assert!(
            prompt.contains("{\"episodes\": [2], \"confidence\": 0.9"),
            "{prompt}"
        );
    }

    #[test]
    fn prompt_omits_an_unknown_year() {
        let request = MatchRequest {
            show: "Some Show",
            year: None,
            season: 3,
            episodes: &[],
            file_duration: None,
            subtitles: "text",
        };
        let prompt = build_prompt(&request);
        assert!(prompt.contains("\"Some Show\", season 3"), "{prompt}");
        assert!(!prompt.contains("("), "no year parenthetical expected");
    }

    #[test]
    fn prompt_reports_runtimes_and_the_file_length() {
        let request = MatchRequest {
            show: "Some Show",
            year: None,
            season: 1,
            episodes: &[
                episode(1, Some("Pilot"), None, Some(57)),
                episode(2, Some("Next"), None, None),
            ],
            // 57 minutes and 12 seconds rounds to 57.
            file_duration: Some(std::time::Duration::from_secs(57 * 60 + 12)),
            subtitles: "text",
        };
        let prompt = build_prompt(&request);

        // The runtime rides on the episode line; episodes without one
        // simply lack it.
        assert!(prompt.contains("- E1: \"Pilot\" (57 min)"), "{prompt}");
        assert!(prompt.contains("- E2: \"Next\"\n"), "{prompt}");
        // The file's own length is stated up front.
        assert!(
            prompt.contains("season 1. The file is about 57 minutes long."),
            "{prompt}"
        );
    }

    #[test]
    fn prompt_warns_about_recaps_and_length_arithmetic() {
        let request = MatchRequest {
            show: "Some Show",
            year: None,
            season: 1,
            episodes: &[],
            file_duration: None,
            subtitles: "text",
        };
        let prompt = build_prompt(&request);

        // The Part 2 recap caution and the runtime-add-up caution are
        // always present, with or without duration data.
        assert!(prompt.contains("recap of Part 1"), "{prompt}");
        assert!(
            prompt.contains("the file's length has to cover every episode"),
            "{prompt}"
        );
    }

    #[test]
    fn prompt_discourages_overthinking() {
        let request = MatchRequest {
            show: "Some Show",
            year: None,
            season: 1,
            episodes: &[],
            file_duration: None,
            subtitles: "text",
        };
        let prompt = build_prompt(&request);

        // The no-overthinking instruction is always present...
        assert!(prompt.contains("Do not overthink"), "{prompt}");
        // ...and sits right before the subtitle text: the last thing the
        // model reads before it starts generating.
        let instruction = prompt.find("Do not overthink").expect("instruction");
        let begin = prompt
            .find("Begin subtitle text.")
            .expect("subtitle marker");
        assert!(instruction < begin, "{prompt}");
    }

    #[test]
    fn summary_prompt_asks_for_the_level_and_the_text() {
        let prompt = build_summary_prompt("I am the one who knocks.", SummaryLevel::Short);

        // The level's length instruction is stated...
        assert!(prompt.contains("two or three sentences"), "{prompt}");
        // ...the file may hold several episodes...
        assert!(prompt.contains("more than one episode"), "{prompt}");
        // ...and the subtitle text sits between the markers, unmodified.
        assert!(
            prompt.contains("Begin subtitle text.\nI am the one who knocks.\nEnd subtitle text."),
            "{prompt}"
        );
    }

    #[test]
    fn summary_prompt_leaves_identification_to_the_reader() {
        for level in [
            SummaryLevel::Terse,
            SummaryLevel::Short,
            SummaryLevel::Medium,
            SummaryLevel::Detailed,
        ] {
            let prompt = build_summary_prompt("text", level);
            // The model is told not to guess episodes: the reader does
            // that by hand, against the episode descriptions.
            assert!(
                prompt.contains("Do not identify or guess episode numbers"),
                "{prompt}"
            );
            // No episode-list JSON contract is posed — the reply is prose.
            assert!(!prompt.contains("\"episodes\""), "{prompt}");
        }
    }

    #[test]
    fn summary_level_parses_config_values() {
        assert_eq!(SummaryLevel::default(), SummaryLevel::Short);
        assert_eq!(
            "terse".parse::<SummaryLevel>().unwrap(),
            SummaryLevel::Terse
        );
        assert_eq!(
            "SHORT".parse::<SummaryLevel>().unwrap(),
            SummaryLevel::Short
        );
        assert_eq!(
            " Medium ".parse::<SummaryLevel>().unwrap(),
            SummaryLevel::Medium
        );
        assert_eq!(
            "detailed".parse::<SummaryLevel>().unwrap(),
            SummaryLevel::Detailed
        );
        assert!("ultra".parse::<SummaryLevel>().is_err());
        assert!("".parse::<SummaryLevel>().is_err());
    }

    fn global_request<'a>(
        files: &'a [FileSummary<'a>],
        episodes: &'a [EpisodeInfo],
    ) -> GlobalMatchRequest<'a> {
        GlobalMatchRequest {
            show: "Breaking Bad",
            year: Some(2008),
            season: 1,
            episodes,
            files,
        }
    }

    #[test]
    fn global_prompt_lists_the_episodes_and_every_file() {
        let files = [
            FileSummary {
                id: "kxt",
                duration: Some(std::time::Duration::from_secs(57 * 60)),
                summary: "A chemistry teacher starts cooking meth.",
            },
            FileSummary {
                id: "mzp",
                duration: None,
                summary: "The two clean up a mess in an RV.",
            },
        ];
        let episodes = [
            episode(
                1,
                Some("Pilot"),
                Some("A chemistry teacher cooks meth."),
                Some(57),
            ),
            episode(2, None, None, None),
        ];
        let prompt = build_global_prompt(&global_request(&files, &episodes));

        // Series context and the number of summaries...
        assert!(
            prompt.contains("\"Breaking Bad\" (2008), season 1"),
            "{prompt}"
        );
        assert!(prompt.contains("2 summaries"), "{prompt}");
        // ...the episode list, rendered as in the per-file prompt...
        assert!(
            prompt.contains("- E1: \"Pilot\" (57 min) — A chemistry teacher cooks meth."),
            "{prompt}"
        );
        assert!(prompt.contains("- E2: \"(untitled)\""), "{prompt}");
        // ...and every file, labeled, with duration and summary — no
        // file name and no positional number anywhere: a name's episode
        // marker or a list position could both be read as the episode,
        // and neither may steer the match.
        assert!(prompt.contains("File kxt (about 57 minutes):"), "{prompt}");
        assert!(
            prompt.contains("A chemistry teacher starts cooking meth."),
            "{prompt}"
        );
        // A file without a known duration simply lacks the length.
        assert!(prompt.contains("File mzp:"), "{prompt}");
        assert!(
            prompt.contains("The two clean up a mess in an RV."),
            "{prompt}"
        );
        assert!(!prompt.contains(".mkv"), "{prompt}");
        assert!(!prompt.contains("File 1"), "{prompt}");
        // The reply contract is stated, with the label as a string.
        assert!(
            prompt.contains("{\"matches\": [{\"file\": \"kxt\", \"episodes\": [2]"),
            "{prompt}"
        );
    }

    #[test]
    fn global_prompt_states_the_assignment_rules() {
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let prompt = build_global_prompt(&global_request(&files, &[]));

        // The labels carry no episode information...
        assert!(
            prompt.contains("never infer an episode number from a label"),
            "{prompt}"
        );
        // The global constraints that set this mode apart from the
        // per-file matching...
        assert!(
            prompt.contains("Never assign the same episode number to two files"),
            "{prompt}"
        );
        assert!(prompt.contains("highest overall confidence"), "{prompt}");
        assert!(
            prompt.contains("every file gets exactly one entry"),
            "{prompt}"
        );
        // ...and the multi-episode cautions carried over from the
        // per-file prompt.
        assert!(prompt.contains("recap text is not new content"), "{prompt}");
        assert!(
            prompt.contains("when the lengths do not add up"),
            "{prompt}"
        );
    }

    #[test]
    fn truncate_keeps_short_text_unchanged() {
        assert_eq!(truncate_subtitle("short", 100), "short");
        // Exactly at the cap also passes through.
        assert_eq!(truncate_subtitle("12345", 5), "12345");
    }

    #[test]
    fn truncate_keeps_head_and_tail_and_marks_the_gap() {
        let text: String = (0..1000).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let truncated = truncate_subtitle(&text, 100);

        // Head is the first 66 characters, tail the last 34.
        assert!(truncated.starts_with(&text[..66]), "{truncated}");
        assert!(truncated.ends_with(&text[966..]), "{truncated}");
        // The marker reports how much went missing.
        assert!(
            truncated.contains("[... 900 characters omitted ...]"),
            "{truncated}"
        );
        // Character-boundary safe: the result is valid UTF-8 by
        // construction, but check the round trip anyway.
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        // Multibyte characters must not split mid-glyph.
        let text = "é".repeat(100);
        let truncated = truncate_subtitle(&text, 10);
        assert!(truncated.starts_with(&"é".repeat(6)));
        assert!(truncated.ends_with(&"é".repeat(4)));
    }

    #[test]
    fn truncate_degenerate_cap_still_works() {
        // Nothing survives a zero cap; the marker still explains why.
        let truncated = truncate_subtitle("abcdef", 0);
        assert_eq!(truncated, "\n\n[... 6 characters omitted ...]\n\n");
    }
}
