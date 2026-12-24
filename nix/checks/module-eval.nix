# The NixOS module evaluates in a minimal system.
{ pkgs, berth }:
let
  inherit
    (pkgs.testers.runNixOSTest {
      name = "berth-module-eval";
      nodes.machine = {
        imports = [ berth.nixosModules.berth ];
        services.berth.enable = true;
      };
      testScript = "";
    })
    nodes
    ;
in
pkgs.runCommand "berth-module-eval" { } ''
  echo ${builtins.unsafeDiscardStringContext nodes.machine.system.build.toplevel.drvPath} > $out
''
