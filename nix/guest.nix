{ self, ... }:
{
  flake.nixosModules = rec {
    roost-guest =
      { lib, pkgs, ... }:
      let
        packages = self.packages.${pkgs.stdenv.hostPlatform.system};
      in
      {
        key = "berth#nixosModules.berth-guest";
        imports = [ ./guest ];
        services.roost-guest = {
          package = lib.mkDefault packages.roost-agent;
          clientPackage = lib.mkDefault packages.roost;
        };
      };
    berth-guest = roost-guest;
  };

  perSystem =
    {
      lib,
      pkgs,
      berthBuild,
      ...
    }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux rec {
        # Static, so that it can be copied into a guest of any distribution.
        roost-agent = berthBuild {
          crates = [ "berth-agent" ];
          env = {
            CARGO_BUILD_TARGET = pkgs.pkgsStatic.stdenv.hostPlatform.rust.rustcTarget;
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1";
            CARGO_PROFILE_RELEASE_LTO = "true";
            CARGO_PROFILE_RELEASE_OPT_LEVEL = "s";
            CARGO_PROFILE_RELEASE_PANIC = "abort";
            CARGO_PROFILE_RELEASE_STRIP = "true";
          };
          postInstall = ''
            agent=$out/bin/berth-agent
            ln -s berth-agent "$out/bin/roost-agent"
            size=$(stat --format %s "$agent")
            if ((size > 4 * 1024 * 1024)); then
              echo "the agent has grown to $size bytes" >&2
              exit 1
            fi
            if readelf --program-headers "$agent" | grep --quiet INTERP; then
              echo "the agent needs a dynamic loader" >&2
              exit 1
            fi
          '';
          meta.mainProgram = "roost-agent";
        };

        berth-agent = roost-agent;
        roost-guest-image = self.lib.mkGuestImage { inherit (pkgs.stdenv.hostPlatform) system; };
        guest-image = roost-guest-image;
      };
    };
}
