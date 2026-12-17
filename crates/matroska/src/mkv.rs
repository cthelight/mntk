//! The Matroska structure: track listing and text subtitle extraction.
//!
//! The parser walks the EBML tree in one pass per entry point: the track
//! list comes from the `Tracks` element, the cues from the `Cluster`s that
//! follow it (muxers write `Tracks` before the first `Cluster`).
//! Unknown-size `Segment` and `Cluster` elements (legal in files muxed to
//! streams) are handled by walking their children to end of file.

use std::io::{Read, Seek, SeekFrom};

use crate::ebml::{Header, read_vint};
use crate::text::clean_frame;
use crate::{Context, Error, Mode, Parsed, SubtitleCue, TrackInfo};

// Top-level and structural element ids (RFC 9559).
const ID_EBML: u64 = 0x1A45DFA3;
const ID_SEGMENT: u64 = 0x18538067;
const ID_INFO: u64 = 0x1549A966;
const ID_TIMESTAMP_SCALE: u64 = 0x2AD7B1;
const ID_DURATION: u64 = 0x4489;
const ID_TRACKS: u64 = 0x1654AE6B;
const ID_TRACK_ENTRY: u64 = 0xAE;
const ID_CLUSTER: u64 = 0x1F43B675;

// TrackEntry children.
const ID_TRACK_NUMBER: u64 = 0xD7;
const ID_TRACK_TYPE: u64 = 0x83;
const ID_FLAG_ENABLED: u64 = 0xB9;
const ID_FLAG_DEFAULT: u64 = 0x88;
const ID_FLAG_FORCED: u64 = 0x55AA;
const ID_NAME: u64 = 0x536E;
const ID_LANGUAGE: u64 = 0x22B59C;
const ID_CODEC_ID: u64 = 0x86;
// Note: TrackTimecodeScale (0x23314F) is deliberately ignored; mntk
// assumes the default 1.0, which makes block timecodes milliseconds.

// Cluster children.
const ID_CLUSTER_TIMESTAMP: u64 = 0xE7;
const ID_SIMPLE_BLOCK: u64 = 0xA3;
const ID_BLOCK_GROUP: u64 = 0xA0;
const ID_BLOCK: u64 = 0xA1;
const ID_SLICES: u64 = 0x8E;

/// The default `TimestampScale`: one millisecond per tick.
const DEFAULT_TIMECODE_SCALE: u64 = 1_000_000;

/// Parses a Matroska file from the start to the end.
pub fn parse<R: Read + Seek>(reader: &mut R, mode: &Mode) -> Result<Parsed, Error> {
    reader.rewind()?;
    let mut context = Context {
        mode,
        timecode_scale: DEFAULT_TIMECODE_SCALE,
        duration_ticks: None,
        tracks: Vec::new(),
        cues: Vec::new(),
        extract_codec: None,
    };

    let mut saw_ebml = false;
    let mut saw_segment = false;
    while let Some(header) = Header::read(reader)? {
        match header.id {
            ID_EBML => {
                saw_ebml = true;
                header.skip(reader)?;
            }
            ID_SEGMENT => {
                saw_segment = true;
                parse_segment(reader, &header, &mut context)?;
                // An unknown-size segment runs to end of file; nothing
                // meaningful follows it.
                if header.size.is_none() {
                    break;
                }
            }
            _ => header.skip(reader)?,
        }
    }

    if !saw_ebml {
        return Err(Error::NotMatroska);
    }
    if !saw_segment {
        return Err(Error::Malformed("no Segment element".to_string()));
    }
    Ok(Parsed {
        timecode_scale: context.timecode_scale,
        duration: duration_from_ticks(context.duration_ticks, context.timecode_scale),
        tracks: context.tracks,
        cues: context.cues,
    })
}

/// Converts a `Duration` element's value — Segment ticks — into a real
/// duration: nanoseconds = ticks × TimestampScale (RFC 9559 §11.1.2).
///
/// Returns `None` for anything no real file carries: no element, a
/// non-finite or non-positive value, or one too large for 64-bit
/// nanoseconds.
fn duration_from_ticks(ticks: Option<f64>, timecode_scale: u64) -> Option<std::time::Duration> {
    let ticks = ticks?;
    if !ticks.is_finite() || ticks <= 0.0 {
        return None;
    }
    let nanos = ticks * (timecode_scale as f64);
    if !nanos.is_finite() || nanos > u64::MAX as f64 {
        return None;
    }
    Some(std::time::Duration::from_nanos(nanos as u64))
}

