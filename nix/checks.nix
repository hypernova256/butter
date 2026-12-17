# Checks for `nix flake check`. Building the package also runs the tests.
{ pkgs, butter }:

let
  inherit (pkgs) lib;
  root = ../.;

  formattedSource = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/crates")
      (root + "/flake.nix")
      (root + "/nix")
    ];
  };
in
{
  inherit butter;

  clippy = butter.overrideAttrs (old: {
    pname = "butter-clippy";
    nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
    buildPhase = ''
      runHook preBuild
      cargo clippy --offline --workspace --all-targets -- --deny warnings
      runHook postBuild
    '';
    doCheck = false;
    installPhase = "touch $out";
  });

  fmt =
    pkgs.runCommand "butter-fmt"
      {
        nativeBuildInputs = [
          pkgs.cargo
          pkgs.rustfmt
          pkgs.nixfmt
          pkgs.findutils
        ];
      }
      ''
        export HOME=$TMPDIR
        cd ${formattedSource}
        cargo fmt --all --check
        find . -name '*.nix' -type f -print0 | xargs -0 nixfmt --check
        touch $out
      '';
}
