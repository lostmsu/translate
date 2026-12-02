//! Probe only the container headers, retaining every byte read for the upload.
use std::io::{self, Cursor, Read};

use anyhow::{Context, Result, bail, ensure};
pub const OGG: &str = "audio/ogg";
const MAX_HEADER: usize = 4 * 1024 * 1024;

pub fn probe(input: &mut impl Read) -> Result<(&'static str, Vec<u8>)> {
    let mut magic = [0; 4];
    input
        .read_exact(&mut magic)
        .context("expected an Ogg/Opus or WebM/Opus header on stdin")?;
    let mut source = Cursor::new(magic).chain(input);
    let mut header = Vec::new();

    let mime = match &magic {
        b"OggS" => {
            // RFC 7845 places the identification packet alone on the BOS page.
            header.resize(27, 0);
            source.read_exact(&mut header)?;
            let segments = header[26] as usize;
            header.resize(27 + segments, 0);
            source.read_exact(&mut header[27..])?;
            let body = 27 + segments;
            let size: usize = header[27..].iter().map(|&len| usize::from(len)).sum();
            header.resize(body + size, 0);
            source.read_exact(&mut header[body..])?;
            let mut reader = ogg::PacketReader::new(Cursor::new(&header));
            let packet = reader
                .read_packet_expected()
                .context("invalid first Ogg page")?;
            ensure!(
                packet.first_in_stream() && packet.last_in_page(),
                "invalid Ogg Opus identification page"
            );
            check_opus_head(&packet.data)?;
            OGG
        }
        [0x1a, 0x45, 0xdf, 0xa3] => {
            let recorded = RecordHeader {
                source,
                header: &mut header,
            };
            check_webm(recorded)?;
            "audio/webm"
        }
        _ => bail!(
            "expected Ogg/Opus or WebM/Opus on stdin; for raw 16 kHz mono s16le use --input pcm"
        ),
    };
    Ok((mime, header))
}

fn check_opus_head(head: &[u8]) -> Result<()> {
    ensure!(
        head.starts_with(b"OpusHead"),
        "the audio codec must be Opus"
    );
    ensure!(
        head.len() >= 19 && head[8] < 16 && head[9] > 0,
        "invalid OpusHead"
    );
    let channels = head[9] as usize;
    if head[18] == 0 {
        ensure!(channels <= 2, "invalid Opus mono/stereo channel mapping");
    } else {
        ensure!(
            head.len() >= 21 + channels,
            "incomplete Opus channel mapping"
        );
        let streams = u16::from(head[19]);
        let coupled = u16::from(head[20]);
        ensure!(
            streams > 0 && coupled <= streams && streams + coupled <= 255,
            "invalid Opus stream count"
        );
        ensure!(
            head[21..21 + channels]
                .iter()
                .all(|&i| i == 255 || u16::from(i) < streams + coupled),
            "invalid Opus channel index"
        );
    }
    Ok(())
}

struct RecordHeader<'a, R> {
    source: R,
    header: &'a mut Vec<u8>,
}

impl<R: Read> Read for RecordHeader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().min(MAX_HEADER - self.header.len());
        if limit == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "WebM track headers exceed 4 MiB",
            ));
        }
        let n = self.source.read(&mut buf[..limit])?;
        self.header.extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

// Only the EBML header and Tracks metadata need inspection. A Segment may be
// unbounded on a pipe, or many gigabytes long in a seekable recording.
const EBML: u32 = 0x1a45dfa3;
const SEGMENT: u32 = 0x18538067;
const TRACKS: u32 = 0x1654ae6b;
const CLUSTER: u32 = 0x1f43b675;
const VOID: u32 = 0xec;

fn check_webm(mut reader: impl Read) -> Result<()> {
    let (id, size) = element(&mut reader)?;
    ensure!(id == EBML, "expected EBML header");
    let header = metadata(&mut reader, size)?;
    ensure!(
        field(&header, 0x4282)? == Some(b"webm"),
        "expected WebM document type"
    );

    let segment_size = loop {
        let (id, size) = element(&mut reader)?;
        if id == SEGMENT {
            break size;
        }
        ensure!(id == VOID, "expected WebM Segment");
        skip_element(&mut reader, size)?;
    };
    let mut segment = reader.take(segment_size.unwrap_or(u64::MAX));
    loop {
        let (id, size) = element(&mut segment).context("looking for WebM audio tracks")?;
        if id == TRACKS {
            return check_tracks(&metadata(&mut segment, size)?);
        }
        ensure!(id != CLUSTER, "WebM has no track headers before its audio");
        skip_element(&mut segment, size)?;
    }
}

