{ self, inputs, ... }:
{
  flake.nixosModules.berth-guest =
    { lib, pkgs, ... }:
    let
      packages = self.packages.${pkgs.stdenv.hostPlatform.system};
    in
    {
      imports = [ ./guest ];
      services.berth-guest = {
        package = lib.mkDefault packages.berth-agent;
        clientPackage = lib.mkDefault packages.berth;
      };
    };

  perSystem =
    {
      lib,
      pkgs,
      berthBuild,
      ...
    }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Static, so that it can be copied into a guest of any distribution.
        berth-agent = berthBuild {
          crates = [ "berth-agent" ];
          env = {
            CARGO_BUILD_TARGET = "${pkgs.stdenv.hostPlatform.linuxArch}-unknown-linux-musl";
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1";
            CARGO_PROFILE_RELEASE_LTO = "true";
            CARGO_PROFILE_RELEASE_OPT_LEVEL = "s";
            CARGO_PROFILE_RELEASE_PANIC = "abort";
            CARGO_PROFILE_RELEASE_STRIP = "true";
          };
          postInstall = ''
            agent=$out/bin/berth-agent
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
          meta.mainProgram = "berth-agent";
        };

        guest-image =
          import ./guest/image.nix
            {
              inherit (inputs) nixpkgs;
              guestModule = self.nixosModules.berth-guest;
            }
            {
              inherit (pkgs.stdenv.hostPlatform) system;
            };
      };
    };
}
