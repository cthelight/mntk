//! Pure-Rust Matroska/MKV reader for mntk.
//!
//! Extracts text subtitle tracks from MKV files without any external
//! tools: list the tracks, pick a text one (`S_TEXT/UTF8`, `S_TEXT/ASS`,
//! ...), and pull its cues out as plain text. Bitmap subtitles (PGS,
//! VobSub) are listed but not decoded here — the CLI shells those out to
//! rustitles for OCR — and so are audio tracks, which the CLI transcribes
//! with rustitles when a file carries no subtitles at all. The file's
//! own length is available too, as matching context.
//!
//! ```no_run
//! let path = std::path::Path::new("episode.mkv");
//! let tracks = mntk_matroska::list_tracks(path).unwrap();
//! let text = tracks
//!     .iter()
//!     .find(|track| track.is_text_subtitle() && track.enabled);
//! if let Some(track) = text {
//!     let subtitles =
//!         mntk_matroska::extract_subtitle(path, track.number).unwrap();
//!     println!("{}", subtitles.to_plain_text());
//! }
//! if let Ok(Some(length)) = mntk_matroska::duration(path) {
//!     println!("runtime: {} s", length.as_secs());
//! }
//! ```

mod ebml;
mod mkv;
mod text;

use std::io::BufReader;
use std::path::Path;

use thiserror::Error;

pub use text::clean_frame;

/// Everything that can go wrong reading a Matroska file.
#[derive(Debug, Error)]
pub enum Error {
    /// The file could not be read.
    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),

    /// The file does not start with an EBML header.
    #[error("not a Matroska file: no EBML header found")]
    NotMatroska,

    /// The file's structure does not follow the specification.
    #[error("malformed Matroska data: {0}")]
    Malformed(String),

    /// An element that cannot be walked as a container has an unknown
    /// size, so its extent cannot be determined.
    #[error("Matroska element {id:#X} has an unknown size")]
    UnknownSize { id: u64 },
}

impl From<std::io::Error> for Error {
    fn from(source: std::io::Error) -> Self {
        Self::Io(source)
    }
}

/// One track of a Matroska file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    /// The track number, as referenced by blocks.
    pub number: u64,
    /// The track type (1 video, 2 audio, 17 subtitle, ...).
    pub track_type: u64,
    /// The codec id (e.g. `S_TEXT/UTF8`, `V_MPEG4/ISO/AVC`).
    pub codec_id: String,
    /// The ISO 639-2 language code, when the track declares one.
    pub language: Option<String>,
    /// The human-readable track name, when present.
    pub name: Option<String>,
    /// Whether the track is enabled (spec default: yes).
    pub enabled: bool,
    /// Whether this is the track a player should pick by default.
    pub default_track: bool,
    /// Whether the track is a forced-subtitles track.
    pub forced: bool,
}

impl TrackInfo {
    /// The RFC 9559 track type for audio.
    pub const TYPE_AUDIO: u64 = 2;

    /// The RFC 9559 track type for subtitles.
    pub const TYPE_SUBTITLE: u64 = 17;

    /// Whether this is an audio track.
    pub fn is_audio(&self) -> bool {
        self.track_type == Self::TYPE_AUDIO
    }

    /// Whether this is a subtitle track.
    pub fn is_subtitle(&self) -> bool {
        self.track_type == Self::TYPE_SUBTITLE
    }

    /// Whether this is a subtitle track mntk can extract as text.
    pub fn is_text_subtitle(&self) -> bool {
        self.is_subtitle() && self.codec_id.starts_with("S_TEXT/")
    }

    /// Whether this is a bitmap subtitle track (PGS, VobSub, ...), which
    /// mntk lists but cannot decode.
    pub fn is_bitmap_subtitle(&self) -> bool {
        self.is_subtitle() && !self.is_text_subtitle()
    }
}

/// One extracted subtitle cue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    /// The cue's start time in milliseconds from the start of the file.
    pub timestamp_ms: u64,
    /// The cue's text, cleaned of markup.
    pub text: String,
}

/// A fully extracted text subtitle track.
#[derive(Debug, Clone)]
pub struct SubtitleTrack {
    /// The track the cues came from.
    pub track: TrackInfo,
    /// The cues, in file order.
    pub cues: Vec<SubtitleCue>,
}

