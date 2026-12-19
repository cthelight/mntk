//! The `mntk tv` command.
//!
//! Takes MKV files (or directories scanned recursively), identifies the
//! series and season they belong to, extracts each file's subtitle text
//! (shelling out to rustitles for bitmap-only files), asks a local LLM
//! which episode(s) the file contains — one file may hold several
//! episodes — and renames the file into the Jellyfin/Plex TV layout:
//!
//! `<Show (Year)>/Season NN/<file name>.<ext>`
//!
//! The file name's shape follows the density preset (`--name-density` or
//! `tv.name_density`, default `superdense`): `Episode S01E02.mkv` up to
//! `<Show (Year)> - S01E02 - <Episode Title> [imdbid-ttXXXXXXX].<ext>`.
//!
//! Files the LLM cannot identify confidently — or whose claimed episodes
//! conflict with an earlier file — are reported and left in place.
//!
//! A `--summarize` mode skips the match and the rename entirely: each
//! file's subtitle text goes to the LLM, which writes a summary per file
//! (`--summary-level` picks the brevity) for the reader to match to
//! episode descriptions by hand. No series, episode list, or metadata
//! source is involved.
//!
//! A `--match-together` mode melds the two: a summarize pass over every
//! file, then a single LLM pass that assigns the season's episodes across
//! all the summaries at once — every episode to the file that describes
//! it best, no episode claimed twice.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use mntk_core::config::{self, Config, LLM_BASE_URL_ENV, LLM_MODEL_ENV};
use mntk_core::naming::{NameDensity, plan_episode_rename};
use mntk_core::source::{EpisodeInfo, SeriesSearchResult, SeriesSource};
use mntk_matcher_llm::{
    DEFAULT_SUBTITLE_CHAR_CAP, FileSummary, GlobalMatchRequest, LlmMatcher, MatchRequest,
    MatchResult, SummaryLevel, truncate_subtitle,
};

use crate::cli::{GlobalOpts, Source, TvOpts};
use crate::movie::{Interrupted, derive_query, is_interactive, move_file, picker_skipped};
use crate::rustitles::Tool;
use crate::tui::{self, Choice};

/// The model's confidence below which a file is left alone.
const CONFIDENCE_FLOOR: f64 = 0.5;

pub fn run(opts: TvOpts, global: GlobalOpts) -> Result<()> {
    let files = collect_mkv_files(&opts.files)?;
    if files.is_empty() {
        bail!("no .mkv files found");
    }

    let config = Config::load(global.config.as_deref())?;
    // Checked before any search: a missing LLM config should not cost a
    // round trip to the metadata source.
    let matcher = build_matcher(&opts, &config)?;

    // Summarize mode: no series, no episode list, no rename — the
    // subtitles go to the LLM and the summaries to stdout.
    if opts.summarize {
        return run_summarize(&files, &matcher, &opts, &config);
    }

    let kind = crate::cli::resolve_source(&global, &config)?;
    let source = crate::sources::build_series_source(kind, &global, &config)?;

    let embed_imdb_id = config.embed_imdb_id && !opts.no_imdb_id;
    let subtitle_chars = subtitle_chars(&opts, &config);
    let density = name_density(&opts, &config)?;
    let base =
        std::env::current_dir().context("failed to determine the current working directory")?;

    let series = choose_series(&*source, kind, &opts, &files, embed_imdb_id)?;
    let season = choose_season(&opts, &files)?;
    let episodes = source.list_episodes(&series, season).with_context(|| {
        format!(
            "listing the episodes of {:?} season {season} failed",
            series.title
        )
    })?;
    if episodes.is_empty() {
        bail!(
            "{:?} season {season} has no episodes on the metadata source",
            series.title
        );
    }
    // Best-effort: the search hit may already carry the IMDB id (OMDB);
    // otherwise the source resolves it with one extra request (TMDB).
    let imdb_id = series.imdb_id.clone().or_else(|| source.imdb_id(&series));

    // One-pass matching: summarize every file, then assign the season's
    // episodes across all summaries in a single LLM pass.
    if opts.match_together {
        return run_match_together(
            &files,
            &series,
            season,
            &episodes,
            imdb_id.as_deref(),
            embed_imdb_id,
            density,
            &matcher,
            &opts,
            &config,
            &base,
        );
    }

    let mut claimed: HashSet<u32> = HashSet::new();
    let mut done = 0;
    let mut skipped = 0;
    for file in &files {
        let outcome = process_file(
            file,
            &series,
            season,
            &episodes,
            imdb_id.as_deref(),
            embed_imdb_id,
            subtitle_chars,
            density,
            &matcher,
            &opts,
            &base,
            &mut claimed,
        );
        match outcome {
            Ok(true) => done += 1,
            Ok(false) => skipped += 1,
            Err(error) => {
                eprintln!("mntk: {}: {error:#}", file.display());
                skipped += 1;
            }
        }
    }

    if opts.dry_run {
        println!("dry run: {done} file(s) would be renamed, {skipped} skipped");
    } else {
        println!("done: {done} renamed, {skipped} skipped");
    }
    Ok(())
}

/// Summarizes each file's subtitle text instead of matching it.
///
/// No series, season, or episode list is involved: the LLM writes a
/// summary per file — for the reader to match to episode descriptions by
/// hand. Summaries print to stdout, one block per file; files that fail
/// are reported on stderr and counted, never fatal on their own.
fn run_summarize(
    files: &[PathBuf],
    matcher: &LlmMatcher,
    opts: &TvOpts,
    config: &Config,
) -> Result<()> {
    let level = summary_level(opts, config)?;
    let subtitle_chars = subtitle_chars(opts, config);
    let tool = rustitles_tool(opts);

    let mut done = 0;
    let mut failed = 0;
    for file in files {
        match summarize_file(file, matcher, level, subtitle_chars, &tool) {
            Ok(summary) => {
                println!("== {} ==", file.display());
                println!("{summary}");
                println!();
                done += 1;
            }
            Err(error) => {
                eprintln!("mntk: {}: {error:#}", file.display());
                failed += 1;
            }
        }
    }
    println!("summarized: {done} file(s), {failed} failed");
    Ok(())
}

/// Extracts one file's subtitle text and has the LLM summarize it at the
/// chosen brevity.
fn summarize_file(
    file: &Path,
    matcher: &LlmMatcher,
    level: SummaryLevel,
    subtitle_chars: usize,
    tool: &Tool,
) -> Result<String> {
    let subtitles = extract_text(file, tool)?;
    let text = truncate_subtitle(&subtitles, subtitle_chars);
    matcher
        .summarize(&text, level)
        .with_context(|| "summarizing the episode(s) failed")
}

