#!/usr/bin/env bash
# Install a completed build without tying the installation to this checkout.
set -euo pipefail
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
prefix="${PREFIX:-$HOME/.local}"
build_dir="$root/target/release"
while (($#)); do
  case "$1" in
    --prefix) prefix="${2:?--prefix needs a directory}"; shift 2 ;;
    --build-dir) build_dir="${2:?--build-dir needs a directory}"; shift 2 ;;
    --help)
      printf 'Usage: %s [--prefix DIRECTORY] [--build-dir DIRECTORY]\nSupports PREFIX and DESTDIR. Installs rspc; Soloist is a separate dependency.\n' "$0"
      exit 0 ;;
    *) printf 'Unknown argument: %s\n' "$1" >&2; exit 1 ;;
  esac
done
case "$prefix" in
  /*) ;;
  *) printf 'The installation prefix must be absolute.\n' >&2; exit 1 ;;
esac
[[ -x "$build_dir/rspc" ]] || {
  printf 'Missing %s. Build the executable with cargo build --release --locked -p rspc.\n' "$build_dir/rspc" >&2
  exit 1
}
dest="${DESTDIR:-}$prefix"
install -d "$dest/bin" "$dest/share/doc/rspc" \
  "$dest/share/licenses/rspc" "$dest/share/rspc"
temp=""
trap '[[ -z "$temp" ]] || rm -f -- "$temp"' EXIT
# Rename over existing development symlinks instead of writing through them.
temp="$(mktemp "$dest/bin/.rspc-install.XXXXXX")"
install -m755 "$build_dir/rspc" "$temp"
mv -f -- "$temp" "$dest/bin/rspc"
temp=""
for doc in README.md NOTICE; do
  install -m644 "$root/$doc" "$dest/share/doc/rspc/$doc"
done
install -d "$dest/share/doc/rspc/assets"
install -m644 "$root/assets/screenshot.png" "$dest/share/doc/rspc/assets/screenshot.png"
for license in LICENSE-MIT LICENSE-BSD-3-Clause LICENSE-librespot; do
  install -m644 "$root/$license" "$dest/share/licenses/rspc/$license"
done
# Release builds come with the licenses of their dependencies.
if [[ -s "$build_dir/LICENSE-THIRD-PARTY" ]]; then
  install -m644 "$build_dir/LICENSE-THIRD-PARTY" "$dest/share/licenses/rspc/LICENSE-THIRD-PARTY"
fi
install -d "$dest/share/rspc/config/themes"
install -m644 "$root/config/config.ron" "$dest/share/rspc/config/config.ron"
install -m644 "$root/config/themes/default.ron" "$dest/share/rspc/config/themes/default.ron"
printf 'Installed rspc in %s/bin\n' "$dest"
