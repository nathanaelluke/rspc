//! What an audio file says about itself, for files outside MPD's library.
use super::decode::probe;
use crate::model::TrackInfo;
use std::{fs::File, path::Path};
use symphonia::core::{
    codecs::CODEC_TYPE_NULL,
    meta::{MetadataRevision, StandardTagKey},
    probe::ProbeResult,
    units::{Time, TimeBase},
};

/// Tags can be in front of the audio or inside it. Call `read` for both.
pub fn each_revision(probed: &mut ProbeResult, mut read: impl FnMut(&MetadataRevision)) {
    if let Some(metadata) = probed.metadata.get()
        && let Some(revision) = metadata.current()
    {
        read(revision);
    }
    if let Some(revision) = probed.format.metadata().current() {
        read(revision);
    }
}

pub fn info(path: &Path) -> Option<TrackInfo> {
    let mut probed = probe(Box::new(File::open(path).ok()?)).ok()?;
    let tracks = probed.format.tracks().iter();
    let audio = tracks
        .map(|track| &track.codec_params)
        .find(|audio| audio.codec != CODEC_TYPE_NULL)?;
    let duration = match (audio.n_frames, audio.time_base, audio.sample_rate) {
        (Some(frames), Some(base), _) => base.calc_time(frames),
        (Some(frames), None, Some(rate)) => TimeBase::new(1, rate).calc_time(frames),
        _ => Time::default(),
    };
    let mut info = TrackInfo {
        uri: Some(format!("mpd:{}", path.display())),
        name: path.file_stem()?.to_string_lossy().into_owned(),
        duration_ms: duration.seconds * 1000 + (duration.frac * 1000.0).round() as u64,
        is_playable: true,
        ..Default::default()
    };
    let add = |list: &mut Vec<String>, value: String| {
        if !list.contains(&value) {
            list.push(value);
        }
    };
    // As in `3/12`.
    let number = |text: &str| text.split('/').next()?.trim().parse().ok();
    each_revision(&mut probed, |revision| {
        for tag in revision.tags() {
            let value = tag.value.to_string();
            match tag.std_key {
                _ if value.is_empty() => {}
                Some(StandardTagKey::TrackTitle) => info.name = value,
                Some(StandardTagKey::Album) => info.album = value,
                Some(StandardTagKey::Artist) => add(&mut info.artists, value),
                Some(StandardTagKey::AlbumArtist) => add(&mut info.album_artists, value),
                Some(StandardTagKey::Genre) => add(&mut info.genres, value),
                Some(StandardTagKey::Date | StandardTagKey::ReleaseDate) => {
                    info.release_date.get_or_insert(value);
                }
                Some(StandardTagKey::TrackNumber) => {
                    info.track_number = number(&value).unwrap_or_default();
                }
                Some(StandardTagKey::DiscNumber) => {
                    info.disc_number = number(&value).unwrap_or_default();
                }
                _ => {}
            }
        }
    });
    Some(info)
}

pub fn cover(path: &Path) -> Option<Vec<u8>> {
    let mut probed = probe(Box::new(File::open(path).ok()?)).ok()?;
    let mut cover = None;
    each_revision(&mut probed, |revision| {
        let image = revision.visuals().first().map(|image| image.data.to_vec());
        cover = cover.take().or(image);
    });
    cover
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_file_without_tags_has_its_name_and_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("My Song.wav");
        crate::audio::tests::write_wav(&path, 2.0);
        let info = super::info(&path).unwrap();
        assert_eq!((info.name.as_str(), info.duration_ms), ("My Song", 2000));
        assert_eq!(super::cover(&path), None);
    }
}
