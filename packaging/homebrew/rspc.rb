cask "@NAME@" do
  version "@VERSION@"

  on_macos do
    sha256 "@aarch64-apple-darwin@"

    url "https://github.com/nathanaelluke/rspc/releases/download/v@VERSION@/rspc-#{version}-aarch64-apple-darwin.tar.gz"

    depends_on arch: :arm64
    depends_on formula: "openssl@3"
    depends_on macos: :ventura
  end
  on_linux do
    on_arm do
      sha256 "@aarch64-unknown-linux-gnu@"
      url "https://github.com/nathanaelluke/rspc/releases/download/v@VERSION@/rspc-#{version}-aarch64-unknown-linux-gnu.tar.gz"
    end
    on_intel do
      sha256 "@x86_64-unknown-linux-gnu@"
      url "https://github.com/nathanaelluke/rspc/releases/download/v@VERSION@/rspc-#{version}-x86_64-unknown-linux-gnu.tar.gz"
    end
  end

  name "rspc"
  desc "Terminal music player for Spotify, local files and streams"
  homepage "https://github.com/nathanaelluke/rspc"

  conflicts_with cask: "rspc"
  depends_on cask: "spotify-soloist"

  binary "rspc-#{version}/bin/rspc"
  binary "rspc-#{version}/bin/rspc-ui"

  caveats <<~EOS
    Run `rspc` to sign in. Spotify requires your own Soloist API key.
    See https://github.com/nathanaelluke/rspc/blob/main/README.md#spotify-setup
    Refresh expiring builds with: brew upgrade --cask --greedy spotify-soloist
    Stop rspc before replacing its running player.
  EOS
end
