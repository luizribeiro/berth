# The packages for people to install, and what must be true of them. They take much longer to build
# than those for tests, so they are not in `checks`. Run `just dist-check` before a release.
{
  perSystem =
    {
      pkgs,
      config,
      ...
    }:
    let
      dist = package: package.override { profile = "dist"; };
    in
    {
      packages = rec {
        roost-dist = dist config.packages.roost;
        roost-node-dist = dist config.packages.roost-node;
        berth-dist = roost-dist;
        berth-node-dist = roost-node-dist;
      };

      # The programs contain no address of the public infrastructure of iroh's authors, so no
      # mistake in the configuration can reach it.
      legacyPackages.distChecks = {
        no-foreign-hosts = import ./dist/no-foreign-hosts.nix {
          inherit pkgs;
          client = config.packages.roost-dist;
          node = config.packages.roost-node-dist;
        };
      };
    };
}
