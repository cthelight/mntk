# mntk — Media Naming Toolkit

A suite of fast, efficient command-line tools for naming local media files
using metadata from public sources.

`mntk` replaces a collection of bash + `curl` + `jq` + `dialog` scripts with
a single, well-tested Rust binary. `mntk movie` ports
`movie_search_and_rename_single` from `legacy/media_funcs.sh`; `mntk tv`
adds episode-level naming driven by subtitle text and a local LLM.

## Status

`mntk movie` and `mntk tv` are functional.

## Requirements

- Rust (edition 2024 toolchain)
- An [OMDB API key](https://www.omdbapi.com/apikey.aspx) — free, and required
  by OMDB even for the basic API
- For `mntk tv`: a [TMDB API key](https://www.themoviedb.org/) (recommended —
  OMDB episode listings carry no plots, which the LLM matcher leans on) and
  an OpenAI-compatible LLM endpoint — local (Ollama, llama.cpp, vLLM, LM
  Studio, …) or hosted (pass an API key; it travels as a Bearer token).
  There is no default endpoint: it must be configured.

## Building

```sh
make            # debug build
make release    # release build -> target/release/mntk
make install    # installs to $PREFIX/bin (default: ~/.local/bin)
make uninstall  # removes it again
```

`PREFIX` can be overridden: `make install PREFIX=/usr/local`
(sudo may be required for system prefixes).

## `mntk movie`

Searches the metadata source for the movie a file belongs to, then moves it
into a `<Title (Year)>/` folder under the **current working directory**:

```
The.Matrix.1999.1080p.mkv
    → The Matrix (1999)/The Matrix (1999) [imdbid-tt0133093].mkv
```

The `[imdbid-ttXXXXXXX]` tag is recognized by Jellyfin (and other media
servers) for library matching; the folder name stays clean.

### Usage

```
mntk movie [OPTIONS] <FILE>
```

| Flag | Description |
|---|---|
| `--search <TITLE>` | Search term. In a terminal this prefills the input box (editable); outside a terminal it is used directly. |
| `--guess` | Derive the search term from the file name (bracketed tags dropped, tokens stop after the first year). Mutually exclusive with `--search`. |
| `--select <N>` | Pick result N (1-based) without prompting — even in a terminal, the result resolves directly (no picker). |
| `--dry-run` | Print the planned move without touching anything. |
| `--force` | Overwrite an existing file at the destination. |
| `--no-imdb-id` | Do not embed the `[imdbid-…]` tag in the file name. |
| `--source <SOURCE>` | Metadata source (`omdb` or `tmdb`). Global; may appear before or after the subcommand. |
| `--api-key <KEY>` | API key for the selected source. Global; highest-priority key source. |
| `--config <PATH>` | Config file to use instead of the default location. Global. |

### Interactive (terminal)

```sh
cd ~/Downloads
mntk movie "The.Matrix.1999.1080p.mkv"
```

A dialog-style TUI opens, rendered in-process with ratatui (no external
`dialog` tool required). Every screen is a centered dialog with a title bar
(`1/2 search` / `2/2 pick`) and a footer of key hints:

1. An **input box** for the search term. It starts empty — the file name is
   never assumed. Prefill it with `--search <TITLE>`, or pass `--guess` to
   derive a term from the file name (bracketed release tags dropped, tokens
   stop after the first year-like one, so `The.Matrix.1999.1080p.mkv` becomes
   `The Matrix 1999`); a note under the box shows where the prefill came
   from. Edit with arrows, Home/End, Ctrl+A/E, Backspace/Delete, then press
   Enter to search.
2. Every result is shown in a **menu** as `Title (Year)` with the id on the
   right, plus a **Search again…** item at the bottom. Arrow keys move,
   `1`–`9` pick a numbered result directly, PgUp/PgDn page long lists, and
   Enter selects. Below the list, a **rename preview** box shows exactly
   where the file will move for the highlighted result. If the first search
   was wrong, pick **Search again…** and the input box reopens prefilled
   with your last term — no restart needed.
3. A failed or empty search shows a message screen; Enter returns to the
   input box prefilled with the same term.
4. The file is moved. Esc or Ctrl+C at any point aborts with exit code 130.

### Non-interactive (no TTY)

Prompts are impossible without a terminal, so the command is fully
deterministic:

```sh
mntk movie movie.mkv --search "The Matrix" --select 1
```

- A search term is required: pass `--search <TITLE>` explicitly, or `--guess`
  to derive one from the file name.
- A single match is selected automatically; `--select <N>` picks explicitly.
- Several matches and no `--select` is an error that lists every candidate
  (with ids) so you can rerun with `--select`.
- The loop/retry behavior of interactive mode never happens; zero results
  are a plain error.

### Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Failure (missing file, no API key, no results, destination collision, network/HTTP error, …) |
| `2` | Command-line usage error (clap) |
| `130` | Interrupted (Ctrl+C) |

### Naming rules

- The invalid file-name character set `: \ / * " < > | ?` is replaced with
  `_`, leading whitespace is trimmed, and trailing dots/whitespace are
  stripped (the most restrictive common denominator, Windows included).
- The source file's extension is preserved (the legacy script hard-coded
  `.mkv`).
