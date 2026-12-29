# Everything that a manifest or node.toml can say is an option of the module, and the other options
# only say how Roost is installed. `cargo xtask schema` checks the same between the API and the
# manifest.
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  schema = lib.importJSON ../../crates/portable/api/schema/manifest.json;
  # These settings limit what somebody can do who has taken over the daemon or an account with every
  # right, so the API only shows them, as `hostConfig` of a node.
  nodeSchema = lib.importJSON ../../crates/daemon/service/config.schema.json;

  inherit
    (import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      modules = [
        roost.nixosModules.roost
        { nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system; }
      ];
    })
    options
    ;
  subOptions = type: removeAttrs (type.getSubOptions [ ]) [ "_module" ];
  paths =
    prefix: tree:
    lib.concatLists (
      lib.mapAttrsToList (
        name: value:
        let
          path = prefix ++ [ name ];
        in
        if lib.isOption value then
          # The other options have generated types, whose fields `different` compares.
          [ path ] ++ lib.optionals (lib.head path == "node") (paths path (subOptions value.type))
        else
          paths path value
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

  nodePaths =
    root:
    let
      resolve = value: if value ? "$ref" then root."$defs".${baseNameOf value."$ref"} else value;
      inside =
        prefix: value:
        let
          definition = resolve value;
        in
        lib.concatLists (
          lib.mapAttrsToList (
            name: field:
            let
              path = "${prefix}.${name}";
            in
            # In the module a map is one option, but an object is only a set of them.
            lib.optional (!(resolve field ? properties)) path ++ inside path field
          ) (definition.properties or { })
        )
        ++ lib.concatMap (inside prefix) (lib.attrValues (definition.patternProperties or { }));
    in
    inside "node" root;

  # How Roost is installed. None of it is an object.
  byHand = [
    "enable"
    "package"
    "clientPackage"
    "bundle"
    "backends"
    "openFirewall"
    "prune"
  ];

  compare =
    root:
    let
      known = declared ++ nodePaths root;
    in
    {
      missing = lib.subtractLists found known;
      undeclared = lib.subtractLists (known ++ byHand) found;
    };
  inherit (compare nodeSchema) missing undeclared;

  # If `compare` overlooked a field, the check would still pass. So it also has to find these.
  extended = lib.recursiveUpdate nodeSchema {
    properties.invented = { };
    "$defs" = {
      BackupRoot.properties.invented = { };
      VmLimits.properties.invented = { };
    };
  };
  reduced = nodeSchema // {
    properties = removeAttrs nodeSchema.properties [ "log" ];
  };
  overlooked =
    lib.subtractLists (compare extended).missing [
      "node.invented"
      "node.backupRoots.invented"
      "node.limits.vm.invented"
    ]
    ++ lib.subtractLists (compare reduced).undeclared [ "node.log" ];

  # The fields of an option against those of its definition in the schema, at every depth.
  generated = import ../generated/options.nix { inherit lib; };
  fields = type: lib.attrNames (subOptions type);
  different = lib.filter (
    name:
    let
      definition = schema."$defs".${name};
    in
    definition ? properties && fields generated.types.${name} != lib.attrNames definition.properties
  ) (lib.attrNames schema."$defs");

  problems =
    map (path: "no option for ${path}") missing
    ++ map (path: "an option that is in neither a schema nor the list: ${path}") undeclared
    ++ map (path: "the comparison overlooks ${path}") overlooked
    ++ map (name: "the fields of ${name} differ") different;
in
lib.throwIfNot (problems == [ ]) (lib.concatStringsSep "\n" problems) pkgs.emptyFile
