//! File naming rules.
//!
//! Turns a [`MovieSearchResult`] into a directory and file name suitable
//! for moving a media file into. All functions are pure: no I/O, no
//! environment access, so the rename decision is fully unit-testable.

use std::path::{Path, PathBuf};

use crate::source::{EpisodeInfo, MovieSearchResult, SeriesSearchResult};

/// Characters that are invalid in file names.
///
/// This is Windows' set (the most restrictive common denominator) plus the
/// backslash; the original bash scripts used the same set minus `\`.
const INVALID_CHARS: &[char] = &[':', '\\', '/', '*', '"', '<', '>', '|', '?'];

/// Replaces characters that are invalid in file names with `_`.
///
/// Leading whitespace is trimmed and any trailing run of dots and
/// whitespace is stripped, both of which are problematic on Windows.
pub fn sanitize(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if INVALID_CHARS.contains(&c) { '_' } else { c })
        .collect();
    let trimmed = replaced.trim_start();
    let end = trimmed
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .len();
    trimmed[..end].to_string()
}

/// Checks that `id` looks like an IMDB id: `tt` followed by 7 to 10 digits.
///
/// The `tt` prefix is accepted in either case; ids are conventionally
/// lowercase.
pub fn is_valid_imdb_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() >= 9
        && bytes.len() <= 12
        && (bytes[0] == b't' || bytes[0] == b'T')
        && (bytes[1] == b't' || bytes[1] == b'T')
        && bytes[2..].iter().all(u8::is_ascii_digit)
}

/// The computed names for a rename operation.
///
/// Both names are relative to whatever base directory the caller chooses
/// (the CLI uses the current working directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePlan {
    /// The movie directory name, e.g. `The Matrix (1999)`.
    pub dir_name: String,
    /// The file name including extension, e.g.
    /// `The Matrix (1999) [imdbid-tt0133093].mkv`.
    pub file_name: String,
}

impl RenamePlan {
    /// The movie directory path under `base`.
    pub fn target_dir(&self, base: &Path) -> PathBuf {
        base.join(&self.dir_name)
    }

    /// The final file path under `base`.
    pub fn target_file(&self, base: &Path) -> PathBuf {
        self.target_dir(base).join(&self.file_name)
    }
}

/// Computes the directory and file name for moving `source` to its new
/// location according to the metadata in `result`.
///
/// The layout is `<dir_name>/<file_name>` where `dir_name` is the sanitized
/// `Title (Year)` and `file_name` is that plus an optional
/// `[imdbid-ttXXXXXXX]` tag (Jellyfin recognizes it) and the source file's
/// extension.
pub fn plan_rename(source: &Path, result: &MovieSearchResult, embed_imdb_id: bool) -> RenamePlan {
    let base = base_name(&result.title, result.year);
    let dir_name = sanitize(&base);
    let mut stem = dir_name.clone();
    if embed_imdb_id && let Some(id) = result.imdb_id.as_deref().filter(|id| is_valid_imdb_id(id)) {
        // Normalize to lowercase: that is the canonical form.
        stem.push_str(&format!(" [imdbid-{}]", id.to_ascii_lowercase()));
    }
    let file_name = match source.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem,
    };
    RenamePlan {
        dir_name,
        file_name,
    }
}

fn base_name(title: &str, year: Option<u16>) -> String {
    match year {
        Some(year) => format!("{title} ({year})"),
        None => title.to_string(),
    }
}

/// The computed names for an episode rename operation.
///
/// All names are relative to whatever base directory the caller chooses
/// (the CLI uses the current working directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeRenamePlan {
    /// The show directory name, e.g. `Breaking Bad (2008)`.
    pub show_dir: String,
    /// The season directory name, e.g. `Season 01`.
    pub season_dir: String,
    /// The file name including extension, e.g.
    /// `Breaking Bad (2008) - S01E02 - Hit the Monkey [imdbid-tt0903747].mkv`.
    pub file_name: String,
}

impl EpisodeRenamePlan {
    /// The final file path under `base`.
    pub fn target_file(&self, base: &Path) -> PathBuf {
        base.join(&self.show_dir)
            .join(&self.season_dir)
            .join(&self.file_name)
    }
}

/// The show directory name for `series`: the sanitized `Title (Year)`,
/// e.g. `Breaking Bad (2008)`.
pub fn series_dir_name(series: &SeriesSearchResult) -> String {
    sanitize(&base_name(&series.title, series.year))
}

