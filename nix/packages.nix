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
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux rec {
        # Everything a node runs.
        roost-node = berthBuild {
          crates = [
            "berthd"
            "berth-archive"
            "berth-vmctl"
            "berth-launch"
            "berth-privd"
            "berth-relay"
          ];
          pname = "roost-node";
          nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
          # A quarter of them would be the names of functions, for backtraces that nobody asks for. The
          # message of a panic has its file and line without them.
          stripAllList = [ "bin" ];
          # For `berthd user up`. Units name the bundle themselves, so nothing that runs as root is
          # wrapped.
          postInstall = ''
            wrapProgram $out/bin/berthd --set-default BERTH_BUNDLE ${config.packages.roost-bundle}
            ln -s berthd "$out/bin/roostd"
            for helper in archive vmctl launch privd relay; do
              ln -s "berth-$helper" "$out/bin/roost-$helper"
            done
          '';
          # The only library that they need of the compiler's, which are fifty times as large together.
          postFixup =
            let
              inherit (pkgs.stdenv.cc) cc;
            in
            ''
              for program in $(find $out/bin -type f); do
                patchelf --set-rpath "$(patchelf --print-rpath $program | sed 's|${cc.lib}|${cc.libgcc}|g')" $program
              done
            '';
          meta.mainProgram = "roostd";
        };
        berth-node = roost-node;
        # The client for tests, which can be made to end at a certain step.
        berth-failpoints = berthBuild {
          crates = [ "berth" ];
          features = [ "berth/failpoints" ];
          pname = "berth-failpoints";
          meta.mainProgram = "berth";
        };
        # What the scripts of the appliance leave to a program.
        roost-os = berthBuild {
          crates = [ "berth-os" ];
          pname = "roost-os";
          postInstall = ''
            ln -s berth-os "$out/bin/roost-os"
          '';
          meta.mainProgram = "roost-os";
        };
        berth-os = roost-os;
      };
    };
}
