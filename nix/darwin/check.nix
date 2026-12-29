{
  lib,
  pkgs,
  linux ? null,
}:
let
  declarations = {
    node.name = "studio";
    node.limits.vm.memoryMib = 4096;
    node.storageRoots = [ "/srv/guests" ];
    volumes.data.spec.size = 8;
    vms.web.spec = {
      placement.profile = "arm64-linux-v1";
      cpu.vcpus = 2;
    };
    prune = false;
  };
  settings = {
    enable = true;
    instance = "sample";
    stateHome = "/Users/example/.local/state";
    runtimeDir = "/Users/example/.run";
    kernel = "/images/Linux Image";
    initrd = "/images/initrd";
  };
  qemu = {
    qemu = "/tools/qemu-system-aarch64";
    ovmfCode = "/images/code";
    ovmfVars = "/images/vars";
  };
  packages = {
    roost-node = pkgs.emptyDirectory // {
      guestAgent = pkgs.emptyDirectory;
    };
    roost = pkgs.writeShellScriptBin "roost" "exit 1";
  };
  darwinModules =
    (import ../darwin.nix { self.packages.aarch64-darwin = packages; }).flake.darwinModules;
  mac =
    system:
    pkgs
    // {
      stdenv.hostPlatform = {
        inherit system;
        isDarwin = true;
      };
    };
  evaluateOn =
    pkgs: values:
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [
        darwinModules.roost
        { services.roost = values; }
        {
          options = {
            environment.systemPackages = lib.mkOption {
              type = lib.types.listOf lib.types.package;
              default = [ ];
            };
            assertions = lib.mkOption {
              type = lib.types.listOf lib.types.attrs;
              default = [ ];
            };
            launchd.user.agents = lib.mkOption {
              type = lib.types.attrsOf (
                lib.types.submodule {
                  config._module.freeformType = lib.types.attrs;
                  options.serviceConfig = lib.mkOption {
                    type = lib.types.submodule {
                      config._module.freeformType = lib.types.attrs;
                      options.ProgramArguments = lib.mkOption { type = lib.types.listOf lib.types.str; };
                    };
                  };
                }
              );
              default = { };
            };
          };
        }
      ];
    }).config;
  evaluate = evaluateOn (if linux == null then pkgs else mac "aarch64-darwin");
  valid = cfg: lib.all (test: test.assertion) cfg.assertions;
  intel = evaluateOn (mac "x86_64-darwin") settings;
  direct = evaluate settings;
  declared = evaluate (settings // declarations);
  converge = cfg: cfg.launchd.user.agents.roost-converge.serviceConfig;
  apply = (converge declared).ProgramArguments;
  manifest = declared.services.roost.node.manifest;
  node = (agent declared).environment.ROOST_NODE_CONFIG;
  efi = removeAttrs settings [
    "kernel"
    "initrd"
  ];
  withQemu = backends: evaluate (efi // qemu // { inherit backends; });
  mixed = withQemu [
    "qemu"
    "vz"
  ];
  single = withQemu [ "qemu" ];
  reversed = withQemu [
    "vz"
    "qemu"
  ];
  rejected = extra: !(valid (evaluate (settings // extra)));
  automatic = evaluate (builtins.removeAttrs settings [ "runtimeDir" ]);
  runtime = length: "/${lib.concatStrings (lib.replicate length "x")}";
  agent = cfg: cfg.launchd.user.agents.roost;
  args = cfg: (agent cfg).serviceConfig.ProgramArguments;
  bundle = cfg: (agent cfg).environment.ROOST_BUNDLE;
in
assert (evaluate { }).launchd.user.agents == { };
assert lib.all valid [
  direct
  (evaluate efi)
  (evaluate (settings // qemu))
  mixed
  single
  reversed
];
assert valid declared;
assert lib.elem "services.roost requires Apple Silicon macOS." (
  map (test: test.message) (lib.filter (test: !test.assertion) intel.assertions)
);
assert valid automatic;
assert !(automatic.launchd.user.agents.roost.environment ? XDG_RUNTIME_DIR);
assert !(automatic.launchd.user.agents.roost-converge.environment ? XDG_RUNTIME_DIR);
assert direct.launchd.user.agents.roost.environment.XDG_RUNTIME_DIR == settings.runtimeDir;
assert direct.launchd.user.agents.roost-converge.environment.XDG_RUNTIME_DIR == settings.runtimeDir;
assert lib.head (args declared) == "${packages.roost-node}/bin/roostd";
assert lib.head apply == "${packages.roost}/bin/roost";
assert declared.environment.systemPackages == [ packages.roost ];
assert builtins.elem "--prune" (converge direct).ProgramArguments;
assert (converge direct).Umask == 63 && (agent direct).serviceConfig.Umask == 63;
assert
  direct.launchd.user.agents.roost-converge.environment.STATE_DIRECTORY
  == "${settings.stateHome}/roost/sample/converge";
assert rejected { runtimeDir = settings.stateHome; };
assert rejected { stateHome = "${settings.runtimeDir}/persistent"; };
assert
  lib.tail apply == [
    "--instance"
    "sample"
    "apply"
    "--file"
    manifest
    "--manager"
    "nix"
    "--timeout"
    "15m"
    "--require-node-manifest"
  ];
assert (converge declared).KeepAlive.SuccessfulExit == false;
assert rejected { node.localAdmins = [ 501 ]; };
assert rejected {
  node.fleet.joinTokenFile = "/run/invite";
  users.ana.spec = { };
};
assert
  linux == null
  || manifest == toString (linux declarations).environment.etc."roost/manifest.json".source;
assert lib.last (args direct) == "vz";
assert lib.last (args mixed) == "qemu,vz";
assert lib.last (args reversed) == "vz,qemu";
assert lib.last (args single) == "qemu";
assert (agent direct).environment.ROOST_INSTANCE == settings.instance;
assert (agent direct).environment.ROOST_MODE == "user";
assert rejected { backends = [ ]; };
assert rejected {
  backends = [
    "vz"
    "vz"
  ];
};
assert rejected { initrd = null; };
assert rejected { kernel = null; };
assert rejected { backends = [ "qemu" ]; };
assert rejected { inherit (qemu) qemu; };
assert !(rejected { runtimeDir = runtime 33; });
assert rejected { runtimeDir = runtime 34; };
pkgs.runCommand "roost-darwin-module" { } ''
  grep -Fx 'kernel = "/images/Linux Image"' ${bundle direct}
  grep -Fx 'initrd = "/images/initrd"' ${bundle direct}
  if grep -q 'qemu' ${bundle direct}; then exit 1; fi
  grep -Fx 'guest-agent = "${pkgs.emptyDirectory}"' ${bundle single}
  grep -Fx 'vz = "${pkgs.emptyDirectory}/bin/roost-vz"' ${bundle single}
  grep -Fx 'vmm-proxy = "${pkgs.emptyDirectory}/bin/roost-vmm-proxy"' ${bundle single}
  if grep -Eq 'kernel|initrd' ${bundle mixed}; then exit 1; fi
  grep -Fx 'qemu = "/tools/qemu-system-aarch64"' ${bundle mixed}
  grep -Fx 'ovmf-code = "/images/code"' ${bundle mixed}
  grep -Fx 'ovmf-vars = "/images/vars"' ${bundle mixed}
  grep -F 'memoryMib = 4096' ${node}
  grep -F 'manifest = "${manifest}"' ${node}
  grep -F 'arm64-linux-v1' ${manifest}
  touch "$out"
''