/// The extent of an element's children: an absolute end offset, or `None`
/// for "until end of file" (unknown-size containers).
struct Extent {
    end: Option<u64>,
}

impl Extent {
    /// The extent of a container's children: its payload range, or unbounded
    /// when the container has an unknown size.
    fn from_header(header: &Header) -> Self {
        Self {
            end: header.size.map(|size| header.data_start + size),
        }
    }

    fn exhausted(&self, position: u64) -> bool {
        self.end.is_some_and(|end| position >= end)
    }
}

/// Walks the children of the Segment element.
fn parse_segment<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(()); // end of file
        };
        match child.id {
            ID_INFO => parse_info(reader, &child, context)?,
            ID_TRACKS => {
                // Both modes need the track list: extraction resolves the
                // target track's codec id from it.
                parse_tracks(reader, &child, context)?;
            }
            ID_CLUSTER => {
                if matches!(context.mode, Mode::Tracks) {
                    // The track list never lives inside a cluster.
                    match child.size {
                        Some(_) => child.skip(reader)?,
                        None => return Ok(()),
                    }
                } else {
                    parse_cluster(reader, &child, context)?;
                    // Unknown-size clusters run to the end of the segment.
                    if child.size.is_none() {
                        return Ok(());
                    }
                }
            }
            _ => match child.size {
                Some(_) => child.skip(reader)?,
                // Unknown-size elements other than Segment/Cluster do not
                // exist; stop rather than desynchronise.
                None => return Ok(()),
            },
        }
    }
}

/// Reads `Info` for the timestamp scale and the segment duration.
fn parse_info<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(());
        };
        if child.id == ID_TIMESTAMP_SCALE {
            context.timecode_scale = child.read_uint(reader)?;
            if context.timecode_scale == 0 {
                return Err(Error::Malformed("TimestampScale is zero".to_string()));
            }
        } else if child.id == ID_DURATION {
            // Best-effort metadata: only four- or eight-octet IEEE floats
            // decode, and anything odd (a corrupt width, NaN, a
            // non-positive value) leaves the duration unset rather than
            // failing the whole parse — the tracks and cues around it are
            // still worth extracting.
            context.duration_ticks = match child.size {
                Some(4) | Some(8) => child.read_float(reader).ok(),
                _ => {
                    child.skip(reader)?;
                    None
                }
            };
        } else {
            child.skip(reader)?;
        }
    }
}

/// Reads every `TrackEntry` in the Tracks element.
fn parse_tracks<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(());
        };
        if child.id == ID_TRACK_ENTRY {
            context.tracks.push(parse_track_entry(reader, &child)?);
        } else {
            child.skip(reader)?;
        }
    }
}

/// Reads one `TrackEntry`.
fn parse_track_entry<R: Read + Seek>(reader: &mut R, header: &Header) -> Result<TrackInfo, Error> {
    let mut track = TrackInfo {
        number: 0,
        track_type: 0,
        codec_id: String::new(),
        language: None,
        name: None,
        enabled: true, // spec default
        default_track: false,
        forced: false,
    };
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(track);
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(track);
        };
        match child.id {
            ID_TRACK_NUMBER => track.number = child.read_uint(reader)?,
            ID_TRACK_TYPE => track.track_type = child.read_uint(reader)?,
            ID_FLAG_ENABLED => track.enabled = child.read_bool(reader)?,
            ID_FLAG_DEFAULT => track.default_track = child.read_bool(reader)?,
            ID_FLAG_FORCED => track.forced = child.read_bool(reader)?,
            ID_NAME => track.name = Some(child.read_string(reader)?),
            ID_LANGUAGE => {
                let language = decode_language(&child.read_bytes(reader)?);
                if !language.is_empty() {
                    track.language = Some(language);
                }
            }
            ID_CODEC_ID => {
                // Some muxers NUL-pad the codec id.
                track.codec_id = child
                    .read_string(reader)?
                    .trim_end_matches('\0')
                    .trim()
                    .to_string();
            }
            _ => child.skip(reader)?,
        }
    }
}

/// Decodes the three-octet ISO 639-2 language code ("eng" is stored as
/// `0x45 0x4E 0x47`: each character shifted down by 0x20).
fn decode_language(bytes: &[u8]) -> String {
    bytes
        .iter()
        .filter(|byte| (0x20..0x60).contains(*byte))
        .map(|byte| char::from(byte + 0x20))
        .collect()
}