impl SubtitleTrack {
    /// The cue texts joined by newlines — the blob mntk hands to the
    /// episode matcher.
    pub fn to_plain_text(&self) -> String {
        self.cues
            .iter()
            .map(|cue| cue.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// What a parse pass is looking for.
pub(crate) enum Mode {
    /// Collect the track list; skip everything else.
    Tracks,
    /// Collect the cues of one track.
    Extract { track_number: u64 },
}

/// Everything one parse pass collected.
pub(crate) struct Parsed {
    /// Nanoseconds per `Timestamp` tick (usually 1_000_000).
    #[allow(dead_code)]
    pub timecode_scale: u64,
    /// The segment's duration, when the file declares a usable one.
    pub duration: Option<std::time::Duration>,
    /// The track list, in file order.
    pub tracks: Vec<TrackInfo>,
    /// The extracted cues (only filled in [`Mode::Extract`]).
    pub cues: Vec<SubtitleCue>,
}

/// Mutable state shared across the parse.
pub(crate) struct Context<'a> {
    pub mode: &'a Mode,
    pub timecode_scale: u64,
    /// The raw `Info\Duration` value, in Segment ticks; converted once the
    /// whole `Info` element has been read (the scale may come after it).
    pub duration_ticks: Option<f64>,
    pub tracks: Vec<TrackInfo>,
    pub cues: Vec<SubtitleCue>,
    /// The codec id of the track being extracted, resolved on first block.
    pub extract_codec: Option<String>,
}

impl Context<'_> {
    /// The track number being extracted (zero in [`Mode::Tracks`]).
    pub fn target_track(&self) -> u64 {
        match self.mode {
            Mode::Extract { track_number } => *track_number,
            Mode::Tracks => 0,
        }
    }
}

/// Lists the tracks of the Matroska file at `path`, in file order.
pub fn list_tracks(path: &Path) -> Result<Vec<TrackInfo>, Error> {
    let parsed = parse_file(path, &Mode::Tracks)?;
    Ok(parsed.tracks)
}

/// The length of the Matroska file at `path`, from its `Info\Duration`
/// element.
///
/// `Ok(None)` when the file declares no duration — or declares one mntk
/// cannot make sense of: a corrupt value is ignored rather than rejected,
/// because the rest of the file may still parse. Cheap to call: the parse
/// skips the clusters.
pub fn duration(path: &Path) -> Result<Option<std::time::Duration>, Error> {
    let parsed = parse_file(path, &Mode::Tracks)?;
    Ok(parsed.duration)
}

/// Extracts the text cues of one track.
///
/// The track should be a text subtitle track (see [`TrackInfo::
/// is_text_subtitle`]); the cleanup applied to each frame depends on its
/// codec id.
pub fn extract_subtitle(path: &Path, track_number: u64) -> Result<SubtitleTrack, Error> {
    let parsed = parse_file(path, &Mode::Extract { track_number })?;
    let track = parsed
        .tracks
        .iter()
        .find(|track| track.number == track_number)
        .cloned()
        .ok_or_else(|| Error::Malformed(format!("no track numbered {track_number}")))?;
    Ok(SubtitleTrack {
        track,
        cues: parsed.cues,
    })
}

fn parse_file(path: &Path, mode: &Mode) -> Result<Parsed, Error> {
    let file = std::fs::File::open(path).map_err(Error::Io)?;
    let mut reader = BufReader::new(file);
    mkv::parse(&mut reader, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Element ids used by the fixture builder.
    const ID_EBML: u64 = 0x1A45DFA3;
    const ID_SEGMENT: u64 = 0x18538067;
    const ID_INFO: u64 = 0x1549A966;
    const ID_TIMESTAMP_SCALE: u64 = 0x2AD7B1;
    const ID_DURATION: u64 = 0x4489;
    const ID_TRACKS: u64 = 0x1654AE6B;
    const ID_TRACK_ENTRY: u64 = 0xAE;
    const ID_CLUSTER: u64 = 0x1F43B675;
    const ID_CLUSTER_TIMESTAMP: u64 = 0xE7;
    const ID_SIMPLE_BLOCK: u64 = 0xA3;
    const ID_BLOCK_GROUP: u64 = 0xA0;
    const ID_BLOCK: u64 = 0xA1;
    const ID_TRACK_NUMBER: u64 = 0xD7;
    const ID_TRACK_TYPE: u64 = 0x83;
    const ID_FLAG_ENABLED: u64 = 0xB9;
    const ID_NAME: u64 = 0x536E;
    const ID_LANGUAGE: u64 = 0x22B59C;
    const ID_CODEC_ID: u64 = 0x86;

    /// Minimal-length VINT encoding of an element id (marker kept).
    ///
    /// An `n`-octet id occupies the value range [2^(7n), 2^(8n)): the
    /// marker bit must land inside the value.
    fn vint_id(id: u64) -> Vec<u8> {
        let len = (1..=8u32)
            .find(|&len| id >= (1u64 << (7 * len)) && (len == 8 || id < (1u64 << (8 * len))))
            .expect("id is not VINT-encodable");
        let mut out = Vec::with_capacity(len as usize);
        for shift in (0..len).rev() {
            out.push(((id >> (8 * shift)) & 0xFF) as u8);
        }
        out
    }

    /// Minimal-length VINT encoding of a size (marker stripped).
    fn vint_size(value: u64) -> Vec<u8> {
        let len = (1..=8)
            .find(|len| value < (1u64 << (7 * len)))
            .expect("size fits in eight octets");
        let marker = 1u64 << (8 - len);
        let mut out = vec![(marker | (value >> (8 * (len - 1)))) as u8];
        for shift in (0..len - 1).rev() {
            out.push(((value >> (8 * shift)) & 0xFF) as u8);
        }
        out
    }

    /// A complete element with a known size.
    fn element(id: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = vint_id(id);
        out.extend(vint_size(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    /// An element header with an unknown size; children follow.
    fn element_open(id: u64) -> Vec<u8> {
        let mut out = vint_id(id);
        out.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out
    }

    fn uint_element(id: u64, value: u64) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut remaining = value;
        loop {
            payload.push((remaining & 0xFF) as u8);
            remaining >>= 8;
            if remaining == 0 {
                break;
            }
        }
        payload.reverse(); // EBML integers are big-endian.
        element(id, &payload)
    }

    fn string_element(id: u64, value: &str) -> Vec<u8> {
        element(id, value.as_bytes())
    }

    /// An element carrying a big-endian IEEE 754 double — the shape
    /// FFmpeg writes for `Info\Duration`.
    fn float_element(id: u64, value: f64) -> Vec<u8> {
        element(id, &value.to_be_bytes())
    }

    /// One TrackEntry with the fields mntk cares about.
    fn track_entry(
        number: u64,
        track_type: u64,
        codec_id: &str,
        language: Option<&str>,
        enabled: bool,
        name: Option<&str>,
    ) -> Vec<u8> {
        let mut entry = uint_element(ID_TRACK_NUMBER, number);
        entry.extend(uint_element(ID_TRACK_TYPE, track_type));
        entry.extend(element(ID_FLAG_ENABLED, &[u8::from(enabled)]));
        if let Some(language) = language {
            // ISO 639-2 stored shifted down by 0x20.
            let stored: Vec<u8> = language
                .bytes()
                .map(|byte| byte.saturating_sub(0x20))
                .collect();
            entry.extend(element(ID_LANGUAGE, &stored));
        }
        if let Some(name) = name {
            entry.extend(string_element(ID_NAME, name));
        }
        entry.extend(string_element(ID_CODEC_ID, codec_id));
        element(ID_TRACK_ENTRY, &entry)
    }

    /// One SimpleBlock.
    fn simple_block(track: u64, timecode: i16, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut payload = vint_size(track);
        payload.extend_from_slice(&timecode.to_be_bytes());
        payload.push(flags);
        payload.extend_from_slice(data);
        element(ID_SIMPLE_BLOCK, &payload)
    }

    /// A small but complete MKV: video + audio + two subtitle tracks,
    /// two clusters (one with a known size, one unknown), a junk video
    /// block, and a BlockGroup.
    fn test_mkv() -> Vec<u8> {
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));

        let mut info = uint_element(ID_TIMESTAMP_SCALE, 1_000_000);
        // 135 000 millisecond ticks: the fixture file runs 135 seconds.
        info.extend(float_element(ID_DURATION, 135_000.0));
        out.extend(element(ID_INFO, &info));

        let mut tracks = Vec::new();
        tracks.extend(track_entry(1, 1, "V_MPEG4/ISO/AVC", None, true, None));
        tracks.extend(track_entry(2, 2, "VORBIS", Some("eng"), true, None));
        tracks.extend(track_entry(
            3,
            17,
            "S_TEXT/UTF8",
            Some("eng"),
            true,
            Some("English"),
        ));
        tracks.extend(track_entry(4, 17, "S_HDMV/PGS", None, false, None));
        out.extend(element(ID_TRACKS, &tracks));

        // Cluster 1: known size, contains a junk video block to skip.
        let mut cluster = uint_element(ID_CLUSTER_TIMESTAMP, 1000);
        cluster.extend(simple_block(1, 0, 0, &vec![0xAB; 5000]));
        cluster.extend(simple_block(3, 0, 0, b"Hello"));
        cluster.extend(simple_block(3, 500, 0, b"World"));
        cluster.extend(simple_block(4, 0, 0, b"bitmap"));
        out.extend(element(ID_CLUSTER, &cluster));

        // Cluster 2: unknown size, negative timecode, a BlockGroup.
        out.extend(element_open(ID_CLUSTER));
        out.extend(uint_element(ID_CLUSTER_TIMESTAMP, 5000));
        out.extend(simple_block(3, -100, 0, b"Third"));
        out.extend(element(
            ID_BLOCK_GROUP,
            &element(ID_BLOCK, &simple_block_payload(3, 200, 0, b"Fourth")),
        ));

        out
    }

    /// The payload of a SimpleBlock without its element wrapper.
    fn simple_block_payload(track: u64, timecode: i16, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut payload = vint_size(track);
        payload.extend_from_slice(&timecode.to_be_bytes());
        payload.push(flags);
        payload.extend_from_slice(data);
        payload
    }

    /// Writes `contents` to a unique temp file and returns its path.
    struct TempMkv(std::path::PathBuf);

    impl TempMkv {
        fn new(name: &str, contents: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mntk-matroska-test-{}-{}.mkv",
                std::process::id(),
                name
            ));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }
    }

