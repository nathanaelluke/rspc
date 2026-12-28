{
  description = "rspc terminal music player";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = {self, nixpkgs, ...}: let
    systems = ["x86_64-linux" "aarch64-linux" "aarch64-darwin"];
    forAllSystems = nixpkgs.lib.genAttrs systems;
    packagesFor = system: import nixpkgs {inherit system;};
  in {
    packages = forAllSystems (system: let
      pkgs = packagesFor system;
      rspc = pkgs.callPackage ./packaging/nix/package.nix {};
      mpd = pkgs.mpd;
    in {inherit rspc mpd; default = rspc;});
    apps = forAllSystems (system: {
      default = {
        type = "app";
        program = "${self.packages.${system}.rspc}/bin/rspc";
      };
    });
    devShells = forAllSystems (system: let pkgs = packagesFor system; in {
      default = pkgs.mkShell {
        packages = with pkgs; [cargo rustc clippy rustfmt pkg-config mpd git cargo-about];
        buildInputs = [pkgs.openssl] ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.alsa-lib];
      };
    });
    formatter = forAllSystems (system: (packagesFor system).alejandra);
  };
}
