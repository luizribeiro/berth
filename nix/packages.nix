{
  perSystem =
    {
      lib,
      pkgs,
      config,
      berthBuild,
      ...
    }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Everything a node runs.
        berth-node = berthBuild {
          crates = [
            "berthd"
            "berth-vmctl"
            "berth-launch"
            "berth-vmm-proxy"
            "berth-privd"
            "berth-relay"
          ];
          pname = "berth-node";
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            for program in $out/bin/*; do
              wrapProgram "$program" --set-default BERTH_BUNDLE ${config.packages.berth-bundle}
            done
          '';
          meta.mainProgram = "berthd";
        };
      };
    };
}
