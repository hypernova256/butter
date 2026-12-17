# Tools and environment shared by the development shell and the apps. Both use
# the same Rust flags, so switching between them doesn't rebuild everything.
{ lib, pkgs }:

let
  inherit (pkgs.stdenv.hostPlatform) isLinux;
  moldFlags = "-C link-arg=-fuse-ld=mold";
in
{
  packages = [
    pkgs.cargo
    pkgs.rustc
    pkgs.clippy
    pkgs.rustfmt
    pkgs.nixfmt
    pkgs.stdenv.cc
  ]
  ++ lib.optional isLinux pkgs.mold;

  env = lib.optionalAttrs isLinux {
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = moldFlags;
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = moldFlags;
  };
}
