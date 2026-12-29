cask "@NAME@" do
  version "@VERSION@"

  on_macos do
    sha256 "@aarch64-apple-darwin@"

    url "@DOWNLOADS@/rspc-#{version}-aarch64-apple-darwin.tar.gz"

    depends_on arch: :arm64
    depends_on formula: "openssl@3"
    depends_on macos: :ventura
  end
  on_linux do
    on_arm do
      sha256 "@aarch64-unknown-linux-gnu@"
      url "@DOWNLOADS@/rspc-#{version}-aarch64-unknown-linux-gnu.tar.gz"
    end
    on_intel do
      sha256 "@x86_64-unknown-linux-gnu@"
      url "@DOWNLOADS@/rspc-#{version}-x86_64-unknown-linux-gnu.tar.gz"
    end
  end

  name "rspc"
  desc "Terminal music player for Spotify, local files and streams"
  homepage "https://github.com/nathanaelluke/rspc"

  conflicts_with cask: "@OTHER@"

  binary "rspc-#{version}/bin/rspc"

  caveats <<~EOS
    Run `rspc` to sign in to Spotify in your browser, or `rspc --demo` to try it offline.
    Spotify songs also need Soloist: brew install --cask spotify-soloist
    See https://nathanaelluke.github.io/rspc/spotify-setup/
  EOS
end
