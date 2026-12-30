# rusty spotify player client

I like rmpc's interface, but most of my music is on Spotify. rspc keeps that
interface and adds Spotify alongside local files and streams, all in one queue.
Full documentation lives at
[nathanaelluke.github.io/rspc](https://nathanaelluke.github.io/rspc/).

![rspc showing the queue](docs/src/content/docs/assets/queue.png)

## install

Linux (x86-64/AArch64) and Apple Silicon macOS 13+.

| package manager | command                                          |
| --------------- | ------------------------------------------------ |
| Homebrew        | `brew install --cask nathanaelluke/tap/rspc`     |
| Nix             | `nix profile add github:nathanaelluke/rspc#rspc` |

[Prebuilt binaries](https://github.com/nathanaelluke/rspc/releases) are also
available. On Linux, ALSA (`libasound2` / `alsa-lib`) is required at runtime; on
macOS, OpenSSL 3 (`openssl@3`) is required.

## spotify setup

You need Spotify Premium. Run `rspc` to sign in through your browser, or run
`rspc login` later if you skip it.

```sh
rspc login           # sign in to Spotify in your browser
rspc login --logout  # remove the saved Spotify login
```

## usage

```sh
rspc                          # open the interface
rspc --demo                   # try offline without an account
rspc -- add /path/to/song.flac
rspc -- add https://example.org/stream
rspc --local                  # use your existing MPD queue directly
rspc doctor                   # inspect player state and errors
rspc stop                     # stop the daemon and playback
```

The GX tab finds new songs that are similar to the ones you play.

Spotify tracks, local files, and HTTP/HTTPS streams share one queue. Crossfade
works between tracks that use rspc's mixer, including Spotify via `Librespot`.
Soloist uses its own output, so transitions to or from Soloist wait for the
current track to finish.

Optionally connect MPD `0.24` or newer under `mpd` in `config.ron` (or with
`RSPC_MPD_ADDRESS` and `RSPC_MPD_PASSWORD`) to browse local music and `Local Playlists/`.
For a local MPD server, rspc can discover `music_directory` from `mpd.conf`
even over loopback TCP. Set `mpd.music_directory` in `config.ron` to override
it or point to a locally mounted remote library. Browsing and playback leave
MPD's queue and audio outputs alone.

## configuration

Config lives in `~/.config/rspc/config.ron`, with themes in `themes/`. Themes,
layouts and keybindings use rmpc 0.11's RON format. See the
[shipped defaults](config/) and
[rmpc documentation](https://rmpc.mierak.dev/configuration/). Use `--config` for
an existing config. Spotify and playback options live under `spotify`.

Caches live in `~/.cache/rspc`, and state, queue and logs live in
`~/.local/state/rspc` (XDG overrides supported). Stale caches and old logs are
removed automatically. Keep saved credentials private, and check logs for paths
and library metadata before sharing.

## development

From a checkout, use `nix develop` for build dependencies, `make build install`
to build and install, and `make check` for tests, formatting and Clippy. Live
Spotify tests require `--ignored` and a saved login.

Release and maintenance tools live in `crates/xtask`
(`cargo run --locked -p xtask -- --help`). Version tags create draft releases.

The frontend derives from [rmpc](https://github.com/mierak/rmpc). Spotify
protocol and playback libraries come from
[librespot](https://github.com/librespot-org/librespot). See [NOTICE](NOTICE)
and the license files for attribution. rspc is not affiliated with Spotify or
its upstream projects.
