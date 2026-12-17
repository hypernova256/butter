# Checks for `nix flake check`. Building the package also runs the tests.
{
  pkgs,
  nixpkgs,
  self,
  butter,
}:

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

  # A NixOS system using the module, evaluated but not built.
  nixos = nixpkgs.lib.nixosSystem {
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      self.nixosModules.default
      {
        programs.butter = {
          enable = true;
          systemSigner = true;
          reviewers = [
            {
              name = "Mohammad";
              key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtkHRpKJjvL9GaoIgN86V9wP3Q6YyoD8y6R1z3wF0wK";
              signer = "system-password";
              grants = true;
            }
          ];
        };
        boot.loader.grub.enable = false;
        fileSystems."/" = {
          device = "none";
          fsType = "tmpfs";
        };
        system.stateVersion = "26.05";
      }
    ];
  };
in
{
  inherit butter;

  # The module's system config, and the polkit action pinned to the helper.
  nixos-module = pkgs.runCommand "butter-nixos-module" { } (
    ''
      config=${nixos.config.environment.etc."butter/butter.toml".source}
      cat $config
      grep -q 'helper = "${butter}/bin/butter-review-signer"' $config
      grep -q 'signer = "system-password"' $config
    ''
    + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
      grep -q '${butter}/bin/butter-review-signer' \
        ${butter}/share/polkit-1/actions/dev.butter.review-sign.policy
      grep -q '<allow_active>auth_self</allow_active>' \
        ${butter}/share/polkit-1/actions/dev.butter.review-sign.policy
    ''
    + ''
      touch $out
    ''
  );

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
