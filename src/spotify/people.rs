//! Listeners and the playlists on their profiles.
use super::{
    client::{Client, Login},
    records::{Playlist, Profile},
    request,
};
use anyhow::{Context, Result};
use serde_json::Value;

fn profile_path(username: &str) -> String {
    format!(
        "/user-profile-view/v3/profile/{}",
        request::segment(username)
    )
}
async fn fetch(client: &Client, path: &str, login: Login) -> Result<Value> {
    let body = request::read(|| client.get(path, "application/json", login)).await?;
    Ok(serde_json::from_slice(&body)?)
}
fn text(value: &Value) -> Option<String> {
    Some(value.as_str()?.to_owned())
}
pub async fn following(client: &Client) -> Result<Vec<Profile>> {
    let path = format!("{}/following", profile_path(&client.username()));
    let reply = fetch(client, &path, Login::Library).await?;
    let profiles = reply
        .get("profiles")
        .or_else(|| reply.get("following"))
        .and_then(Value::as_array)
        .context("Following response has no profiles")?;
    // Artists are in the same list.
    let listener = |profile: &Value| {
        let id = profile["uri"].as_str()?.strip_prefix("spotify:user:")?;
        let name = text(&profile["name"]).or_else(|| text(&profile["display_name"]));
        Some(Profile {
            id: id.into(),
            name: name.unwrap_or_else(|| id.into()),
        })
    };
    Ok(profiles.iter().filter_map(listener).collect())
}
pub async fn public_playlists(client: &Client, username: &str) -> Result<Vec<Playlist>> {
    let path = profile_path(username);
    let request = |limit: u64| format!("{path}?playlist_limit={limit}&artist_limit=0");
    let mut profile = fetch(client, &request(1000), Login::Public).await?;
    let count = profile["total_public_playlists"].as_u64().unwrap_or(0);
    if count > 1000 {
        profile = fetch(client, &request(count.min(100_000)), Login::Public).await?;
    }
    playlists_on(&profile, username)
}
fn playlists_on(profile: &Value, username: &str) -> Result<Vec<Playlist>> {
    let playlists = &profile["public_playlists"];
    // Profiles without public playlists leave the field out.
    if playlists.is_null() {
        return Ok(Vec::new());
    }
    let playlists = playlists
        .as_array()
        .or_else(|| playlists["items"].as_array())
        .context("Spotify returned an invalid public playlist list")?;
    let playlist = |playlist: &Value| {
        let id = playlist["uri"]
            .as_str()?
            .strip_prefix("spotify:playlist:")?;
        Some(Playlist {
            id: id.into(),
            name: text(&playlist["name"]).unwrap_or_else(|| "Untitled playlist".into()),
            owner: username.into(),
            ..Playlist::default()
        })
    };
    Ok(playlists.iter().filter_map(playlist).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_names_are_encoded_as_one_path_segment() {
        for (name, path) in [
            ("plain123", "plain123"),
            ("josé", "jos%C3%A9"),
            ("a/b?c d", "a%2Fb%3Fc%20d"),
        ] {
            assert_eq!(
                profile_path(name),
                format!("/user-profile-view/v3/profile/{path}")
            );
        }
    }

    #[test]
    fn both_forms_of_public_playlists_are_read() {
        let list = json!([{"uri":"spotify:playlist:one","name":"One"}, {"uri":"spotify:playlist:two"}, {"name":"No URI"}]);
        for profile in [
            json!({"public_playlists": list}),
            json!({"public_playlists": {"items": list}}),
        ] {
            let playlists = playlists_on(&profile, "alice").unwrap();
            let names: Vec<_> = playlists
                .iter()
                .map(|list| (&*list.id, &*list.name))
                .collect();
            assert_eq!(names, [("one", "One"), ("two", "Untitled playlist")]);
        }
        assert!(playlists_on(&json!({}), "alice").unwrap().is_empty());
        assert!(playlists_on(&json!({"public_playlists": 3}), "alice").is_err());
    }
}