/// Walks one Cluster, extracting blocks for the target track.
fn parse_cluster<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    let mut cluster_timestamp: u64 = 0;
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(()); // end of file inside an unknown-size cluster
        };
        match child.id {
            ID_CLUSTER_TIMESTAMP => cluster_timestamp = child.read_uint(reader)?,
            ID_SIMPLE_BLOCK => parse_block(reader, &child, cluster_timestamp, context)?,
            ID_BLOCK_GROUP => parse_block_group(reader, &child, cluster_timestamp, context)?,
            ID_SLICES => parse_slices(reader, &child, cluster_timestamp, context)?,
            _ => match child.size {
                Some(_) => child.skip(reader)?,
                None => return Ok(()),
            },
        }
    }
}

/// Reads a `BlockGroup`: one `Block` plus metadata mntk does not need.
fn parse_block_group<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    cluster_timestamp: u64,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(());
        };
        match child.id {
            ID_BLOCK => parse_block(reader, &child, cluster_timestamp, context)?,
            _ => match child.size {
                Some(_) => child.skip(reader)?,
                None => return Ok(()),
            },
        }
    }
}

/// Reads a `Slices` element: each child is a bare mini-block.
fn parse_slices<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    cluster_timestamp: u64,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let extent = Extent::from_header(header);
    loop {
        if extent.exhausted(reader.stream_position()?) {
            return Ok(());
        }
        let Some(child) = Header::read(reader)? else {
            return Ok(());
        };
        parse_slice_payload(reader, &child, cluster_timestamp, context)?;
    }
}

/// Parses one Slices child: its payload is a mini-block (track VINT,
/// signed timecode, flags, frame data — no lacing).
fn parse_slice_payload<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    cluster_timestamp: u64,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let Mode::Extract { track_number } = context.mode else {
        return header.skip(reader);
    };
    let payload = header.read_bytes(reader)?;

    let mut cursor = std::io::Cursor::new(&payload);
    let (raw_track, track_len) = read_vint(&mut cursor)?;
    if strip_marker(raw_track, track_len) != *track_number {
        return Ok(());
    }
    let mut prefix = [0u8; 3];
    cursor.read_exact(&mut prefix)?;
    let relative = i16::from_be_bytes([prefix[0], prefix[1]]) as i64;
    let flags = prefix[2];
    let timestamp = block_timestamp(cluster_timestamp, context.timecode_scale, relative);
    let frames = &payload[cursor.position() as usize..];
    collect_frames(frames, flags, timestamp, context)
}

/// The timestamp of a block in milliseconds.
fn block_timestamp(cluster_timestamp: u64, timecode_scale: u64, relative: i64) -> u64 {
    let cluster_ms =
        (u128::from(cluster_timestamp) * u128::from(timecode_scale) / 1_000_000) as u64;
    (i128::from(cluster_ms) + i128::from(relative)).max(0) as u64
}

/// Parses a SimpleBlock (or the `Block` inside a BlockGroup).
fn parse_block<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    cluster_timestamp: u64,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let size = header.size.ok_or(Error::UnknownSize { id: header.id })?;
    reader.seek(SeekFrom::Start(header.data_start))?;

    // Block header: track number (VINT, marker stripped like a size),
    // relative timecode (signed i16), flags octet. Blocks of other tracks
    // are skipped whole.
    let (raw_track, track_len) = read_vint(reader)?;
    let track = strip_marker(raw_track, track_len);
    let mut prefix = [0u8; 3];
    reader.read_exact(&mut prefix)?;
    let consumed = (track_len + prefix.len()) as u64;

    let Mode::Extract { track_number } = context.mode else {
        return Ok(());
    };
    if track != *track_number {
        if size < consumed {
            return Err(Error::Malformed(
                "block shorter than its header".to_string(),
            ));
        }
        reader.seek(SeekFrom::Current((size - consumed) as i64))?;
        return Ok(());
    }

    let relative = i16::from_be_bytes([prefix[0], prefix[1]]) as i64;
    let flags = prefix[2];
    let timestamp = block_timestamp(cluster_timestamp, context.timecode_scale, relative);

    let mut payload = vec![0u8; (size - consumed) as usize];
    reader.read_exact(&mut payload)?;
    collect_frames(&payload, flags, timestamp, context)
}

