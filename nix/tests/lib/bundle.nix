# The programs that VMs run with, for tests. GitHub's machines are VMs themselves. A VM in a VM in one
# of those takes many minutes to boot with KVM, and seconds without. VMs with two CPUs get KVM all
# the same, and the QEMU that is shipped. The other one differs only in that it can do without KVM.
{
  pkgs,
  roost,
  emulator ? roost.testPackages.roost-qemu-tcg,
}:
let
  inherit (pkgs) lib;
  qemu = pkgs.writeShellScript "qemu" ''
    given=("$@")
    for arg in "''${given[@]}"; do
      shift
      case $arg in
        cpus=2,*) exec ${lib.getExe roost.packages.roost-qemu} "''${given[@]}" ;;
        host | host,*) arg=max''${arg#host} ;;
        kvm,device=*) arg=tcg,tb-size=64 ;;
      esac
      set -- "$@" "$arg"
    done
    exec ${emulator}/bin/${roost.testPackages.roost-qemu-tcg.meta.mainProgram} "$@"
  '';
in
pkgs.runCommand "bundle.toml" { } ''
  sed 's|^qemu = .*|qemu = "${qemu}"|' ${roost.packages.roost-bundle} > $out
''
