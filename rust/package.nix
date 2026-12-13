{ pkgs, interop ? false }:
pkgs.rustPlatform.buildRustPackage ({
  pname = if interop then "straps-message-interop" else "straps-message-client";
  version = "0.1.0";
  src = pkgs.lib.fileset.toSource {
    root = ./.;
    fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./tests ./examples ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = [ pkgs.openssl ];
  doCheck = !interop;
  meta.mainProgram = if interop then "interop" else "straps-message-client";
} // pkgs.lib.optionalAttrs interop {
  cargoBuildFlags = [ "--examples" ];
  postInstall = ''
    rm -rf $out/bin
    install -Dm755 target/*/release/examples/interop $out/bin/interop
  '';
})
