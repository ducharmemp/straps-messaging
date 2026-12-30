{
  description = "Straps Relay with its NixOS module, and the straps-message-client helper";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107";

  outputs = { self, nixpkgs }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ];
    in
    {
      packages = forAllSystems (system: {
        default = import ./relay/package.nix { pkgs = nixpkgs.legacyPackages.${system}; };
        straps-message-client = import ./rust/package.nix { pkgs = nixpkgs.legacyPackages.${system}; };
      });
      nixosModules.default = import ./nix/relay-module.nix {
        relayPackages = self.packages;
        relayNixpkgs = nixpkgs;
      };
      checks = forAllSystems (system: {
        straps-relay = self.packages.${system}.default;
        relay-admin-browser = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/relay-browser-test.nix {
          relayModule = self.nixosModules.default;
        });
        relay-nixos = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/relay-test.nix {
          relayModule = self.nixosModules.default;
        });
        relay-pairing = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/relay-pairing-test.nix {
          relayModule = self.nixosModules.default;
          clientPackage = self.packages.${system}.straps-message-client;
          interopPackage = import ./rust/package.nix { pkgs = nixpkgs.legacyPackages.${system}; interop = true; };
        });
      });
    };
}
