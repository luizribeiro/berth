{ inputs, ... }:
{
  perSystem =
    {
      config,
      lib,
      pkgs,
      roostBuild,
      rustToolchain,
      ...
    }:
    let
      craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;
      crates = [
        "roost"
        "roostop"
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
      inherit (roostBuild { inherit crates; }) src version;
      build =
        { profile }:
        roostBuild {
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
            installShellCompletion --cmd roost \
              --bash <("$out/bin/roost" completions bash) \
              --fish <("$out/bin/roost" completions fish) \
              --zsh <("$out/bin/roost" completions zsh)
          '';
          meta.mainProgram = "roost";
        };
      # Tests override the profile, because this one takes much longer to build.
      roost = lib.makeOverridable build { profile = "dist"; };
    in
    {
      packages = {
        inherit roost;
        # A host that can run VMs gets the node too, so that one install is enough to start one.
        default =
          if config.packages ? roost-node then
            pkgs.symlinkJoin {
              name = "roost-with-node-${roost.version}";
              paths = [
                roost
                config.packages.roost-node
              ];
              # `nix run` executes roost without adding its siblings to PATH.
              nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
              postBuild = ''
                wrapProgram "$out/bin/roost" --prefix PATH : "${config.packages.roost-node}/bin"
              '';
              meta.mainProgram = "roost";
            }
          else
            roost;
      };
      apps.roostop = {
        type = "app";
        meta.description = "Monitor Roost nodes and virtual machines in the terminal";
        program = lib.getExe' roost "roostop";
      };
      checks.roost = config.legacyPackages.testPackages.roost;
    };
}