/// Matches and renames (or plans) one file.
///
/// Returns `Ok(true)` when the file was renamed — or would be, in a dry
/// run — and `Ok(false)` when it was skipped; the reason is reported
/// either way. The episodes the match claimed are recorded in `claimed`
/// so later files cannot steal them.
#[allow(clippy::too_many_arguments)]
fn process_file(
    file: &Path,
    series: &SeriesSearchResult,
    season: u32,
    episodes: &[EpisodeInfo],
    imdb_id: Option<&str>,
    embed_imdb_id: bool,
    subtitle_chars: usize,
    density: NameDensity,
    matcher: &LlmMatcher,
    opts: &TvOpts,
    base: &Path,
    claimed: &mut HashSet<u32>,
) -> Result<bool> {
    let subtitles = extract_text(file, &rustitles_tool(opts))?;
    let text = truncate_subtitle(&subtitles, subtitle_chars);
    // The file's length is matching context, not a requirement: a file
    // that declares no usable duration still gets matched, just without
    // that hint.
    let file_duration = mntk_matroska::duration(file).ok().flatten();

    let request = MatchRequest {
        show: &series.title,
        year: series.year,
        season,
        episodes,
        file_duration,
        subtitles: &text,
    };
    let match_result = matcher
        .match_subtitles(&request)
        .with_context(|| "identifying the episode(s) failed")?;

    let matched = match checked_episodes(&match_result, episodes, season, claimed) {
        Ok(matched) => matched,
        Err(reason) => return skip(file, &reason),
    };

    rename_matched(
        file,
        series,
        season,
        &matched,
        imdb_id,
        embed_imdb_id,
        density,
        opts,
        base,
        claimed,
    )
}

/// Plans the rename for one matched file, checks the destination, and
/// moves (or dry-run plans) the file into the TV layout, recording the
/// matched episode numbers in `claimed`.
///
/// Returns `Ok(true)` when the file was renamed — or would be, in a dry
/// run — and `Ok(false)` when it was skipped because the destination
/// already exists.
#[allow(clippy::too_many_arguments)]
fn rename_matched(
    file: &Path,
    series: &SeriesSearchResult,
    season: u32,
    matched: &[EpisodeInfo],
    imdb_id: Option<&str>,
    embed_imdb_id: bool,
    density: NameDensity,
    opts: &TvOpts,
    base: &Path,
    claimed: &mut HashSet<u32>,
) -> Result<bool> {
    let plan = plan_episode_rename(
        file,
        series,
        season,
        matched,
        imdb_id,
        embed_imdb_id,
        density,
    );
    let target = plan.target_file(base);
    if target.exists() && !opts.force {
        return skip(
            file,
            &format!(
                "destination already exists: {} (use --force to overwrite)",
                target.display()
            ),
        );
    }

    if opts.dry_run {
        println!("would rename:");
        println!("  from: {}", file.display());
        println!("  to:   {}", target.display());
    } else {
        move_file(file, &target).with_context(|| {
            format!("failed to move {} to {}", file.display(), target.display())
        })?;
        println!("renamed:");
        println!("  from: {}", file.display());
        println!("  to:   {}", target.display());
    }

    claimed.extend(matched.iter().map(|episode| episode.number));
    Ok(true)
}

/// Summarizes every file, then matches all summaries against the season's
/// episode list in a single LLM pass, and renames what the model
/// identifies.
///
/// The global pass is what sets this mode apart from the per-file flow:
/// the model sees every summary and the whole episode list at once, so it
/// can assign each episode to the file that describes it best — no
/// episode claimed twice, no locally-good-but-globally-wrong guess.
/// Matching finishes before the first rename, so a failed match leaves
/// every file in place.
#[allow(clippy::too_many_arguments)]
fn run_match_together(
    files: &[PathBuf],
    series: &SeriesSearchResult,
    season: u32,
    episodes: &[EpisodeInfo],
    imdb_id: Option<&str>,
    embed_imdb_id: bool,
    density: NameDensity,
    matcher: &LlmMatcher,
    opts: &TvOpts,
    config: &Config,
    base: &Path,
) -> Result<()> {
    let level = summary_level(opts, config)?;
    let subtitle_chars = subtitle_chars(opts, config);
    let tool = rustitles_tool(opts);

    // Pass 1: one summary per file, printed like --summarize mode's.
    // Files that fail here never reach the matching pass; their errors
    // are reported like any other skip.
    let mut summarized: Vec<(PathBuf, String)> = Vec::new();
    let mut failed = 0;
    for file in files {
        match summarize_file(file, matcher, level, subtitle_chars, &tool) {
            Ok(summary) => {
                println!("== {} ==", file.display());
                println!("{summary}");
                println!();
                summarized.push((file.clone(), summary));
            }
            Err(error) => {
                eprintln!("mntk: {}: {error:#}", file.display());
                failed += 1;
            }
        }
    }
    if summarized.is_empty() {
        bail!("no file could be summarized");
    }

    // Pass 2: one matching pass over all summaries. Neither file names
    // nor list positions reach the prompt: an episode marker in a file
    // name is often wrong — the very thing being fixed — and a batch
    // sorted by name tracks episode order, inviting "the first file is
    // episode one". Files are identified by arbitrary labels instead.
    let labels = file_labels(summarized.iter().map(|(file, _)| file.as_path()));
    let summaries: Vec<FileSummary<'_>> = summarized
        .iter()
        .zip(&labels)
        .map(|((file, summary), label)| FileSummary {
            id: label.as_str(),
            duration: mntk_matroska::duration(file).ok().flatten(),
            summary: summary.as_str(),
        })
        .collect();
    let request = GlobalMatchRequest {
        show: &series.title,
        year: series.year,
        season,
        episodes,
        files: &summaries,
    };
    let matches = matcher
        .match_together(&request)
        .with_context(|| "matching the summaries to episodes failed")?;

    // Pass 3: guard rails and renames, in the order the files came in.
    let mut claimed: HashSet<u32> = HashSet::new();
    let mut done = 0;
    let mut skipped = failed;
    for ((file, _), label) in summarized.iter().zip(&labels) {
        let Some(entry) = matches.iter().find(|entry| entry.file == *label) else {
            skipped += 1;
            skip(file, "the LLM returned no match for this file")?;
            continue;
        };
        let match_result = MatchResult {
            episodes: entry.episodes.clone(),
            confidence: entry.confidence,
            reason: entry.reason.clone(),
        };
        let matched = match checked_episodes(&match_result, episodes, season, &claimed) {
            Ok(matched) => matched,
            Err(reason) => {
                skipped += 1;
                skip(file, &reason)?;
                continue;
            }
        };
        match rename_matched(
            file,
            series,
            season,
            &matched,
            imdb_id,
            embed_imdb_id,
            density,
            opts,
            base,
            &mut claimed,
        ) {
            Ok(true) => done += 1,
            Ok(false) => skipped += 1,
            Err(error) => {
                eprintln!("mntk: {}: {error:#}", file.display());
                skipped += 1;
            }
        }
    }

    if opts.dry_run {
        println!("dry run: {done} file(s) would be renamed, {skipped} skipped");
    } else {
        println!("done: {done} renamed, {skipped} skipped");
    }
    Ok(())
}

