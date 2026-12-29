# Other names of some packages, only for flakes and scripts outside this repository that use them.
{
  perSystem =
    {
      lib,
      pkgs,
      config,
      ...
    }:
    {
      packages = lib.mapAttrs (_: name: config.packages.${name}) (
        {
          roost-dist = "roost";
          roost-node-dist = "roost-node";
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          guest-image = "roost-guest-image";
          guest-agent-packages = "roost-guest-agent-packages";
          guest-agent-setup = "roost-guest-agent-setup";
          guest-agent-release = "roost-guest-agent-release";
        }
      );
    };
}
