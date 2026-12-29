# What must be true of the packages that people install. They take much longer to build than those
# for tests, so this is not in `checks`. Run `just dist-check` before a release.
{
  perSystem =
    {
      pkgs,
      config,
      ...
    }:
    {
      # The programs contain no address of the public infrastructure of iroh's authors, so no
      # mistake in the configuration can reach it.
      legacyPackages.distChecks = {
        no-foreign-hosts = import ./dist/no-foreign-hosts.nix {
          inherit pkgs;
          client = config.packages.roost;
          node = config.packages.roost-node;
        };
      };
    };
}
