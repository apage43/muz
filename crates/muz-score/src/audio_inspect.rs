//! Lightweight tolerant PCM WAV metadata & onset detector for pure `.mz`
//! builtins `audio_info(path)` and `audio_onsets(path, threshold, min_gap_s, max_slices)`.
//!
//! Handles standard PCM (16/24/32-bit int), IEEE float (32-bit), `WAVE_FORMAT_EXTENSIBLE`,
//! and trailing/padded RIFF subchunks without requiring external audio decoder crates.

use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct AudioInfo {
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u64,
}

struct WavData {
    info: AudioInfo,
    mono: Vec<f32>,
}

/// Reads WAV header metadata (duration, sample rate, channels, frame count).
pub fn read_audio_info(path: &Path) -> Result<AudioInfo, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read audio file `{}`: {e}", path.display()))?;
    parse_wav(&bytes, false).map(|w| w.info)
}

/// Detects transient onset timestamps (in seconds) using half-wave rectified energy flux
/// with adaptive threshold and minimum inter-onset gap.
pub fn detect_audio_onsets(
    path: &Path,
    threshold: f64,
    min_gap_s: f64,
    max_slices: usize,
) -> Result<Vec<f64>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read audio file `{}`: {e}", path.display()))?;
    let wav = parse_wav(&bytes, true)?;
    Ok(detect_onsets_from_mono(
        &wav.mono,
        wav.info.sample_rate,
        threshold,
        min_gap_s,
        max_slices,
    ))
}

pub fn detect_onsets_from_mono(
    mono: &[f32],
    sample_rate: u32,
    threshold: f64,
    min_gap_s: f64,
    max_slices: usize,
) -> Vec<f64> {
    if mono.is_empty() || sample_rate == 0 || max_slices == 0 {
        return Vec::new();
    }
    let hop = ((sample_rate as usize) / 200).max(64); // ~5 ms hop
    let win = hop * 2;
    let mut energies = Vec::new();
    let mut i = 0usize;
    while i < mono.len() {
        let end = (i + win).min(mono.len());
        let mut sum = 0.0_f64;
        for &s in &mono[i..end] {
            let v = s as f64;
            sum += v * v;
        }
        energies.push((sum / (end - i).max(1) as f64).sqrt());
        i += hop;
    }
    if energies.is_empty() {
        return Vec::new();
    }
    let mut flux = vec![0.0_f64; energies.len()];
    let mut max_flux = 0.0_f64;
    flux[0] = energies[0];
    max_flux = max_flux.max(flux[0]);
    for k in 1..energies.len() {
        let diff = (energies[k] - energies[k - 1]).max(0.0);
        flux[k] = diff;
        if diff > max_flux {
            max_flux = diff;
        }
    }
    if max_flux <= 1e-9 {
        return Vec::new();
    }
    let thresh = threshold.clamp(0.0, 1.0) * max_flux;
    let min_gap = min_gap_s.max(0.0);
    let mut onsets = Vec::new();
    let mut last_t = -min_gap - 1.0;

    for k in 0..flux.len() {
        let val = flux[k];
        if val < thresh {
            continue;
        }
        let is_peak = (k == 0 || val >= flux[k - 1]) && (k + 1 == flux.len() || val >= flux[k + 1]);
        if !is_peak {
            continue;
        }
        let t = (k * hop) as f64 / sample_rate as f64;
        if t - last_t >= min_gap {
            onsets.push(t);
            last_t = t;
            if onsets.len() >= max_slices {
                break;
            }
        }
    }
    onsets
}

