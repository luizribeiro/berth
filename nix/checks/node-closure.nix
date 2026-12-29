# A node brings along only what it runs.
{ pkgs, roost }:
let
  node = roost.testPackages.roost-node;
  closure = pkgs.closureInfo { rootPaths = [ node ]; };
  expected = [
    "bundle.toml"
    "gcc-libgcc"
    "glibc"
    "libidn2"
    "libunistring"
    "ovmf-code.fd"
    "ovmf-vars.fd"
    "passt"
    "roost-guest-agent-setup"
    "roost-node"
    "roost-qemu"
    "systemctl"
    "vhost-device-vsock"
    "vmm-proxy"
    "xgcc-libgcc"
  ];
  # NAR sizes count the zero padding on the two 64 MiB flash banks of the virt board.
  mebibytes = 170 + (if pkgs.stdenv.hostPlatform.isAarch64 then 124 else 0);
in
pkgs.runCommand "roost-node-closure" { } ''
  # Without hashes and versions.
  sed --regexp-extended 's|^${builtins.storeDir}/[^-]*-||; s/-[0-9][^-]*(-rc[.][0-9]+)?(-[0-9]+)?//' ${closure}/store-paths |
    LC_ALL=C sort > found
  if ! diff --unified ${pkgs.writeText "expected" (pkgs.lib.concatLines expected)} found; then
    echo 'a node needs other packages than expected' >&2
    exit 1
  fi
  size=$(cat ${closure}/total-nar-size)
  if ((size > ${toString mebibytes} << 20)); then
    echo "a node and what it needs have $size bytes, more than ${toString mebibytes} MiB:" >&2
    xargs du --summarize --bytes < ${closure}/store-paths >&2
    exit 1
  fi
  bin=${node}/bin
  for program in roostd roost-archive roost-launch roost-privd roost-relay roost-vmctl; do
    test -x "$bin/$program"
  done
  echo "$size" > $out
''