/// The label alphabet for global-match file labels: lowercase
/// consonants only. No digits — a label like "k7q" invites the model to
/// read episode 7 into it — and no vowels, because three random letters
/// occasionally spell a word.
const LABEL_ALPHABET: &[u8] = b"bcdfghjkmnpqrstvwxyz";

/// One opaque label per file, for the global-match prompt and reply.
///
/// Labels are derived from a fixed-key hash of the file's path, so the
/// same batch always produces the same labels, and they carry no
/// information about episodes: a label like "1" or "e05" would invite
/// the model to read an episode number into it.
fn file_labels<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    paths.map(|path| unique_label(path, &mut used)).collect()
}

/// The label for one file: three characters from [`LABEL_ALPHABET`],
/// re-hashed with a salt while the label is taken.
///
/// The three-character space holds 21³ = 9,261 labels — plenty for a
/// season, but two paths can collide, and a duplicate label would make
/// two files indistinguishable in the reply. So a taken label is never
/// handed out: the path is re-hashed with a salt until the label is
/// free, and should that space ever saturate, the label grows a
/// character instead. Uniqueness is guaranteed by `used`; the caps only
/// bound a pathological batch, which would need billions of files to
/// exhaust even an eight-character label.
fn unique_label(path: &Path, used: &mut HashSet<String>) -> String {
    for len in 3..=8 {
        for salt in 0..1_000u64 {
            let label = label_at(path, salt, len);
            if used.insert(label.clone()) {
                return label;
            }
        }
    }
    unreachable!("21^8 labels dwarfs any batch; the space cannot exhaust")
}

/// The label for `path` at a given salt and length: the first `len`
/// characters of the hash, read in base [`LABEL_ALPHABET`].
fn label_at(path: &Path, salt: u64, len: usize) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    salt.hash(&mut hasher);
    let mut value = hasher.finish();
    let alphabet = LABEL_ALPHABET.len() as u64;
    (0..len)
        .map(|_| {
            let index = (value % alphabet) as usize;
            value /= alphabet;
            LABEL_ALPHABET[index] as char
        })
        .collect()
}

/// Reports a skip and returns the `false` outcome.
fn skip(file: &Path, reason: &str) -> Result<bool> {
    eprintln!("mntk: skipped {}: {reason}", file.display());
    Ok(false)
}

/// Maps a match's episode numbers to `episodes`, keeping the file order
/// the model reported and dropping repeated claims.
///
/// Rejects empty matches, low confidence, numbers the season does not
/// have, and numbers an earlier file already claimed.
fn checked_episodes(
    match_result: &MatchResult,
    episodes: &[EpisodeInfo],
    season: u32,
    claimed: &HashSet<u32>,
) -> Result<Vec<EpisodeInfo>, String> {
    if match_result.episodes.is_empty() {
        return Err("the LLM could not identify any episodes".to_string());
    }
    if match_result.confidence < CONFIDENCE_FLOOR {
        let mut reason = format!("low confidence ({:.0}%)", match_result.confidence * 100.0);
        if !match_result.reason.is_empty() {
            reason.push_str(": ");
            reason.push_str(&match_result.reason);
        }
        return Err(reason);
    }

    let mut matched = Vec::with_capacity(match_result.episodes.len());
    let mut seen = HashSet::new();
    for number in &match_result.episodes {
        // A repeated claim within one match would otherwise produce names
        // like S01E02E02, which no media server parses correctly.
        if !seen.insert(*number) {
            continue;
        }
        if claimed.contains(number) {
            return Err(format!(
                "episode E{number:02} is already claimed by an earlier file"
            ));
        }
        match episodes.iter().find(|episode| episode.number == *number) {
            Some(episode) => matched.push(episode.clone()),
            None => {
                return Err(format!(
                    "the LLM claims episode E{number:02}, which season {season} does not have"
                ));
            }
        }
    }
    Ok(matched)
}

/// The rustitles invocation for this run: the `--rustitles` binary (else
/// `rustitles` on the PATH) with the tuning flags as given — unset
/// tuning is rustitles' own business.
fn rustitles_tool(opts: &TvOpts) -> Tool {
    let mut tool = Tool::new(
        opts.rustitles
            .clone()
            .unwrap_or_else(|| PathBuf::from("rustitles")),
    );
    tool.workers = opts.rustitles_workers;
    tool.model_size = opts.rustitles_model_size.clone();
    tool.asr_parallel = opts.rustitles_asr_parallel;
    tool
}

/// Extracts the subtitle text of one MKV file.
///
/// Prefers an enabled, non-forced text track, then any enabled text
/// track, then any text track (a forced-only track still beats nothing).
/// Bitmap-only files are converted with `rustitles` — short-term OCR
/// support: the picked bitmap track goes through [`crate::rustitles`],
/// and the tool's SRT output becomes the text. Files with no subtitle
/// track at all fall back to transcribing an audio track with
/// rustitles' speech-to-text.
fn extract_text(file: &Path, tool: &Tool) -> Result<String> {
    let tracks = mntk_matroska::list_tracks(file)
        .with_context(|| format!("failed to read {}", file.display()))?;
    let track = tracks
        .iter()
        .find(|track| track.is_text_subtitle() && track.enabled && !track.forced)
        .or_else(|| {
            tracks
                .iter()
                .find(|track| track.is_text_subtitle() && track.enabled)
        })
        .or_else(|| tracks.iter().find(|track| track.is_text_subtitle()));
    let Some(track) = track else {
        if let Some(bitmap) = pick_bitmap_track(&tracks) {
            eprintln!(
                "mntk: {} has bitmap-only subtitles; converting with rustitles, this may take a while...",
                file.display()
            );
            return crate::rustitles::bitmap_to_text(file, bitmap.number, tool);
        }
        if let Some(audio) = pick_audio_track(&tracks) {
            eprintln!(
                "mntk: {} has no subtitles; transcribing its audio track with rustitles, this may take a while...",
                file.display()
            );
            return crate::rustitles::speech_to_text(file, audio.number, tool);
        }
        bail!("no subtitle or audio tracks found");
    };
    let subtitles = mntk_matroska::extract_subtitle(file, track.number)
        .with_context(|| format!("failed to extract subtitle track {}", track.number))?;
    let text = subtitles.to_plain_text();
    if text.trim().is_empty() {
        bail!("subtitle track {} has no text", track.number);
    }
    Ok(text)
}

