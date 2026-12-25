# Files in nix/tests/ and nix/checks/ need no registration. Each is a function of `pkgs` and
# `berth`, this flake's own outputs for the system.
{ self, ... }:
{
  perSystem =
    { lib, pkgs, ... }:
    let
      berth = {
        packages = self.packages.${pkgs.stdenv.hostPlatform.system};
        inherit (self) lib nixosModules;
      };
      discover =
        dir: build:
        lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux && builtins.pathExists dir) (
          lib.mapAttrs' (
            file: _: lib.nameValuePair (lib.removeSuffix ".nix" file) (build (import (dir + "/${file}")))
          ) (lib.filterAttrs (file: _: lib.hasSuffix ".nix" file) (builtins.readDir dir))
        );
    in
    {
      # Not in `checks`: they need KVM and take minutes. Run one with `just vm <name>`.
      legacyPackages.vmTests = discover ./tests (
        test:
        pkgs.testers.runNixOSTest (test {
          inherit pkgs berth;
        })
      );
      checks = discover ./checks (check: check { inherit pkgs berth; });
    };
}
