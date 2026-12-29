//! Symphonia metadata and embedded cover art probing for standalone local files.
use crate::model::TrackInfo;
use std::{fs::File, path::Path};
use symphonia::core::{
    codecs::CODEC_TYPE_NULL,
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::{MetadataOptions, MetadataRevision, StandardTagKey},
    probe::{Hint, ProbeResult},
};

fn probe(path: &Path) -> Option<ProbeResult> {
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(File::open(path).ok()?), Default::default());
    let (format, metadata) = (FormatOptions::default(), MetadataOptions::default());
    symphonia::default::get_probe()
        .format(&hint, stream, &format, &metadata)
        .ok()
}

/// The length and the tags of an audio file.
pub fn probe_metadata(path: &Path) -> Option<TrackInfo> {
    let mut probed = probe(path)?;
    let track = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?;
    let duration_ms = match (track.codec_params.n_frames, track.codec_params.time_base) {
        (Some(frames), Some(tb)) => {
            let t = tb.calc_time(frames);
            t.seconds * 1000 + (t.frac * 1000.0).round() as u64
        }
        (Some(frames), None) => track
            .codec_params
            .sample_rate
            .filter(|&r| r > 0)
            .map_or(0, |r| frames * 1000 / u64::from(r)),
        _ => 0,
    };

    let mut info = TrackInfo {
        uri: Some(format!("mpd:{}", path.display())),
        name: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned(),
        duration_ms,
        is_playable: true,
        ..Default::default()
    };

    let mut apply_tags = |tags: &[symphonia::core::meta::Tag]| {
        for tag in tags {
            let val = tag.value.to_string();
            if val.is_empty() {
                continue;
            }
            match tag.std_key {
                Some(StandardTagKey::TrackTitle) => info.name = val,
                Some(StandardTagKey::Artist) => {
                    if !info.artists.contains(&val) {
                        info.artists.push(val);
                    }
                }
                Some(StandardTagKey::AlbumArtist) => {
                    if !info.album_artists.contains(&val) {
                        info.album_artists.push(val);
                    }
                }
                Some(StandardTagKey::Album) => info.album = val,
                Some(StandardTagKey::Genre) => {
                    if !info.genres.contains(&val) {
                        info.genres.push(val);
                    }
                }
                Some(StandardTagKey::Date | StandardTagKey::ReleaseDate) => {
                    if info.release_date.is_none() {
                        info.release_date = Some(val);
                    }
                }
                Some(StandardTagKey::TrackNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or("").trim().parse() {
                        info.track_number = n;
                    }
                }
                Some(StandardTagKey::DiscNumber) => {
                    if let Ok(n) = val.split('/').next().unwrap_or("").trim().parse() {
                        info.disc_number = n;
                    }
                }
                _ => {}
            }
        }
    };

    if let Some(meta) = probed.metadata.get()
        && let Some(rev) = meta.current()
    {
        apply_tags(rev.tags());
    }
    if let Some(rev) = probed.format.metadata().current() {
        apply_tags(rev.tags());
    }
    Some(info)
}

/// The cover inside an audio file.
pub fn read_embedded_artwork(path: &Path) -> Option<Vec<u8>> {
    let mut probed = probe(path)?;
    let cover = |revision: Option<&MetadataRevision>| {
        let data = &revision?.visuals().first()?.data;
        (!data.is_empty()).then(|| data.to_vec())
    };
    let outside = probed
        .metadata
        .get()
        .and_then(|metadata| cover(metadata.current()));
    outside.or_else(|| cover(probed.format.metadata().current()))
}
