//! Reads a sound file into 48 kHz mono samples.

use std::fs::File;
use std::path::Path;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use sleep_plugin::sound::SAMPLE_RATE;
use symphonia::core::errors::Error;
use symphonia::core::formats::TrackType;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;

/// File name extensions [`load`] understands.
pub const TYPES: &[&str] = &["mp3", "wav", "ogg", "flac", "m4a", "aac"];
const MAX_SECONDS: usize = 60;

pub fn load(path: &Path) -> Result<Vec<f32>, String> {
    let unreadable = |e: Error| format!("не удалось прочитать звук: {e}");
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(&hint, stream, Default::default(), Default::default())
        .map_err(unreadable)?;
    let track = format.default_track(TrackType::Audio).ok_or("в файле нет звука")?;
    let track_id = track.id;
    let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("неизвестный формат звука")?;
    let mut decoder =
        symphonia::default::get_codecs().make_audio_decoder(params, &Default::default()).map_err(unreadable)?;

    let (mut mono, mut interleaved) = (vec![], vec![]);
    let mut rate = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            // A new set of tracks counts as the end.
            Ok(None) | Err(Error::ResetRequired) => break,
            Err(e) => return Err(unreadable(e)),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // One damaged packet does not spoil the rest.
            Err(Error::DecodeError(_) | Error::IoError(_)) => continue,
            Err(e) => return Err(unreadable(e)),
        };
        let (this_rate, channels) = (decoded.spec().rate(), decoded.spec().channels().count().max(1));
        if rate == 0 {
            rate = this_rate;
        } else if rate != this_rate {
            return Err("частота звука меняется посреди файла".into());
        }
        decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
        mono.extend(interleaved.chunks_exact(channels).map(|c| c.iter().sum::<f32>() / channels as f32));
        if mono.len() > MAX_SECONDS * rate as usize {
            return Err(format!("звук длиннее {MAX_SECONDS} секунд"));
        }
    }
    if mono.is_empty() { Err("в файле нет звука".into()) } else { resample(mono, rate) }
}

fn resample(mono: Vec<f32>, rate: u32) -> Result<Vec<f32>, String> {
    if rate == SAMPLE_RATE {
        return Ok(mono);
    }
    let mut fft =
        Fft::<f32>::new(rate as usize, SAMPLE_RATE as usize, 1024, 1, FixedSync::Input).map_err(|e| e.to_string())?;
    let source = InterleavedSlice::new(&mono, 1, mono.len()).map_err(|e| e.to_string())?;
    Ok(fft.process_all(&source, mono.len(), None).map_err(|e| e.to_string())?.take_data())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A 16-bit WAV with a 440 Hz tone in every channel.
    pub fn wav(rate: u32, channels: u16, seconds: f32) -> Vec<u8> {
        let frames = (rate as f32 * seconds) as u32;
        let size = frames * u32::from(channels) * 2;
        let mut out = vec![];
        out.extend(b"RIFF");
        out.extend((36 + size).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * u32::from(channels) * 2).to_le_bytes());
        out.extend((channels * 2).to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(size.to_le_bytes());
        for i in 0..frames {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 16000.0) as i16;
            (0..channels).for_each(|_| out.extend(s.to_le_bytes()));
        }
        out
    }

    fn load_bytes(name: &str, bytes: &[u8]) -> Result<Vec<f32>, String> {
        let path = std::env::temp_dir().join(format!("sleep-clip-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let clip = load(&path);
        std::fs::remove_file(path).unwrap();
        clip
    }

    #[test]
    fn any_rate_and_layout_becomes_48k_mono() {
        for (rate, channels) in [(48_000, 1), (44_100, 2), (22_050, 1)] {
            let clip = load_bytes(&format!("{rate}.wav"), &wav(rate, channels, 1.0)).unwrap();
            assert!(clip.len().abs_diff(48_000) < 50, "{rate}: {}", clip.len());
            let body = &clip[12_000..36_000];
            let rms = (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt();
            assert!((rms - 0.345).abs() < 0.02, "{rate}: {rms}");
            let crossings = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
            assert!((218..=222).contains(&crossings), "{rate}: {crossings}");
        }
    }

    #[test]
    fn unusable_files_are_refused() {
        assert!(load_bytes("long.wav", &wav(8000, 1, 61.0)).unwrap_err().contains("60"));
        assert!(load_bytes("text.mp3", b"this is not a sound").is_err());
        assert!(load_bytes("empty.wav", &wav(8000, 1, 0.0)).is_err());
    }
}