/// How much metadata an episode file name carries.
///
/// The ladder runs from [`NameDensity::SuperVerbose`] (show, year, episode
/// code, episode title, IMDB id) down to [`NameDensity::SuperDense`] (just
/// the word "Episode" and the code). The show and season directories are
/// the same at every level — media servers need that shape — only the file
/// name varies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NameDensity {
    /// `Breaking Bad (2008) - S01E02 - Pilot [imdbid-tt0903747].mkv`
    SuperVerbose,
    /// `Breaking Bad (2008) - S01E02 - Pilot.mkv`
    Verbose,
    /// `Breaking Bad - S01E02 - Pilot.mkv`
    Standard,
    /// `Breaking Bad - S01E02.mkv`
    Dense,
    /// `Episode S01E02.mkv`
    #[default]
    SuperDense,
}

impl NameDensity {
    /// The canonical name, as spelled by the `--name-density` flag and the
    /// config file's `tv.name_density`.
    pub fn as_str(self) -> &'static str {
        match self {
            NameDensity::SuperVerbose => "superverbose",
            NameDensity::Verbose => "verbose",
            NameDensity::Standard => "standard",
            NameDensity::Dense => "dense",
            NameDensity::SuperDense => "superdense",
        }
    }

    /// Whether the file name carries the episode title.
    fn shows_episode_title(self) -> bool {
        matches!(
            self,
            NameDensity::SuperVerbose | NameDensity::Verbose | NameDensity::Standard
        )
    }

    /// Whether the `[imdbid-…]` tag may be embedded at all: only the top
    /// of the ladder carries it, so every level stays distinct.
    fn shows_imdb_id(self) -> bool {
        matches!(self, NameDensity::SuperVerbose)
    }
}

impl std::str::FromStr for NameDensity {
    type Err = ();

    /// Accepts the canonical names case-insensitively, with or without a
    /// hyphen (`super-verbose`, `SUPERDENSE`, ...), for config files.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let canonical: String = s
            .chars()
            .filter(|c| *c != '-')
            .flat_map(char::to_lowercase)
            .collect();
        match canonical.as_str() {
            "superverbose" => Ok(NameDensity::SuperVerbose),
            "verbose" => Ok(NameDensity::Verbose),
            "standard" => Ok(NameDensity::Standard),
            "dense" => Ok(NameDensity::Dense),
            "superdense" => Ok(NameDensity::SuperDense),
            _ => Err(()),
        }
    }
}

/// Computes the directory and file names for moving one episode file (or a
/// multi-episode file) into the Jellyfin/Plex TV layout.
///
/// The directories are always `<Show (Year)>/Season NN/` — media servers
/// need that shape — while `density` picks the file name's verbosity, from
/// [`NameDensity::SuperVerbose`]
/// (`<Show (Year)> - S01E02 - <Title> [imdbid-…].<ext>`) down to
/// [`NameDensity::SuperDense`] (`Episode S01E02.<ext>`).
///
/// `episodes` are the episodes the file contains, in season order; the
/// first one supplies the title. A file with several episodes gets the
/// scene-standard multi-episode code `S01E02E03`.
///
/// The IMDB id tag is embedded only at [`NameDensity::SuperVerbose`], and
/// only when `embed_imdb_id` is set and `imdb_id` is a well-formed IMDB id.
pub fn plan_episode_rename(
    source: &Path,
    series: &SeriesSearchResult,
    season: u32,
    episodes: &[EpisodeInfo],
    imdb_id: Option<&str>,
    embed_imdb_id: bool,
    density: NameDensity,
) -> EpisodeRenamePlan {
    let show_dir = series_dir_name(series);
    let season_dir = format!("Season {season:02}");

    let first = episodes
        .first()
        .expect("an episode rename needs at least one episode");
    let code = episode_code(season, episodes);

    let mut stem = match density {
        NameDensity::SuperVerbose | NameDensity::Verbose => format!("{show_dir} - S{code}"),
        NameDensity::Standard | NameDensity::Dense => {
            format!("{} - S{code}", sanitize(&series.title))
        }
        NameDensity::SuperDense => format!("Episode S{code}"),
    };
    if density.shows_episode_title()
        && let Some(title) = first
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    {
        stem.push_str(&format!(" - {}", sanitize(title)));
    }
    if density.shows_imdb_id()
        && embed_imdb_id
        && let Some(id) = imdb_id.filter(|id| is_valid_imdb_id(id))
    {
        // Normalize to lowercase: that is the canonical form.
        stem.push_str(&format!(" [imdbid-{}]", id.to_ascii_lowercase()));
    }
    let file_name = match source.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem,
    };
    EpisodeRenamePlan {
        show_dir,
        season_dir,
        file_name,
    }
}