fn parse_wav(bytes: &[u8], decode_samples: bool) -> Result<WavData, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("unsupported audio container (expected RIFF WAVE)".to_owned());
    }
    let mut pos = 12usize;
    let mut format_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(bytes.len());
        let chunk = &bytes[pos..end];
        if id == b"fmt " && chunk.len() >= 16 {
            format_tag = u16::from_le_bytes([chunk[0], chunk[1]]);
            channels = u16::from_le_bytes([chunk[2], chunk[3]]);
            sample_rate = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
            if format_tag == 0xFFFE && chunk.len() >= 26 {
                // WAVE_FORMAT_EXTENSIBLE subformat GUID first 2 bytes
                format_tag = u16::from_le_bytes([chunk[24], chunk[25]]);
            }
        } else if id == b"data" {
            data_slice = Some(chunk);
        }
        // RIFF chunks are word-aligned (padded by 1 byte if odd size)
        pos = end + (size & 1);
    }

    let data = data_slice.ok_or_else(|| "WAV file missing `data` chunk".to_owned())?;
    if channels == 0 || sample_rate == 0 || bits_per_sample == 0 {
        return Err("WAV file missing valid `fmt ` chunk".to_owned());
    }
    let bytes_per_sample = (bits_per_sample as usize).div_ceil(8);
    let block_align = bytes_per_sample * channels as usize;
    if block_align == 0 {
        return Err("invalid WAV block alignment".to_owned());
    }
    let frames = (data.len() / block_align) as u64;
    let duration_s = frames as f64 / sample_rate as f64;
    let info = AudioInfo {
        duration_s,
        sample_rate,
        channels,
        frames,
    };

    let mut mono = Vec::new();
    if decode_samples {
        // An encoding this reader cannot decode is an error; decoding it as
        // silence would report "no onsets" for a file that has them.
        if !matches!(
            (format_tag, bits_per_sample),
            (1, 8 | 16 | 24 | 32) | (3, 32)
        ) {
            return Err(format!(
                "unsupported WAV sample encoding (format tag {format_tag}, {bits_per_sample}-bit); \
                 supported: 8/16/24/32-bit PCM and 32-bit float"
            ));
        }
        mono.reserve(frames as usize);
        let ch = channels as usize;
        for f in 0..(frames as usize) {
            let base = f * block_align;
            let mut acc = 0.0_f32;
            for c in 0..ch {
                let off = base + c * bytes_per_sample;
                let s = match (format_tag, bits_per_sample) {
                    (1, 8) => (data[off] as f32 - 128.0) / 128.0,
                    (1, 16) => {
                        let v = i16::from_le_bytes([data[off], data[off + 1]]);
                        v as f32 / 32768.0
                    }
                    (1, 24) => {
                        let b0 = data[off] as i32;
                        let b1 = (data[off + 1] as i32) << 8;
                        let b2 = (data[off + 2] as i8 as i32) << 16;
                        (b0 | b1 | b2) as f32 / 8_388_608.0
                    }
                    (1, 32) => {
                        let v = i32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                        v as f32 / 2_147_483_648.0
                    }
                    (3, 32) => f32::from_le_bytes(data[off..off + 4].try_into().unwrap()),
                    _ => unreachable!("the encoding was checked above"),
                };
                acc += s;
            }
            mono.push(acc / ch as f32);
        }
    }

    Ok(WavData { info, mono })
}

#[cfg(test)]
#[allow(non_snake_case)]
mod S_eval_tests {
    use super::*;

    fn wav(format_tag: u16, bits: u16, samples: &[u8]) -> Vec<u8> {
        let block = bits / 8;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&format_tag.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&(48_000 * block as u32).to_le_bytes());
        out.extend_from_slice(&block.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        out.extend_from_slice(samples);
        out
    }

    #[test]
    fn undecodable_sample_encoding_is_an_error_not_silence() {
        // 64-bit float: the header is readable, the samples are not.
        let bytes = wav(3, 64, &[0u8; 64]);
        let info = parse_wav(&bytes, false).expect("header metadata is still readable");
        assert_eq!(info.info.frames, 8);
        let err = parse_wav(&bytes, true)
            .err()
            .expect("samples cannot be decoded");
        assert!(err.contains("unsupported WAV sample encoding"), "{err}");

        // A supported encoding still decodes.
        let pcm: Vec<u8> = [0i16, 16_384, -16_384, 0]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let decoded = parse_wav(&wav(1, 16, &pcm), true).expect("16-bit PCM decodes");
        assert_eq!(decoded.mono, vec![0.0, 0.5, -0.5, 0.0]);
    }
}
