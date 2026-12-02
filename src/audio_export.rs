//! Audio export module for WAV and MP3 formats.
//!
//! Provides offline rendering and file encoding for project audio data.

use anyhow::{Context, Result, anyhow};
use std::path::Path;

/// Output quantization format for WAV files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavBitDepth {
    /// 16-bit signed integer PCM with triangular (TPDF) dither.
    Int16,
    /// 24-bit signed integer PCM (default; 144 dB dynamic range, universal compatibility).
    Int24,
    /// 32-bit IEEE 754 floating-point PCM (zero quantization loss).
    Float32,
}

impl WavBitDepth {
    pub fn from_bits(bits: u16) -> Self {
        match bits {
            16 => Self::Int16,
            32 => Self::Float32,
            _ => Self::Int24,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Int16 => "16-bit PCM",
            Self::Int24 => "24-bit PCM",
            Self::Float32 => "32-bit Float",
        }
    }
}

/// Clamp/snap an export sample rate to a rate natively supported by LAME MPEG-1 Layer III.
pub fn normalize_mp3_sample_rate(preferred: u32) -> u32 {
    if preferred >= 48_000 {
        48_000
    } else if preferred >= 44_100 {
        44_100
    } else {
        32_000
    }
}

/// Export stereo samples to a 24-bit PCM WAV file (default high-quality format).
#[allow(dead_code)]
pub fn export_wav(
    path: impl AsRef<Path>,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
) -> Result<()> {
    export_wav_with_depth(path, left, right, sample_rate, WavBitDepth::Int24)
}

/// Export stereo samples to a WAV file with the requested [`WavBitDepth`].
pub fn export_wav_with_depth(
    path: impl AsRef<Path>,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    bit_depth: WavBitDepth,
) -> Result<()> {
    let path = path.as_ref();
    let (bits_per_sample, sample_format) = match bit_depth {
        WavBitDepth::Int16 => (16, hound::SampleFormat::Int),
        WavBitDepth::Int24 => (24, hound::SampleFormat::Int),
        WavBitDepth::Float32 => (32, hound::SampleFormat::Float),
    };

    let spec = hound::WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample,
        sample_format,
    };

    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("Failed to create WAV file: {}", path.display()))?;

    match bit_depth {
        WavBitDepth::Int16 => {
            // Deterministic TPDF dither (+/- 1 LSB triangular distribution) prevents
            // correlated quantization distortion on quiet reverb/piano tails.
            let mut rng_state: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut next_tpdf = || -> f32 {
                rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let u1 = ((rng_state >> 40) as f32) * (1.0 / 16_777_216.0);
                rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let u2 = ((rng_state >> 40) as f32) * (1.0 / 16_777_216.0);
                u1 - u2
            };
            for (&l, &r) in left.iter().zip(right.iter()) {
                let sl = (l.clamp(-1.0, 1.0) * 32_766.0 + next_tpdf())
                    .round()
                    .clamp(-32_768.0, 32_767.0) as i16;
                let sr = (r.clamp(-1.0, 1.0) * 32_766.0 + next_tpdf())
                    .round()
                    .clamp(-32_768.0, 32_767.0) as i16;
                writer.write_sample(sl)?;
                writer.write_sample(sr)?;
            }
        }
        WavBitDepth::Int24 => {
            const MAX_24BIT: f32 = 8_388_607.0;
            for (&l, &r) in left.iter().zip(right.iter()) {
                let sample_l = (l.clamp(-1.0, 1.0) * MAX_24BIT).round() as i32;
                let sample_r = (r.clamp(-1.0, 1.0) * MAX_24BIT).round() as i32;
                writer.write_sample(sample_l)?;
                writer.write_sample(sample_r)?;
            }
        }
        WavBitDepth::Float32 => {
            for (&l, &r) in left.iter().zip(right.iter()) {
                writer.write_sample(l)?;
                writer.write_sample(r)?;
            }
        }
    }

    writer.finalize().context("Failed to finalize WAV file")?;
    Ok(())
}