/// The bitmap track to convert, mirroring the text-track preference:
/// enabled and non-forced first, then enabled, then any.
fn pick_bitmap_track(tracks: &[mntk_matroska::TrackInfo]) -> Option<&mntk_matroska::TrackInfo> {
    tracks
        .iter()
        .find(|track| track.is_bitmap_subtitle() && track.enabled && !track.forced)
        .or_else(|| {
            tracks
                .iter()
                .find(|track| track.is_bitmap_subtitle() && track.enabled)
        })
        .or_else(|| tracks.iter().find(|track| track.is_bitmap_subtitle()))
}

/// The audio track to transcribe: the default-flagged enabled track first
/// (what players pick), then any enabled track — an enabled track beats a
/// disabled default — then any track (a disabled one still beats nothing).
fn pick_audio_track(tracks: &[mntk_matroska::TrackInfo]) -> Option<&mntk_matroska::TrackInfo> {
    tracks
        .iter()
        .find(|track| track.is_audio() && track.enabled && track.default_track)
        .or_else(|| {
            tracks
                .iter()
                .find(|track| track.is_audio() && track.enabled)
        })
        .or_else(|| tracks.iter().find(|track| track.is_audio()))
}

/// Identifies the series: the `--imdb-id` when given — resolved
/// directly, no search and no picker — else the picker TUI in a terminal,
/// the `--search`/`--select` resolution outside one.
fn choose_series(
    source: &dyn SeriesSource,
    kind: Source,
    opts: &TvOpts,
    files: &[PathBuf],
    embed_imdb_id: bool,
) -> Result<SeriesSearchResult> {
    if let Some(raw) = opts.imdb_id.as_deref() {
        let id = parse_imdb_id(raw)?;
        return source
            .by_imdb_id(&id)
            .with_context(|| format!("resolving IMDb id {id:?} failed"));
    }
    if picker_skipped(is_interactive(), opts.select) {
        choose_series_non_interactive(source, opts, files)
    } else {
        choose_series_interactive(source, kind, opts, files, embed_imdb_id)
    }
}

/// Validates and normalizes an `--imdb-id` value: `tt` followed by
/// digits, trimmed and lower-cased.
///
/// Checked before any request goes out: a typo'd id would otherwise cost
/// a round trip to answer "not found" anyway.
fn parse_imdb_id(raw: &str) -> Result<String> {
    let id = raw.trim().to_ascii_lowercase();
    let valid = id
        .strip_prefix("tt")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if valid {
        Ok(id)
    } else {
        bail!("invalid IMDb id {raw:?}: expected tt followed by digits (e.g. tt0903747)")
    }
}

fn choose_series_interactive(
    source: &dyn SeriesSource,
    kind: Source,
    opts: &TvOpts,
    files: &[PathBuf],
    embed_imdb_id: bool,
) -> Result<SeriesSearchResult> {
    let seed = series_seed(opts, files);
    let search = |term: &str| -> Result<Vec<SeriesSearchResult>> {
        source
            .search_series(term)
            .with_context(|| format!("search for {term:?} failed"))
    };
    match tui::session("tv", &files[0], seed, kind.as_str(), embed_imdb_id, search)? {
        Some(series) => Ok(series),
        None => Err(anyhow::Error::new(Interrupted)),
    }
}

/// The search term to start with: `--search` wins, `--guess` derives a
/// term from the first file name, and otherwise the box starts empty —
/// the file names are never assumed.
fn series_seed(opts: &TvOpts, files: &[PathBuf]) -> tui::Seed {
    if let Some(search) = opts
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return tui::Seed::Search(search.to_string());
    }
    if opts.guess {
        // Episode markers are release junk as far as the series search is
        // concerned: "Show.S01E02.1080p" should search for "Show 1080p".
        let query = derive_query(&files[0])
            .map(|query| strip_episode_markers(&query))
            .filter(|query| !query.is_empty());
        if let Some(query) = query {
            return tui::Seed::Guess(query);
        }
    }
    tui::Seed::Empty
}

/// Drops space-separated episode markers (`S01E02`, `1x02`) from a
/// derived search term.
fn strip_episode_markers(query: &str) -> String {
    query
        .split(' ')
        .filter(|token| !token.is_empty() && !is_episode_marker(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a single (alphanumeric) token is an episode marker.
fn is_episode_marker(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.first() == Some(&b's') {
        // SxxEyy — up to three episode digits, so E105 still counts.
        let (season, index) = take_digits(bytes, 1, 2);
        return season >= 1
            && index < bytes.len()
            && bytes[index] == b'e'
            && complete_marker(bytes, index + 1, 3).is_some();
    }
    // NxxEy — a single season digit.
    let (season, index) = take_digits(bytes, 0, 1);
    season >= 1
        && index < bytes.len()
        && bytes[index] == b'x'
        && complete_marker(bytes, index + 1, 2).is_some()
}

/// The episode number of a marker whose digits end exactly at the token's
/// end; `None` when the token carries more after them.
fn complete_marker(bytes: &[u8], start: usize, max_digits: usize) -> Option<u32> {
    let (episode, end) = take_digits(bytes, start, max_digits);
    (episode >= 1 && end == bytes.len()).then_some(episode)
}

fn choose_series_non_interactive(
    source: &dyn SeriesSource,
    opts: &TvOpts,
    files: &[PathBuf],
) -> Result<SeriesSearchResult> {
    let query = series_seed(opts, files)
        .term()
        .ok_or_else(|| {
            anyhow!(
                "no search term: pass --search <TITLE>, or --guess to derive a term from the file names"
            )
        })?
        .to_string();
    let results = source.search_series(&query)?;
    if results.is_empty() {
        bail!("no results for {query:?}");
    }
    if let Some(selected) = opts.select {
        let series = selected
            .checked_sub(1)
            .and_then(|index| results.get(index as usize))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "--select {selected} is out of range: {} results are available",
                    results.len()
                )
            })?;
        return Ok(series);
    }
    if results.len() == 1 {
        return Ok(results.into_iter().next().expect("len is 1"));
    }
    let mut message = format!(
        "{} results for {query:?}; pass --select N to pick one without a TTY:",
        results.len()
    );
    for (index, series) in results.iter().enumerate() {
        message.push_str(&format!("\n  {}. {}", index + 1, series.label()));
    }
    bail!("{message}")
}