    impl Drop for TempMkv {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn list_tracks_reports_every_track() {
        let file = TempMkv::new("tracks", &test_mkv());
        let tracks = list_tracks(&file.0).unwrap();

        assert_eq!(tracks.len(), 4);

        assert_eq!(tracks[0].number, 1);
        assert_eq!(tracks[0].codec_id, "V_MPEG4/ISO/AVC");
        assert!(!tracks[0].is_subtitle());
        assert!(!tracks[0].is_audio());

        assert_eq!(tracks[1].number, 2);
        assert!(tracks[1].is_audio());
        assert!(!tracks[1].is_subtitle());
        assert_eq!(tracks[1].language.as_deref(), Some("eng"));

        assert_eq!(tracks[2].number, 3);
        assert!(tracks[2].is_subtitle());
        assert!(tracks[2].is_text_subtitle());
        assert!(!tracks[2].is_bitmap_subtitle());
        assert_eq!(tracks[2].language.as_deref(), Some("eng"));
        assert_eq!(tracks[2].name.as_deref(), Some("English"));
        assert!(tracks[2].enabled);

        assert!(tracks[3].is_bitmap_subtitle());
        assert!(!tracks[3].enabled);
    }

    #[test]
    fn extract_subtitle_collects_cues_with_timestamps() {
        let file = TempMkv::new("cues", &test_mkv());
        let subtitles = extract_subtitle(&file.0, 3).unwrap();

        assert_eq!(subtitles.track.number, 3);
        let cues: Vec<(&str, u64)> = subtitles
            .cues
            .iter()
            .map(|cue| (cue.text.as_str(), cue.timestamp_ms))
            .collect();
        assert_eq!(
            cues,
            vec![
                ("Hello", 1000),
                ("World", 1500),
                // Second cluster: 5000 ms tick, -100 ms relative.
                ("Third", 4900),
                // BlockGroup block at +200 ms.
                ("Fourth", 5200),
            ]
        );
    }

