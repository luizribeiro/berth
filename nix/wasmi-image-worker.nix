{
  perSystem =
    {
      config,
      lib,
      pkgs,
      berthBuild,
      ...
    }:
    let
      host = pkgs.stdenv.hostPlatform;
      supported =
        (host.isLinux && (host.isx86_64 || host.isAarch64)) || (host.isDarwin && host.isAarch64);
      imageGuest = berthBuild {
        crates = [ "berth-image-codec-guest" ];
        cargoArtifacts = null;
        env.CARGO_PROFILE_RELEASE_STRIP = "symbols";
        cargoExtraArgs = "--locked --package berth-image-codec-guest --target wasm32-unknown-unknown";
        doNotPostBuildInstallCargoBinaries = true;
        installPhaseCommand = ''
          mkdir -p "$out"
          cp "''${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/berth_image_codec_guest.wasm" \
            "$out/berth_image_codec_guest.wasm"
        '';
      };
    in
    {
      packages = lib.optionalAttrs supported {
        roost-node-wasmi-images = config.packages.roost-node.override (node: {
          pname = "roost-node-wasmi-images";
          crates = node.crates ++ [ "berth-image-worker" ];
          features = (node.features or [ ]) ++ [
            "berthd/wasmi-image-worker"
            "berth-image-worker/wasmi-image-worker"
          ];
          env = (node.env or { }) // {
            BERTH_IMAGE_WORKER_GUEST = "${imageGuest}/berth_image_codec_guest.wasm";
          };
          postInstall = (node.postInstall or "") + ''
            test -x "$out/bin/berth-image-worker"
          '';
        });
      };
    };
}