- The IMDB id is embedded only when well-formed (`tt` + 7–10 digits) and is
  normalized to lowercase.

## `mntk tv`

Takes MKV files (or directories scanned recursively), identifies the series
and season, extracts each file's subtitle text **in pure Rust** (no ffmpeg),
asks a local LLM which episode(s) the file contains, and renames it into
the Jellyfin/Plex TV layout under the **current working directory**:

```
episodes/bb.s01e02.1080p.mkv
    → Breaking Bad (2008)/Season 01/Breaking Bad (2008) - S01E02 - The Cat's in the Bag [imdbid-tt0903747].mkv
```

A file holding two episodes gets the scene-standard multi-episode code:
`… - S01E02E03 - <Title>.mkv` (the title comes from the first episode).

### How a file is matched

1. **Subtitle extraction** — the first enabled, non-forced text subtitle
   track (`S_TEXT/UTF8`, `S_TEXT/ASS`, …) is parsed out of the Matroska
   container directly; ASS markup and lacing are handled. Bitmap-only files
   (PGS, VobSub) are converted by shelling out to `rustitles` — an OCR tool
   for bitmap subtitles, which needs Tesseract — and files with no subtitles
   at all fall back to transcribing an audio track with `rustitles`'
   speech-to-text (Whisper, voice-activity windowed); either way the result
   is matched like any other text. `--rustitles <PATH>` points at a non-PATH
   install.
2. **Episode identification** — the subtitle text (head and tail kept,
   middle omitted beyond `--subtitle-chars`), the file's own length (read
   from the Matroska `Duration` element), and the season's episode list
   (titles, plots, and runtimes) go to the configured OpenAI-compatible
   chat endpoint at temperature 0. The prompt tells the model that a
   "Part 2" file often opens with a recap of Part 1 — recap text is not
   new episode content — and that the runtimes must add up to the file's
   length, so a 25-minute file is never reported as holding two 25-minute
   episodes. It also tells the model not to overthink: this is a quick
   lookup, so decide from the dialogue and answer with the JSON at once —
   no reasoning or preamble. The reply must be a JSON object with the
   episode numbers, a confidence, and a reason; an unparseable reply is
   retried once with a sterner instruction.
3. **Guard rails** — a file is *not* renamed when the LLM identifies no
   episodes, reports confidence below 0.5, claims an episode the season does
   not have, or claims an episode an earlier file already took. Existing
   destinations are kept unless `--force`. Skipped files are reported and
   left in place; the run ends with a `renamed/skipped` summary.

### Summarize mode

When the LLM struggles to match a file — or you simply want to identify the
episodes by hand — `--summarize` skips the match (and the rename) entirely:
each file's subtitle text goes to the LLM, which writes a summary of what
happens. The summaries print to stdout, one block per file, and you match
them to the season's episode descriptions yourself.

```sh
# One summary per file, at the default brevity:
mntk tv --summarize ~/Downloads/episodes

# Longer summaries, kept for cross-referencing:
mntk tv --summarize --summary-level detailed bb.s01e02.mkv > summaries.txt
```