/// Splits a block payload into frames according to its lacing mode and
/// turns each frame into a cue. Laced frames share the block timestamp
/// (RFC 9559 §10.3.5).
fn collect_frames(
    payload: &[u8],
    flags: u8,
    timestamp: u64,
    context: &mut Context<'_>,
) -> Result<(), Error> {
    let lacing = (flags >> 1) & 0b11;

    // The codec id decides the text cleanup; resolve it once, on the
    // first block of the target track.
    let codec = match context.extract_codec.clone() {
        Some(codec) => codec,
        None => {
            let number = context.target_track();
            let codec = context
                .tracks
                .iter()
                .find(|track| track.number == number)
                .map(|track| track.codec_id.clone())
                .ok_or_else(|| {
                    Error::Malformed(format!("block references unknown track {number}"))
                })?;
            context.extract_codec = Some(codec.clone());
            codec
        }
    };

    for frame in split_frames(payload, lacing)? {
        let text = clean_frame(&codec, frame);
        if !text.trim().is_empty() {
            context.cues.push(SubtitleCue {
                timestamp_ms: timestamp,
                text,
            });
        }
    }
    Ok(())
}

/// Strips a VINT's marker bit (position 7*n of the whole value).
fn strip_marker(raw: u64, len: usize) -> u64 {
    raw & !(1u64 << (7 * len))
}

/// Splits a laced (or unlaced) block payload into frames.
fn split_frames(payload: &[u8], lacing: u8) -> Result<Vec<&[u8]>, Error> {
    match lacing {
        0 => Ok(vec![payload]),
        1 => xiph_lacing(payload),
        2 => fixed_lacing(payload),
        3 => ebml_lacing(payload),
        _ => Err(Error::Malformed(format!("invalid lacing mode {lacing}"))),
    }
}

/// Xiph lacing (RFC 9559 §10.3.2): a count-minus-one head byte, then each
/// frame size except the last as Ogg-style 255-runs; the last frame takes
/// whatever remains.
fn xiph_lacing(payload: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let Some(&count_byte) = payload.first() else {
        return Err(Error::Malformed("empty laced block".to_string()));
    };
    let count = usize::from(count_byte) + 1;

    // All size runs come before all frame data.
    let mut sizes = Vec::with_capacity(count - 1);
    let mut offset = 1;
    for _ in 0..count - 1 {
        let mut size = 0usize;
        loop {
            let Some(&byte) = payload.get(offset) else {
                return Err(Error::Malformed("truncated Xiph lacing".to_string()));
            };
            offset += 1;
            size += usize::from(byte);
            if byte < 255 {
                break;
            }
        }
        sizes.push(size);
    }

    let mut frames = Vec::with_capacity(count);
    for size in sizes {
        let end = offset
            .checked_add(size)
            .ok_or_else(|| Error::Malformed("Xiph lacing size overflow".to_string()))?;
        if end > payload.len() {
            return Err(Error::Malformed(
                "Xiph lacing runs past the block".to_string(),
            ));
        }
        frames.push(&payload[offset..end]);
        offset = end;
    }
    frames.push(&payload[offset..]);
    Ok(frames)
}

/// Fixed-size lacing (RFC 9559 §10.3.4): a count-minus-one head byte, then
/// equally sized frames; any remainder tacks onto the last frame.
fn fixed_lacing(payload: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let Some(&count_byte) = payload.first() else {
        return Err(Error::Malformed("empty laced block".to_string()));
    };
    let count = usize::from(count_byte) + 1;
    let body = &payload[1..];
    let size = body.len() / count;
    let mut frames = Vec::with_capacity(count);
    let mut offset = 0;
    for _ in 0..count - 1 {
        frames.push(&body[offset..offset + size]);
        offset += size;
    }
    frames.push(&body[offset..]);
    Ok(frames)
}

