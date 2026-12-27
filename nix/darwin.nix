{ self, ... }:
{
  flake.darwinModules = rec {
    roost = import ./darwin/module.nix {
      inherit (self.packages.aarch64-darwin) roost-node-dist roost-dist;
    };
    berth = roost;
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
        pname = "roost-node";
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
          ln -s berthd "$out/bin/roostd"
          for helper in vmm-proxy archive; do
            ln -s "berth-$helper" "$out/bin/roost-$helper"
          done
          ln -s ${helper}/bin/berth-vz "$out/bin/berth-vz"
          ln -s berth-vz "$out/bin/roost-vz"
          mkdir -p "$out/libexec/berth"
          cat > "$out/libexec/berth/bundle.toml" <<EOF
          vz = "${helper}/bin/berth-vz"
          vmm-proxy = "$out/bin/berth-vmm-proxy"
          EOF
        '';
        meta.mainProgram = "roostd";
      };
    in
    {
      packages = onMac {
        roost-node = node;
        berth-node = node;
        roost-vz = helper;
        berth-vz = helper;
      };
      checks = onMac {
        berth-darwin-module = import ./darwin/check.nix { inherit lib pkgs; };
      };
    };
}
