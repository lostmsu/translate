use anyhow::{Context, Result, anyhow, ensure};
use bytes::Bytes;
use ogg::PacketWriteEndInfo::{EndPage, EndStream, NormalPacket};
use ogg::PacketWriter;
use opus::{Application, Channels, Encoder};

pub const RATE: u32 = 16_000;
const FRAME: usize = 320; // 20 ms at 16 kHz
const GRANULES_PER_SAMPLE: u64 = 48_000 / RATE as u64;

pub struct SpeechEncoder {
    opus: Encoder,
    ogg: PacketWriter<'static, Vec<u8>>,
    resampler: Option<speexdsp_resampler::State>,
    pending: Vec<f32>,
    samples_encoded: u64,
    lookahead: usize,
}

impl SpeechEncoder {
    pub fn new(rate: u32) -> Result<Self> {
        let mut opus = Encoder::new(RATE, Channels::Mono, Application::Voip)?;
        let lookahead = usize::try_from(opus.get_lookahead()?)?;
        let pre_skip = u16::try_from(lookahead as u64 * GRANULES_PER_SAMPLE)?;
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend(pre_skip.to_le_bytes());
        head.extend(RATE.to_le_bytes());
        head.extend([0; 3]); // zero output gain, mapping family 0

        let mut tags = b"OpusTags".to_vec();
        tags.extend(9u32.to_le_bytes());
        tags.extend(b"translate");
        tags.extend(0u32.to_le_bytes());

        // Each upload is one independent Ogg logical stream.
        let mut ogg = PacketWriter::new(Vec::new());
        ogg.write_packet(head, 1, EndPage, 0)?;
        ogg.write_packet(tags, 1, EndPage, 0)?;

        let resampler = if rate == RATE {
            None
        } else {
            let mut state = speexdsp_resampler::State::new(1, rate as usize, RATE as usize, 5)
                .map_err(|e| anyhow!("initializing microphone resampler: {e:?}"))?;
            state.skip_zeros();
            Some(state)
        };
        Ok(Self {
            opus,
            ogg,
            resampler,
            pending: Vec::new(),
            samples_encoded: 0,
            lookahead,
        })
    }

    pub fn push(&mut self, samples: &[f32]) -> Result<Bytes> {
        self.buffer_samples(samples)?;
        self.encode_frames(None)?;
        Ok(self.take_pages())
    }

    fn buffer_samples(&mut self, mut samples: &[f32]) -> Result<()> {
        if let Some(state) = &mut self.resampler {
            let mut out = [0.; 2048];
            while !samples.is_empty() {
                let (used, count) = state
                    .process_float(0, samples, &mut out)
                    .map_err(|e| anyhow!("resampling microphone audio: {e:?}"))?;
                ensure!(used > 0 || count > 0, "microphone resampler stalled");
                self.pending.extend_from_slice(&out[..count]);
                samples = &samples[used..];
            }
        } else {
            self.pending.extend_from_slice(samples);
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<Bytes> {
        if let Some(state) = &self.resampler {
            // Release the samples held by the filter at the end of the input.
            let silence = vec![0.; state.get_input_latency()];
            self.buffer_samples(&silence)?;
        }
        // Opus delays the signal by lookahead samples. Supply zeros to encode the
        // tail, then trim the padding using the final Ogg granule position.
        let end = self.samples_encoded + self.pending.len() as u64 + self.lookahead as u64;
        let padded = (self.pending.len() + self.lookahead).div_ceil(FRAME).max(1) * FRAME;
        self.pending.resize(padded, 0.);
        self.encode_frames(Some(end))?;
        Ok(self.take_pages())
    }

    fn encode_frames(&mut self, end: Option<u64>) -> Result<()> {
        let count = self.pending.len() / FRAME;
        let mut packet = [0; 1275];
        for (i, frame) in self.pending.chunks_exact(FRAME).enumerate() {
            let size = self
                .opus
                .encode_float(frame, &mut packet)
                .context("encoding Opus")?;
            self.samples_encoded += FRAME as u64;
            let (flag, position) = match end {
                Some(last) if i + 1 == count => (EndStream, last),
                _ if self.samples_encoded.is_multiple_of(4 * FRAME as u64) => {
                    (EndPage, self.samples_encoded)
                }
                _ => (NormalPacket, self.samples_encoded),
            };
            self.ogg.write_packet(
                packet[..size].to_vec(),
                1,
                flag,
                position * GRANULES_PER_SAMPLE,
            )?;
        }
        self.pending.drain(..count * FRAME);
        Ok(())
    }

    fn take_pages(&mut self) -> Bytes {
        std::mem::take(self.ogg.inner_mut()).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn resampling_and_opus_padding_preserve_the_last_sample() -> Result<()> {
        for rate in [16_000, 44_100, 48_000] {
            let mut encoder = SpeechEncoder::new(rate)?;
            let mut bytes = Vec::new();
            // Cross an Opus frame boundary and finish with a partial frame.
            let n = rate as usize + 17;
            for samples in vec![0.1; n].chunks(101) {
                bytes.extend(encoder.push(samples)?);
            }
            assert!(bytes.len() > 100);
            bytes.extend(encoder.finish()?);
            let mut reader = ogg::PacketReader::new(Cursor::new(bytes));
            let head = reader.read_packet_expected()?.data;
            let skip = u16::from_le_bytes([head[10], head[11]]) as u64;
            let mut last = reader.read_packet_expected()?;
            while let Some(packet) = reader.read_packet()? {
                last = packet;
            }
            assert!(last.last_in_stream());
            let duration = last.absgp_page() - skip;
            let expected =
                (n as u64 * u64::from(RATE)).div_ceil(u64::from(rate)) * GRANULES_PER_SAMPLE;
            assert!(
                duration.abs_diff(expected) < GRANULES_PER_SAMPLE,
                "{rate} Hz: {duration} vs {expected}"
            );
        }
        Ok(())
    }
}
