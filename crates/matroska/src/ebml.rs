//! EBML primitives (RFC 8794): variable-size integers and element headers.
//!
//! An EBML element starts with its id and data size, both encoded as
//! variable-size integers ("VINTs"): the first byte's highest set bit is a
//! marker that also encodes the total length, so `0x80`-prefixed values are
//! one octet long, `0x40`-prefixed two, and so on. Element ids keep the
//! marker bits (the id *is* the encoded bytes); sizes strip them. A size
//! whose value bits are all ones means "unknown": the element extends to
//! the end of its parent.

use std::io::{Read, Seek, SeekFrom};

use crate::Error;

/// The header of an EBML element.
#[derive(Debug, Clone, Copy)]
pub struct Header {
    /// The element id, marker bits included (e.g. `0x1F43B675` for Cluster).
    pub id: u64,
    /// The data size in octets; `None` means unknown (extends to the end
    /// of the parent element).
    pub size: Option<u64>,
    /// The file offset of the first data octet.
    pub data_start: u64,
}

impl Header {
    /// Reads the next element header at the current position.
    ///
    /// Returns `Ok(None)` at a clean end of file.
    pub fn read<R: Read + Seek>(reader: &mut R) -> Result<Option<Header>, Error> {
        let mut probe = [0u8; 1];
        match reader.read(&mut probe)? {
            0 => return Ok(None),
            _ => {
                reader.seek(SeekFrom::Current(-1))?;
            }
        }
        let start = reader.stream_position()?;

        let (id, id_len) = read_vint(reader)?;
        let (raw_size, size_len) = read_vint(reader)?;

        // Strip the size's marker bit; an all-ones remainder means the size
        // is unknown (only encodable with two or more octets). The marker
        // sits in the first octet, which for an `n`-octet VINT is the most
        // significant one: bit position 7*n of the whole value.
        let marker = 1u64 << (7 * size_len);
        let stripped = raw_size & !marker;
        let unknown = size_len >= 2 && stripped == marker - 1;
        let size = if unknown { None } else { Some(stripped) };

        let header_len = (id_len + size_len) as u64;
        Ok(Some(Header {
            id,
            size,
            data_start: start + header_len,
        }))
    }

    /// Seeks past the element's payload.
    ///
    /// Errors on unknown-size elements: only containers (Segment, Cluster)
    /// may legitimately have none, and their callers walk children instead.
    pub fn skip<R: Read + Seek>(&self, reader: &mut R) -> Result<(), Error> {
        match self.size {
            Some(size) => {
                reader.seek(SeekFrom::Start(self.data_start + size))?;
                Ok(())
            }
            None => Err(Error::UnknownSize { id: self.id }),
        }
    }

    /// Reads the element's payload as a big-endian unsigned integer.
    pub fn read_uint<R: Read + Seek>(&self, reader: &mut R) -> Result<u64, Error> {
        let bytes = self.read_bytes(reader)?;
        if bytes.len() > 8 {
            return Err(Error::Malformed(format!(
                "integer element {:#X} is {} octets long",
                self.id,
                bytes.len()
            )));
        }
        let mut value: u64 = 0;
        for &byte in &bytes {
            value = (value << 8) | u64::from(byte);
        }
        Ok(value)
    }

