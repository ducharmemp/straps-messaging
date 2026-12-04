{ pkgs }:
pkgs.rustPlatform.buildRustPackage {
  pname = "straps-relay";
  version = "0.1.0";
  src = pkgs.lib.fileset.toSource {
    root = ./.;
    fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./tests ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = [ pkgs.openssl ];
  nativeCheckInputs = [ pkgs.kvrocks ];
  doCheck = true;
  meta.mainProgram = "straps-relay";
}
