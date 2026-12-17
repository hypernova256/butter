{
  description = "butter, version control for people and AI agents working together";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          let
            pkgs = nixpkgs.legacyPackages.${system};
          in
          f {
            inherit pkgs system;
            inherit (pkgs) lib;
            toolchain = import ./nix/toolchain.nix {
              inherit (pkgs) lib;
              inherit pkgs;
            };
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        rec {
          butter = pkgs.callPackage ./nix/package.nix { };
          default = butter;
        }
      );

      apps = forAllSystems (
        {
          pkgs,
          lib,
          system,
          toolchain,
        }:
        import ./nix/apps.nix { inherit lib pkgs toolchain; }
        // {
          default = {
            type = "app";
            program = lib.getExe self.packages.${system}.butter;
            meta.description = "Run butter";
          };
        }
      );

      checks = forAllSystems (
        { pkgs, system, ... }:
        import ./nix/checks.nix {
          inherit pkgs nixpkgs self;
          butter = self.packages.${system}.butter;
        }
      );

      devShells = forAllSystems (
        { pkgs, toolchain, ... }:
        {
          default = pkgs.mkShell {
            packages = toolchain.packages ++ [ pkgs.rust-analyzer ];
            env = toolchain.env // {
              RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            };
          };
        }
      );

      nixosModules.default = import ./nix/module.nix { inherit self; };

      formatter = forAllSystems ({ pkgs, ... }: pkgs.nixfmt-tree);
    };
}
