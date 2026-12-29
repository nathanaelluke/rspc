#!/usr/bin/env bash
# Steps of the release workflow:
#   release.sh version
#   release.sh archive TARGET OUTPUT
#   release.sh cask ARTIFACTS OUTPUT [DOWNLOADS]
set -euo pipefail
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)"
case "${1:-}" in
  version) printf '%s\n' "$version" ;;
  archive)
    # cargo-about writes it, see the release workflow.
    test -s "$root/target/release/LICENSE-THIRD-PARTY"
    stage="$(mktemp -d)"
    trap 'rm -rf -- "$stage"' EXIT
    "$root/scripts/install.sh" --prefix "$stage/rspc-$version"
    mkdir -p "$3"
    tar -czf "$3/rspc-$version-$2.tar.gz" -C "$stage" "rspc-$version"
    ;;
  cask)
    downloads="${4:-https://github.com/nathanaelluke/rspc/releases/download/v$version}"
    name=rspc other=rspc@beta
    # Homebrew installs a beta only when asked for it by name.
    case "$version" in *-*) name=rspc@beta other=rspc ;; esac
    cask="$(<"$root/packaging/homebrew/rspc.rb")"
    cask="${cask//@NAME@/$name}"
    cask="${cask//@OTHER@/$other}"
    cask="${cask//@VERSION@/$version}"
    cask="${cask//@DOWNLOADS@/$downloads}"
    for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do
      hash="$(shasum -a 256 "$2/rspc-$version-$target.tar.gz")"
      cask="${cask//@$target@/${hash%% *}}"
    done
    mkdir -p "$3"
    printf '%s\n' "$cask" > "$3/$name.rb"
    ;;
  *) printf 'Usage: %s version|archive|cask\n' "$0" >&2; exit 1 ;;
esac
