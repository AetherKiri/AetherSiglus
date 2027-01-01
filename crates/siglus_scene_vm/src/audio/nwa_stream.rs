//! Stream native NWA music in frame units. A long track must not be expanded
//! into a complete WAV on the scene thread before the first frame can render.

use std::io;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use kira::Frame;
use kira::sound::FromFileError;
use kira::sound::streaming::Decoder;
use siglus_assets::nwa::NwaReader;

const CHUNK_FRAMES: usize = 2048;

#[derive(Debug)]
pub(super) struct NwaStream {
    reader: NwaReader,
}

impl NwaStream {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let file = crate::resource::resolve_game_file(path)?
            .with_context(|| format!("NWA missing: {}", path.display()))?;
        Self::new(NwaReader::open(file)?)
    }

    fn new(reader: NwaReader) -> Result<Self> {
        let header = reader.header();
        ensure!(
            matches!(header.channels, 1 | 2),
            "invalid NWA channel count"
        );
        ensure!(
            header.samples_per_sec > 0 && header.frame_count() > 0,
            "empty NWA"
        );
        ensure!(
            header.sample_cnt % u32::from(header.channels) == 0,
            "incomplete NWA frame"
        );
        if header.is_uncompressed() {
            ensure!(
                matches!(header.bits_per_sample, 8 | 16),
                "unsupported NWA PCM"
            );
        } else {
            ensure!(
                header.bits_per_sample == 16 && header.unit_sample_cnt > 0,
                "invalid NWA block"
            );
        }
        Ok(Self { reader })
    }
}

impl Decoder for NwaStream {
    type Error = FromFileError;

    fn sample_rate(&self) -> u32 {
        self.reader.header().samples_per_sec
    }

    fn num_frames(&self) -> usize {
        self.reader.header().frame_count() as usize
    }

    fn decode(&mut self) -> Result<Vec<Frame>, Self::Error> {
        let pos = self.reader.get_read_sample_pos() as usize;
        let count = self.num_frames().saturating_sub(pos).min(CHUNK_FRAMES);
        let pcm = self
            .reader
            .read_samples(count as u32)
            .map_err(|err| FromFileError::IoError(io::Error::other(err)))?;
        let header = self.reader.header();
        let sample_bytes = usize::from(header.bits_per_sample / 8);
        let stride = sample_bytes * usize::from(header.channels);
        if pcm.len() != count * stride {
            return Err(FromFileError::IoError(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated NWA PCM block",
            )));
        }
        let sample = |b: &[u8]| match sample_bytes {
            1 => (f32::from(b[0]) - 128.0) / 128.0,
            _ => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
        };
        Ok(pcm
            .chunks_exact(stride)
            .map(|frame| {
                let left = sample(frame);
                if header.channels == 1 {
                    Frame::from_mono(left)
                } else {
                    Frame::new(left, sample(&frame[sample_bytes..]))
                }
            })
            .collect())
    }

    fn seek(&mut self, index: usize) -> Result<usize, Self::Error> {
        let pos = index.min(self.num_frames());
        self.reader.set_read_sample_pos(pos as u32);
        Ok(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(channels: u16, bits: u16, samples: u32) -> Vec<u8> {
        let mut data = vec![0; 44];
        data[..2].copy_from_slice(&channels.to_le_bytes());
        data[2..4].copy_from_slice(&bits.to_le_bytes());
        data[4..8].copy_from_slice(&44100u32.to_le_bytes());
        data[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        data[28..32].copy_from_slice(&samples.to_le_bytes());
        data
    }

    fn stream(bytes: Vec<u8>) -> Result<NwaStream> {
        NwaStream::new(NwaReader::open_from_bytes(bytes)?)
    }

    #[test]
    fn stereo_chunks_end_at_declared_length_and_seek_in_frames() {
        let count = CHUNK_FRAMES + 3;
        let mut data = pcm(2, 16, count as u32 * 2);
        for i in 0..count as i16 {
            data.extend_from_slice(&i.to_le_bytes());
            data.extend_from_slice(&(-i).to_le_bytes());
        }
        let mut d = stream(data).unwrap();
        assert_eq!(d.num_frames(), count);
        assert_eq!(d.sample_rate(), 44100);
        assert_eq!(d.decode().unwrap().len(), CHUNK_FRAMES);
        let tail = d.decode().unwrap();
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0], Frame::new(0.0625, -0.0625));
        assert!(d.decode().unwrap().is_empty());
        assert_eq!(d.seek(CHUNK_FRAMES).unwrap(), CHUNK_FRAMES);
        assert_eq!(tail, d.decode().unwrap());
        assert_eq!(d.seek(usize::MAX).unwrap(), count);
    }

    #[test]
    fn eight_bit_mono_matches_unsigned_wave_pcm() {
        let mut data = pcm(1, 8, 3);
        data.extend_from_slice(&[0, 128, 255]);
        let mut d = stream(data).unwrap();
        assert_eq!(
            d.decode().unwrap(),
            [-1.0, 0.0, 127.0 / 128.0].map(Frame::from_mono)
        );
    }

    #[test]
    fn compressed_blocks_preserve_predictors_across_loop_seek() {
        let mut data = pcm(1, 16, 8);
        // Two four-frame blocks, each with a predictor and four zero deltas.
        for (offset, value) in [(8, 0u32), (16, 2), (32, 4), (36, 4), (40, 4)] {
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        data.extend_from_slice(&52u32.to_le_bytes());
        data.extend_from_slice(&56u32.to_le_bytes());
        for value in [8192i16, -16384] {
            data.extend_from_slice(&value.to_le_bytes());
            data.extend_from_slice(&[0, 0]);
        }
        let mut d = stream(data).unwrap();
        let all = d.decode().unwrap();
        assert_eq!(all[..4], [Frame::from_mono(0.25); 4]);
        assert_eq!(all[4..], [Frame::from_mono(-0.5); 4]);
        assert_eq!(d.seek(3).unwrap(), 3);
        assert_eq!(d.decode().unwrap(), &all[3..]);
    }

    #[test]
    fn invalid_or_truncated_stream_cannot_keep_the_decoder_spinning() {
        assert!(stream(pcm(2, 16, 3)).is_err());
        assert!(stream(pcm(1, 16, 2)).unwrap().decode().is_err());
        let mut bad = pcm(1, 16, 8);
        bad[8..12].fill(0);
        assert!(stream(bad).is_err());
    }
}
