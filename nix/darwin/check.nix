{ lib, pkgs }:
let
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
  evaluate =
    values:
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [
        (import ./module.nix { berth-node = pkgs.emptyDirectory; })
        {
          options = {
            assertions = lib.mkOption {
              type = lib.types.listOf lib.types.attrs;
              default = [ ];
            };
            launchd.user.agents = lib.mkOption {
              type = lib.types.attrs;
              default = { };
            };
          };
          config.services.berth = values;
        }
      ];
    }).config;
  valid = cfg: lib.all (test: test.assertion) cfg.assertions;
  direct = evaluate settings;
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
  runtime = length: "/${lib.concatStrings (lib.replicate length "x")}";
  agent = cfg: cfg.launchd.user.agents.berth;
  args = cfg: (agent cfg).serviceConfig.ProgramArguments;
  bundle = cfg: (agent cfg).environment.BERTH_BUNDLE;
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
assert lib.last (args direct) == "vz";
assert lib.last (args mixed) == "qemu,vz";
assert lib.last (args reversed) == "vz,qemu";
assert lib.last (args single) == "qemu";
assert (agent direct).environment.BERTH_INSTANCE == settings.instance;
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
pkgs.runCommand "berth-darwin-module" { } ''
  grep -Fx 'kernel = "/images/Linux Image"' ${bundle direct}
  grep -Fx 'initrd = "/images/initrd"' ${bundle direct}
  if grep -q 'qemu' ${bundle direct}; then exit 1; fi
  grep -Fx 'vz = "${pkgs.emptyDirectory}/bin/berth-vz"' ${bundle single}
  grep -Fx 'vmm-proxy = "${pkgs.emptyDirectory}/bin/berth-vmm-proxy"' ${bundle single}
  if grep -Eq 'kernel|initrd' ${bundle mixed}; then exit 1; fi
  grep -Fx 'qemu = "/tools/qemu-system-aarch64"' ${bundle mixed}
  grep -Fx 'ovmf-code = "/images/code"' ${bundle mixed}
  grep -Fx 'ovmf-vars = "/images/vars"' ${bundle mixed}
  touch "$out"
''
