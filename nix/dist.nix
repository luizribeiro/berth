# The packages for people to install, and what must be true of them. They take much longer to build
# than those for tests, so they are not in `checks`. Run `just dist-check` before a release.
{
  perSystem =
    {
      lib,
      pkgs,
      config,
      ...
    }:
    let
      dist = package: package.override { profile = "dist"; };
      inherit (pkgs.stdenv.hostPlatform) isLinux;
    in
    {
      packages = {
        berth-dist = dist config.packages.berth;
      }
      // lib.optionalAttrs isLinux { berth-node-dist = dist config.packages.berth-node; };

      # The programs contain no address of the public infrastructure of iroh's authors, so no
      # mistake in the configuration can reach it.
      legacyPackages.distChecks = lib.optionalAttrs isLinux {
        no-foreign-hosts = import ./dist/no-foreign-hosts.nix {
          inherit pkgs;
          programs = [
            config.packages.berth-dist
            config.packages.berth-node-dist
          ];
        };
      };
    };
}
