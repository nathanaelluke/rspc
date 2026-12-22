//! Listener profiles are separate from music artists and saved collections.
use super::{client::Client, request};
use anyhow::{Context, Result};
use serde_json::{Value, json};
fn profile_path(username: &str) -> String {
    // Form encoding writes a space as "+", which a path would take literally.
    let escaped = url::form_urlencoded::byte_serialize(username.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    format!("/user-profile-view/v3/profile/{escaped}")
}
async fn fetch(client: &Client, path: &str) -> Result<Value> {
    let body = request::read(|| client.get(path, "application/json"))
        .await
        .map_err(request::upstream)?;
    Ok(serde_json::from_slice(&body)?)
}
pub async fn following(client: &Client) -> Result<Value> {
    let result = fetch(
        client,
        &format!("{}/following", profile_path(&client.username())),
    )
    .await?;
    let profiles = result
        .get("profiles")
        .or_else(|| result.get("following"))
        .and_then(Value::as_array)
        .context("Following response has no profiles")?;
    let listeners: Vec<_> = profiles
        .iter()
        .filter(|profile| {
            profile["uri"]
                .as_str()
                .is_some_and(|uri| uri.starts_with("spotify:user:"))
        })
        .cloned()
        .collect();
    Ok(json!({"items":listeners}))
}
/// `segment` is the user ID as it appears in a catalog path, already encoded.
fn segment_path(segment: &str) -> String {
    let username = url::form_urlencoded::parse(segment.as_bytes())
        .next()
        .map(|(name, _)| name.into_owned())
        .unwrap_or_default();
    profile_path(&username)
}
pub async fn profile(client: &Client, segment: &str) -> Result<Value> {
    let path = segment_path(segment);
    let first = fetch(
        client,
        &format!("{path}?playlist_limit=1000&artist_limit=0"),
    )
    .await?;
    let count = first["total_public_playlists"]
        .as_u64()
        .unwrap_or(0)
        .min(100_000);
    if count > 1000 {
        fetch(
            client,
            &format!("{path}?playlist_limit={count}&artist_limit=0"),
        )
        .await
    } else {
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_ids_are_encoded_once() {
        for name in ["plain123", "josé", "a.b+c", "50%", "a/b?c&d=e"] {
            let segment: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
            assert_eq!(segment_path(&segment), profile_path(name), "{name}");
        }
        assert_eq!(
            segment_path("jos%C3%A9"),
            "/user-profile-view/v3/profile/jos%C3%A9"
        );
    }
}
