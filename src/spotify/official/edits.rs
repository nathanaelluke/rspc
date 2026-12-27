//! Library and playlist edits. Each is sent once; only a request that Spotify
//! turned away before doing anything is repeated.
use super::{Api, checked, reads::Collection};
use crate::spotify::{
    PlaylistChange,
    catalog::collection::{CollectionEdit, distinct},
    request::Window,
};
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

/// The most items that one edit accepts.
const LIBRARY: usize = 40;
const PLAYLIST: usize = 100;

/// Neighbouring positions that move together.
#[derive(Debug, PartialEq)]
struct Shift {
    from: usize,
    length: usize,
    before: usize,
}

impl Api {
    /// Returns how many items were added and removed.
    pub async fn edit_library(
        &self,
        uris: &[String],
        kind: &str,
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        let mut unique = distinct(uris, kind)?;
        let uris: Vec<_> = uris
            .iter()
            .map(String::as_str)
            .filter(|uri| unique.remove(uri))
            .collect();
        let _write = self.writes.lock().await;
        let (mut add, mut remove) = (Vec::new(), Vec::new());
        for uris in uris.chunks(LIBRARY) {
            let saved = self
                .read("me/library/contains", &[("uris", uris.join(","))])
                .await?;
            let saved = saved
                .as_array()
                .filter(|saved| saved.len() == uris.len())
                .context("Spotify did not say which items are saved")?;
            for (uri, saved) in uris.iter().zip(saved) {
                let saved = saved
                    .as_bool()
                    .context("Spotify returned an invalid library membership")?;
                if saved && edit != CollectionEdit::Add {
                    remove.push(*uri);
                } else if !saved && edit != CollectionEdit::Remove {
                    add.push(*uri);
                }
            }
        }
        let result = async {
            for (method, uris) in [(Method::PUT, &add), (Method::DELETE, &remove)] {
                for uris in uris.chunks(LIBRARY) {
                    self.call(
                        method.clone(),
                        "me/library",
                        &[("uris", uris.join(","))],
                        None,
                    )
                    .await?;
                }
            }
            anyhow::Ok(())
        }
        .await;
        let collection = match kind {
            "track" => Some(Collection::Songs),
            "album" => Some(Collection::Albums),
            _ => None,
        };
        if let Some(collection) = collection {
            let mut shelf = self.shelf(collection).lock().await;
            if result.is_ok() {
                shelf.remove(&remove);
            }
            shelf.recheck();
        }
        result?;
        Ok((add.len(), remove.len()))
    }

    /// Returns false for a change that only the unofficial connection can make
    /// in one step. Several steps could lose songs if one of them failed.
    pub async fn edit_playlist(&self, id: &str, change: &PlaylistChange) -> Result<bool> {
        let path = format!("playlists/{}", checked(id)?);
        let items = format!("{path}/items");
        let _write = self.writes.lock().await;
        let result = self.change(&path, &items, id, change).await;
        self.playlist_edited(id).await;
        result
    }

    async fn change(
        &self,
        path: &str,
        items: &str,
        id: &str,
        change: &PlaylistChange,
    ) -> Result<bool> {
        match change {
            PlaylistChange::Rename(name) => {
                self.call(Method::PUT, path, &[], Some(&json!({"name": name})))
                    .await?;
            }
            PlaylistChange::Clear => {
                self.call(Method::PUT, items, &[], Some(&json!({"uris": []})))
                    .await?;
            }
            PlaylistChange::Replace { uris } if uris.len() > PLAYLIST => return Ok(false),
            PlaylistChange::Replace { uris } => {
                playable(uris)?;
                self.call(Method::PUT, items, &[], Some(&json!({"uris": uris})))
                    .await?;
            }
            PlaylistChange::Add { uris, position } => {
                playable(uris)?;
                self.append(items, uris, *position).await?;
            }
            PlaylistChange::Remove { entries } => {
                let (rows, version) = self.current(path, id).await?;
                let chosen = selected(&rows, entries)?;
                let Some(uris) = whole_songs(&rows, &chosen) else {
                    return Ok(false);
                };
                // One request can be refused as a whole, several cannot.
                if uris.len() > PLAYLIST {
                    return Ok(false);
                }
                if !uris.is_empty() {
                    let uris: Vec<_> = uris.iter().map(|uri| json!({"uri": uri})).collect();
                    let body = json!({"items": uris, "snapshot_id": version});
                    self.call(Method::DELETE, items, &[], Some(&body)).await?;
                }
            }
            PlaylistChange::Move { entries, to } => {
                let (rows, mut version) = self.current(path, id).await?;
                let chosen = selected(&rows, entries)?;
                ensure!(
                    *to <= rows.len() - chosen.len(),
                    "Playlist destination is out of range"
                );
                for shift in shifts(rows.len(), &chosen, *to) {
                    let body = json!({
                        "range_start": shift.from,
                        "range_length": shift.length,
                        "insert_before": shift.before,
                        "snapshot_id": version,
                    });
                    let answer = self.call(Method::PUT, items, &[], Some(&body)).await?;
                    version = answer["snapshot_id"].clone();
                }
            }
        }
        Ok(true)
    }

