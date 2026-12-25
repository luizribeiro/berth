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
          nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
          # For `berthd user up`. Units name the bundle themselves, so nothing that runs as root is
          # wrapped.
          postInstall = ''
            wrapProgram $out/bin/berthd --set-default BERTH_BUNDLE ${config.packages.berth-bundle}
          '';
          meta.mainProgram = "berthd";
        };
      };
    };
}