/// The episode code for a (possibly multi-episode) file: `01E02`, `01E02E03`.
fn episode_code(season: u32, episodes: &[EpisodeInfo]) -> String {
    let mut code = format!("{season:02}");
    for episode in episodes {
        code.push_str(&format!("E{:02}", episode.number));
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SourceId;

    fn result(title: &str, year: Option<u16>, imdb_id: Option<&str>) -> MovieSearchResult {
        MovieSearchResult {
            id: SourceId::new(imdb_id.unwrap_or("tt0000000")),
            imdb_id: imdb_id.map(str::to_string),
            title: title.to_string(),
            year,
        }
    }

    #[test]
    fn sanitize_replaces_each_invalid_character() {
        for invalid in ['/', '\\', ':', '*', '"', '<', '>', '|', '?'] {
            let input = format!("a{invalid}b");
            assert_eq!(sanitize(&input), "a_b", "failed for {invalid:?}");
        }
    }

    #[test]
    fn sanitize_leaves_valid_characters_untouched() {
        assert_eq!(sanitize("The Matrix (1999)"), "The Matrix (1999)");
        // Unicode is preserved; only the invalid ASCII set is replaced.
        assert_eq!(sanitize("Šöme Mörvie: 24\""), "Šöme Mörvie_ 24_");
    }

    #[test]
    fn sanitize_trims_whitespace_and_trailing_dots() {
        assert_eq!(sanitize("  padded  "), "padded");
        assert_eq!(sanitize("trailing..."), "trailing");
        assert_eq!(sanitize("dots . . "), "dots");
        assert_eq!(sanitize("no trailing junk"), "no trailing junk");
    }

    #[test]
    fn plan_normalizes_imdb_id_case() {
        let plan = plan_rename(
            Path::new("/tmp/a.mkv"),
            &result("The Matrix", Some(1999), Some("TT0133093")),
            true,
        );
        assert_eq!(plan.file_name, "The Matrix (1999) [imdbid-tt0133093].mkv");
    }

    #[test]
    fn sanitize_handles_empty_and_degenerate_input() {
        assert_eq!(sanitize(""), "");
        assert_eq!(sanitize("..."), "");
        assert_eq!(sanitize("///"), "___");
    }

    #[test]
    fn is_valid_imdb_id_accepts_tt_plus_7_to_10_digits() {
        assert!(is_valid_imdb_id("tt0133093"));
        assert!(is_valid_imdb_id("TT0133093"));
        assert!(is_valid_imdb_id("tt1234567890"));
        assert!(!is_valid_imdb_id("tt123456")); // too short
        assert!(!is_valid_imdb_id("tt12345678901")); // too long
        assert!(!is_valid_imdb_id("xx0133093")); // wrong prefix
        assert!(!is_valid_imdb_id("tt0133o93")); // non-digit
    }

    #[test]
    fn plan_with_year_and_imdb_id() {
        let plan = plan_rename(
            Path::new("/tmp/The.Matrix.1999.1080p.mkv"),
            &result("The Matrix", Some(1999), Some("tt0133093")),
            true,
        );
        assert_eq!(plan.dir_name, "The Matrix (1999)");
        assert_eq!(plan.file_name, "The Matrix (1999) [imdbid-tt0133093].mkv");
    }

    #[test]
    fn plan_without_imdb_embedding() {
        let plan = plan_rename(
            Path::new("/tmp/a.mkv"),
            &result("The Matrix", Some(1999), Some("tt0133093")),
            false,
        );
        assert_eq!(plan.file_name, "The Matrix (1999).mkv");
    }

    #[test]
    fn plan_ignores_invalid_imdb_ids() {
        let plan = plan_rename(
            Path::new("/tmp/a.mkv"),
            &result("The Matrix", Some(1999), Some("not-an-id")),
            true,
        );
        assert_eq!(plan.file_name, "The Matrix (1999).mkv");
    }

    #[test]
    fn plan_without_year_omits_parentheses() {
        let plan = plan_rename(
            Path::new("/tmp/a.avi"),
            &result("Mystery", None, None),
            true,
        );
        assert_eq!(plan.dir_name, "Mystery");
        assert_eq!(plan.file_name, "Mystery.avi");
    }

    #[test]
    fn plan_sanitizes_the_title() {
        let plan = plan_rename(
            Path::new("/tmp/a.mkv"),
            &result("Schindler's List: The Cut", Some(1993), None),
            false,
        );
        assert_eq!(plan.dir_name, "Schindler's List_ The Cut (1993)");
        assert_eq!(plan.file_name, "Schindler's List_ The Cut (1993).mkv");
    }

    #[test]
    fn plan_preserves_the_source_extension_case() {
        let plan = plan_rename(
            Path::new("/tmp/a.MP4"),
            &result("X", Some(2000), None),
            false,
        );
        assert_eq!(plan.file_name, "X (2000).MP4");
    }

    #[test]
    fn plan_without_extension_has_no_dot() {
        let plan = plan_rename(Path::new("/tmp/a"), &result("X", Some(2000), None), false);
        assert_eq!(plan.file_name, "X (2000)");
    }

    #[test]
    fn target_paths_join_under_base() {
        let plan = RenamePlan {
            dir_name: "The Matrix (1999)".to_string(),
            file_name: "The Matrix (1999).mkv".to_string(),
        };
        let base = Path::new("/home/user/movies");
        assert_eq!(
            plan.target_dir(base),
            Path::new("/home/user/movies/The Matrix (1999)")
        );
        assert_eq!(
            plan.target_file(base),
            Path::new("/home/user/movies/The Matrix (1999)/The Matrix (1999).mkv")
        );
    }

    fn series(title: &str, year: Option<u16>) -> SeriesSearchResult {
        SeriesSearchResult {
            id: SourceId::new("533"),
            imdb_id: Some("tt0903747".to_string()),
            title: title.to_string(),
            year,
        }
    }

    fn episode(number: u32, title: Option<&str>, plot: Option<&str>) -> EpisodeInfo {
        EpisodeInfo {
            season: 1,
            number,
            title: title.map(str::to_string),
            plot: plot.map(str::to_string),
            runtime_minutes: None,
        }
    }

    #[test]
    fn episode_plan_full_layout() {
        let plan = plan_episode_rename(
            Path::new("/tmp/bb_s01e02.mkv"),
            &series("Breaking Bad", Some(2008)),
            1,
            &[episode(2, Some("The Cat's in the Bag..."), None)],
            Some("tt0903747"),
            true,
            NameDensity::SuperVerbose,
        );
        assert_eq!(plan.show_dir, "Breaking Bad (2008)");
        assert_eq!(plan.season_dir, "Season 01");
        // Trailing dots in the episode title are stripped by sanitize.
        assert_eq!(
            plan.file_name,
            "Breaking Bad (2008) - S01E02 - The Cat's in the Bag [imdbid-tt0903747].mkv"
        );
        assert_eq!(
            plan.target_file(Path::new("/tv")),
            Path::new(
                "/tv/Breaking Bad (2008)/Season 01/Breaking Bad (2008) - S01E02 - The Cat's in the Bag [imdbid-tt0903747].mkv"
            )
        );
    }

    #[test]
    fn episode_plan_multi_episode_file() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Breaking Bad", Some(2008)),
            1,
            &[episode(2, Some("One"), None), episode(3, Some("Two"), None)],
            Some("tt0903747"),
            true,
            NameDensity::SuperVerbose,
        );
        // The title comes from the first episode only.
        assert_eq!(
            plan.file_name,
            "Breaking Bad (2008) - S01E02E03 - One [imdbid-tt0903747].mkv"
        );
    }

    #[test]
    fn episode_plan_without_title_omits_the_dash() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Some Show", None),
            3,
            &[episode(12, None, None)],
            None,
            false,
            NameDensity::SuperVerbose,
        );
        assert_eq!(plan.show_dir, "Some Show");
        assert_eq!(plan.season_dir, "Season 03");
        assert_eq!(plan.file_name, "Some Show - S03E12.mkv");
    }

    #[test]
    fn episode_plan_ignores_invalid_imdb_ids() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Some Show", Some(2020)),
            1,
            &[episode(1, Some("Pilot"), None)],
            Some("not-an-id"),
            true,
            NameDensity::SuperVerbose,
        );
        assert_eq!(plan.file_name, "Some Show (2020) - S01E01 - Pilot.mkv");
    }

    #[test]
    fn series_dir_name_is_the_sanitized_title_and_year() {
        assert_eq!(
            series_dir_name(&series("Breaking Bad", Some(2008))),
            "Breaking Bad (2008)"
        );
        assert_eq!(series_dir_name(&series("Some Show", None)), "Some Show");
        assert_eq!(
            series_dir_name(&series("Show: The <Reboot>", Some(2020))),
            "Show_ The _Reboot_ (2020)"
        );
    }

    #[test]
    fn episode_plan_zero_pads_seasons_and_episodes() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Show", Some(2000)),
            7,
            &[episode(9, Some("Nine"), None)],
            None,
            false,
            NameDensity::SuperVerbose,
        );
        assert_eq!(plan.season_dir, "Season 07");
        assert_eq!(plan.file_name, "Show (2000) - S07E09 - Nine.mkv");

        // Three-digit episode numbers are not truncated.
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Show", Some(2000)),
            1,
            &[episode(105, None, None)],
            None,
            false,
            NameDensity::SuperVerbose,
        );
        assert!(plan.file_name.contains("S01E105"), "{}", plan.file_name);
    }

    #[test]
    fn episode_plan_sanitizes_show_and_episode_titles() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Show: The Reboot <2020>", None),
            1,
            &[episode(1, Some("Pilot: Part 1/2"), None)],
            None,
            false,
            NameDensity::SuperVerbose,
        );
        assert_eq!(plan.show_dir, "Show_ The Reboot _2020_");
        assert_eq!(
            plan.file_name,
            "Show_ The Reboot _2020_ - S01E01 - Pilot_ Part 1_2.mkv"
        );
    }

    #[test]
    fn episode_plan_honours_the_density_ladder() {
        let file = Path::new("file.mkv");
        let series = series("Breaking Bad", Some(2008));
        let episodes = [
            episode(1, Some("Pilot"), None),
            episode(2, Some("The Cat's in the Bag..."), None),
        ];
        let plan = |density| {
            plan_episode_rename(
                file,
                &series,
                1,
                &episodes,
                Some("tt0903747"),
                true,
                density,
            )
        };

        assert_eq!(
            plan(NameDensity::SuperVerbose).file_name,
            "Breaking Bad (2008) - S01E01E02 - Pilot [imdbid-tt0903747].mkv"
        );
        assert_eq!(
            plan(NameDensity::Verbose).file_name,
            "Breaking Bad (2008) - S01E01E02 - Pilot.mkv"
        );
        assert_eq!(
            plan(NameDensity::Standard).file_name,
            "Breaking Bad - S01E01E02 - Pilot.mkv"
        );
        assert_eq!(
            plan(NameDensity::Dense).file_name,
            "Breaking Bad - S01E01E02.mkv"
        );
        assert_eq!(
            plan(NameDensity::SuperDense).file_name,
            "Episode S01E01E02.mkv"
        );

        // The directories never change with density.
        for density in [
            NameDensity::SuperVerbose,
            NameDensity::Verbose,
            NameDensity::Standard,
            NameDensity::Dense,
            NameDensity::SuperDense,
        ] {
            let plan = plan(density);
            assert_eq!(plan.show_dir, "Breaking Bad (2008)");
            assert_eq!(plan.season_dir, "Season 01");
        }
    }

    #[test]
    fn episode_plan_single_episode_at_superdense() {
        let plan = plan_episode_rename(
            Path::new("file.mkv"),
            &series("Breaking Bad", Some(2008)),
            4,
            &[episode(1, Some("Pilot"), None)],
            Some("tt0903747"),
            true,
            NameDensity::SuperDense,
        );
        assert_eq!(plan.file_name, "Episode S04E01.mkv");
    }

    #[test]
    fn episode_plan_dense_levels_never_embed_the_imdb_id() {
        // Even with embedding on, the tag stays out of the denser names.
        for density in [
            NameDensity::Standard,
            NameDensity::Dense,
            NameDensity::SuperDense,
        ] {
            let plan = plan_episode_rename(
                Path::new("file.mkv"),
                &series("Some Show", Some(2020)),
                1,
                &[episode(1, Some("Pilot"), None)],
                Some("tt0903747"),
                true,
                density,
            );
            assert!(
                !plan.file_name.contains("imdbid"),
                "{density:?} must not carry the tag: {}",
                plan.file_name
            );
        }
    }

    #[test]
    fn superdense_is_the_default_density() {
        assert_eq!(NameDensity::default(), NameDensity::SuperDense);
    }

    #[test]
    fn name_density_parses_flag_and_config_spellings() {
        assert_eq!(
            "superdense".parse::<NameDensity>(),
            Ok(NameDensity::SuperDense)
        );
        assert_eq!(
            "Super-Dense".parse::<NameDensity>(),
            Ok(NameDensity::SuperDense)
        );
        assert_eq!(
            "SUPERVERBOSE".parse::<NameDensity>(),
            Ok(NameDensity::SuperVerbose)
        );
        assert_eq!("standard".parse::<NameDensity>(), Ok(NameDensity::Standard));
        assert!("ultra".parse::<NameDensity>().is_err());
        assert_eq!(NameDensity::SuperDense.as_str(), "superdense");
    }
}
