{
  description = "Opaque message relay for Straps";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      packageFor = system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "straps-relay";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./tests ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeCheckInputs = [ pkgs.kvrocks ];
          doCheck = true;
          meta.mainProgram = "straps-relay";
        };
    in
    {
      packages = forAllSystems (system: {
        default = packageFor system;
      });
      checks = forAllSystems (system: {
        straps-relay = self.packages.${system}.default;
      });
      devShells = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [ cargo rustc clippy rustfmt kvrocks ];
          };
        });
    };
}