- No series, season, or episode list is involved — and no metadata API key
  is needed either. The prompt tells the model not to guess episode numbers
  or titles: the matching is yours.
- `--summary-level` picks the brevity: `terse` (one sentence), `short` (two
  or three sentences, the default), `medium` (one paragraph), or `detailed`
  (several paragraphs). The config file's `tv.summary_level` sets the
  default.
- `--subtitle-chars` and the rustitles flags apply as usual — bitmap OCR
  and audio transcription feed the summaries too.
- Files that fail (no subtitle or audio track, LLM trouble) are reported on
  stderr and counted; the run ends with a `summarized/failed` tally.

### Match-together mode

Per-file matching can fail when two files plausibly fit the same episode, or
when a summary is too thin to match in isolation. `--match-together` melds
the two passes: every file is summarized first, then **one** prompt carries
all the summaries plus the season's episode list, and the model assigns the
episodes across the whole batch at once — every episode to the file that
describes it best, no episode claimed twice, highest overall confidence.
Files are renamed as in the normal flow, with the same guard rails.

```sh
# Summarize every file, then match the batch in one pass and rename:
mntk tv --match-together ~/Downloads/episodes

# With longer summaries for a harder season:
mntk tv --match-together --summary-level detailed ~/Downloads/episodes
```

- The summarize pass prints each summary to stdout as it is written, like
  `--summarize` mode. Files that fail there never reach the matching pass;
  their errors are reported and counted like any other skip.
- The matching pass sees the episode list (titles, plots, runtimes) and
  every file's length and summary — never the file name or its position:
  an episode marker in a file name is often the very thing that is wrong,
  and a batch sorted by name invites the easy wrong answer "the first
  file is episode one". Files are identified by an arbitrary three-letter
  label (no digits, so nothing in a label can be read as an episode
  number), and the prompt says the labels carry no episode information.
  The prompt also states the global rules — no episode to two files, best
  overall assignment, multi-episode files in order, recap text is not new
  content, lengths must add up — and the reply is the same JSON contract,
  retried once on an unparseable answer.
- Matching finishes before the first rename: a failed match leaves every
  file in place. Afterwards the usual guard rails apply — the confidence
  floor, episodes the season lacks, and (belt and braces) an episode an
  earlier file claimed.
- Mutually exclusive with `--summarize`; the series, season, and metadata
  key are needed just as in the normal flow.

### Usage

```
mntk tv [OPTIONS] <FILES>...
```

