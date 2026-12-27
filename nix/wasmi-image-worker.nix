{
  perSystem =
    {
      config,
      lib,
      pkgs,
      roostBuild,
      ...
    }:
    let
      host = pkgs.stdenv.hostPlatform;
      supported =
        (host.isLinux && (host.isx86_64 || host.isAarch64)) || (host.isDarwin && host.isAarch64);
      imageGuest = roostBuild {
        crates = [ "roost-image-codec-guest" ];
        cargoArtifacts = null;
        env.CARGO_PROFILE_RELEASE_STRIP = "symbols";
        cargoExtraArgs = "--locked --package roost-image-codec-guest --target wasm32-unknown-unknown";
        doNotPostBuildInstallCargoBinaries = true;
        installPhaseCommand = ''
          mkdir -p "$out"
          cp "''${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/roost_image_codec_guest.wasm" \
            "$out/roost_image_codec_guest.wasm"
        '';
      };
    in
    {
      packages = lib.optionalAttrs supported {
        roost-node-wasmi-images = config.packages.roost-node.override (node: {
          pname = "roost-node-wasmi-images";
          crates = node.crates ++ [ "roost-image-worker" ];
          features = (node.features or [ ]) ++ [
            "roostd/wasmi-image-worker"
            "roost-image-worker/wasmi-image-worker"
          ];
          env = (node.env or { }) // {
            ROOST_IMAGE_WORKER_GUEST = "${imageGuest}/roost_image_codec_guest.wasm";
          };
          postInstall = (node.postInstall or "") + ''
            test -x "$out/bin/roost-image-worker"
          '';
        });
      };
    };
}