    /// Reads the element's payload as a big-endian IEEE 754 float: four
    /// octets decode as a 32-bit float, eight as a 64-bit double.
    ///
    /// This is how Matroska muxers store `Info\Duration` (RFC 9559
    /// §5.1.2.10): FFmpeg writes eight-octet doubles, mkvmerge
    /// four-octet floats, and both readers agree on the encoding.
    pub fn read_float<R: Read + Seek>(&self, reader: &mut R) -> Result<f64, Error> {
        let bytes = self.read_bytes(reader)?;
        match bytes.as_slice() {
            [b0, b1, b2, b3] => Ok(f32::from_bits(u32::from_be_bytes([*b0, *b1, *b2, *b3])) as f64),
            [b0, b1, b2, b3, b4, b5, b6, b7] => {
                Ok(f64::from_be_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7]))
            }
            _ => Err(Error::Malformed(format!(
                "float element {:#X} is {} octets long",
                self.id,
                bytes.len()
            ))),
        }
    }

    /// Reads the element's payload as a boolean (first octet non-zero).
    pub fn read_bool<R: Read + Seek>(&self, reader: &mut R) -> Result<bool, Error> {
        let bytes = self.read_bytes(reader)?;
        Ok(bytes.first().copied().unwrap_or(0) != 0)
    }

    /// Reads the element's payload as a lossy UTF-8 string.
    pub fn read_string<R: Read + Seek>(&self, reader: &mut R) -> Result<String, Error> {
        Ok(String::from_utf8_lossy(&self.read_bytes(reader)?).into_owned())
    }

    /// Reads the element's payload as raw bytes.
    ///
    /// The reader is left just past the payload.
    pub fn read_bytes<R: Read + Seek>(&self, reader: &mut R) -> Result<Vec<u8>, Error> {
        let size = self.size.ok_or(Error::UnknownSize { id: self.id })?;
        if size > MAX_READ {
            return Err(Error::Malformed(format!(
                "element {:#X} claims a {}-octet payload",
                self.id, size
            )));
        }
        reader.seek(SeekFrom::Start(self.data_start))?;
        let mut buffer = vec![0u8; size as usize];
        reader.read_exact(&mut buffer)?;
        Ok(buffer)
    }
}

/// Safety cap for whole-payload reads: nothing mntk reads (track entries,
/// timestamps, subtitle frames) comes close, and it keeps corrupt size
/// fields from allocating wildly.
const MAX_READ: u64 = 64 * 1024 * 1024;