| Flag | Description |
|---|---|
| `--imdb-id <ID>` | The series' IMDb id (e.g. `tt0903747`), resolved directly — no search, no picker, terminal or not. The stable identity: unlike `--search` plus `--select`, a changed result ranking cannot perturb it. Mutually exclusive with `--search`, `--guess`, and `--select`. |
| `--search <TITLE>` | Series search term. In a terminal this prefills the input box (editable); outside a terminal it is used directly. |
| `--guess` | Derive the search term from the first file name (bracketed tags and episode markers like `S01E02` dropped). Mutually exclusive with `--search`. |
| `--select <N>` | Pick series result N (1-based) without prompting — even in a terminal, the series resolves directly (no picker). |
| `--season <N>` | The season the files belong to. Without it, a terminal prompts (prefilled from an `Sxx` hint in the file names, else 1); a non-interactive session falls back to the hint and otherwise fails. |
| `--dry-run` | Print the rename plans without touching anything. |
| `--force` | Overwrite an existing file at a destination. |
| `--no-imdb-id` | Do not embed the `[imdbid-…]` tag in the file name. |
| `--summarize` | Summarize mode: write a summary of each file's episode(s) from the subtitles instead of matching and renaming — no series, episode list, or metadata key involved. Summaries print to stdout; see *Summarize mode* above. Mutually exclusive with `--match-together`. |
| `--match-together` | Summarize every file, then match all summaries against the season's episode list in a single LLM pass — the model assigns episodes across the whole batch, so no episode is claimed twice. Renames with the usual guard rails; see *Match-together mode* above. Mutually exclusive with `--summarize`. |
| `--summary-level <LEVEL>` | Brevity of the summaries: `terse`, `short` (default), `medium`, or `detailed`. Overrides `tv.summary_level`; requires `--summarize` or `--match-together`. |
| `--name-density <LEVEL>` | File-name density: `superdense` (default), `dense`, `standard`, `verbose`, or `superverbose`. Overrides `tv.name_density`; see the table below. |
| `--llm-base-url <URL>` | OpenAI-compatible endpoint, e.g. `http://localhost:11434/v1`. Overrides `MNTK_LLM_BASE_URL` and `llm.base_url`. No default. |
| `--llm-model <MODEL>` | Model name to request. Overrides `MNTK_LLM_MODEL` and `llm.model`. No default. |
| `--llm-api-key <KEY>` | API key for the endpoint, sent as an `Authorization: Bearer` header. Overrides `MNTK_LLM_API_KEY` and `llm.api_key`. Optional — local endpoints need no auth. |
| `--llm-timeout <SECONDS>` | Total time budget for one LLM request (each retry gets the full budget). Overrides `llm.timeout_secs`; default 30 s — raise it for slow local models with long prompts. |
| `--subtitle-chars <N>` | Subtitle-text budget per request; overrides `tv.subtitle_chars` (default 24000); longer text is trimmed head and tail. |
| `--rustitles <PATH>` | Path to the `rustitles` binary for bitmap-only (PGS/VobSub) OCR and, when a file has no subtitles at all, audio transcription (Whisper). Default: `rustitles` on the PATH. |
| `--rustitles-model-size <SIZE>` | Whisper preset for the audio fallback: `tiny`, `base` (default), `small`, `medium`, `large`, or `turbo`. Downloaded to rustitles' cache on first use. |
| `--rustitles-workers <N>` | Threads for rustitles: whisper inference when transcribing, Tesseract workers for bitmap OCR. Default: rustitles' own — the core count, capped at 8. |
| `--rustitles-asr-parallel <K>` | Concurrent voice-activity window workers for transcription. Default: rustitles splits its thread budget automatically, keeping ≥4 threads per worker. |

Series selection, the season prompt, and the rename preview use the same
dialog TUI as `mntk movie` — unless `--imdb-id <ID>` or `--select <N>`
is given, which resolve the series directly and skip the picker.

### Name density

The directory layout (`<Show (Year)>/Season NN/`) is fixed — media servers
need that shape — but the file name comes in five densities, chosen with
`--name-density` or `tv.name_density` (default `superdense`):

| Preset | Single episode | Multi-episode |
|---|---|---|
| `superverbose` | `Breaking Bad (2008) - S01E02 - Hit the Monkey [imdbid-tt0903747].mkv` | `… - S01E02E03 - Hit the Monkey [imdbid-…].mkv` |
| `verbose` | `Breaking Bad (2008) - S01E02 - Hit the Monkey.mkv` | `… - S01E02E03 - Hit the Monkey.mkv` |
| `standard` | `Breaking Bad - S01E02 - Hit the Monkey.mkv` | `… - S01E02E03 - Hit the Monkey.mkv` |
| `dense` | `Breaking Bad - S01E02.mkv` | `Breaking Bad - S01E02E03.mkv` |
| `superdense` | `Episode S01E02.mkv` | `Episode S01E02E03.mkv` |

The `[imdbid-…]` tag only appears at `superverbose`; there `--no-imdb-id`
and `embed_imdb_id: false` still suppress it.

### Examples

```sh
# Interactive: pick the series, confirm the season, rename everything.
mntk tv ~/Downloads/episodes

# Non-interactive, against Ollama, TMDB, print-only:
mntk tv bb.s01e02.mkv bb.s01e03.mkv \
    --search "Breaking Bad" --select 1 --season 1 \
    --source tmdb --llm-base-url http://localhost:11434/v1 --llm-model llama3 \
    --dry-run

# Hosted OpenAI-compatible endpoint: the API key travels as a Bearer token.
mntk tv bb.s01e02.mkv \
    --llm-base-url https://api.example.com/v1 --llm-model some-model \
    --llm-api-key "$SOME_API_KEY"
```