/// Resolves the season: `--season` wins; otherwise a terminal prompts for
/// it (prefilled from an `Sxx` hint in the file names), and a non-
/// interactive session falls back to the hint or fails.
fn choose_season(opts: &TvOpts, files: &[PathBuf]) -> Result<u32> {
    if let Some(season) = opts.season {
        return Ok(season);
    }
    let hint = files.iter().find_map(|file| season_hint(file));
    if is_interactive() {
        return match tui::prompt_season(&files[0], hint)? {
            Some(season) => Ok(season),
            None => Err(anyhow::Error::new(Interrupted)),
        };
    }
    hint.ok_or_else(|| anyhow!("no TTY detected: pass --season N"))
}

/// The season number suggested by a file name, if it carries one: `S02E05`
/// or `1x02` style markers.
fn season_hint(file: &Path) -> Option<u32> {
    let stem = file.file_stem()?.to_string_lossy();
    let bytes = stem.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        // SxxEyy — the marker must stand alone, not sit inside a word.
        let standalone = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        if standalone && (bytes[index] | 0x20) == b's' {
            let (season, next) = take_digits(bytes, index + 1, 2);
            if season >= 1 && next < bytes.len() && (bytes[next] | 0x20) == b'e' {
                let (episode, _) = take_digits(bytes, next + 1, 2);
                if episode >= 1 {
                    return Some(season);
                }
            }
        }
        // NxxEy shorthand: a single season digit, "x", then the episode.
        // The digit must stand alone and be non-zero, and the episode
        // must end the token — that keeps resolution markers like
        // 1080x1920 or 4096x2160 out of the hint.
        if bytes[index].is_ascii_digit()
            && bytes[index] != b'0'
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
            && index + 1 < bytes.len()
            && (bytes[index + 1] | 0x20) == b'x'
        {
            let (episode, next) = take_digits(bytes, index + 2, 2);
            let ends_token = next == bytes.len() || !bytes[next].is_ascii_alphanumeric();
            if episode >= 1 && ends_token {
                return Some(u32::from(bytes[index] - b'0'));
            }
        }
        index += 1;
    }
    None
}

/// Reads up to `max` ASCII digits starting at `start`. Returns the value
/// (zero when there are no digits) and the index just past them.
fn take_digits(bytes: &[u8], start: usize, max: usize) -> (u32, usize) {
    let mut value = 0;
    let mut index = start;
    let mut digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() && digits < max {
        value = value * 10 + u32::from(bytes[index] - b'0');
        index += 1;
        digits += 1;
    }
    (value, index)
}

/// Builds the LLM matcher from CLI flags, environment, and config, in
/// that precedence. The endpoint and model are required — mntk has no
/// default endpoint. The API key is optional: local endpoints need no
/// auth.
fn build_matcher(opts: &TvOpts, config: &Config) -> Result<LlmMatcher> {
    let env_base_url = config::llm_base_url_from_env();
    let env_model = config::llm_model_from_env();
    let env_api_key = config::llm_api_key_from_env();
    let base_url = first_set([
        opts.llm_base_url.as_deref(),
        env_base_url.as_deref(),
        config.llm.base_url.as_deref(),
    ])
    .ok_or_else(|| {
        anyhow!(
            "no LLM endpoint configured: set {LLM_BASE_URL_ENV}, pass --llm-base-url, or add llm.base_url to the config file"
        )
    })?;
    let model = first_set([
        opts.llm_model.as_deref(),
        env_model.as_deref(),
        config.llm.model.as_deref(),
    ])
    .ok_or_else(|| {
        anyhow!(
            "no LLM model configured: set {LLM_MODEL_ENV}, pass --llm-model, or add llm.model to the config file"
        )
    })?;
    let api_key = first_set([
        opts.llm_api_key.as_deref(),
        env_api_key.as_deref(),
        config.llm.api_key.as_deref(),
    ]);
    // The timeout resolves flag first, then the config file; there is no
    // environment counterpart, and with neither set the transport's
    // 30-second default applies. The flag rejects 0 at parse time, but a
    // config value needs its own check.
    let timeout = opts.llm_timeout.or(config.llm.timeout_secs);
    if timeout == Some(0) {
        bail!("llm.timeout_secs in the config file must be at least 1 second");
    }
    Ok(match timeout {
        Some(secs) => LlmMatcher::with_timeout(
            base_url,
            model,
            api_key,
            std::time::Duration::from_secs(secs),
        ),
        None => LlmMatcher::new(base_url, model, api_key),
    })
}

/// The subtitle-text budget per matching request: the `--subtitle-chars`
/// flag, then the config file's `tv.subtitle_chars`, then the built-in
/// cap.
fn subtitle_chars(opts: &TvOpts, config: &Config) -> usize {
    opts.subtitle_chars
        .or(config.tv.subtitle_chars)
        .unwrap_or(DEFAULT_SUBTITLE_CHAR_CAP)
}

/// The file-name density for renames: the `--name-density` flag, then the
/// config file's `tv.name_density`, then the built-in default (superdense).
fn name_density(opts: &TvOpts, config: &Config) -> Result<NameDensity> {
    if let Some(density) = opts.name_density {
        return Ok(density.into());
    }
    if let Some(raw) = config.tv.name_density.as_deref() {
        return raw.parse().map_err(|_| {
            anyhow!(
                "unknown name density {raw:?} in config file (expected one of: superdense, dense, standard, verbose, superverbose)"
            )
        });
    }
    Ok(NameDensity::default())
}

/// The summary brevity: the `--summary-level` flag, then the config file's
/// `tv.summary_level`, then the built-in default (short).
fn summary_level(opts: &TvOpts, config: &Config) -> Result<SummaryLevel> {
    if let Some(level) = opts.summary_level {
        return Ok(level.into());
    }
    if let Some(raw) = config.tv.summary_level.as_deref() {
        return raw.parse().map_err(|_| {
            anyhow!(
                "unknown summary level {raw:?} in config file (expected one of: terse, short, medium, detailed)"
            )
        });
    }
    Ok(SummaryLevel::default())
}