    async fn append(&self, items: &str, uris: &[String], position: Option<usize>) -> Result<()> {
        if let Some(position) = position {
            position
                .checked_add(uris.len())
                .context("Playlist position is out of range")?;
        }
        for (index, part) in uris.chunks(PLAYLIST).enumerate() {
            let done = index * PLAYLIST;
            let mut body = json!({"uris": part});
            if let Some(position) = position {
                body["position"] = (position + done).into();
            }
            self.call(Method::POST, items, &[], Some(&body))
                .await
                .with_context(|| {
                    format!("{done} of {} songs were added to the playlist", uris.len())
                })?;
        }
        Ok(())
    }

    /// The URI at every position and the version that they belong to.
    async fn current(&self, path: &str, id: &str) -> Result<(Vec<String>, Value)> {
        let version = async || {
            let fields = [("fields", "snapshot_id".to_owned())];
            let answer = self.read(path, &fields).await?;
            anyhow::Ok(answer["snapshot_id"].clone())
        };
        let before = version().await?;
        let everything = Window {
            offset: 0,
            limit: 100_000,
        };
        let (rows, total) = self.playlist_rows(id, everything).await?;
        ensure!(
            rows.len() == total && before.is_string() && version().await? == before,
            "Playlist changed while loading; reopen it"
        );
        let uris = rows
            .iter()
            .map(|row| row["item"]["uri"].as_str().unwrap_or_default().to_owned())
            .collect();
        Ok((uris, before))
    }

    pub async fn create_playlist(&self, name: &str, uris: &[String]) -> Result<()> {
        playable(uris)?;
        let _write = self.writes.lock().await;
        let body = json!({"name": name, "public": false});
        let playlist = self
            .call(Method::POST, "me/playlists", &[], Some(&body))
            .await?;
        let id = playlist["id"]
            .as_str()
            .context("The new playlist has no ID")?;
        let added = self
            .append(&format!("playlists/{}/items", checked(id)?), uris, None)
            .await;
        if added.is_err()
            && let Err(error) = self.unlist(id).await
        {
            log::warn!("could not remove the unfinished playlist: {error:#}");
        }
        self.playlist_edited(id).await;
        added
    }

    pub async fn remove_playlist(&self, id: &str) -> Result<()> {
        let _write = self.writes.lock().await;
        let result = self.unlist(checked(id)?).await;
        self.playlist_edited(id).await;
        result
    }
    async fn unlist(&self, id: &str) -> Result<()> {
        let uris = [("uris", format!("spotify:playlist:{id}"))];
        self.call(Method::DELETE, "me/library", &uris, None)
            .await
            .map(|_| ())
    }
}

fn playable(uris: &[String]) -> Result<()> {
    for uri in uris {
        let id = uri
            .strip_prefix("spotify:track:")
            .or_else(|| uri.strip_prefix("spotify:episode:"))
            .context("Only tracks and episodes can be added to Spotify playlists")?;
        checked(id)?;
    }
    Ok(())
}

fn selected(rows: &[String], entries: &[(usize, String)]) -> Result<BTreeSet<usize>> {
    let mut chosen = BTreeSet::new();
    for (position, uri) in entries {
        ensure!(
            rows.get(*position) == Some(uri),
            "Playlist changed; reopen it before editing"
        );
        ensure!(
            chosen.insert(*position),
            "A playlist position was selected twice"
        );
    }
    Ok(chosen)
}