Exit codes are the same as `mntk movie` (see above); a skipped file is not
a failure — read the summary line.

## Configuration

Optionally place a YAML file at `~/.config/mntk/config.yaml`
(`$XDG_CONFIG_HOME/mntk/config.yaml`):

```yaml
source: omdb            # default metadata source (omdb or tmdb)
embed_imdb_id: true     # embed [imdbid-…] tags in file names
omdb:
  api_key: "your-key-here"
  base_url: "http://www.omdbapi.com"   # e.g. https://api.omdbbox.com for the paid API
tmdb:
  api_key: "your-tmdb-key-or-v4-token" # v3 keys and v4 read-access tokens both work
  base_url: "https://api.themoviedb.org/3"
llm:
  base_url: "http://localhost:11434/v1"  # OpenAI-compatible endpoint (no default)
  model: "llama3"                        # model name to request (no default)
  api_key: "sk-..."                      # optional; sent as a Bearer token
  timeout_secs: 300                      # optional; per-request budget (default 30)
tv:
  subtitle_chars: 24000                  # subtitle budget per request; --subtitle-chars overrides
  summary_level: short                   # terse | short | medium | detailed; --summary-level overrides
  name_density: superdense               # superdense | dense | standard | verbose | superverbose
```

A missing file is fine — everything except the LLM settings has a default.
`llm.base_url` and `llm.model` have no defaults on purpose: `mntk tv`
refuses to guess where your subtitles should go. `llm.api_key` is optional;
local endpoints need no auth.

### API key precedence

Per source, the first set wins:

1. `--api-key <KEY>`
2. `OMDB_API_KEY` / `TMDB_API_KEY` environment variable
3. `OMDB_ID` environment variable (legacy OMDB name, kept for the old scripts)
4. `omdb.api_key` / `tmdb.api_key` in the config file

The LLM settings follow the same shape: `--llm-base-url` /
`--llm-model` / `--llm-api-key`, then `MNTK_LLM_BASE_URL` /
`MNTK_LLM_MODEL` / `MNTK_LLM_API_KEY`, then `llm.base_url` /
`llm.model` / `llm.api_key`. The endpoint and model are required; the
API key is optional and, when set, travels as an `Authorization: Bearer`
header — so hosted OpenAI-compatible endpoints work too.

## Workspace layout

| Crate | Package | Description |
|---|---|---|
| `crates/core` | `mntk-core` | Source-agnostic core: metadata source traits, naming rules, configuration, HTTP transport seam |
| `crates/source-omdb` | `mntk-source-omdb` | OMDB metadata source (movies + episode listings) |
| `crates/source-tmdb` | `mntk-source-tmdb` | TMDB metadata source (v3 keys and v4 tokens; episodes with plots) |
| `crates/matroska` | `mntk-matroska` | Pure-Rust Matroska reader: track listing and text subtitle extraction |
| `crates/matcher-llm` | `mntk-matcher-llm` | Local LLM subtitle-to-episode matcher (OpenAI-compatible chat endpoints) |
| `crates/cli` | `mntk` | The command-line interface (binary `mntk`) |

Providers implement `mntk_core::MovieSource` / `mntk_core::SeriesSource`;
the CLI depends only on those traits. Adding another provider is a new
`crates/source-*` crate plus one more `Source` variant — no changes to the
core or the command flow.

## Development

```sh
make test         # ~190 unit tests, no network required
make clippy
make fmt          # or: make fmt-check (CI-style, exits non-zero on drift)
make check        # quick type-check without codegen
make clean
```

Tests never touch the network: the metadata providers and the LLM matcher
are tested against in-memory transports, the MKV parser against
hand-built fixtures, and the CLI's decision logic against in-memory
sources.

## Reference

The original bash implementation this project replaces lives in `legacy/`
(`media_funcs.sh`, `rename_seq.sh`). Notable bugs fixed along the way: an
inverted `Response` check in the rename step, a hard-coded `.mkv`
extension, and unquoted curl arguments.