    #[test]
    fn plain_text_joins_cues() {
        let file = TempMkv::new("plain", &test_mkv());
        let subtitles = extract_subtitle(&file.0, 3).unwrap();
        assert_eq!(subtitles.to_plain_text(), "Hello\nWorld\nThird\nFourth");
    }

    #[test]
    fn extracting_an_unknown_track_is_an_error() {
        let file = TempMkv::new("unknown-track", &test_mkv());
        let error = extract_subtitle(&file.0, 9).unwrap_err();
        assert!(matches!(error, Error::Malformed(_)), "{error}");
    }

    #[test]
    fn laced_subtitle_blocks_are_split() {
        // A Xiph-laced subtitle block with two cues.
        let mut block_payload = vint_size(3);
        block_payload.extend_from_slice(&0i16.to_be_bytes());
        block_payload.push(0b10); // lacing bits: Xiph
        block_payload.push(0x01); // two frames
        block_payload.push(0x03); // first frame: 3 octets
        block_payload.extend_from_slice(b"one");
        block_payload.extend_from_slice(b"twos");
        let block = element(ID_SIMPLE_BLOCK, &block_payload);

        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let tracks = track_entry(3, 17, "S_TEXT/UTF8", None, true, None);
        out.extend(element(ID_TRACKS, &tracks));
        let mut cluster = uint_element(ID_CLUSTER_TIMESTAMP, 0);
        cluster.extend(block);
        out.extend(element(ID_CLUSTER, &cluster));

        let file = TempMkv::new("laced", &out);
        let subtitles = extract_subtitle(&file.0, 3).unwrap();
        assert_eq!(
            subtitles
                .cues
                .iter()
                .map(|cue| cue.text.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "twos"]
        );
        // Laced frames share the block timestamp.
        assert!(subtitles.cues.iter().all(|cue| cue.timestamp_ms == 0));
    }

