{ self, ... }:
{
  flake.darwinModules.berth = import ./darwin/module.nix {
    inherit (self.packages.aarch64-darwin) berth-node-dist berth-dist;
  };

  perSystem =
    {
      lib,
      pkgs,
      berthBuild,
      ...
    }:
    let
      onMac = lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-darwin");
      helper = pkgs.callPackage ./darwin/vz.nix { };
      node = berthBuild {
        pname = "berth-node";
        crates = [
          "berthd"
          "berth-vmm-proxy"
          "berth-archive"
        ];
        # The workspace also has Linux-only launchers.
        cargoArtifacts = null;
        postFixup = ''
          for program in berthd berth-vmm-proxy berth-archive; do
            test -x "$out/bin/$program"
          done
          ln -s ${helper}/bin/berth-vz "$out/bin/berth-vz"
          mkdir -p "$out/libexec/berth"
          cat > "$out/libexec/berth/bundle.toml" <<EOF
          vz = "${helper}/bin/berth-vz"
          vmm-proxy = "$out/bin/berth-vmm-proxy"
          EOF
        '';
        meta.mainProgram = "berthd";
      };
    in
    {
      packages = onMac {
        berth-node = node;
        berth-vz = helper;
      };
      checks = onMac {
        berth-darwin-module = import ./darwin/check.nix { inherit lib pkgs; };
      };
    };
}
