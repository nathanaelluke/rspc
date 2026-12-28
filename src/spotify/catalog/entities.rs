//! Batched metadata with caches scoped to a single authenticated client.
use super::super::{
    client::Client,
    request::{self, ApiError},
};
use futures::{StreamExt, TryStreamExt, stream};
use librespot_core::SpotifyUri;
use librespot_metadata::{Album, Artist, Metadata, Track};
use librespot_protocol::{
    extended_metadata::{
        BatchedEntityRequest, BatchedExtensionResponse, EntityRequest, ExtensionQuery,
    },
    extension_kind::ExtensionKind,
};
use parking_lot::Mutex;
use protobuf::{EnumOrUnknown, Message};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

const CAPACITY: usize = 4096;
struct Cached<T> {
    value: Option<Arc<T>>,
    expires: Instant,
    used: Instant,
}
struct StoreState<T> {
    values: HashMap<String, Cached<T>>,
    in_flight: HashMap<String, tokio::sync::watch::Receiver<bool>>,
}
pub struct Store<T> {
    state: Mutex<StoreState<T>>,
}
impl<T> Default for Store<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(StoreState {
                values: HashMap::new(),
                in_flight: HashMap::new(),
            }),
        }
    }
}
struct InFlightGuard<'a, T> {
    store: &'a Store<T>,
    ids: &'a [String],
    done: Option<tokio::sync::watch::Sender<bool>>,
}
impl<T> Drop for InFlightGuard<'_, T> {
    fn drop(&mut self) {
        {
            let mut state = self.store.state.lock();
            for id in self.ids {
                state.in_flight.remove(id);
            }
        }
        if let Some(done) = self.done.take() {
            let _ = done.send(true);
        }
    }
}
#[derive(Default)]
pub struct EntityCache {
    tracks: Store<Track>,
    albums: Store<Album>,
    artists: Store<Artist>,
}
pub trait Entity: Metadata + Send + Sync {
    const KIND: ExtensionKind;
    fn store(client: &Client) -> &Store<Self>;
}
macro_rules! entity {
    ($ty:ty,$field:ident,$kind:ident) => {
        impl Entity for $ty {
            const KIND: ExtensionKind = ExtensionKind::$kind;
            fn store(client: &Client) -> &Store<Self> {
                &client.entities.$field
            }
        }
    };
}
entity!(Track, tracks, TRACK_V4);
entity!(Album, albums, ALBUM_V4);
entity!(Artist, artists, ARTIST_V4);

struct Claim<T> {
    ready: Vec<Option<Arc<T>>>,
    to_fetch: Vec<String>,
    wait_on: Vec<tokio::sync::watch::Receiver<bool>>,
    done: Option<tokio::sync::watch::Sender<bool>>,
}

impl<T> Store<T> {
    fn claim(&self, ids: &[String]) -> Claim<T> {
        let now = Instant::now();
        let mut state = self.state.lock();
        let mut to_fetch = Vec::new();
        let mut seen_fetch = HashSet::new();
        let mut wait_on = Vec::new();
        let mut seen_wait = HashSet::new();
        let mut done: Option<tokio::sync::watch::Sender<bool>> = None;
        let ready = ids
            .iter()
            .map(|id| {
                if let Some(value) = state.values.get_mut(id).filter(|value| value.expires > now) {
                    value.used = now;
                    return value.value.clone();
                }
                if let Some(rx) = state.in_flight.get(id) {
                    if seen_wait.insert(id.clone()) {
                        wait_on.push(rx.clone());
                    }
                } else if seen_fetch.insert(id.clone()) {
                    let rx = done
                        .get_or_insert_with(|| tokio::sync::watch::channel(false).0)
                        .subscribe();
                    state.in_flight.insert(id.clone(), rx);
                    to_fetch.push(id.clone());
                }
                None
            })
            .collect();
        Claim {
            ready,
            to_fetch,
            wait_on,
            done,
        }
    }
    #[cfg(test)]
    fn lookup(&self, ids: &[String]) -> (Vec<Option<Arc<T>>>, Vec<String>) {
        let now = Instant::now();
        let mut state = self.state.lock();
        let mut missing = HashSet::new();
        let ordered = ids
            .iter()
            .map(
                |id| match state.values.get_mut(id).filter(|value| value.expires > now) {
                    Some(value) => {
                        value.used = now;
                        value.value.clone()
                    }
                    None => {
                        missing.insert(id.clone());
                        None
                    }
                },
            )
            .collect();
        (ordered, missing.into_iter().collect())
    }
    fn insert(&self, requested: &[String], mut received: HashMap<String, Arc<T>>) {
        let now = Instant::now();
        let mut state = self.state.lock();
        let cache = &mut state.values;
        for id in requested {
            let value = received.remove(id);
            let ttl = if value.is_some() {
                Duration::from_secs(600)
            } else {
                Duration::from_secs(30)
            };
            cache.insert(
                id.clone(),
                Cached {
                    value,
                    expires: now + ttl,
                    used: now,
                },
            );
        }
        if cache.len() > CAPACITY {
            cache.retain(|_, entry| entry.expires > now);
        }
        if cache.len() > CAPACITY {
            let target = CAPACITY * 3 / 4;
            let remove = cache.len() - target;
            let mut age: Vec<_> = cache
                .iter()
                .map(|(id, entry)| (entry.used, id.clone()))
                .collect();
            age.select_nth_unstable_by_key(remove - 1, |&(used, _)| used);
            for (_, id) in age.into_iter().take(remove) {
                cache.remove(&id);
            }
        }
    }
}