    #[test]
    fn ass_subtitles_are_cleaned() {
        let payload = "Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\i1}Clean{\\i0} me";
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let tracks = track_entry(3, 17, "S_TEXT/ASS", None, true, None);
        out.extend(element(ID_TRACKS, &tracks));
        let mut cluster = uint_element(ID_CLUSTER_TIMESTAMP, 0);
        cluster.extend(simple_block(3, 0, 0, payload.as_bytes()));
        out.extend(element(ID_CLUSTER, &cluster));

        let file = TempMkv::new("ass", &out);
        let subtitles = extract_subtitle(&file.0, 3).unwrap();
        assert_eq!(subtitles.to_plain_text(), "Clean me");
    }

    #[test]
    fn non_matroska_files_are_rejected() {
        let file = TempMkv::new("garbage", b"this is not an matroska file at all");
        let error = list_tracks(&file.0).unwrap_err();
        assert!(matches!(error, Error::NotMatroska), "{error}");
    }

    #[test]
    fn segments_without_tracks_yield_no_tracks() {
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let file = TempMkv::new("empty", &out);
        let tracks = list_tracks(&file.0).unwrap();
        assert!(tracks.is_empty());
    }

    #[test]
    fn duration_reads_the_segment_duration() {
        // The fixture declares 135 000 millisecond ticks at the default
        // scale: 135 seconds.
        let file = TempMkv::new("duration", &test_mkv());
        assert_eq!(
            duration(&file.0).unwrap(),
            Some(std::time::Duration::from_secs(135))
        );
    }

    #[test]
    fn duration_honours_a_non_default_timecode_scale() {
        // 2 ms per tick: 1500 ticks are 3 seconds.
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let mut info = uint_element(ID_TIMESTAMP_SCALE, 2_000_000);
        info.extend(float_element(ID_DURATION, 1500.0));
        out.extend(element(ID_INFO, &info));

        let file = TempMkv::new("duration-scale", &out);
        assert_eq!(
            duration(&file.0).unwrap(),
            Some(std::time::Duration::from_secs(3))
        );
    }

    #[test]
    fn a_file_without_a_duration_element_reports_none() {
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let file = TempMkv::new("no-duration", &out);
        assert_eq!(duration(&file.0).unwrap(), None);
    }

    #[test]
    fn corrupt_durations_are_ignored_not_fatal() {
        // A Duration of the wrong width leaves the duration unset, but the
        // rest of the file still parses.
        let mut out = element(ID_EBML, &[0x00]);
        out.extend(element_open(ID_SEGMENT));
        let mut info = uint_element(ID_TIMESTAMP_SCALE, 1_000_000);
        info.extend(element(ID_DURATION, &[1, 2, 3]));
        out.extend(element(ID_INFO, &info));
        out.extend(element(
            ID_TRACKS,
            &track_entry(3, 17, "S_TEXT/UTF8", None, true, None),
        ));

        let file = TempMkv::new("corrupt-duration", &out);
        assert_eq!(duration(&file.0).unwrap(), None);
        assert_eq!(list_tracks(&file.0).unwrap().len(), 1);
    }

    #[test]
    fn missing_files_are_io_errors() {
        let error = list_tracks(Path::new("/nonexistent/mntk/nope.mkv")).unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error}");
    }
}
