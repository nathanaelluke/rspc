{ lib, stdenv, rustPlatform, pkg-config, openssl, alsa-lib, mpd, git }:
rustPlatform.buildRustPackage {
  pname = "rspc";
  version = (builtins.fromTOML (builtins.readFile ../../Cargo.toml)).workspace.package.version;
  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../Cargo.toml ../../Cargo.lock ../../build.rs ../../src ../../protocol ../../crates
      ../../config ../../assets ../../scripts/install.sh ../../README.md ../../NOTICE ../../LICENSE-MIT
      ../../LICENSE-BSD-3-Clause ../../LICENSE-librespot
      ../../packaging/aur ../../packaging/rspc.service
      ../../packaging/homebrew
      ../../flake.nix ../../packaging/nix/package.nix
      ../../.github/workflows/ci.yml ../../.github/workflows/release.yml
    ];
  };
  cargoLock.lockFile = ../../Cargo.lock;
  nativeBuildInputs = [pkg-config];
  buildInputs = [openssl] ++ lib.optionals stdenv.isLinux [alsa-lib];
  nativeCheckInputs = [mpd git];
  cargoBuildFlags = ["-p" "rspc"];
  cargoTestFlags = ["--workspace"];
  preCheck = ''
    export RUST_TEST_THREADS=1
    export RSPC_AUDIO_BACKEND=null
    export RSPC_TEST_BINARY="$PWD/target/${stdenv.hostPlatform.rust.rustcTarget}/release/rspc"
  '';
  installPhase = ''
    runHook preInstall
    bash ./scripts/install.sh --prefix "$out" --build-dir "target/${stdenv.hostPlatform.rust.rustcTarget}/release"
    runHook postInstall
  '';
  meta = {
    description = "Terminal music player for Spotify, local files and streams";
    homepage = "https://github.com/nathanaelluke/rspc";
    license = with lib.licenses; [mit bsd3];
    mainProgram = "rspc";
    platforms = lib.platforms.unix;
  };
}
