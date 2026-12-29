{ self, ... }:
{
  flake.darwinModules = {
    roost = import ./darwin/module.nix {
      inherit (self.packages.aarch64-darwin) roost-node roost;
    };
  };

  perSystem =
    {
      lib,
      pkgs,
      roostBuild,
      ...
    }:
    let
      onMac = lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-darwin");
      helper = pkgs.callPackage ./darwin/vz.nix { };
      node = roostBuild {
        pname = "roost-node";
        profile = "dist";
        crates = [
          "roostd"
          "roost-vmm-proxy"
          "roost-archive"
        ];
        # The workspace also has Linux-only launchers.
        cargoArtifacts = null;
        postFixup = ''
          for program in roostd roost-vmm-proxy roost-archive; do
            test -x "$out/bin/$program"
          done
          ln -s ${helper}/bin/roost-vz "$out/bin/roost-vz"
          mkdir -p "$out/libexec/roost"
          cat > "$out/libexec/roost/bundle.toml" <<EOF
          vz = "${helper}/bin/roost-vz"
          vmm-proxy = "$out/bin/roost-vmm-proxy"
          EOF
        '';
        meta.mainProgram = "roostd";
      };
    in
    {
      packages = onMac {
        roost-node = node;
        roost-vz = helper;
      };
      checks = onMac {
        roost-darwin-module = import ./darwin/check.nix { inherit lib pkgs; };
      };
    };
}
