{
  lib,
  pkgs,
  cfg,
}:
let
  generated = import ../generated/options.nix { inherit lib; };
  kinds = removeAttrs generated.options [
    "version"
    "signedChanges"
  ];
  manifest = lib.mapAttrs (name: _: cfg.${name}) kinds // {
    version = generated.options.version.default;
    inherit (cfg.fleet) signedChanges;
  };

in
{
  inherit generated kinds;
  manifestFile = pkgs.writers.writeJSON "roost-manifest.json" manifest;
  nodeConfig = (pkgs.formats.toml { }).generate "node.toml" (
    lib.filterAttrsRecursive (_: value: value != null) cfg.node
  );
  applyArgs = [
    "apply"
    "--file"
    cfg.node.manifest
    "--manager"
    "nix"
    # For one image or one VM.
    "--timeout"
    "15m"
  ]
  ++ lib.optional cfg.prune "--prune";
}