/// The first non-blank value, for the CLI > env > config precedence.
fn first_set(values: [Option<&str>; 3]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

/// Collects the MKV files to process: each path is either a file (which
/// must be an MKV) or a directory (scanned recursively; non-MKV files are
/// ignored).
fn collect_mkv_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            collect_mkv_dir(path, &mut files)?;
        } else if !path.exists() {
            bail!("file not found: {}", path.display());
        } else if is_mkv(path) {
            if path.is_file() {
                files.push(path.clone());
            } else {
                bail!("not a regular file: {}", path.display());
            }
        } else {
            bail!(
                "not an MKV file (only Matroska is supported): {}",
                path.display()
            );
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn collect_mkv_dir(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            collect_mkv_dir(&path, files)?;
        } else if is_mkv(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn is_mkv(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mntk_core::config::TvConfig;
    use mntk_core::source::{SourceError, SourceId};

    fn episode(number: u32) -> EpisodeInfo {
        EpisodeInfo {
            season: 1,
            number,
            title: Some(format!("Episode {number}")),
            plot: None,
            runtime_minutes: None,
        }
    }

    fn match_result(episodes: Vec<u32>, confidence: f64) -> MatchResult {
        MatchResult {
            episodes,
            confidence,
            reason: String::new(),
        }
    }

    fn track(
        number: u64,
        track_type: u64,
        enabled: bool,
        default_track: bool,
    ) -> mntk_matroska::TrackInfo {
        mntk_matroska::TrackInfo {
            number,
            track_type,
            codec_id: "A_AAC".to_string(),
            language: None,
            name: None,
            enabled,
            default_track,
            forced: false,
        }
    }

    fn tv_opts(search: Option<&str>, guess: bool) -> TvOpts {
        TvOpts {
            files: Vec::new(),
            imdb_id: None,
            search: search.map(str::to_string),
            guess,
            select: None,
            season: None,
            dry_run: false,
            force: false,
            no_imdb_id: false,
            summarize: false,
            match_together: false,
            summary_level: None,
            llm_base_url: None,
            llm_model: None,
            llm_api_key: None,
            llm_timeout: None,
            subtitle_chars: None,
            name_density: None,
            rustitles: None,
            rustitles_model_size: None,
            rustitles_workers: None,
            rustitles_asr_parallel: None,
        }
    }

    #[test]
    fn parse_imdb_id_validates_and_normalizes() {
        assert_eq!(parse_imdb_id("tt0903747").unwrap(), "tt0903747");
        // Trimmed and lower-cased.
        assert_eq!(parse_imdb_id("  TT0903747 ").unwrap(), "tt0903747");

        // No tt prefix, non-digit tails, and a bare tt are rejected —
        // before any request goes out.
        for raw in ["0903747", "tt", "ttabc", "tt0903747x", "", "  "] {
            let err = parse_imdb_id(raw).unwrap_err();
            assert!(
                err.to_string().contains("invalid IMDb id"),
                "{raw:?}: {err}"
            );
        }
    }

    /// A series source that answers `by_imdb_id` and fails loudly on
    /// everything else: `--imdb-id` must not search.
    struct ImdbStubSource;

    impl SeriesSource for ImdbStubSource {
        fn search_series(&self, _query: &str) -> Result<Vec<SeriesSearchResult>, SourceError> {
            panic!("--imdb-id must not search");
        }

        fn list_episodes(
            &self,
            _series: &SeriesSearchResult,
            _season: u32,
        ) -> Result<Vec<EpisodeInfo>, SourceError> {
            panic!("--imdb-id resolution does not list episodes");
        }

        fn by_imdb_id(&self, imdb_id: &str) -> Result<SeriesSearchResult, SourceError> {
            Ok(SeriesSearchResult {
                id: SourceId::new(imdb_id.to_string()),
                imdb_id: Some(imdb_id.to_string()),
                title: "Breaking Bad".to_string(),
                year: Some(2008),
            })
        }
    }

    #[test]
    fn choose_series_resolves_imdb_id_without_searching() {
        // A search term rides along to prove it is ignored: --imdb-id
        // conflicts with --search at parse time, so a hand-built opts
        // is the only way to get here.
        let mut opts = tv_opts(Some("must not be used"), false);
        opts.imdb_id = Some("TT0903747".to_string());

        let series = choose_series(&ImdbStubSource, Source::Tmdb, &opts, &[], false).unwrap();
        assert_eq!(series.title, "Breaking Bad");
        assert_eq!(series.imdb_id.as_deref(), Some("tt0903747"));
    }

    #[test]
    fn choose_series_rejects_a_malformed_imdb_id() {
        let mut opts = tv_opts(None, false);
        opts.imdb_id = Some("not-an-id".to_string());

        let err = choose_series(&ImdbStubSource, Source::Tmdb, &opts, &[], false).unwrap_err();
        assert!(err.to_string().contains("invalid IMDb id"), "{err:#}");
    }

    #[test]
    fn subtitle_chars_prefers_flag_then_config_then_default() {
        let mut opts = tv_opts(None, false);
        let config = Config::default();

        // Neither set: the built-in cap.
        assert_eq!(subtitle_chars(&opts, &config), DEFAULT_SUBTITLE_CHAR_CAP);

        // The flag beats the config file...
        opts.subtitle_chars = Some(1000);
        let config = Config {
            tv: TvConfig {
                subtitle_chars: Some(2000),
                ..TvConfig::default()
            },
            ..config
        };
        assert_eq!(subtitle_chars(&opts, &config), 1000);

        // ...and without it, the config file's value applies.
        opts.subtitle_chars = None;
        assert_eq!(subtitle_chars(&opts, &config), 2000);
    }

    #[test]
    fn name_density_prefers_flag_then_config_then_default() {
        let mut opts = tv_opts(None, false);
        let config = Config::default();

        // Neither set: superdense.
        assert_eq!(
            name_density(&opts, &config).unwrap(),
            NameDensity::SuperDense
        );

        // The flag beats the config file...
        opts.name_density = Some(crate::cli::NameDensity::Dense);
        let config = Config {
            tv: TvConfig {
                name_density: Some("verbose".to_string()),
                ..TvConfig::default()
            },
            ..config
        };
        assert_eq!(name_density(&opts, &config).unwrap(), NameDensity::Dense);

        // ...and without it, the config file's value applies.
        opts.name_density = None;
        assert_eq!(name_density(&opts, &config).unwrap(), NameDensity::Verbose);

        // An unknown config value is an error, not a silent fallback.
        let config = Config {
            tv: TvConfig {
                name_density: Some("ultra".to_string()),
                ..TvConfig::default()
            },
            ..config
        };
        assert!(name_density(&opts, &config).is_err());
    }

    #[test]
    fn summary_level_prefers_flag_then_config_then_default() {
        let mut opts = tv_opts(None, false);
        let config = Config::default();

        // Neither set: short.
        assert_eq!(summary_level(&opts, &config).unwrap(), SummaryLevel::Short);

        // The flag beats the config file...
        opts.summary_level = Some(crate::cli::SummaryLevel::Terse);
        let config = Config {
            tv: TvConfig {
                summary_level: Some("detailed".to_string()),
                ..TvConfig::default()
            },
            ..config
        };
        assert_eq!(summary_level(&opts, &config).unwrap(), SummaryLevel::Terse);

        // ...and without it, the config file's value applies.
        opts.summary_level = None;
        assert_eq!(
            summary_level(&opts, &config).unwrap(),
            SummaryLevel::Detailed
        );

        // An unknown config value is an error, not a silent fallback.
        let config = Config {
            tv: TvConfig {
                summary_level: Some("ultra".to_string()),
                ..TvConfig::default()
            },
            ..config
        };
        assert!(summary_level(&opts, &config).is_err());
    }

    #[test]
    fn season_hint_reads_sxxeyy_markers() {
        assert_eq!(season_hint(Path::new("Show.S02E05.1080p.mkv")), Some(2));
        assert_eq!(season_hint(Path::new("show s1e1 remux.mkv")), Some(1));
        assert_eq!(season_hint(Path::new("S12E03 finale.mkv")), Some(12));
    }

    #[test]
    fn season_hint_reads_digit_x_digit_markers() {
        assert_eq!(season_hint(Path::new("Show - 3x07.mkv")), Some(3));
        assert_eq!(season_hint(Path::new("show.9x01.mkv")), Some(9));
    }

    #[test]
    fn season_hint_ignores_non_markers() {
        assert_eq!(season_hint(Path::new("Some Show.mkv")), None);
        // "Season" starts with S but has no digits after it.
        assert_eq!(season_hint(Path::new("Season Finale.mkv")), None);
        // A zero season is not a season.
        assert_eq!(season_hint(Path::new("S0E1.mkv")), None);
        // The marker must stand alone: "Xs2e9" is not a show.
        assert_eq!(season_hint(Path::new("Xs2e9.mkv")), None);
    }

    #[test]
    fn season_hint_ignores_resolution_markers() {
        // 1080x1920 and friends must not masquerade as NxxEy markers.
        assert_eq!(season_hint(Path::new("Show.1080x1920.S01E02.mkv")), Some(1));
        assert_eq!(season_hint(Path::new("Show.1920x1080.S02E01.mkv")), Some(2));
        assert_eq!(season_hint(Path::new("Show.1080x1920.mkv")), None);
        assert_eq!(season_hint(Path::new("Show.4096x2160.S01E02.mkv")), Some(1));
        assert_eq!(season_hint(Path::new("Show.4096x2160.mkv")), None);
        // …while genuine markers still work.
        assert_eq!(season_hint(Path::new("Show.1x02.mkv")), Some(1));
        assert_eq!(season_hint(Path::new("Show - 3x07.mkv")), Some(3));
    }

    #[test]
    fn episode_markers_are_stripped_from_guesses() {
        assert_eq!(strip_episode_markers("Show S01E02 1080p"), "Show 1080p");
        assert_eq!(strip_episode_markers("Show s1e1"), "Show");
        assert_eq!(strip_episode_markers("Show 1x02 x264"), "Show x264");
        // Three-digit episode numbers count as markers too.
        assert_eq!(strip_episode_markers("Show S01E105"), "Show");
        // Non-markers survive, including near-misses.
        assert_eq!(strip_episode_markers("Show 1080p x264"), "Show 1080p x264");
        assert_eq!(strip_episode_markers("S01"), "S01");
        assert_eq!(strip_episode_markers("1x264"), "1x264");
        assert_eq!(strip_episode_markers("S01E02"), "");
    }

    #[test]
    fn series_seed_guess_drops_episode_markers() {
        let opts = tv_opts(None, true);
        let files = [PathBuf::from("Breaking.Bad.S01E02.1080p.mkv")];
        assert_eq!(
            series_seed(&opts, &files),
            tui::Seed::Guess("Breaking Bad 1080p".to_string())
        );

        // A file name that is nothing but markers guesses nothing.
        let files = [PathBuf::from("S01E02.mkv")];
        assert_eq!(series_seed(&opts, &files), tui::Seed::Empty);
    }

    #[test]
    fn rustitles_tool_maps_the_flags() {
        // Unset: the PATH lookup and rustitles' own tuning defaults.
        let tool = rustitles_tool(&tv_opts(None, false));
        assert_eq!(tool.binary, PathBuf::from("rustitles"));
        assert!(tool.workers.is_none());
        assert!(tool.model_size.is_none());
        assert!(tool.asr_parallel.is_none());

        let mut opts = tv_opts(None, false);
        opts.rustitles = Some(PathBuf::from("/opt/rustitles"));
        opts.rustitles_workers = Some(6);
        opts.rustitles_model_size = Some("small".to_string());
        opts.rustitles_asr_parallel = Some(2);
        let tool = rustitles_tool(&opts);
        assert_eq!(tool.binary, PathBuf::from("/opt/rustitles"));
        assert_eq!(tool.workers, Some(6));
        assert_eq!(tool.model_size.as_deref(), Some("small"));
        assert_eq!(tool.asr_parallel, Some(2));
    }

    #[test]
    fn pick_audio_track_prefers_default_then_enabled_then_any() {
        let audio = mntk_matroska::TrackInfo::TYPE_AUDIO;

        // The default-flagged enabled track is what players pick...
        let tracks = [track(1, audio, true, false), track(2, audio, true, true)];
        assert_eq!(pick_audio_track(&tracks).unwrap().number, 2);

        // ...an enabled track beats a disabled default...
        let tracks = [track(1, audio, false, true), track(2, audio, true, false)];
        assert_eq!(pick_audio_track(&tracks).unwrap().number, 2);

        // ...and any audio track still beats nothing.
        let tracks = [track(3, audio, false, false)];
        assert_eq!(pick_audio_track(&tracks).unwrap().number, 3);
    }

    #[test]
    fn pick_audio_track_ignores_non_audio_tracks() {
        // Subtitles and video are not transcription material.
        let tracks = [
            track(1, mntk_matroska::TrackInfo::TYPE_SUBTITLE, true, true),
            track(2, 1, true, true),
        ];
        assert!(pick_audio_track(&tracks).is_none());
        assert!(pick_audio_track(&[]).is_none());
    }

    #[test]
    fn checked_episodes_maps_numbers_to_episodes() {
        let episodes = vec![episode(1), episode(2), episode(3)];
        let matched = checked_episodes(
            &match_result(vec![2, 3], 0.9),
            &episodes,
            1,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            matched.iter().map(|e| e.number).collect::<Vec<_>>(),
            vec![2, 3],
            "the file order the model reported is kept"
        );
    }

    #[test]
    fn checked_episodes_rejects_low_confidence() {
        let episodes = vec![episode(1)];
        let error = checked_episodes(&match_result(vec![1], 0.2), &episodes, 1, &HashSet::new())
            .unwrap_err();
        assert!(error.contains("low confidence"), "{error}");
    }

    #[test]
    fn checked_episodes_rejects_empty_and_unknown_claims() {
        let episodes = vec![episode(1)];
        let error = checked_episodes(&match_result(vec![], 0.9), &episodes, 1, &HashSet::new())
            .unwrap_err();
        assert!(error.contains("could not identify"), "{error}");

        let error = checked_episodes(&match_result(vec![99], 0.9), &episodes, 4, &HashSet::new())
            .unwrap_err();
        assert!(error.contains("E99"), "{error}");
        assert!(error.contains("season 4"), "{error}");
    }

    #[test]
    fn checked_episodes_rejects_claimed_numbers() {
        let episodes = vec![episode(1), episode(2)];
        let mut claimed = HashSet::new();
        claimed.insert(1);
        let error =
            checked_episodes(&match_result(vec![1, 2], 0.9), &episodes, 1, &claimed).unwrap_err();
        assert!(error.contains("claimed"), "{error}");
    }

    #[test]
    fn checked_episodes_drops_repeated_claims() {
        let episodes = vec![episode(1), episode(2), episode(3)];
        let matched = checked_episodes(
            &match_result(vec![2, 2, 3], 0.9),
            &episodes,
            1,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            matched.iter().map(|e| e.number).collect::<Vec<_>>(),
            vec![2, 3],
            "a repeated claim must not produce an S01E02E02 name"
        );
    }

    #[test]
    fn first_set_prefers_the_first_present_value() {
        assert_eq!(
            first_set([Some("cli"), Some("env"), None]).as_deref(),
            Some("cli")
        );
        assert_eq!(
            first_set([None, Some("env"), Some("cfg")]).as_deref(),
            Some("env")
        );
        // Blank values count as unset.
        assert_eq!(
            first_set([Some("  "), None, Some("cfg")]).as_deref(),
            Some("cfg")
        );
        assert_eq!(first_set([None, None, None]), None);
    }

    #[test]
    fn file_labels_are_three_consonants() {
        let files = [PathBuf::from("Show.S01E02.1080p.mkv")];
        let labels = file_labels(files.iter().map(|file| file.as_path()));
        assert_eq!(labels.len(), 1);
        let label = &labels[0];
        assert_eq!(label.len(), 3, "three characters by default: {label}");
        assert!(
            label.chars().all(|c| LABEL_ALPHABET.contains(&(c as u8))),
            "letters only — no digit can be read as an episode: {label}"
        );
    }

    #[test]
    fn file_labels_are_deterministic() {
        let files: Vec<PathBuf> = (0..10)
            .map(|index| PathBuf::from(format!("show - {index:02}.mkv")))
            .collect();
        let first = file_labels(files.iter().map(|file| file.as_path()));
        let second = file_labels(files.iter().map(|file| file.as_path()));
        assert_eq!(first, second, "the same batch labels the same");
    }

    #[test]
    fn file_labels_never_collide() {
        // 300 paths against a 21³ = 9,261 label space: by the birthday
        // paradox, several first-try collisions occur (three with these
        // exact paths) — and every label must still be unique, the
        // salted re-hash resolving each clash.
        let files: Vec<PathBuf> = (0..300)
            .map(|index| PathBuf::from(format!("show - episode {index:03}.mkv")))
            .collect();
        let labels = file_labels(files.iter().map(|file| file.as_path()));
        let unique: HashSet<&String> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "no two files share a label");
        assert!(
            labels.iter().all(|label| (3..=8).contains(&label.len())),
            "labels stay short"
        );
    }

    #[test]
    fn unique_label_resolves_a_taken_label() {
        // The collision path, forced: a path whose natural label is
        // already used must re-hash to a different, unused one.
        let path = Path::new("show - episode 007.mkv");
        let taken = label_at(path, 0, 3);
        let mut used: HashSet<String> = HashSet::from([taken.clone()]);
        let label = unique_label(path, &mut used);
        assert_ne!(label, taken, "the taken label is never handed out");
        assert!(used.contains(&label), "the new label joins the used set");
    }

    #[test]
    fn collect_finds_mkv_files_recursively() {
        let dir = std::env::temp_dir().join(format!("mntk-tv-collect-{}", std::process::id()));
        let nested = dir.join("season 01");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.join("a.mkv"), b"").unwrap();
        std::fs::write(nested.join("b.MKV"), b"").unwrap();
        std::fs::write(dir.join("notes.txt"), b"").unwrap();

        let files = collect_mkv_files(std::slice::from_ref(&dir)).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|file| file.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.mkv", "b.MKV"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_rejects_non_mkv_and_missing_files() {
        // A file that exists but is not an MKV.
        let dir = std::env::temp_dir().join(format!("mntk-tv-collect2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, b"").unwrap();
        let error = collect_mkv_files(&[notes]).unwrap_err();
        assert!(error.to_string().contains("not an MKV"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);

        // Missing paths are "not found", whatever their extension.
        let error = collect_mkv_files(&[PathBuf::from("/nonexistent/mntk/nope.mkv")]).unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
        let error = collect_mkv_files(&[PathBuf::from("/nonexistent/mntk/nope.txt")]).unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
    }

    #[test]
    fn is_mkv_is_case_insensitive() {
        assert!(is_mkv(Path::new("a.mkv")));
        assert!(is_mkv(Path::new("a.MKV")));
        assert!(is_mkv(Path::new("a.MkV")));
        assert!(!is_mkv(Path::new("a.avi")));
        assert!(!is_mkv(Path::new("mkv")));
    }
}
