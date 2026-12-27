# Everything that a manifest can say is an option of the module, and no option written by hand says
# it a second time. `cargo xtask schema` checks the same between the API and the manifest.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  schema = lib.importJSON ../../crates/portable/api/schema/manifest.json;

  inherit
    (import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      modules = [
        berth.nixosModules.roost
        { nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system; }
      ];
    })
    options
    ;
  paths =
    prefix: tree:
    lib.concatLists (
      lib.mapAttrsToList (
        name: value:
        if lib.isOption value then [ (prefix ++ [ name ]) ] else paths (prefix ++ [ name ]) value
      ) tree
    );
  found = map (lib.concatStringsSep ".") (paths [ ] options.services.roost);

  # Where the module has a property of the manifest, if not under its own name.
  elsewhere = {
    signedChanges = "fleet.signedChanges";
    # The manifest is written by the module, in the version that it knows.
    version = null;
  };
  declared = lib.filter (path: path != null) (
    map (name: elsewhere.${name} or name) (lib.attrNames schema.properties)
  );

  byHand = [
    # How Roost is installed. None of it is an object.
    "enable"
    "package"
    "clientPackage"
    "bundle"
    "backends"
    "openFirewall"
    "prune"
    # These limit what somebody can do who has taken over the daemon or an account with every
    # right, so the API only shows them, as `hostConfig` of a node.
    "node.name"
    "node.limits.agent.install"
    "node.limits.perNode.diskGib"
    "node.limits.perNode.memoryMib"
    "node.limits.perNode.vcpus"
    "node.limits.perNode.vms"
    "node.limits.vm.cpuWeight"
    "node.limits.vm.diskGib"
    "node.limits.vm.memoryMib"
    "node.limits.vm.ttlSeconds"
    "node.limits.vm.vcpus"
    "node.listen.iroh"
    "node.log"
    "node.storageRoots"
    "node.backupRoots"
    "node.localAdmins"
    "node.manifest"
    "node.fleet.admins"
    "node.fleet.joinTokenFile"
    "node.fleet.hostHints"
  ];

  # The fields of an option against those of its definition in the schema, at every depth.
  generated = import ../generated/options.nix { inherit lib; };
  fields = type: lib.attrNames (removeAttrs (type.getSubOptions [ ]) [ "_module" ]);
  different = lib.filter (
    name:
    let
      definition = schema."$defs".${name};
    in
    definition ? properties && fields generated.types.${name} != lib.attrNames definition.properties
  ) (lib.attrNames schema."$defs");

  problems =
    map (path: "no option for ${path}") (lib.subtractLists found declared)
    ++ map (path: "an option that is neither generated nor in the list: ${path}") (
      lib.subtractLists (declared ++ byHand) found
    )
    ++ map (name: "the fields of ${name} differ") different;
in
lib.throwIfNot (problems == [ ]) (lib.concatStringsSep "\n" problems) pkgs.emptyFile
