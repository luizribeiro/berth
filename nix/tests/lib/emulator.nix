# For a host whose VMs run with ./bundle.nix.
{ lib, ... }:
{
  # An emulator writes the code that it then runs, and the QEMU that is shipped is none.
  systemd.services."berth-vm@" = {
    restartIfChanged = false;
    serviceConfig.MemoryDenyWriteExecute = lib.mkForce false;
  };
}