fn check_tracks(mut tracks: &[u8]) -> Result<()> {
    while !tracks.is_empty() {
        let (id, entry) = next_field(&mut tracks)?;
        if id != 0xae {
            continue;
        } // TrackEntry
        let Some(kind) = field(entry, 0x83)? else {
            continue;
        }; // TrackType
        ensure!(kind.len() <= 8, "invalid WebM track type");
        if kind.iter().copied().skip_while(|&b| b == 0).eq([2]) {
            // The service maps the first audio track (FFmpeg's 0:a:0).
            ensure!(
                field(entry, 0x86)? == Some(b"A_OPUS"),
                "the first WebM audio track must be Opus"
            );
            return check_opus_head(
                field(entry, 0x63a2)?.context("missing WebM Opus identification header")?,
            );
        }
    }
    bail!("WebM has no Opus audio track")
}

fn element(reader: &mut impl Read) -> Result<(u32, Option<u64>)> {
    let (id, _) = vint(reader, true)?;
    let (size, width) = vint(reader, false)?;
    let unknown = (1u64 << (7 * width)) - 1;
    Ok((id as u32, (size != unknown).then_some(size)))
}

// EBML IDs retain the leading length marker, sizes strip it.
fn vint(reader: &mut impl Read, id: bool) -> Result<(u64, u32)> {
    let mut byte = [0];
    reader.read_exact(&mut byte)?;
    let width = byte[0].leading_zeros() + 1;
    ensure!(
        width <= if id { 4 } else { 8 },
        "invalid EBML length marker"
    );
    let mut value = u64::from(byte[0]);
    if !id {
        value ^= 1 << (8 - width);
    }
    for _ in 1..width {
        reader.read_exact(&mut byte)?;
        value = (value << 8) | u64::from(byte[0]);
    }
    Ok((value, width))
}

fn metadata(reader: &mut impl Read, size: Option<u64>) -> Result<Vec<u8>> {
    let size = size.context("unknown WebM metadata size")?;
    ensure!(size <= MAX_HEADER as u64, "WebM metadata exceeds 4 MiB");
    let mut data = vec![0; size as usize];
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn skip_element(reader: &mut impl Read, size: Option<u64>) -> Result<()> {
    let size = size.context("unknown element size before WebM tracks")?;
    ensure!(
        io::copy(&mut reader.take(size), &mut io::sink())? == size,
        "truncated WebM element"
    );
    Ok(())
}

fn next_field<'a>(fields: &mut &'a [u8]) -> Result<(u32, &'a [u8])> {
    let (id, size) = element(fields)?;
    let n = usize::try_from(size.context("unknown WebM field size")?)?;
    let (data, rest) = fields.split_at_checked(n).context("truncated WebM field")?;
    *fields = rest;
    Ok((id, data))
}

fn field(mut fields: &[u8], wanted: u32) -> Result<Option<&[u8]>> {
    while !fields.is_empty() {
        let (id, data) = next_field(&mut fields)?;
        if id == wanted {
            return Ok(Some(data));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{RATE, SpeechEncoder};

    #[test]
    fn ogg_probe_preserves_input_and_rejects_bad_checksum() -> Result<()> {
        let mut encoder = SpeechEncoder::new(RATE)?;
        let bytes = encoder.push(&[0.; 1600])?;
        let mut remaining = &bytes[..];
        let (mime, mut forwarded) = probe(&mut remaining)?;
        assert_eq!(mime, OGG);
        forwarded.extend(remaining);
        assert_eq!(forwarded, bytes);
        forwarded[22] ^= 1;
        assert!(probe(&mut &forwarded[..]).is_err());
        Ok(())
    }

    #[test]
    fn webm_accepts_large_or_live_segments_and_checks_the_first_audio_track() {
        // A WebM header, followed by a Segment with eight-byte size and Tracks.
        let header = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67";
        let tracks = b"\x16\x54\xae\x6b\xa3\xae\xa1\x83\x81\x02\x86\x86A_OPUS\x63\xa2\x93OpusHead\x01\x01\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
        for size in [0x01ff_ffff_ffff_ffffu64, 0x0100_0000_0200_0000] {
            let mut input = [header.as_slice(), &size.to_be_bytes(), tracks].concat();
            let (mime, retained) = probe(&mut &input[..]).unwrap();
            assert_eq!((mime, retained), ("audio/webm", input.clone()));
            let codec = input.windows(6).position(|w| w == b"A_OPUS").unwrap();
            input[codec..codec + 6].copy_from_slice(b"A_FAKE");
            assert!(probe(&mut &input[..]).is_err());
        }
    }
}
