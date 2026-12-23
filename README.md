# rusty spotify player client

I like rmpc's interface, but most of my music is on Spotify. rspc keeps that
interface and adds Spotify alongside local files and streams from MPD, all in
one queue.

![rspc showing the queue](assets/screenshot.png)

## install

Linux (x86-64/AArch64) and Apple Silicon macOS 13+.

| package manager | command                                               |
| --------------- | ----------------------------------------------------- |
| Homebrew        | `brew install --cask nathanaelluke/tap/rspc`             |
| Nix             | `nix profile add github:nathanaelluke/rspc#rspc`        |

Both include Spotify's Soloist player. [Prebuilt binaries](https://github.com/nathanaelluke/rspc/releases)
are also available. Manual installs require OpenSSL 3 and
[Soloist](https://developer.spotify.com/documentation/soloist/reference/downloads-and-updates)
separately.

## spotify setup

You need Spotify Premium. Run `rspc` and it walks you through signing in once:

1. Paste your own
   [Soloist API key](https://developer.spotify.com/dashboard/soloist). Spotify
   requires every listener to create one, so rspc cannot include it.
2. Approve rspc on the Spotify page that opens. This covers both the library and
   playback.

The key and login are stored only on your computer, in `~/.config/rspc`,
`~/.cache/rspc` and `~/.local/state/rspc`, and are sent only to Spotify. Press
Enter at the key prompt to use rspc without Spotify.

| command                | use                                          |
| ---------------------- | -------------------------------------------- |
| `rspc login`           | sign in later or finish an interrupted setup |
| `rspc login --new-key` | replace the Soloist key                      |
| `rspc login --repair`  | renew an expired or revoked audio session    |

The last two interrupt playback. Soloist builds expire after 90 days, so keep
the player package current. Use Soloist 1.4 or newer: older versions only accept
the key on their command line, where other users of the computer can read it.

### unofficial access

Playback uses Soloist, Spotify's own player. Your library, playlists and search
do not use Spotify's public Web API: rspc reads them through the private
interfaces of Spotify's apps, using librespot and the client ID of a Spotify app.
Spotify does not document or support this. It can stop working at any time, it
may conflict with [Spotify's terms](https://www.spotify.com/legal/end-user-agreement/),
and Spotify could restrict an account that uses it. Decide whether you accept
that before signing in.

## usage

```sh
rspc                          # open the interface
rspc -- add /path/to/song.flac
rspc -- add https://example.org/stream
rspc --local                  # use your existing MPD queue directly
rspc doctor                   # inspect player state and errors
rspc stop                     # stop the daemon and playback
```

Local files and streams need MPD 0.24 or newer. rspc uses a separate partition
and reads MPD settings from `~/.config/rmpc/config.ron` or `--config`. Override
them with `RSPC_MPD_ADDRESS`, `RSPC_MPD_PASSWORD` and `RSPC_MPD_OUTPUT`. MPD is
optional for Spotify-only use. Switching between players has a short gap.

## gx

GX plays without end: songs you know and songs you have never heard, in batches
of five that sound alike. Open the GX tab and press Enter on Start. Your own
queue is set aside and comes back when you stop. Songs that you queue meanwhile
play first, and skipping two songs of a batch moves on to something else.

The galaxy shows every song it knows as a star, brighter if you have heard it.
Songs that sound alike are close to each other. A song has a place by genre and
mood, but also by release, plays, listeners and when you listened to it; change
View to turn the galaxy and see it from there.

Boxes narrow the choice. Empty ones leave it open.

| box              | examples                                        |
| ---------------- | ----------------------------------------------- |
| Genre or mood    | `shoegaze`, `jazz, calm`                        |
| Artists          | `Big Thief, Caamp` also finds artists like them |
| Avoid            | `christmas`, `rap`                              |
| Heard before     | `70%`, `all`, `none`                            |
| Known artists    | `20%`: new songs mostly by artists new to you   |
| Batch size       | `1` to `20`                                     |
| Listened         | `summer 2022`, `last 3 months`                  |
| Released         | `90s`, `2015-2020`, `before 2000`               |
| Song plays       | `niche`, `hits`, `under 1m`                     |
| Artist listeners | `niche`, `10k-200k`                             |

The coming songs are in the Queue tab. With an older config, add the GX tab
yourself, for example after Queue:

```ron
(name: "GX", pane: Pane(GX)),
```

Songs are chosen on your computer. GX asks Spotify about your library, similar
artists and new songs, as described under [unofficial access](#unofficial-access).
To know what you have heard, rspc writes down what it plays in
`~/.local/state/rspc/plays.jsonl`, which never leaves your computer. Delete the
file to start over. For everything you played before, request your data on
Spotify's [privacy page](https://www.spotify.com/account/privacy/) and import
the download:

```sh
rspc history my_spotify_data.zip
```

## configuration

Config lives in `~/.config/rspc/config.ron`, with themes in `themes/`. Themes,
layouts and keybindings use rmpc 0.11's RON format. See the
[shipped defaults](config/) and
[rmpc documentation](https://rmpc.mierak.dev/configuration/). Use `--config` for
an existing config. Spotify options live under `spotify`.

Caches live in `~/.cache/rspc`. The queue, volume, repeat and shuffle settings,
pairing and logs are in `~/.local/state/rspc`. Library pages unused for 30 days
and old logs are removed automatically. XDG overrides are supported. Keep keys
and pairing state private, and inspect logs for paths and library metadata
before sharing.

## development

From a checkout, use `nix develop` for build dependencies, `make build install`
to build and install, and `make check` for tests, formatting and Clippy. Live
Spotify tests require `--ignored` and a saved login.

Release tools live in `crates/xtask`: `check-release --history` scans for
private data, `licenses` refreshes the third-party notices after dependency
changes, and `update-soloist --write` refreshes Nix's player checksums. Run them
with `cargo run --locked -p xtask -- <command>`. Version tags create draft
releases. A weekly run repeats all checks and tests the newest MPD and Soloist.

The frontend derives from [rmpc](https://github.com/mierak/rmpc). Protocol
libraries come from [librespot](https://github.com/librespot-org/librespot). See
[NOTICE](NOTICE) and the license files for attribution. rspc is not affiliated
with Spotify or its upstream projects.
