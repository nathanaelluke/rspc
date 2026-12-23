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

You need Spotify Premium and your own
[Soloist API key](https://developer.spotify.com/dashboard/soloist). Run `rspc` to
paste the key and authorize Spotify, or press Enter at the prompt to use rspc
without Spotify.

```sh
rspc login            # sign in later
rspc login --new-key  # replace the Soloist key
rspc login --repair   # renew an expired or revoked audio session
```

`--new-key` and `--repair` interrupt playback. Soloist builds expire after 90
days, so keep the player package current, and use 1.4 or newer so the key stays
off its command line.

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