pub async fn many<T: Entity>(
    client: &Client,
    ids: &[String],
) -> anyhow::Result<Vec<Option<Arc<T>>>> {
    let store = T::store(client);
    loop {
        let Claim {
            ready,
            to_fetch,
            wait_on,
            done,
        } = store.claim(ids);
        if to_fetch.is_empty() && wait_on.is_empty() {
            return Ok(ready);
        }
        if !to_fetch.is_empty() {
            let guard = InFlightGuard {
                store,
                ids: &to_fetch,
                done,
            };
            let batches: Vec<_> = to_fetch.chunks(100).map(<[String]>::to_vec).collect();
            let replies: Vec<HashMap<String, Arc<T>>> = stream::iter(batches)
                .map(|batch| async move { fetch::<T>(client, &batch).await })
                .buffer_unordered(4)
                .try_collect()
                .await?;
            let received: HashMap<_, _> = replies.into_iter().flatten().collect();
            store.insert(&to_fetch, received);
            drop(guard);
        }
        for mut rx in wait_on {
            let _ = rx.wait_for(|&finished| finished).await;
        }
    }
}

pub async fn one<T: Entity>(client: &Client, id: &str) -> anyhow::Result<Arc<T>> {
    many::<T>(client, &[id.to_owned()])
        .await?
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| ApiError::Missing.into())
}
/// Ask for all of these kinds of metadata about each URI.
pub async fn request(
    client: &Client,
    uris: &[String],
    kinds: &[ExtensionKind],
) -> anyhow::Result<BatchedExtensionResponse> {
    let query = |kind: &ExtensionKind| ExtensionQuery {
        extension_kind: EnumOrUnknown::new(*kind),
        ..Default::default()
    };
    let entity = |uri: &String| EntityRequest {
        entity_uri: uri.clone(),
        query: kinds.iter().map(query).collect(),
        ..Default::default()
    };
    let message = BatchedEntityRequest {
        entity_request: uris.iter().map(entity).collect(),
        ..Default::default()
    };
    Ok(request::read(|| client.extended_metadata(&message)).await?)
}
pub(super) fn parse_entity<T: Metadata>(uri: &str, data: &[u8]) -> Option<T> {
    let uri = SpotifyUri::from_uri(uri).ok()?;
    T::parse(&T::Message::parse_from_bytes(data).ok()?, &uri).ok()
}

async fn fetch<T: Entity>(
    client: &Client,
    ids: &[String],
) -> anyhow::Result<HashMap<String, Arc<T>>> {
    let reply = request(client, ids, &[T::KIND]).await?;
    let expected: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut result = HashMap::new();
    for group in reply.extended_metadata {
        if group.extension_kind.enum_value().ok() != Some(T::KIND) {
            continue;
        }
        for entry in group.extension_data {
            if !expected.contains(entry.entity_uri.as_str()) {
                continue;
            }
            let Some(data) = entry.extension_data.as_ref() else {
                continue;
            };
            if let Some(item) = parse_entity::<T>(&entry.entity_uri, &data.value) {
                result.insert(entry.entity_uri, Arc::new(item));
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_entries_are_cached_in_place() {
        let store = Store::default();
        let requested = vec!["known".into(), "absent".into()];
        store.insert(&requested, HashMap::from([("known".into(), Arc::new(7))]));
        let (values, missing) = store.lookup(&["known".into(), "absent".into(), "known".into()]);
        assert!(missing.is_empty());
        assert_eq!(
            values
                .iter()
                .map(|v| v.as_deref().copied())
                .collect::<Vec<_>>(),
            [Some(7), None, Some(7)]
        );
    }
    #[test]
    fn expired_entries_are_refetched() {
        let store = Store::default();
        store.insert(
            &["key".into()],
            HashMap::from([("key".into(), Arc::new(1))]),
        );
        store.state.lock().values.get_mut("key").unwrap().expires = Instant::now();
        assert_eq!(store.lookup(&["key".into()]).1, ["key"]);
    }
}