/// EBML lacing (RFC 9559 §10.3.3): a count-minus-one head byte, the first
/// frame size as an unsigned VINT, then signed-delta VINTs; the last frame
/// takes whatever remains.
fn ebml_lacing(payload: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let Some(&count_byte) = payload.first() else {
        return Err(Error::Malformed("empty laced block".to_string()));
    };
    let count = usize::from(count_byte) + 1;
    if count == 1 {
        return Ok(vec![&payload[1..]]);
    }

    // All size VINTs (the first unsigned, the rest signed deltas) come
    // before any frame data; collect the sizes first.
    let mut cursor = std::io::Cursor::new(&payload[1..]);
    let mut sizes = Vec::with_capacity(count - 1);

    let (raw_first, first_len) = read_vint(&mut cursor)?;
    let first = strip_marker(raw_first, first_len);
    let first = usize::try_from(first)
        .map_err(|_| Error::Malformed("EBML lacing first frame too large".to_string()))?;
    if first > cursor.get_ref().len() {
        return Err(Error::Malformed(
            "EBML lacing first frame too large".to_string(),
        ));
    }
    sizes.push(first);

    let mut previous = first;
    for _ in 1..count - 1 {
        let (raw, len) =
            read_vint(&mut cursor).map_err(|_| Error::Malformed("truncated EBML lacing".into()))?;
        // Signed deltas: strip the marker, then subtract 2^((7*n)-1) - 1
        // (RFC 9559 §10.3.3).
        let unsigned = strip_marker(raw, len);
        let delta = i128::from(unsigned) - ((1i128 << (7 * len as u32 - 1)) - 1);
        let size = previous as i128 + delta;
        if !(0..=isize::MAX as i128).contains(&size) {
            return Err(Error::Malformed(
                "EBML lacing frame size out of range".to_string(),
            ));
        }
        sizes.push(size as usize);
        previous = size as usize;
    }

    // Frame data starts after the head byte and every size VINT.
    let mut frames = Vec::with_capacity(count);
    let mut offset = 1 + cursor.position() as usize;
    for size in sizes {
        let end = offset
            .checked_add(size)
            .ok_or_else(|| Error::Malformed("EBML lacing size overflow".to_string()))?;
        if end > payload.len() {
            return Err(Error::Malformed(
                "EBML lacing runs past the block".to_string(),
            ));
        }
        frames.push(&payload[offset..end]);
        offset = end;
    }
    frames.push(&payload[offset..]);
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a Xiph-laced payload: head byte, 255-runs, then the frames.
    fn xiph_payload(frames: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![frames.len() as u8 - 1];
        for frame in &frames[..frames.len() - 1] {
            let mut size = frame.len();
            while size >= 255 {
                out.push(255);
                size -= 255;
            }
            out.push(size as u8);
        }
        for frame in frames {
            out.extend_from_slice(frame);
        }
        out
    }

    #[test]
    fn xiph_lacing_splits_frames() {
        // The RFC's example: 3-, 2-, and 4-octet frames.
        let payload = xiph_payload(&[b"abc", b"de", b"fwij"]);
        let frames = xiph_lacing(&payload).unwrap();
        let texts: Vec<&[u8]> = frames.to_vec();
        assert_eq!(texts, vec![&b"abc"[..], &b"de"[..], &b"fwij"[..]]);
    }

    #[test]
    fn xiph_lacing_handles_255_runs() {
        let big = vec![b'x'; 300];
        let payload = xiph_payload(&[&big, b"tail"]);
        let frames = xiph_lacing(&payload).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].len(), 300);
        assert_eq!(frames[1], b"tail");
    }

    #[test]
    fn xiph_lacing_single_frame() {
        let payload = xiph_payload(&[b"only"]);
        let frames = xiph_lacing(&payload).unwrap();
        assert_eq!(frames, vec![&b"only"[..]]);
    }

    #[test]
    fn fixed_lacing_splits_equal_frames() {
        // Head byte 0x02 (three frames), then 800-octet frames.
        let mut payload = vec![0x02];
        for index in 0..3 {
            payload.extend(std::iter::repeat_n(b'a' + index, 10));
        }
        let frames = fixed_lacing(&payload).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0], &b"aaaaaaaaaa"[..]);
        assert_eq!(frames[2], &b"cccccccccc"[..]);
    }

    #[test]
    fn fixed_lacing_tacks_remainder_onto_last_frame() {
        let mut payload = vec![0x01]; // two frames
        payload.extend_from_slice(b"aaaaa"); // 5 octets over 2 frames: 2 + 3
        let frames = fixed_lacing(&payload).unwrap();
        assert_eq!(frames, vec![&b"aa"[..], &b"aaa"[..]]);
    }

    /// Builds an EBML-laced payload: head byte, unsigned VINT first size,
    /// signed-delta VINTs, then the frames.
    fn ebml_payload(frames: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![frames.len() as u8 - 1];
        // First size as a two-octet VINT (matches the RFC example shape).
        out.push(0x40 | ((frames[0].len() >> 8) as u8));
        out.push((frames[0].len() & 0xFF) as u8);
        let mut previous = frames[0].len();
        for frame in &frames[1..frames.len() - 1] {
            push_signed_vint(&mut out, frame.len() as i128 - previous as i128);
            previous = frame.len();
        }
        for frame in frames {
            out.extend_from_slice(frame);
        }
        out
    }

    /// Encodes a signed EBML-lacing delta as an n-octet signed VINT:
    /// the stored unsigned value is `delta + 2^((7*n)-1) - 1`.
    fn push_signed_vint(out: &mut Vec<u8>, delta: i128) {
        for n in 1..=4usize {
            let half = (1i128 << (7 * n - 1)) - 1;
            if (-half..=half + 1).contains(&delta) {
                let stored = (delta + half) as u64;
                let marker = 1u64 << (8 - n);
                out.push((marker | (stored >> (8 * (n - 1)))) as u8);
                for shift in (0..n - 1).rev() {
                    out.push(((stored >> (8 * shift)) & 0xFF) as u8);
                }
                return;
            }
        }
        panic!("delta {delta} too large for a test VINT");
    }

    #[test]
    fn ebml_lacing_splits_frames() {
        // 800, 500, 1000 octets — the RFC's example sizes.
        let first = vec![b'a'; 800];
        let second = vec![b'b'; 500];
        let third = vec![b'c'; 1000];
        let payload = ebml_payload(&[&first, &second, &third]);
        let split = ebml_lacing(&payload).unwrap();
        assert_eq!(split.len(), 3);
        assert_eq!(split[0].len(), 800);
        assert_eq!(split[1].len(), 500);
        assert_eq!(split[2].len(), 1000);
    }

    #[test]
    fn ebml_lacing_single_frame() {
        let mut payload = vec![0x00];
        payload.extend_from_slice(b"just one");
        let frames = ebml_lacing(&payload).unwrap();
        assert_eq!(frames, vec![&b"just one"[..]]);
    }

    #[test]
    fn ebml_lacing_rejects_truncated_deltas() {
        // Two frames promised, but no delta octets follow.
        let payload = vec![0x01, 0x40, 0x05];
        let error = ebml_lacing(&payload).unwrap_err();
        assert!(matches!(error, Error::Malformed(_)), "{error}");
    }

    #[test]
    fn block_timestamp_applies_scale_and_relative_offset() {
        // Default scale: cluster ticks are milliseconds.
        assert_eq!(block_timestamp(1000, 1_000_000, 250), 1250);
        assert_eq!(block_timestamp(1000, 1_000_000, -250), 750);
        // Negative results clamp to zero.
        assert_eq!(block_timestamp(100, 1_000_000, -500), 0);
        // A one-second timecode scale: 5000 ticks are 5000 seconds.
        assert_eq!(block_timestamp(5000, 1_000_000_000, 0), 5_000_000);
    }

    #[test]
    fn language_codes_decode_iso639_two() {
        // ISO 639-2 codes stored shifted down by 0x20: "eng" and "fre".
        assert_eq!(decode_language(&[0x45, 0x4E, 0x47]), "eng");
        assert_eq!(decode_language(&[0x46, 0x52, 0x45]), "fre");
        assert_eq!(decode_language(&[0x00, 0x00, 0x00]), "");
    }

    #[test]
    fn duration_ticks_convert_with_the_timecode_scale() {
        use std::time::Duration;
        // Default scale: ticks are milliseconds.
        assert_eq!(
            duration_from_ticks(Some(3023.0), 1_000_000),
            Some(Duration::from_millis(3023))
        );
        // A one-second scale: 90 ticks are 90 seconds.
        assert_eq!(
            duration_from_ticks(Some(90.0), 1_000_000_000),
            Some(Duration::from_secs(90))
        );
        // Garbage reads as no duration.
        assert_eq!(duration_from_ticks(None, 1_000_000), None);
        assert_eq!(duration_from_ticks(Some(f64::NAN), 1_000_000), None);
        assert_eq!(duration_from_ticks(Some(-1.0), 1_000_000), None);
        assert_eq!(duration_from_ticks(Some(0.0), 1_000_000), None);
        assert_eq!(duration_from_ticks(Some(f64::INFINITY), 1_000_000), None);
        // Absurd values cannot fit in 64-bit nanoseconds.
        assert_eq!(duration_from_ticks(Some(1e30), 1_000_000_000), None);
    }
}
