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
      config,
      roostBuild,
      imageWorkerGuest,
      ...
    }:
    let
      onMac = lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-darwin");
      helper = pkgs.callPackage ./darwin/vz.nix { };
      guestAgent = config.packages.roost-guest-agent-setup;
      node = roostBuild {
        passthru = { inherit guestAgent; };
        pname = "roost-node";
        profile = "dist";
        crates = [
          "roostd"
          "roost-vmm-proxy"
          "roost-archive"
          "roost-image-worker"
        ];
        # The workspace also has Linux-only launchers.
        cargoArtifacts = null;
        env.ROOST_IMAGE_WORKER_GUEST = imageWorkerGuest;
        preBuild = ''test -s "$ROOST_IMAGE_WORKER_GUEST"'';
        postFixup = ''
          for program in roostd roost-vmm-proxy roost-archive roost-image-worker; do
            test -x "$out/bin/$program"
          done
          ln -s ${helper}/bin/roost-vz "$out/bin/roost-vz"
          mkdir -p "$out/libexec/roost"
          cat > "$out/libexec/roost/bundle.toml" <<EOF
          vz = "${helper}/bin/roost-vz"
          vmm-proxy = "$out/bin/roost-vmm-proxy"
          guest-agent = "${guestAgent}"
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
