# NixOS module: installs butter, and optionally the system signer, which
# signs reviews after polkit asks for your password.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.butter;
  toml = pkgs.formats.toml { };

  reviewer = lib.types.submodule {
    options = {
      name = lib.mkOption {
        type = lib.types.str;
        description = "The reviewer's name, as butter shows it.";
      };
      key = lib.mkOption {
        type = lib.types.str;
        description = "The reviewer's public key, in OpenSSH format.";
      };
      grants = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Whether this reviewer's trust grants count on this machine.";
      };
      signer = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum [ "system-password" ]);
        default = null;
        description = ''
          Set to "system-password" for a key made by `butter review --setup`,
          which signs after polkit asks for the reviewer's password. Leave
          unset for a security key.
        '';
      };
    };
  };

  reviewers = map (entry: lib.filterAttrs (_: value: value != null) entry) cfg.reviewers;
in
{
  options.programs.butter = {
    enable = lib.mkEnableOption "butter, version control for people and AI agents";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.butter;
      description = "The butter package.";
    };

    systemSigner = lib.mkEnableOption ''
      signing reviews with your system password, for people without a
      security key. polkit asks for the password every time
    '';

    reviewers = lib.mkOption {
      type = lib.types.listOf reviewer;
      default = [ ];
      description = "The people whose butter reviews count on this machine.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    security.polkit.enable = lib.mkIf cfg.systemSigner true;
    environment.etc."butter/butter.toml".source = toml.generate "butter.toml" {
      review = {
        inherit reviewers;
      }
      // lib.optionalAttrs cfg.systemSigner {
        helper = "${cfg.package}/bin/butter-review-signer";
      };
    };
  };
}
