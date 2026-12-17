{
  lib,
  rustPlatform,
  pkg-config,
  zstd,
}:

let
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
in
rustPlatform.buildRustPackage {
  pname = "butter";
  inherit (cargoToml.workspace.package) version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/crates")
    ];
  };

  cargoLock.lockFile = root + "/Cargo.lock";

  # zstd-sys links the system zstd through pkg-config in Nix builds.
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ zstd ];

  meta = {
    description = "Version control for people and AI agents working together";
    homepage = cargoToml.workspace.package.repository;
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "butter";
  };
}
