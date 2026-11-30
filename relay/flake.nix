{
  description = "Opaque message relay for Straps";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      packageFor = system: import ./package.nix { pkgs = nixpkgs.legacyPackages.${system}; };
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
