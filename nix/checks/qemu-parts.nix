# What QEMU can do is what somebody has looked at: a new version or a change of its configuration
# brings nothing along unseen. That berth finds all that it asks for is up to the conformance cases.
{ pkgs, berth }:
let
  file = "${pkgs.stdenv.hostPlatform.parsed.cpu.name}.txt";
in
pkgs.runCommand "berth-qemu-parts" { qemu = pkgs.lib.getExe berth.packages.berth-qemu; } ''
  list() { $qemu -accel qtest $2 | sed --quiet --regexp-extended "s/$3/$1 \1/p"; }
  {
    list accel '-accel help' '^([a-z]+)$'
    list device '-device help' '^name "([^"]+)".*'
    list drive '-machine none -drive format=help' '^Supported formats: (.*)'
    # Each version of QEMU has a new one of the same kind.
    list machine '-machine help' '^([a-z0-9.-]*[a-z0-9]) .*' | sed --regexp-extended 's/-[0-9]+\.[0-9]+$//'
    list netdev '-machine none -netdev help' '^([a-z-]+)$'
    list object '-object help' '^  ([a-z0-9-]+)$'
  } | grep --invert-match -- '-cpu$' | LC_ALL=C sort --unique > parts
  if ! diff --unified ${../bundle/parts + "/${file}"} parts; then
    echo 'QEMU has other parts than nix/bundle/parts/${file} says. Lines with a plus are new.' >&2
    exit 1
  fi
  touch $out
''