/// Export stereo samples to a high-quality 320 kbps MP3 file using LAME encoder.
pub fn export_mp3(
    path: impl AsRef<Path>,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
) -> Result<()> {
    let path = path.as_ref();
    let mut builder = mp3lame_encoder::Builder::new()
        .ok_or_else(|| anyhow!("Failed to initialize MP3 LAME encoder"))?;

    builder
        .set_num_channels(2)
        .map_err(|e| anyhow!("Failed to set channels: {:?}", e))?;
    builder
        .set_sample_rate(sample_rate)
        .map_err(|e| anyhow!("Failed to set sample rate: {:?}", e))?;
    builder
        .set_brate(mp3lame_encoder::Bitrate::Kbps320)
        .map_err(|e| anyhow!("Failed to set bitrate: {:?}", e))?;
    builder
        .set_quality(mp3lame_encoder::Quality::Best)
        .map_err(|e| anyhow!("Failed to set quality: {:?}", e))?;

    let mut encoder = builder
        .build()
        .map_err(|e| anyhow!("Failed to build MP3 encoder: {:?}", e))?;

    let pcm_left: Vec<i16> = left
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect();
    let pcm_right: Vec<i16> = right
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect();

    let mut mp3_buffer = Vec::new();
    let input = mp3lame_encoder::DualPcm {
        left: &pcm_left,
        right: &pcm_right,
    };

    mp3_buffer.reserve(mp3lame_encoder::max_required_buffer_size(pcm_left.len()));
    encoder
        .encode_to_vec(input, &mut mp3_buffer)
        .map_err(|e| anyhow!("MP3 encoding error: {:?}", e))?;

    mp3_buffer.reserve(mp3lame_encoder::max_required_buffer_size(1152));
    encoder
        .flush_to_vec::<mp3lame_encoder::FlushNoGap>(&mut mp3_buffer)
        .map_err(|e| anyhow!("MP3 flush error: {:?}", e))?;

    std::fs::write(path, mp3_buffer)
        .with_context(|| format!("Failed to write MP3 file: {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wav_export_roundtrip() {
        let sample_rate = 48_000;
        let left = vec![0.0, 0.5, -0.5, 1.0, -1.0];
        let right = vec![0.0, -0.5, 0.5, -1.0, 1.0];

        let tmp_path = std::env::temp_dir().join("test_output_24bit.wav");
        export_wav(&tmp_path, &left, &right, sample_rate).unwrap();

        assert!(tmp_path.exists());
        let reader = hound::WavReader::open(&tmp_path).unwrap();
        assert_eq!(reader.spec().channels, 2);
        assert_eq!(reader.spec().sample_rate, sample_rate);
        assert_eq!(reader.spec().bits_per_sample, 24);
        assert_eq!(reader.spec().sample_format, hound::SampleFormat::Int);
        assert_eq!(reader.len(), 10); // 5 frames * 2 channels
        let _ = std::fs::remove_file(tmp_path);
    }

    #[test]
    fn test_wav_export_float32_and_int16() {
        let sample_rate = 48_000;
        let left = vec![0.0f32, 0.125, -0.25, 0.75];
        let right = vec![0.0f32, -0.125, 0.25, -0.75];

        let tmp_f32 = std::env::temp_dir().join("test_output_f32.wav");
        export_wav_with_depth(&tmp_f32, &left, &right, sample_rate, WavBitDepth::Float32).unwrap();
        let mut reader_f32 = hound::WavReader::open(&tmp_f32).unwrap();
        assert_eq!(reader_f32.spec().bits_per_sample, 32);
        assert_eq!(reader_f32.spec().sample_format, hound::SampleFormat::Float);
        let samples_f32: Vec<f32> = reader_f32.samples::<f32>().map(|s| s.unwrap()).collect();
        assert_eq!(
            samples_f32,
            vec![0.0, 0.0, 0.125, -0.125, -0.25, 0.25, 0.75, -0.75]
        );
        let _ = std::fs::remove_file(tmp_f32);

        let tmp_i16 = std::env::temp_dir().join("test_output_i16.wav");
        export_wav_with_depth(&tmp_i16, &left, &right, sample_rate, WavBitDepth::Int16).unwrap();
        let reader_i16 = hound::WavReader::open(&tmp_i16).unwrap();
        assert_eq!(reader_i16.spec().bits_per_sample, 16);
        assert_eq!(reader_i16.len(), 8);
        let _ = std::fs::remove_file(tmp_i16);
    }

    #[test]
    fn test_mp3_export_creates_valid_file() {
        let sample_rate = 48_000;
        // Generate 0.1 second of 440 Hz sine wave
        let frames = (sample_rate as f64 * 0.1) as usize;
        let left: Vec<f32> = (0..frames)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / sample_rate as f32)).sin())
            .collect();
        let right = left.clone();

        let tmp_path = std::env::temp_dir().join("test_output.mp3");
        export_mp3(&tmp_path, &left, &right, sample_rate).unwrap();

        assert!(tmp_path.exists());
        let metadata = std::fs::metadata(&tmp_path).unwrap();
        assert!(metadata.len() > 0);
        let _ = std::fs::remove_file(tmp_path);
    }
}
