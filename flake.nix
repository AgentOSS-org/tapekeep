{
  description = "Tapekeep: automatic AI coding harness trace collector and shared archive";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "tapekeep";
          version = "1.0.1";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [
            "-p" "tapekeep-cli" "--bin" "tapekeep"
            "-p" "tapekeep-server" "--bin" "tapekeepd"
          ];
          doCheck = false;
          meta = with pkgs.lib; {
            description = "Automatic AI coding harness trace collector and shared archive";
            homepage = "https://tapekeep.dev";
            license = licenses.asl20;
            mainProgram = "tapekeep";
          };
        };
      });
    };
}
