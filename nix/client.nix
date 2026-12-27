{ inputs, ... }:
{
  perSystem =
    {
      lib,
      pkgs,
      berthBuild,
      rustToolchain,
      ...
    }:
    let
      craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;
      crates = [
        "berth"
        "berthtop"
      ];
      cc = pkgs.pkgsStatic.stdenv.cc;
      target = pkgs.pkgsStatic.stdenv.hostPlatform.rust.rustcTarget;
      variable = lib.replaceStrings [ "-" ] [ "_" ] target;
      # Each binary must run on any Linux.
      static = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        CARGO_BUILD_TARGET = target;
        "CC_${variable}" = "${cc}/bin/${cc.targetPrefix}cc";
        "CARGO_TARGET_${lib.toUpper variable}_LINKER" = "${cc}/bin/${cc.targetPrefix}cc";
        "CARGO_TARGET_${lib.toUpper variable}_RUSTFLAGS" = "-C target-feature=+crt-static";
      };
      # Only to know where the source is, without its dependencies for another target.
      inherit (berthBuild { inherit crates; }) src version;
      build =
        { profile }:
        berthBuild {
          inherit crates profile;
          pname = "roost";
          env = static;
          cargoArtifacts = craneLib.buildDepsOnly {
            pname = "roost-static";
            CARGO_PROFILE = profile;
            inherit src version;
            cargoExtraArgs = "--locked " + lib.concatMapStringsSep " " (name: "--package ${name}") crates;
            strictDeps = true;
            doCheck = false;
            env = static;
          };
          # The two static programs share a 60 MiB closure budget.
          stripAllList = lib.optionals pkgs.stdenv.hostPlatform.isLinux [ "bin" ];
          nativeBuildInputs = [ pkgs.installShellFiles ];
          postInstall = ''
            ln -s berth "$out/bin/roost"
            ln -s berthtop "$out/bin/roostop"
            for cmd in roost berth; do
              installShellCompletion --cmd "$cmd" \
                --bash <("$out/bin/$cmd" completions bash) \
                --fish <("$out/bin/$cmd" completions fish) \
                --zsh <("$out/bin/$cmd" completions zsh)
            done
          '';
          meta.mainProgram = "roost";
        };
      # The packages for people to install choose another profile.
      roost = lib.makeOverridable build { profile = "release"; };
    in
    {
      packages = {
        inherit roost;
        berth = roost;
        default = roost;
      };
      apps.roostop = {
        type = "app";
        meta.description = "Monitor Roost nodes and virtual machines in the terminal";
        program = lib.getExe' roost "roostop";
      };
      checks.berth = roost;
    };
}
