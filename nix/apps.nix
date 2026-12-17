# Development commands for `nix run .#NAME`. Each one finds the checkout from
# the current directory, so it works from any subdirectory.
{
  lib,
  pkgs,
  toolchain,
}:

let
  exportEnv = lib.concatStrings (
    lib.mapAttrsToList (name: value: "export ${name}=${lib.escapeShellArg value}\n") toolchain.env
  );

  findRoot = ''
    root=$PWD
    until [ -f "$root/Cargo.toml" ] && [ -f "$root/flake.nix" ]; do
      if [ "$root" = / ]; then
        echo "error: run this from inside the butter checkout" >&2
        exit 1
      fi
      root=$(dirname "$root")
    done
  '';

  # Lists the Nix files to format, skipping build output and VCS metadata.
  nixFiles = lib.concatStringsSep " " [
    "find . \\( -name target -o -name .direnv -o -name .jj -o -name .git -o -name .butter \\)"
    "-prune -o -name '*.nix' -type f -print0"
  ];

  script =
    name: text:
    pkgs.writeShellApplication {
      name = "butter-${name}";
      runtimeInputs = toolchain.packages ++ [ pkgs.findutils ];
      text = exportEnv + findRoot + text;
    };

  scripts = rec {
    # Builds the CLI, then runs it in the caller's directory, so commands act
    # on the repository you're in rather than on the butter checkout.
    dev = script "dev" ''
      cargo build --quiet --package butter-cli --manifest-path "$root/Cargo.toml"
      exec "''${CARGO_TARGET_DIR:-$root/target}/debug/butter" "$@"
    '';

    build = script "build" ''
      cd "$root"
      exec cargo build --release --workspace "$@"
    '';

    test = script "test" ''
      cd "$root"
      exec cargo test --workspace "$@"
    '';

    lint = script "lint" ''
      cd "$root"
      exec cargo clippy --workspace --all-targets "$@" -- --deny warnings
    '';

    fmt = script "fmt" ''
      cd "$root"
      cargo fmt --all
      ${nixFiles} | xargs -0 nixfmt
    '';

    fmt-check = script "fmt-check" ''
      cd "$root"
      cargo fmt --all --check
      ${nixFiles} | xargs -0 nixfmt --check
    '';

    check = script "check" ''
      ${lib.getExe fmt-check}
      ${lib.getExe lint}
      ${lib.getExe test}
    '';
  };
in
lib.mapAttrs (_: drv: {
  type = "app";
  program = lib.getExe drv;
  meta.description = "butter ${drv.name}";
}) scripts
