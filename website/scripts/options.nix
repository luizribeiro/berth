let
  # A path input would also copy the local Cargo target and node_modules into the store.
  project = builtins.getFlake "git+file://${toString ../..}";
  inherit (project.inputs.nixpkgs) lib;
  system = lib.nixosSystem {
    modules = [
      project.nixosModules.berth
      { nixpkgs.hostPlatform = "x86_64-linux"; }
    ];
  };
  options = lib.optionAttrSetToDocList { inherit (system.options.services) berth; };
in
map (
  opt:
  {
    inherit (opt) name type;
    description = opt.description or "";
  }
  // lib.optionalAttrs (opt ? default) { inherit (opt) default; }
  // lib.optionalAttrs (opt ? example) { inherit (opt) example; }
) (lib.filter (opt: opt.visible && !opt.internal) options)
