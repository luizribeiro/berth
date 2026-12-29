# The decoder that a Mac interprets, because it cannot confine the native one. Its tests run anywhere.
{
  perSystem =
    { roostBuild, ... }:
    let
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
      imageWorkerGuest = "${imageGuest}/roost_image_codec_guest.wasm";
    in
    {
      _module.args = { inherit imageWorkerGuest; };

      checks.image-worker = roostBuild {
        crates = [ "roost-image-worker" ];
        # This also runs on a Mac, and the workspace has Linux-only launchers.
        cargoArtifacts = null;
        env.ROOST_IMAGE_WORKER_GUEST = imageWorkerGuest;
        doCheck = true;
        # Tests that need the guest are ignored by default. Those in tests/ also need Darwin 27.
        cargoTestExtraArgs = "--bins -- --include-ignored";
      };
    };
}