/// The API removes a song from everywhere in a playlist. `None` if one of the
/// songs also stands at a position that has to stay.
fn whole_songs<'a>(rows: &'a [String], chosen: &BTreeSet<usize>) -> Option<Vec<&'a str>> {
    let mut seen = HashSet::new();
    let uris: Vec<_> = chosen
        .iter()
        .map(|&position| rows[position].as_str())
        .filter(|uri| seen.insert(*uri))
        .collect();
    let stays = |(position, uri): (usize, &String)| {
        !chosen.contains(&position) && seen.contains(uri.as_str())
    };
    (!rows.iter().enumerate().any(stays)).then_some(uris)
}

/// Bring the chosen positions together, in order, with `to` others before them.
fn shifts(length: usize, chosen: &BTreeSet<usize>, to: usize) -> Vec<Shift> {
    let mut order: Vec<usize> = (0..length).collect();
    let others: Vec<_> = order
        .iter()
        .filter(|row| !chosen.contains(row))
        .copied()
        .collect();
    let mut shifts = Vec::new();
    let mut chosen = chosen.iter().copied().peekable();
    // Work backwards from the first row that comes after the moved ones.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    while let Some(first) = chosen.next() {
        let mut count = 1;
        while chosen.next_if_eq(&(first + count)).is_some() {
            count += 1;
        }
        groups.push((first, count));
    }
    let mut next = others.get(to).copied();
    for (first, count) in groups.into_iter().rev() {
        let position = |order: &[usize], row| order.iter().position(|&other| other == row);
        let from = position(&order, first).unwrap_or_default();
        let before = next.and_then(|row| position(&order, row)).unwrap_or(length);
        if !(from..=from + count).contains(&before) {
            shifts.push(Shift {
                from,
                length: count,
                before,
            });
            let moving: Vec<_> = order.drain(from..from + count).collect();
            let at = if before > from {
                before - count
            } else {
                before
            };
            order.splice(at..at, moving);
        }
        next = Some(first);
    }
    shifts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_give_the_same_order_as_taking_out_and_inserting() {
        for length in 0..7_usize {
            for mask in 0..1_u32 << length {
                let chosen: BTreeSet<_> = (0..length).filter(|row| mask >> row & 1 == 1).collect();
                for to in 0..=length - chosen.len() {
                    let mut wanted: Vec<_> =
                        (0..length).filter(|row| !chosen.contains(row)).collect();
                    wanted.splice(to..to, chosen.iter().copied());
                    let mut order: Vec<_> = (0..length).collect();
                    for shift in shifts(length, &chosen, to) {
                        // What Spotify documents for a reorder.
                        let tail = order.split_off(shift.before);
                        let end = shift.from + shift.length;
                        let marker = usize::MAX;
                        order.push(marker);
                        order.extend(tail);
                        let from = shift.from + usize::from(shift.from >= shift.before);
                        assert!(end <= length);
                        let moving: Vec<_> = order.drain(from..from + shift.length).collect();
                        let at = order.iter().position(|row| *row == marker).unwrap();
                        order.splice(at..=at, moving);
                    }
                    assert_eq!(order, wanted, "{length} {chosen:?} {to}");
                }
            }
        }
    }

    #[test]
    fn a_song_that_also_stays_elsewhere_is_not_removed_everywhere() {
        let rows: Vec<_> = ["a", "b", "a", "c"].map(String::from).into();
        let entries = |positions: &[usize]| -> Vec<_> {
            positions
                .iter()
                .map(|&row| (row, rows[row].clone()))
                .collect()
        };
        let songs = |positions: &[usize]| {
            whole_songs(&rows, &selected(&rows, &entries(positions)).unwrap())
        };
        assert_eq!(songs(&[1, 3]), Some(vec!["b", "c"]));
        assert_eq!(songs(&[0, 2]), Some(vec!["a"]));
        assert_eq!(songs(&[0]), None);
        assert!(selected(&rows, &[(0, "b".into())]).is_err());
        assert!(selected(&rows, &[(9, "b".into())]).is_err());
        assert!(selected(&rows, &entries(&[1, 1])).is_err());
    }
}
