//! Reads a sound file into 48 kHz mono samples.

use std::fs::File;
use std::path::Path;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use sleep_plugin::i18n::Catalog;
use sleep_audio_common::SAMPLE_RATE;
use symphonia::core::errors::Error;
use symphonia::core::formats::TrackType;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;

/// File name extensions [`load`] understands.
pub const TYPES: &[&str] = &["mp3", "wav", "ogg", "flac", "m4a", "aac"];
const MAX_SECONDS: usize = 60;

pub fn load(path: &Path, catalog: &Catalog) -> Result<Vec<f32>, String> {
    let unreadable = |e: Error| catalog.tf("node.soundpad.unreadable", &[("error", &e)]);
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(&hint, stream, Default::default(), Default::default())
        .map_err(unreadable)?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| catalog.t("node.soundpad.no_audio"))?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| catalog.t("node.soundpad.unknown_format"))?;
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
            return Err(catalog.t("node.soundpad.rate_changed").into());
        }
        decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
        mono.extend(interleaved.chunks_exact(channels).map(|c| c.iter().sum::<f32>() / channels as f32));
        if mono.len() > MAX_SECONDS * rate as usize {
            return Err(catalog.tf("node.soundpad.too_long", &[("seconds", &MAX_SECONDS)]));
        }
    }
    if mono.is_empty() { Err(catalog.t("node.soundpad.no_audio").into()) } else { resample(mono, rate) }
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