/// Reads a variable-size integer at the current position.
///
/// Returns the raw value (marker bits included for ids) and the number of
/// octets consumed.
pub fn read_vint<R: Read>(reader: &mut R) -> Result<(u64, usize), Error> {
    let mut buffer = [0u8; 8];
    reader.read_exact(&mut buffer[..1])?;
    let first = buffer[0];
    if first == 0 {
        return Err(Error::Malformed(
            "zero byte where a variable-size integer should start".to_string(),
        ));
    }
    // The highest set bit of the first byte is the marker; its position
    // encodes the total length.
    let len = first.leading_zeros() as usize + 1;
    reader.read_exact(&mut buffer[1..len])?;
    let mut value: u64 = 0;
    for &byte in &buffer[..len] {
        value = (value << 8) | u64::from(byte);
    }
    Ok((value, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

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
        let len = (1..=8).find(|len| value < (1u64 << (7 * len))).unwrap();
        // The marker sits in the first octet: bit (8 - len) of it.
        let marker = 1u64 << (8 - len);
        let mut out = vec![(marker | (value >> (8 * (len - 1)))) as u8];
        for shift in (0..len - 1).rev() {
            out.push(((value >> (8 * shift)) & 0xFF) as u8);
        }
        out
    }

    #[test]
    fn vint_id_round_trips() {
        for id in [
            0xA3u64,            // SimpleBlock: one octet
            0xAE,               // TrackEntry: one octet
            0x55AA,             // FlagForced: two octets
            0x2AD7B1,           // TimestampScale: three octets
            0x1A45DFA3,         // EBML: four octets
            0x1F43B675,         // Cluster: four octets
            0x18538067,         // Segment: four octets
            0x1549A966,         // Info: four octets
            0x1654AE6B,         // Tracks: four octets
            0x01F1FF43B6751234, // eight octets
        ] {
            let encoded = vint_id(id);
            let mut cursor = Cursor::new(&encoded);
            let (decoded, len) = read_vint(&mut cursor).expect("decodes");
            assert_eq!(decoded, id, "id {id:#X} encoded as {encoded:02X?}");
            assert_eq!(len, encoded.len());
        }
    }

    #[test]
    fn vint_size_round_trips() {
        for value in [
            0u64,
            1,
            126,
            127,
            128,
            16382,
            16383,
            1_000_000,
            (1u64 << 56) - 1,
        ] {
            let encoded = vint_size(value);
            let mut cursor = Cursor::new(&encoded);
            let (raw, len) = read_vint(&mut cursor).expect("decodes");
            assert_eq!(len, encoded.len());
            // The marker sits at bit position 7*n of the whole value.
            let stripped = raw & !(1u64 << (7 * len));
            assert_eq!(stripped, value, "size {value} encoded as {encoded:02X?}");
        }
    }

    #[test]
    fn header_reads_known_sizes() {
        // Element 0xA3 with a four-octet payload.
        let mut data = vint_id(0xA3);
        data.extend(vint_size(4));
        data.extend([1, 2, 3, 4]);
        let mut cursor = Cursor::new(data);

        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert_eq!(header.id, 0xA3);
        assert_eq!(header.size, Some(4));
        assert_eq!(header.data_start, 2);
        assert_eq!(header.read_bytes(&mut cursor).unwrap(), vec![1, 2, 3, 4]);
        assert!(Header::read(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn header_reads_unknown_sizes() {
        // The classic streaming Segment: eight octets of all-ones data.
        let mut data = vint_id(0x18538067);
        data.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        let mut cursor = Cursor::new(data);

        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert_eq!(header.id, 0x18538067);
        assert_eq!(header.size, None);
        assert!(matches!(
            header.skip(&mut cursor),
            Err(Error::UnknownSize { .. })
        ));
    }

    #[test]
    fn two_octet_unknown_size_is_detected() {
        // 0x7F 0xFF is the two-octet unknown size.
        let mut data = vint_id(0xBF);
        data.extend([0x7F, 0xFF]);
        let mut cursor = Cursor::new(data);
        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert_eq!(header.size, None);
    }

    #[test]
    fn floats_decode_big_endian_ieee() {
        // Four octets: a 32-bit float — mkvmerge's Duration shape
        // (3041.0 milliseconds, the value mkvmerge writes for a 3.041 s
        // segment).
        let mut data = vint_id(0x4489);
        data.extend(vint_size(4));
        data.extend(3041.0f32.to_be_bytes());
        let mut cursor = Cursor::new(data);
        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert!((header.read_float(&mut cursor).unwrap() - 3041.0).abs() < f64::EPSILON);

        // Eight octets: a 64-bit double — FFmpeg's Duration shape
        // (3023.0 milliseconds for the same 3.023 s segment).
        let mut data = vint_id(0x4489);
        data.extend(vint_size(8));
        data.extend(3023.0f64.to_be_bytes());
        let mut cursor = Cursor::new(data);
        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert!((header.read_float(&mut cursor).unwrap() - 3023.0).abs() < f64::EPSILON);
    }

    #[test]
    fn odd_width_floats_are_malformed() {
        // Only four and eight octets decode; anything else is corrupt.
        let mut data = vint_id(0x4489);
        data.extend(vint_size(5));
        data.extend([0u8; 5]);
        let mut cursor = Cursor::new(data);
        let header = Header::read(&mut cursor).unwrap().expect("a header");
        assert!(matches!(
            header.read_float(&mut cursor),
            Err(Error::Malformed(_))
        ));
    }

    #[test]
    fn zero_first_byte_is_malformed() {
        let mut cursor = Cursor::new([0x00u8]);
        let error = Header::read(&mut cursor).unwrap_err();
        assert!(matches!(error, Error::Malformed(_)), "{error}");
    }

    #[test]
    fn oversized_payloads_are_refused() {
        let mut data = vint_id(0xA3);
        data.extend(vint_size(MAX_READ + 1));
        let mut cursor = Cursor::new(data);
        let header = Header::read(&mut cursor).unwrap().expect("a header");
        let error = header.read_bytes(&mut cursor).unwrap_err();
        assert!(matches!(error, Error::Malformed(_)), "{error}");
    }
}
