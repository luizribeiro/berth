{
  perSystem =
    {
      lib,
      pkgs,
      config,
      roostBuild,
      ...
    }:
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Everything a node runs.
        roost-node = roostBuild {
          crates = [
            "roostd"
            "roost-archive"
            "roost-vmctl"
            "roost-launch"
            "roost-privd"
            "roost-relay"
          ];
          pname = "roost-node";
          profile = "dist";
          nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
          # A quarter of them would be the names of functions, for backtraces that nobody asks for. The
          # message of a panic has its file and line without them.
          stripAllList = [ "bin" ];
          # For `roostd user up`. Units name the bundle themselves, so nothing that runs as root is
          # wrapped.
          postInstall = ''
            wrapProgram $out/bin/roostd --set-default ROOST_BUNDLE ${config.packages.roost-bundle}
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
        # What the scripts of the appliance leave to a program.
        roost-os = roostBuild {
          crates = [ "roost-os" ];
          pname = "roost-os";
          profile = "dist";
          meta.mainProgram = "roost-os";
        };
      };
    };
}
