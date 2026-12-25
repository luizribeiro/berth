# The NixOS module evaluates in a minimal system, and refuses one that has no room for the accounts
# of VMs.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  withUsers = count: {
    imports = [ berth.nixosModules.berth ];
    services.berth.enable = true;
    users.users = lib.genAttrs' (lib.range 1 count) (
      number: lib.nameValuePair "user${toString number}" { isNormalUser = true; }
    );
  };
  inherit
    (pkgs.testers.runNixOSTest {
      name = "berth-module-eval";
      nodes = {
        machine = withUsers 12;
        crowded = withUsers 13;
      };
      testScript = "";
    })
    nodes
    ;
  refused = lib.filter (assertion: !assertion.assertion) nodes.crowded.assertions;
in
assert lib.any (assertion: lib.hasInfix "autoSubUidGidRange" assertion.message) refused;
pkgs.runCommand "berth-module-eval" { } ''
  echo ${builtins.unsafeDiscardStringContext nodes.machine.system.build.toplevel.drvPath} > $out
''
