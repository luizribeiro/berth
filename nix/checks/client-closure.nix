# The client can be installed without anything that runs VMs.
{ pkgs, berth }:
let
  client = berth.packages.berth;
  closure = pkgs.closureInfo { rootPaths = [ client ]; };
in
pkgs.runCommand "berth-client-closure" { } ''
  sed 's|^${builtins.storeDir}/[^-]*-||' ${closure}/store-paths > names
  if grep -iE 'qemu|OVMF|edk2|berthd|berth-node|passt|vhost-device|systemd' names; then
    echo 'the client brings these along'
    exit 1
  fi
  size=$(cat ${closure}/total-nar-size)
  if (( size > 60 * 1024 * 1024 )); then
    echo "the client and what it needs have $size bytes:"
    cat names
    exit 1
  fi
  for name in berth berthtop; do
    program=${client}/bin/$name
    if ${pkgs.binutils-unwrapped}/bin/readelf --program-headers "$program" | grep INTERP; then
      echo "$name is not statically linked"
      exit 1
    fi
    "$program" --version | grep -Fx "$name ${client.version}"
  done
  echo "$size" > $out
''
